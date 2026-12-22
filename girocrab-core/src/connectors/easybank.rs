//! easybank (formerly Barclays Deutschland, BAWAG Group) credit cards via the
//! web portal's JSON API (`banking.easybank.de`, VeriBranch). No PSD2 access.
//!
//! Login: user name + password, then an SMS-TAN unless the portal recognises
//! the client by its tracking cookie (sent back as `BrowserTrackingToken`);
//! the cookies are persisted in the connection state so later syncs skip the
//! TAN. Every request needs `UniqueKey` (from the login page / login
//! response), the `XSRF-TOKEN` cookie and an Application-Insights style
//! `Request-Id` (`<trace uuid>.2.<uuid>`); other ids are rejected with
//! `VINZ_PV_001`. Details: `docs/easybank-connector.md`.
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::cookie::{CookieStore, Jar};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BankConnector, Challenge, ChallengeKind, ChallengeResponse, ConnectContext, ContentIds,
    Documents, FetchResult, Phase, RemoteAccount, RemoteTransaction,
};
use crate::{
    error::{CoreError, CoreResult},
    i18n::tr,
    models::AccountKind,
    secret::{SecretJson, SecretString},
};

const BASE: &str = "https://banking.easybank.de";
/// The portal keeps at most two years of history.
const MAX_DAYS: i64 = 730;
/// Without a fresh SCA the portal serves 90 days (PSD2).
const NO_TAN_DAYS: i64 = 89;
/// external_id prefix of pre-authorised card payments (holds, #2640).
const HOLD_PREFIX: &str = "pending-hold-easybank-";
/// Session cookies are recreated on every login; everything else (the
/// browser-tracking cookie) is kept so the portal recognises GiroCrab.
const SESSION_COOKIES: [&str; 6] = [
    "ASP.NET_SessionId",
    ".ASPXAUTH",
    "XSRF-TOKEN",
    "__RequestVerificationToken",
    "ARRAffinity",
    "ARRAffinitySameSite",
];

fn invalid() -> CoreError {
    CoreError::InvalidInput {
        message: tr("easybank: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen.").into(),
    }
}

/// Name of a field the portal left out or sent in another form (never its value): the
/// warning about the account names it, so a report says what changed (#2852).
type Field = &'static str;

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().map(str::trim).unwrap_or("")
}

fn required(v: &Value, key: Field) -> Result<&str, Field> {
    Some(text(v, key)).filter(|s| !s.is_empty()).ok_or(key)
}

/// Installment loans (`AccountType: "Loan"`, #2852) are listed with the cards, but their
/// figures come from another call and their bookings were never seen: left out, not read as a card.
fn is_loan(a: &Value) -> bool {
    text(a, "AccountType") == "Loan"
}

/// `AccountType` for a warning: the portal's type name only, never other text.
fn account_type(a: &Value) -> &str {
    Some(text(a, "AccountType"))
        .filter(|t| !t.is_empty() && t.len() <= 20 && t.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("?")
}

/// `YYYY-MM-DD` of an ISO timestamp; `None` for the portal's empty `0001-01-01`.
fn date(v: &Value, key: &str) -> Option<String> {
    let s = text(v, key).get(..10)?;
    jiff::civil::Date::strptime("%Y-%m-%d", s).ok()?;
    (!s.starts_with("0001-")).then(|| s.to_string())
}

/// `{ "Value": 12.34, "Currency": { "Code": "EUR" } }` → (cents, currency).
/// The portal returns binary-float artefacts; round once at the boundary.
fn money(v: &Value, key: Field) -> Result<(i64, String), Field> {
    let m = &v[key];
    let cents = crate::money::json_number_to_cents_rounded(&m["Value"]).map_err(|_| key)?;
    Ok((cents, text(&m["Currency"], "Code").to_uppercase()))
}

fn account(a: &Value) -> Result<RemoteAccount, Field> {
    let number = required(a, "Number")?;
    let (balance_cents, currency) = money(a, "CurrentBalance")?;
    let name = [text(a, "ProductName"), text(a, "AccountName")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("easybank Kreditkarte");
    Ok(RemoteAccount {
        external_ref: format!("card:{number}"),
        name: name.into(),
        owner: String::new(),
        iban: text(a, "IBAN").replace(' ', ""),
        account_number: number.into(),
        currency: if currency.is_empty() {
            "EUR".into()
        } else {
            currency
        },
        kind: AccountKind::CreditCard,
        balance_cents,
        balance_date: super::today(),
    })
}

/// Credit line of a card (`CurrentCreditLimit`, cents ≥ 0) in the card's currency (#2592).
/// Display metadata only: an absent, unreadable or foreign-currency value is `None` and never
/// fails the fetch. `AvailableCreditLimit` is what is left, so it is never used as the line.
fn credit_limit(a: &Value, currency: &str) -> Option<i64> {
    let limit = &a["CurrentCreditLimit"];
    let (amount, code) = if limit.is_object() {
        (&limit["Value"], text(&limit["Currency"], "Code"))
    } else {
        (limit, "")
    };
    if !code.is_empty() && !code.eq_ignore_ascii_case(currency) {
        return None;
    }
    // the sign is checked before rounding: -0.001 would round to a valid 0 and wipe the stored line
    let negative = amount.as_f64().is_some_and(|v| v < 0.0)
        || amount
            .as_str()
            .is_some_and(|s| s.trim_start().starts_with('-'));
    if negative {
        return None;
    }
    crate::money::json_number_to_cents_rounded(amount).ok()
}

/// What the bank still lets the card spend (`AvailableCreditLimit`, cents) in the card's currency
/// (#2626). The bank deducts pending payments here, the balance does not. It may be 0 or negative
/// (over the line). Display metadata only: an absent, unreadable or foreign-currency value is
/// `None` and never fails the fetch. It is never stored as the credit line.
fn available_credit(a: &Value, currency: &str) -> Option<i64> {
    let available = &a["AvailableCreditLimit"];
    let (amount, code) = if available.is_object() {
        (&available["Value"], text(&available["Currency"], "Code"))
    } else {
        (available, "")
    };
    if !code.is_empty() && !code.eq_ignore_ascii_case(currency) {
        return None;
    }
    crate::money::json_number_to_cents_rounded(amount).ok()
}

/// A pre-authorised card payment: the booking list marks it with
/// `TransactionType: "Pending"` (with `IsPending: false`), the dashboard with
/// `IsPending: true` (#2640).
fn is_pending(t: &Value) -> bool {
    t["IsPending"].as_bool() == Some(true) || text(t, "TransactionType") == "Pending"
}

/// One booking or hold; `snapshot` gives holds their id.
fn transaction(account_ref: &str, t: &Value) -> Result<RemoteTransaction, Field> {
    let booking_date = date(t, "PostingDate")
        .or_else(|| date(t, "TransactionDate"))
        .ok_or("PostingDate")?;
    let value_date = date(t, "TransactionDate")
        .or_else(|| date(t, "ValueDate"))
        .unwrap_or_else(|| booking_date.clone());
    // `Amount` is the original currency and may be 0 without a currency;
    // `LocalCurrencyAmount` is always the card currency. Both are unsigned.
    let (local, local_currency) = money(t, "LocalCurrencyAmount")?;
    let sign = match text(t, "TransactionNature") {
        "Debit" => -1,
        "Credit" => 1,
        _ => return Err("TransactionNature"),
    };
    let merchant = text(t, "MerchantName");
    let description = text(t, "Description");
    let counterparty = if description.is_empty() {
        merchant
    } else {
        description
    };
    let mut purpose = if merchant != counterparty {
        merchant.to_string()
    } else {
        String::new()
    };
    if let Ok((original, currency)) = money(t, "Amount")
        && original != 0
        && !currency.is_empty()
        && currency != local_currency
    {
        let foreign = format!(
            "{} {}.{:02}",
            currency,
            original.abs() / 100,
            original.abs() % 100
        );
        purpose = [purpose.as_str(), &foreign]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" · ");
    }
    let booking_text = [
        text(t, "TransactionCodeDescription"),
        text(t, "TransactionCode"),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or("")
    .to_string();
    Ok(RemoteTransaction {
        account_ref: account_ref.into(),
        // `InternalID` is regenerated on every login (live-tested: a second
        // sync duplicated every booking) and the portal's reference numbers
        // repeat, so `store_fetch` derives a content id (dates, amount,
        // counterparty, purpose; identical bookings are numbered).
        external_id: String::new(),
        booking_date,
        value_date,
        amount_cents: sign * local.abs(),
        currency: if local_currency.is_empty() {
            "EUR".into()
        } else {
            local_currency
        },
        counterparty: counterparty.into(),
        counterparty_iban: String::new(),
        purpose,
        booking_text,
        ..Default::default()
    })
}

/// Maps collected cards: `{ "version": 1, "cards": [ { "account": {…},
/// "transactions": [ … ], "holds_incomplete": bool } ] }` (field names as the
/// portal returns them; `holds_incomplete` and `endless` are set by `card_entry`).
pub(crate) fn snapshot(json: &str) -> CoreResult<FetchResult> {
    let v: Value = serde_json::from_str(json).map_err(|_| invalid())?;
    if v["version"].as_u64() != Some(1) {
        return Err(invalid());
    }
    let cards = v["cards"].as_array().ok_or_else(invalid)?;
    let mut out = FetchResult::default();
    for card in cards {
        if is_loan(&card["account"]) {
            let hint =
                tr("easybank: Ratenkredite ruft GiroCrab noch nicht ab, nur die Kreditkarten.");
            if !out.hints.iter().any(|h| h == hint) {
                out.hints.push(hint.into());
            }
            continue;
        }
        if card["endless"].as_bool() == Some(true) {
            out.warnings.push(crate::i18n::trf(
                "easybank: Die Umsatzliste eines Kontos vom Typ „{0}“ endet nach 60 Seiten (3000 Umsätze) nicht; das Konto wurde nicht übernommen.",
                &[&account_type(&card["account"])],
            ));
        // One account the portal answers for in another form must not cost the others (#2852).
        } else if let Err(field) = add_card(&mut out, card) {
            out.warnings.push(crate::i18n::trf(
                "easybank: Ein Konto vom Typ „{0}“ wurde nicht übernommen, weil die Portalantwort unvollständig oder ungültig ist (Feld {1}).",
                &[&account_type(&card["account"]), &field],
            ));
        }
    }
    if out.accounts.is_empty() {
        // nothing to store: the alert names the reason (only loans: the hint says it)
        if let Some(message) = out.warnings.first() {
            return Err(CoreError::InvalidInput {
                message: message.clone(),
            });
        }
        if out.hints.is_empty() {
            return Err(invalid());
        }
    }
    out.hold_prefix = Some(HOLD_PREFIX.into());
    Ok(out)
}

/// One card with its bookings: added only when all of it reads.
fn add_card(out: &mut FetchResult, card: &Value) -> Result<(), Field> {
    let acc = account(&card["account"])?;
    let mut hold_ids = ContentIds::default();
    let mut transactions = Vec::new();
    for t in card["transactions"].as_array().ok_or("Transactions")? {
        let mut tx = transaction(&acc.external_ref, t)?;
        // A hold has no posting date yet, so its content id changes once
        // it is booked: as a hold it is replaced by the booking.
        if is_pending(t) {
            tx.external_id = format!("{HOLD_PREFIX}{}", hold_ids.next(&tx));
        }
        transactions.push(tx);
    }
    // `account` requires `CurrentBalance`: the balance is always reported (also 0), so
    // `store_fetch` never derives one from the stored rows (which include the holds).
    out.balances_reported.push(acc.external_ref.clone());
    out.transactions.extend(transactions);
    if card["holds_incomplete"].as_bool() == Some(true) {
        out.holds_incomplete.push(acc.external_ref.clone());
    }
    if let Some(cents) = credit_limit(&card["account"], &acc.currency) {
        out.credit_limits.push((acc.external_ref.clone(), cents));
    }
    if let Some(cents) = available_credit(&card["account"], &acc.currency) {
        out.available_credits
            .push((acc.external_ref.clone(), cents));
    }
    out.accounts.push(acc);
    Ok(())
}

fn bank_error(item: &Value) -> CoreError {
    let e = &item["Result"]["Error"];
    let message = [text(e, "DisplayMessage"), text(e, "Description")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    CoreError::Bank {
        code: format!("easybank.{}", text(e, "Code")),
        message: if message.is_empty() {
            tr("easybank: Die Anfrage wurde abgelehnt.").into()
        } else {
            message
        },
    }
}

fn captcha() -> CoreError {
    CoreError::Authentication {
        message: tr("easybank verlangt ein Captcha. Bitte einmal auf banking.easybank.de anmelden und den Abruf danach wiederholen.").into(),
    }
}

/// `UniqueKey` the login page embeds: `VeriBranch.Config.UniqueKey = '…';`.
fn page_unique_key(html: &str) -> Option<String> {
    let rest = html.split("VeriBranch.Config.UniqueKey").nth(1)?;
    let start = rest.find('\'')? + 1;
    let end = start + rest[start..].find('\'')?;
    let key = rest[start..end].trim();
    (!key.is_empty() && key.len() < 100).then(|| key.to_string())
}

/// `%XX` decoding as `decodeURIComponent` does for the XSRF cookie ('+' stays).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Persistable cookies (`name=value`) from a `Cookie` header value.
/// A persisted `name=value` pair is only replayed when it cannot smuggle
/// attributes (`;`) or extra header lines (control characters) into the jar.
fn valid_cookie(c: &str) -> bool {
    c.split_once('=')
        .is_some_and(|(name, _)| !name.trim().is_empty())
        && !c.contains(';')
        && !c.chars().any(|ch| ch.is_control())
}

fn persistent_cookies(header: &str) -> Vec<String> {
    header
        .split(';')
        .map(str::trim)
        .filter(|c| {
            let name = c.split('=').next().unwrap_or("");
            !c.is_empty() && !SESSION_COOKIES.contains(&name) && !name.starts_with("ai_")
        })
        .map(str::to_string)
        .collect()
}

/// Request body for one page of bookings (all fields are required).
fn transactions_query(account: &Value, days: i64, page: u32) -> Value {
    let end = jiff::Timestamp::now();
    let start = end - jiff::SignedDuration::from_hours(days * 24);
    let millis = |t: jiff::Timestamp| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    json!({
        "SelectedApprovalRule": 0, "SelectedApprovalSubRule": 0, "DisableNonStp": false,
        "IsSourceFutureDated": false, "OpenCaseAndExecuteTransaction": false,
        "OpenConditionalCase": false, "OpenCaseAndNotExecute": false,
        "Account": account,
        "StartDate": millis(start),
        "EndDate": millis(end),
        "HasStartAmountValue": false, "HasEndAmountValue": false, "TransactionFlag": "All",
        "TransactionTypeIndicator": 0, "Status": "ALL", "OTPAlreadyChecked": false,
        "IsExporting": false, "hasOptionDetail": false, "CardNetwork": "Undefined",
        "IsDisputeOnly": false, "IsStatementDateSelected": false,
        "StatementDate": "0001-01-01T00:00:00+00:00", "FetchAll": false, "HasFilters": false,
        "HasSorting": false, "PageSize": 50, "PageIndex": page, "SortingOrder": "Ascending",
        "IncludeTotalCount": false, "Take": 50, "Skip": page * 50,
        "IsDisputeCategorySelection": false, "TwoFactorAuthentication": { "Password": "" },
        "Currency": "EUR", "Description": ""
    })
}

/// Cards from a flow start's `InitialCallResponses` (`…/GetAccountList`).
fn initial_account_list(flow: &Value) -> Vec<Value> {
    flow["InitialCallResponses"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| text(&c["Config"], "Url").ends_with("GetAccountList"))
        .and_then(|c| c["Response"]["Item"]["AccountList"].as_array().cloned())
        .unwrap_or_default()
}

/// Days from `since` (YYYY-MM-DD) until today, within the portal's limits.
fn days_since(since: &str) -> i64 {
    jiff::civil::Date::strptime("%Y-%m-%d", since)
        .map(|d| crate::dates::days_between(d, crate::dates::today()) + 1)
        .unwrap_or(MAX_DAYS)
        .clamp(1, MAX_DAYS)
}

#[derive(Default)]
pub struct EasybankConnector {
    jar: Arc<Jar>,
    client: Option<reqwest::Client>,
    unique_key: String,
    trace_id: String,
    /// `Item.Request` of the last login step, echoed to the next one.
    login_request: Value,
    logged_in: bool,
    /// Statement dates of the stored state, kept when a fetch fails.
    stored_statements: HashMap<String, Vec<String>>,
}

impl EasybankConnector {
    pub fn new() -> Self {
        Self::default()
    }

    fn url() -> reqwest::Url {
        reqwest::Url::parse(BASE).expect("static url")
    }

    fn client(&mut self) -> CoreResult<reqwest::Client> {
        if let Some(c) = &self.client {
            return Ok(c.clone());
        }
        let c = super::http::configure_reqwest(
            reqwest::Client::builder()
                .cookie_provider(self.jar.clone())
                .user_agent(super::BROWSER_UA)
                .timeout(std::time::Duration::from_secs(60))
                .redirect(super::same_host_redirects()),
        )
        .build()?;
        self.client = Some(c.clone());
        Ok(c)
    }

    fn restore_cookies(&self, cookies: &[SecretString]) {
        let url = Self::url();
        for c in cookies {
            let c = c.expose();
            if valid_cookie(c) {
                self.jar.add_cookie_str(
                    &format!("{c}; Domain=banking.easybank.de; Path=/; Secure; HttpOnly"),
                    &url,
                );
            }
        }
    }

    fn cookie_header(&self) -> String {
        self.jar
            .cookies(&Self::url())
            .and_then(|h| h.to_str().ok().map(str::to_string))
            .unwrap_or_default()
    }

    fn xsrf(&self) -> String {
        self.cookie_header()
            .split(';')
            .map(str::trim)
            .find_map(|c| c.strip_prefix("XSRF-TOKEN="))
            .map(percent_decode)
            .unwrap_or_default()
    }

    /// POST `path` with the headers the portal checks; returns the JSON
    /// envelope (`Item` + `Result`). An HTML answer means the session is gone.
    async fn post(&mut self, path: &str, body: &Value) -> CoreResult<Value> {
        let client = self.client()?;
        let request_id = format!("{}.2.{}", self.trace_id, uuid::Uuid::new_v4());
        let resp = client
            .post(format!("{BASE}/{path}"))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/plain, */*")
            .header("Accept-Language", "de-DE")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("UniqueKey", &self.unique_key)
            .header("X-XSRF-TOKEN", self.xsrf())
            .header("Request-Id", request_id)
            .header("Origin", BASE)
            .header("Referer", format!("{BASE}/"))
            .body(body.to_string())
            .send()
            .await?;
        let status = resp.status();
        let text = super::read_text_limited(resp).await?;
        serde_json::from_str::<Value>(&text).map_err(|_| CoreError::Protocol {
            message: format!(
                "easybank: {path}: HTTP {} {}",
                status.as_u16(),
                tr("ohne JSON-Antwort (Sitzung abgelaufen oder Portal geändert)")
            ),
        })
    }

    /// Like `post`, but fails unless `Result.IsSuccess`; returns `Item`.
    async fn call(&mut self, path: &str, body: &Value) -> CoreResult<Value> {
        let v = self.post(path, body).await?;
        if v["Result"]["IsSuccess"].as_bool() != Some(true) {
            return Err(bank_error(&v));
        }
        Ok(v["Item"].clone())
    }

    /// Reads a login step's answer and decides what comes next.
    async fn after_step(&mut self, item: Value) -> CoreResult<Phase> {
        if item["Request"]["NeedCaptcha"].as_bool() == Some(true) {
            return Err(captcha());
        }
        let response = &item["Response"];
        let key = text(response, "UniqueKey");
        if !key.is_empty() {
            self.unique_key = key.to_string();
        }
        self.login_request = item["Request"].clone();
        match text(response, "NextFlowItemType") {
            "OTPSecurity" => {
                // Sending the SMS is a separate call; if it fails the user can
                // still get a code (the portal may already have sent one).
                let body = self.login_request.clone();
                let _ = self
                    .call("call/directive/VbOtpboxDirective/SendOTP", &body)
                    .await;
                let phone = text(&response["Customer"], "MaskedMobilePhoneNumber");
                let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
                Ok(Phase::Challenge(Challenge {
                    kind: ChallengeKind::Code,
                    title: "easybank SMS-TAN".into(),
                    message: if digits.is_empty() {
                        tr("Bitte die SMS-TAN eingeben, die easybank an Ihre Mobilnummer gesendet hat.").into()
                    } else {
                        crate::i18n::trf(
                            "Bitte die SMS-TAN eingeben, die easybank an die Mobilnummer mit der Endung {0} gesendet hat.",
                            &[&digits],
                        )
                    },
                    method_name: "SMS-TAN".into(),
                    redirect_url: None,
                    image: None,
                    expires_in_seconds: Some(300),
                    poll_interval_seconds: 0,
                }))
            }
            "SuccessfulAuthentication" | "MainPage" | "" => {
                self.finish_login().await?;
                Ok(Phase::Ready)
            }
            _ => Err(CoreError::Authentication {
                message: tr("easybank verlangt einen zusätzlichen Schritt (z. B. neue AGB oder Passwortwechsel). Bitte einmal auf banking.easybank.de anmelden und den Abruf danach wiederholen.").into(),
            }),
        }
    }

    async fn finish_login(&mut self) -> CoreResult<()> {
        let mut body = self.login_request.clone();
        if body.is_object() {
            body["Password"] = Value::Null;
            body["OTPPassword"] = json!("");
        }
        // The web app continues to its dashboard (`RetailLanding`) here. The
        // data calls don't need it and the server may answer "Account
        // configuration not found for transactionName:RetailLanding", so this
        // step is best effort; `fetch` opens the transactions flow itself.
        let _ = self.post("call/flow/Login/AfterLogin", &body).await;
        self.logged_in = true;
        Ok(())
    }

    async fn bookings(&mut self, account: &Value, days: i64) -> CoreResult<Listing> {
        let mut out = Vec::new();
        for page in 0..MAX_BOOKING_PAGES {
            let item = self
                .call(
                    "call/directive/TransactionViewDirective/GetTransactions",
                    &transactions_query(account, days, page),
                )
                .await?;
            if item["OTPRequired"].as_bool() == Some(true) {
                return Ok(Listing::NeedsTan);
            }
            let list = item["Transactions"].as_array().cloned().unwrap_or_default();
            let n = list.len();
            out.extend(list);
            if item["HasMore"].as_bool() != Some(true) || n == 0 {
                return Ok(Listing::Complete(out));
            }
        }
        Ok(Listing::Endless)
    }
}

/// 60 pages of 50 bookings; a list that is longer for the period never ends.
const MAX_BOOKING_PAGES: u32 = 60;

/// A card's booking list for one period.
pub(super) enum Listing {
    Complete(Vec<Value>),
    /// The portal wants an SMS-TAN for this period.
    NeedsTan,
    /// Still `HasMore` after `MAX_BOOKING_PAGES` pages.
    Endless,
}

/// Whether a card's list for the period since its newest booking is asked again for the window
/// without TAN: when the portal wants a TAN, and for a list that does not end only in the login's
/// full fetch. In an ordinary sync the bookings between would be skipped for good
/// (`ConnectContext::full_fetch`), so the card is left out instead (#2852).
pub(super) fn retry_without_tan(first: &Listing, full_fetch: bool) -> bool {
    match first {
        Listing::NeedsTan => true,
        Listing::Endless => full_fetch,
        Listing::Complete(_) => false,
    }
}

/// A card as `snapshot` reads it.
pub(super) fn card_entry(account: &Value, listing: Listing) -> Value {
    match listing {
        Listing::Complete(transactions) => {
            json!({ "account": account, "transactions": transactions })
        }
        // still a TAN: the card stays, its stored holds too (#2640)
        Listing::NeedsTan => {
            json!({ "account": account, "transactions": [], "holds_incomplete": true })
        }
        Listing::Endless => json!({ "account": account, "endless": true }),
    }
}

/// 12 statements per page; 10 pages cover the portal's whole archive.
const MAX_STATEMENT_PAGES: u32 = 10;
const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;

#[async_trait]
impl BankConnector for EasybankConnector {
    async fn begin(&mut self, ctx: &ConnectContext) -> CoreResult<Phase> {
        let stored = stored_state(&ctx.state);
        self.stored_statements = stored.statements;
        if ctx.login_name.trim().is_empty() || ctx.secret.expose().is_empty() {
            return Err(CoreError::Authentication {
                message: tr("Benutzername und Passwort erforderlich").into(),
            });
        }
        self.restore_cookies(&stored.cookies);
        self.trace_id = uuid::Uuid::new_v4().to_string();
        let client = self.client()?;
        let html =
            super::read_text_limited(client.get(format!("{BASE}/Login")).send().await?).await?;
        self.unique_key = page_unique_key(&html).ok_or_else(|| CoreError::Protocol {
            message: tr("easybank: Anmeldeseite nicht erkannt (Portal geändert?).").into(),
        })?;
        self.call("services/flow/LoginTransaction", &json!({}))
            .await?;
        let body = json!({
            "DefineLater": false, "DisableNonStp": false, "IsCaptchaRequired": true,
            "IsNotLoginTransaction": false, "IsSourceFutureDated": false, "OTPPassword": "",
            "OpenCaseAndExecuteTransaction": false, "OpenCaseAndNotExecute": false,
            "OpenConditionalCase": false, "Password": ctx.secret.expose(),
            "SelectedApprovalRule": 0, "SelectedApprovalSubRule": 0,
            "SkipAuthenticationItem": false, "UserName": ctx.login_name.trim()
        });
        let v = self
            .post("services/flow/logintransaction/firstlevel/next", &body)
            .await?;
        if v["Item"]["Request"]["NeedCaptcha"].as_bool() == Some(true) {
            return Err(captcha());
        }
        if v["Result"]["IsSuccess"].as_bool() != Some(true) {
            let err = bank_error(&v);
            return Err(match err {
                CoreError::Bank { message, .. } => CoreError::Authentication { message },
                e => e,
            });
        }
        self.after_step(v["Item"].clone()).await
    }

    async fn respond(
        &mut self,
        _ctx: &ConnectContext,
        response: ChallengeResponse,
    ) -> CoreResult<Phase> {
        let ChallengeResponse::Code(tan) = response else {
            return Err(CoreError::InvalidInput {
                message: tr("Bitte die SMS-TAN eingeben.").into(),
            });
        };
        let tan = tan.expose().trim().to_string();
        if tan.is_empty() {
            return Err(CoreError::InvalidInput {
                message: tr("Bitte die SMS-TAN eingeben.").into(),
            });
        }
        let mut body = self.login_request.clone();
        if !body.is_object() {
            return Err(invalid());
        }
        body["OTPPassword"] = json!(tan);
        body["Password"] = Value::Null;
        let v = self
            .post("services/flow/logintransaction/otpsecurity/next", &body)
            .await?;
        if v["Result"]["IsSuccess"].as_bool() != Some(true) {
            let err = bank_error(&v);
            return Err(match err {
                CoreError::Bank { message, .. } => CoreError::Authentication { message },
                e => e,
            });
        }
        let mut item = v["Item"].clone();
        if text(&item["Response"], "NextFlowItemType") == "OTPSecurity" {
            return Err(CoreError::Authentication {
                message: tr("easybank: Die SMS-TAN wurde nicht akzeptiert.").into(),
            });
        }
        if item["Response"]["NextFlowItemType"].is_null() {
            item["Response"]["NextFlowItemType"] = json!("SuccessfulAuthentication");
        }
        self.after_step(item).await
    }

    async fn fetch(&mut self, ctx: &ConnectContext) -> CoreResult<FetchResult> {
        if !self.logged_in {
            return Err(CoreError::SessionClosed);
        }
        // "Kontoauszüge abrufen" for one card: statements only, no bookings.
        if let Documents::StatementsOnly(card) = &ctx.documents {
            let mut known = stored_state(&ctx.state).statements;
            let documents = self
                .statements(std::slice::from_ref(card), &mut known, true)
                .await?;
            return Ok(FetchResult {
                documents,
                state: self.state(known),
                ..Default::default()
            });
        }
        // Opening the transactions flow sets the server-side context the
        // booking calls run in and delivers the card list as an initial call.
        let flow = self
            .call("services/flow/AccountTransactionHistory", &json!({}))
            .await?;
        let mut accounts = initial_account_list(&flow);
        if accounts.is_empty() {
            let list = self
                .call("call/directive/CustomAccount/GetAccountList", &json!({}))
                .await?;
            accounts = list["AccountList"].as_array().cloned().unwrap_or_default();
        }
        let mut cards = Vec::new();
        for account in accounts
            .iter()
            .filter(|a| !text(a, "Number").is_empty() && text(a, "AccountStatus") != "Closed")
        {
            if is_loan(account) {
                cards.push(json!({ "account": account }));
                continue;
            }
            let external = format!("card:{}", text(account, "Number"));
            // At least the window without OTP: the list must hold every open
            // hold, `hold_prefix` removes the stored ones it lacks (#2640).
            let days = days_since(ctx.since_for(&external)).max(NO_TAN_DAYS);
            let mut listing = self.bookings(account, days).await?;
            if retry_without_tan(&listing, ctx.full_fetch) {
                listing = self.bookings(account, NO_TAN_DAYS).await?;
            }
            cards.push(card_entry(account, listing));
        }
        let mut out = snapshot(&json!({ "version": 1, "cards": cards }).to_string())?;
        let due = ctx.documents.due_statements();
        let mut known = stored_state(&ctx.state).statements;
        if !due.is_empty() {
            // Optional: a failed download never fails the sync. On failure the
            // dates of what was downloaded so far are dropped with the documents.
            let mut fetched = known.clone();
            if let Ok(docs) = self.statements(due, &mut fetched, false).await {
                out.documents = docs;
                out.statements_fetched = due.to_vec();
                known = fetched;
            }
        }
        out.state = self.state(known);
        Ok(out)
    }

    /// After the login the portal recognises GiroCrab by its cookie: a failed fetch keeps it
    /// (and the statement dates it started with), so a retry needs no new SMS-TAN (#2852).
    fn state_after_failed_fetch(&self) -> Option<SecretJson> {
        self.logged_in
            .then(|| self.state(self.stored_statements.clone()))
            .flatten()
    }
}

/// Connection state saved between syncs (inside the encrypted vault).
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredState {
    cookies: Vec<SecretString>,
    /// Statement dates already downloaded per card (`card:<n>` → `[YYYY-MM-DD]`).
    statements: HashMap<String, Vec<String>>,
}

fn stored_state(state: &SecretJson) -> StoredState {
    state.decode().unwrap_or_default()
}

impl EasybankConnector {
    fn state(&self, statements: HashMap<String, Vec<String>>) -> Option<SecretJson> {
        let header = SecretString::from(self.cookie_header());
        let cookies = persistent_cookies(header.expose());
        SecretJson::encode(&StoredState {
            cookies: cookies.into_iter().map(SecretString::from).collect(),
            statements,
        })
        .ok()
    }

    /// Monthly statements (PDF) of the given cards. Opens the statements
    /// flow (cards + first page), pages through the list and downloads every
    /// statement not in `known` (all of them when `all`).
    async fn statements(
        &mut self,
        cards: &[String],
        known: &mut HashMap<String, Vec<String>>,
        all: bool,
    ) -> CoreResult<Vec<crate::documents::RemoteDocument>> {
        let flow = self
            .call("services/flow/GetStatementsTransaction", &json!({}))
            .await?;
        let first_page = flow["InitialCallResponses"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| text(&c["Config"], "Url").ends_with("GetAccountStatementList"))
            .map(|c| c["Response"]["Item"].clone());
        let accounts = initial_account_list(&flow);
        let mut docs = Vec::new();
        let mut first_error: Option<CoreError> = None;
        for account in &accounts {
            let number = text(account, "Number");
            let card = format!("card:{number}");
            if number.is_empty() || !cards.contains(&card) {
                continue;
            }
            let mut page_item = match (&first_page, accounts.len()) {
                (Some(p), 1) => p.clone(),
                _ => {
                    self.call(
                        "call/flow/GetStatementsTransaction/GetAccountStatementList",
                        &json!({ "Account": account, "PageIndex": 0 }),
                    )
                    .await?
                }
            };
            let have = known.entry(card.clone()).or_default();
            for page in 1..=MAX_STATEMENT_PAGES {
                for (date, st) in pending_statements(&page_item, have, all) {
                    // One broken PDF must not cost the other statements (or
                    // the transactions already fetched); it is retried on the
                    // next sync because its date stays unknown.
                    let bytes = match self.download_statement(account, &st, &date).await {
                        Ok(b) => b,
                        Err(CoreError::SessionClosed) => return Err(CoreError::SessionClosed),
                        Err(e) => {
                            first_error.get_or_insert(e);
                            continue;
                        }
                    };
                    docs.push(statement_document(&card, number, &date, bytes));
                    if !have.contains(&date) {
                        have.push(date);
                    }
                }
                if !statements_has_more(&page_item) {
                    break;
                }
                page_item = self
                    .call(
                        "call/flow/GetStatementsTransaction/GetAccountStatementList",
                        &json!({ "Account": account, "PageIndex": page }),
                    )
                    .await?;
            }
            have.sort();
        }
        match first_error {
            // nothing came through: tell the caller why
            Some(e) if docs.is_empty() => Err(e),
            _ => Ok(docs),
        }
    }

    /// The web app posts a classic form (it triggers a browser download);
    /// the answer is the PDF itself.
    async fn download_statement(
        &mut self,
        account: &Value,
        statement: &Value,
        date: &str,
    ) -> CoreResult<Vec<u8>> {
        self.post("services/export/CheckAuthorization", &json!({}))
            .await?;
        let file_name = format!("Kontoauszug_{date}.pdf");
        let options = json!({
            "exportRequest": { "Account": account, "StatementDocument": statement },
            "isLandscape": false,
            "fileName": file_name,
            "uniqueID": crate::dates::now_ms(),
        });
        let client = self.client()?;
        let resp = client
            .post(format!(
                "{BASE}/call/flow/GetStatementsTransaction/DownloadStatement"
            ))
            .header("Origin", BASE)
            .header("Referer", format!("{BASE}/getstatementstransaction/start"))
            .form(&[
                ("fileName", file_name.as_str()),
                ("receivers", ""),
                ("options", &options.to_string()),
                ("UniqueKey", self.unique_key.as_str()),
                ("pcid", ""),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(CoreError::Protocol {
                message: format!(
                    "easybank: {} HTTP {}",
                    tr("Der Kontoauszug konnte nicht geladen werden."),
                    resp.status().as_u16()
                ),
            });
        }
        // size-limited while streaming, not after the whole body is in memory
        let bytes = super::read_body_limited(resp, MAX_PDF_BYTES).await?;
        if !bytes.starts_with(b"%PDF-") {
            return Err(CoreError::Protocol {
                message: tr("easybank: Der Kontoauszug ist kein PDF.").into(),
            });
        }
        Ok(bytes)
    }
}

/// Statements of one list page that still have to be downloaded: those with
/// a date that are not in `have` (all of them when `all`).
fn pending_statements(page: &Value, have: &[String], all: bool) -> Vec<(String, Value)> {
    page["Statements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|st| date(st, "StatementDate").map(|d| (d, st.clone())))
        .filter(|(d, _)| all || !have.contains(d))
        .collect()
}

fn statements_has_more(page: &Value) -> bool {
    page["HasMore"].as_bool() == Some(true)
}

fn statement_document(
    card: &str,
    number: &str,
    date: &str,
    bytes: Vec<u8>,
) -> crate::documents::RemoteDocument {
    crate::documents::RemoteDocument {
        delivered: String::new(),
        account_ref: card.into(),
        booking_external_id: None,
        title: crate::i18n::trf("Kontoauszug {0}", &[&date]),
        doc_type: "kontoauszug".into(),
        mime_type: "application/pdf".into(),
        file_name: format!("Kontoauszug_easybank_{date}.pdf"),
        // Stable across sessions (the portal's DocumentID is opaque and may change).
        source_url: format!("easybank:statement:{number}:{date}"),
        bytes,
        date: date.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `HOLD_PREFIX` as a literal, so the tests also build without it (Fix-Proof).
    const HOLD: &str = "pending-hold-easybank-";

    fn eur(v: f64) -> Value {
        json!({"Value": v, "Currency": {"ID": 0, "Code": "EUR"}})
    }

    /// Invented data only (Max Mustermann, public example IBAN).
    fn fixture() -> Value {
        json!({"version": 1, "cards": [{
            "account": {"Number": "1234567890", "IBAN": "DE89370400440532013000",
                "AccountName": "easybank Kreditkarte", "ProductName": "easybank Kreditkarte",
                "CurrentBalance": eur(-123.45)},
            "transactions": [
                {"InternalID": "11111111-1111-4111-8111-111111111111", "PostingDate": "2026-11-04T00:00:00+00:00",
                 "TransactionDate": "2026-11-03T21:27:55+00:00", "ValueDate": "2026-11-03T21:27:55+00:00",
                 "BookingDate": "0001-01-01T00:00:00+00:00", "TransactionNature": "Debit",
                 "Amount": eur(19.990000000000002), "LocalCurrencyAmount": eur(19.990000000000002),
                 "Description": "Beispiel Shop", "MerchantName": "PAYPAL *BEISPIEL SHOP 0123 DE",
                 "TransactionCode": "6107", "TransactionCodeDescription": "", "IsPending": false},
                {"InternalID": "22222222-2222-4222-8222-222222222222", "PostingDate": "2026-11-03T00:00:00+00:00",
                 "TransactionDate": "2026-11-03T00:00:00+00:00", "TransactionNature": "Credit",
                 "Amount": {"Value": 0.0, "Currency": {"Code": ""}}, "LocalCurrencyAmount": eur(100.0),
                 "Description": "Gutschrift Lastschrift", "MerchantName": "Gutschrift Lastschrift",
                 "TransactionCode": "6550", "IsPending": false},
                {"InternalID": "33333333-3333-4333-8333-333333333333", "PostingDate": "2026-11-02T00:00:00+00:00",
                 "TransactionDate": "2026-11-01T12:00:00+00:00", "TransactionNature": "Debit",
                 "Amount": {"Value": 25.0, "Currency": {"Code": "USD"}}, "LocalCurrencyAmount": eur(23.17),
                 "Description": "Example Store", "MerchantName": "Example Store", "IsPending": false},
                {"InternalID": "44444444-4444-4444-8444-444444444444", "PostingDate": "0001-01-01T00:00:00+00:00",
                 "TransactionDate": "2026-11-12T08:00:00+00:00", "TransactionNature": "Debit",
                 "Amount": eur(5.0), "LocalCurrencyAmount": eur(5.0), "Description": "Café", "IsPending": true}
            ]
        }]})
    }

    #[test]
    fn maps_card_signs_dates_and_foreign_currency() {
        let r = snapshot(&fixture().to_string()).unwrap();
        assert_eq!(r.accounts.len(), 1);
        let a = &r.accounts[0];
        assert_eq!(
            (a.external_ref.as_str(), a.kind, a.balance_cents),
            ("card:1234567890", AccountKind::CreditCard, -12345)
        );
        assert_eq!(r.transactions.len(), 4, "pending booking is a hold");
        assert_eq!(r.hold_prefix.as_deref(), Some(HOLD));
        assert!(r.holds_incomplete.is_empty());
        let t = &r.transactions;
        assert!(t[3].external_id.starts_with(HOLD));
        assert!(
            t[3].external_id.starts_with("pending-"),
            "Booking.is_pending"
        );
        assert_eq!(
            (t[3].booking_date.as_str(), t[3].amount_cents),
            ("2026-11-12", -500)
        );
        assert_eq!(t[0].amount_cents, -1999);
        assert_eq!(
            (t[0].booking_date.as_str(), t[0].value_date.as_str()),
            ("2026-11-04", "2026-11-03")
        );
        assert_eq!(t[0].counterparty, "Beispiel Shop");
        assert_eq!(t[0].purpose, "PAYPAL *BEISPIEL SHOP 0123 DE");
        assert_eq!(t[0].booking_text, "6107");
        assert!(
            t[..3].iter().all(|t| t.external_id.is_empty()),
            "content ids, not InternalID"
        );
        assert_eq!((t[1].amount_cents, t[1].currency.as_str()), (10000, "EUR"));
        assert_eq!(t[1].purpose, "");
        assert_eq!(t[2].amount_cents, -2317);
        assert_eq!(t[2].purpose, "USD 25.00");
    }

    #[test]
    fn credit_line_is_read_from_the_limit_field_and_leaves_the_balance_alone() {
        let mut f = fixture();
        f["cards"][0]["account"]["CurrentCreditLimit"] = eur(2500.0);
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(2376.55);
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(
            r.credit_limits,
            vec![("card:1234567890".to_string(), 250_000)]
        );
        assert_eq!(r.accounts[0].balance_cents, -12345);
        // a bare number is accepted as well
        f["cards"][0]["account"]["CurrentCreditLimit"] = json!(2500.5);
        assert_eq!(
            snapshot(&f.to_string()).unwrap().credit_limits[0].1,
            250_050
        );
        // a reported zero is passed on (the store replaces the line, shown as no line)
        f["cards"][0]["account"]["CurrentCreditLimit"] = eur(0.0);
        assert_eq!(snapshot(&f.to_string()).unwrap().credit_limits[0].1, 0);
    }

    #[test]
    fn missing_or_unreadable_credit_line_is_ignored_and_does_not_fail() {
        let mut usd = eur(100.0);
        usd["Currency"]["Code"] = json!("USD");
        for bad in [
            json!(null),
            json!("viel"),
            json!(1e30),
            json!(-5),
            json!(-0.001),
            json!("-0.001"),
            eur(-5.0),
            eur(-0.001),
            usd,
        ] {
            let mut f = fixture();
            f["cards"][0]["account"]["CurrentCreditLimit"] = bad.clone();
            let r = snapshot(&f.to_string()).unwrap_or_else(|_| panic!("{bad}"));
            assert!(r.credit_limits.is_empty(), "{bad}");
            assert_eq!(r.transactions.len(), 4, "{bad}");
        }
        // only the available amount: never taken as the line
        let mut f = fixture();
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(2376.55);
        assert!(snapshot(&f.to_string()).unwrap().credit_limits.is_empty());
    }

    #[test]
    fn available_amount_of_the_bank_is_read_and_leaves_balance_and_line_alone() {
        // Invented numbers: line 2500, balance -123.45, a pending 5.00 payment the balance lacks.
        let mut f = fixture();
        f["cards"][0]["account"]["CurrentCreditLimit"] = eur(2500.0);
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(2371.55);
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(
            r.available_credits,
            vec![("card:1234567890".to_string(), 237_155)]
        );
        assert_eq!(r.accounts[0].balance_cents, -12345);
        assert_eq!(r.credit_limits[0].1, 250_000, "the line is its own field");
        // zero and over the line (negative) are real values
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(0.0);
        assert_eq!(snapshot(&f.to_string()).unwrap().available_credits[0].1, 0);
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(-10.5);
        assert_eq!(
            snapshot(&f.to_string()).unwrap().available_credits[0].1,
            -1050
        );
    }

    #[test]
    fn missing_or_unreadable_available_amount_is_ignored_and_does_not_fail() {
        let mut usd = eur(100.0);
        usd["Currency"]["Code"] = json!("USD");
        for bad in [json!(null), json!("viel"), json!(1e30), usd] {
            let mut f = fixture();
            f["cards"][0]["account"]["AvailableCreditLimit"] = bad.clone();
            let r = snapshot(&f.to_string()).unwrap_or_else(|_| panic!("{bad}"));
            assert!(r.available_credits.is_empty(), "{bad}");
            // 3 bookings and the pending payment as a hold
            assert_eq!(r.transactions.len(), 4, "{bad}");
        }
        assert!(
            snapshot(&fixture().to_string())
                .unwrap()
                .available_credits
                .is_empty()
        );
    }

    #[test]
    fn available_amount_is_stored_and_cleared_when_a_later_fetch_lacks_it() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank-available");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let store = |v: &Value| {
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&v.to_string()).unwrap(),
            )
            .unwrap();
            vault.list_accounts().unwrap()[0].available_credit_cents
        };
        let mut f = fixture();
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(2371.55);
        assert_eq!(store(&f), Some(237_155));
        // a zero is a value and replaces the old one
        f["cards"][0]["account"]["AvailableCreditLimit"] = eur(0.0);
        assert_eq!(store(&f), Some(0));
        // not delivered: the old figure would not match the new balance, so it goes
        assert_eq!(store(&fixture()), None);
    }

    #[test]
    fn rejects_incomplete_snapshots() {
        for bad in [
            json!({"version": 2, "cards": []}),
            json!({"version": 1, "cards": []}),
            json!({"version": 1, "cards": [{"account": {"CurrentBalance": eur(0.0)}, "transactions": []}]}),
        ] {
            assert!(snapshot(&bad.to_string()).is_err(), "{bad}");
        }
        let mut f = fixture();
        f["cards"][0]["transactions"][0]["TransactionNature"] = json!("Unknown");
        assert!(snapshot(&f.to_string()).is_err());
    }

    /// #2852: a second account the portal sends in another form is left out with a warning
    /// naming its type and the field (never its number); the readable card is still stored.
    #[test]
    fn an_unreadable_account_is_left_out_and_the_others_are_kept() {
        let mut f = fixture();
        let mut other = f["cards"][0].clone();
        other["account"]["Number"] = json!("9876543210");
        other["account"]["AccountType"] = json!("Card");
        other["transactions"][1]["TransactionNature"] = json!(null);
        f["cards"].as_array_mut().unwrap().push(other);
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(r.accounts.len(), 1);
        assert_eq!(r.balances_reported, ["card:1234567890"]);
        assert_eq!(r.transactions.len(), 4, "only the readable card's bookings");
        assert!(
            r.transactions
                .iter()
                .all(|t| t.account_ref == "card:1234567890")
        );
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        let w = &r.warnings[0];
        assert!(w.contains("Card") && w.contains("TransactionNature"), "{w}");
        assert!(!w.contains("9876543210"), "{w}");
        // a booking list the portal does not end is left out the same way
        f["cards"][1] = json!({"account": f["cards"][1]["account"].clone(), "endless": true});
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(r.accounts.len(), 1);
        assert!(r.warnings[0].contains("3000"), "{:?}", r.warnings);
        assert!(
            !r.warnings[0].contains("TransactionNature"),
            "{:?}",
            r.warnings
        );
    }

    /// #2852: an installment loan listed with the cards is left out with a hint; it neither
    /// fails the card nor counts as an unreadable account.
    #[test]
    fn loans_are_left_out_with_a_hint() {
        let loan = json!({"account": {"Number": "5555555555", "AccountType": "Loan"}});
        let mut f = fixture();
        f["cards"].as_array_mut().unwrap().push(loan.clone());
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(r.accounts.len(), 1);
        assert_eq!(r.accounts[0].kind, AccountKind::CreditCard);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.hints.len(), 1, "{:?}", r.hints);
        // only loans: nothing to store, the hint says why
        let only = json!({"version": 1, "cards": [loan.clone(), loan]});
        let r = snapshot(&only.to_string()).unwrap();
        assert!(r.accounts.is_empty());
        assert_eq!(r.hints.len(), 1, "once for several loans");
    }

    /// #2852: when no account can be read, the error names the field instead of only
    /// "incomplete or invalid portal response".
    #[test]
    fn no_readable_account_fails_with_the_field() {
        let mut f = fixture();
        f["cards"][0]["account"]["CurrentBalance"] = json!(null);
        let Err(CoreError::InvalidInput { message }) = snapshot(&f.to_string()) else {
            panic!("expected InvalidInput");
        };
        assert!(message.contains("CurrentBalance"), "{message}");
    }

    /// #2852: a fetch that fails after the login keeps the cookie that spares the next login
    /// its SMS-TAN, and the statement dates the sync started with.
    #[tokio::test]
    async fn failed_fetch_keeps_cookies_and_statement_dates() {
        let mut dates = HashMap::new();
        dates.insert(
            "card:1234567890".to_string(),
            vec!["2026-11-30".to_string()],
        );
        let stored = StoredState {
            cookies: Vec::new(),
            statements: dates.clone(),
        };
        let ctx = ConnectContext {
            state: SecretJson::encode(&stored).unwrap(),
            ..Default::default()
        };
        let mut c = EasybankConnector::new();
        // no login name: `begin` stops before any request
        assert!(c.begin(&ctx).await.is_err());
        c.restore_cookies(&[SecretString::from("tracking=1")]);
        c.logged_in = true;
        let kept = stored_state(&c.state_after_failed_fetch().expect("state kept"));
        let cookies: Vec<&str> = kept.cookies.iter().map(|c| c.expose()).collect();
        assert_eq!(cookies, ["tracking=1"]);
        assert_eq!(kept.statements, dates);
    }

    #[test]
    fn restore_cookies_rejects_attribute_and_header_injection() {
        let c = EasybankConnector::new();
        let cookies = [
            "good=1",
            "evil=1; Domain=attacker.example",
            "crlf=1\r\nX-Injected: 1",
            "=novalue",
            "noequals",
        ];
        c.restore_cookies(&cookies.map(SecretString::from));
        let header = c.cookie_header();
        assert!(header.contains("good=1"), "{header}");
        for bad in ["evil", "crlf", "Injected", "noequals", "novalue"] {
            assert!(!header.contains(bad), "{bad} in {header}");
        }
    }

    #[test]
    fn statement_pages_skip_known_and_undated_unless_all() {
        let page = json!({"HasMore": true, "Statements": [
            {"StatementDate": "2026-10-10T00:00:00+00:00", "DocumentID": "a"},
            {"StatementDate": "2026-09-10T00:00:00+00:00", "DocumentID": "b"},
            {"DocumentID": "no-date"},
        ]});
        let have = vec!["2026-10-10".to_string()];
        let new: Vec<_> = pending_statements(&page, &have, false)
            .into_iter()
            .map(|(d, _)| d)
            .collect();
        assert_eq!(new, ["2026-09-10"]);
        assert_eq!(pending_statements(&page, &have, true).len(), 2);
        assert!(statements_has_more(&page));
        assert!(!statements_has_more(&json!({"HasMore": false})));
        assert!(!statements_has_more(&json!({})));
        assert!(pending_statements(&json!({}), &[], true).is_empty());
    }

    #[test]
    fn reads_unique_key_and_keeps_only_persistent_cookies() {
        let html = "<script>VeriBranch.Config.PCID = '';\n VeriBranch.Config.UniqueKey = 'abc-123';</script>";
        assert_eq!(page_unique_key(html).as_deref(), Some("abc-123"));
        assert_eq!(page_unique_key("<html></html>"), None);
        assert_eq!(percent_decode("a%2Bb%3D+c%"), "a+b=+c%");
        assert_eq!(
            persistent_cookies(
                "ASP.NET_SessionId=x; XSRF-TOKEN=y; ai_user=z; Tracker=keep; ARRAffinity=a"
            ),
            vec!["Tracker=keep".to_string()]
        );
    }

    #[test]
    fn new_internal_ids_on_next_login_do_not_duplicate() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let first = fixture();
        let mut second = fixture();
        for (i, t) in second["cards"][0]["transactions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            t["InternalID"] = json!(format!("99999999-0000-4000-8000-00000000000{i}"));
        }
        let store = |v: &Value| {
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&v.to_string()).unwrap(),
            )
            .unwrap()
            .transactions_imported
        };
        assert_eq!(store(&first), 4);
        assert_eq!(store(&second), 0, "same bookings, new ids → no duplicates");
    }

    /// #2640: the booking list marks a hold only by `TransactionType`.
    #[test]
    fn pending_transaction_type_is_a_hold_although_is_pending_is_false() {
        let mut f = fixture();
        let hold = &mut f["cards"][0]["transactions"][3];
        hold["IsPending"] = json!(false);
        hold["TransactionType"] = json!("Pending");
        let r = snapshot(&f.to_string()).unwrap();
        assert_eq!(r.transactions.len(), 4);
        assert!(r.transactions[3].external_id.starts_with(HOLD));
        assert!(r.transactions[..3].iter().all(|t| t.external_id.is_empty()));
    }

    /// A card reporting 0 with only a hold keeps the reported 0: the hold is
    /// never summed into a derived balance.
    #[test]
    fn reported_zero_balance_is_not_replaced_by_a_hold() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank-zero");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let mut f = fixture();
        f["cards"][0]["account"]["CurrentBalance"] = eur(0.0);
        let hold = f["cards"][0]["transactions"][3].clone();
        f["cards"][0]["transactions"] = json!([hold]);
        for _ in 0..2 {
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&f.to_string()).unwrap(),
            )
            .unwrap();
        }
        let db = vault.db().unwrap();
        let mut q = db.prepare("SELECT balance_cents FROM accounts").unwrap();
        let balances: Vec<i64> = q
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(balances, vec![0]);
    }

    #[test]
    fn booked_hold_replaces_the_hold_and_an_incomplete_card_keeps_it() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank-hold");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let hold = json!({"PostingDate": "0001-01-01T00:00:00+00:00",
            "TransactionDate": "2026-11-12T08:00:00+00:00", "TransactionNature": "Debit",
            "Amount": eur(5.0), "LocalCurrencyAmount": eur(5.0), "Description": "Café",
            "MerchantName": "CAFE 01 MUSTERSTADT", "TransactionType": "Pending", "IsPending": false});
        let mut booked = hold.clone();
        booked["PostingDate"] = json!("2026-11-13T00:00:00+00:00");
        booked["TransactionType"] = json!("Unbilled");
        let store = |txs: Vec<Value>, incomplete: bool| {
            let mut f = fixture();
            f["cards"][0]["transactions"] = json!(txs);
            f["cards"][0]["holds_incomplete"] = json!(incomplete);
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&f.to_string()).unwrap(),
            )
            .unwrap();
        };
        let rows = || -> Vec<String> {
            let db = vault.db().unwrap();
            let mut q = db
                .prepare("SELECT external_id FROM transactions WHERE deleted_ms IS NULL ORDER BY 1")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        store(vec![hold], false);
        let r = rows();
        assert!(r.len() == 1 && r[0].starts_with(HOLD), "{r:?}");
        // OTP blocked the list: the hold stays
        store(Vec::new(), true);
        assert_eq!(rows(), r);
        // booked: the hold is gone, the booking is there once
        store(vec![booked], false);
        let r = rows();
        assert!(r.len() == 1 && !r[0].starts_with("pending-"), "{r:?}");
    }

    #[test]
    fn booking_takes_over_an_import_dated_by_the_payment_day() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank-import-twin");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let entry = |posting: &str| {
            json!({"PostingDate": posting, "TransactionDate": "2026-11-12T08:00:00+00:00",
                "TransactionNature": "Debit", "Amount": eur(5.0), "LocalCurrencyAmount": eur(5.0),
                "Description": "Beispiel Laden", "MerchantName": "Beispiel Laden", "TransactionType": "Unbilled",
                "IsPending": false})
        };
        let store = |t: Value| {
            let mut f = fixture();
            f["cards"][0]["transactions"] = json!([t]);
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&f.to_string()).unwrap(),
            )
            .unwrap();
        };
        // creates the account; then the row as the import stores it: the payment day
        // is its booking date, the posting day its value date
        store(entry("2026-11-15T00:00:00+00:00"));
        let db = vault.db().unwrap();
        db.execute(
            "UPDATE transactions SET external_id = 'mm-1', booking_date = '2026-11-12',
                    value_date = '2026-11-15'",
            [],
        )
        .unwrap();
        drop(db);
        store(entry("2026-11-15T00:00:00+00:00"));
        let db = vault.db().unwrap();
        let rows: Vec<String> = db
            .prepare("SELECT external_id FROM transactions WHERE deleted_ms IS NULL")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(!rows[0].starts_with("mm-"), "the bank's id is taken over");
    }

    #[test]
    fn stored_booking_merges_with_a_later_import_dated_by_the_payment_day() {
        use crate::models::ConnectorKind;
        let dir = crate::test_support::TempDir::new("easybank-import-twin2");
        let vault =
            crate::vault::Vault::open(dir.join("vault.db").to_string_lossy().into(), vec![7; 32])
                .unwrap();
        let card = vault
            .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
            .unwrap();
        let entry = |posting: &str| {
            json!({"PostingDate": posting, "TransactionDate": "2026-11-12T08:00:00+00:00",
                "TransactionNature": "Debit", "Amount": eur(5.0), "LocalCurrencyAmount": eur(5.0),
                "Description": "Beispiel Laden", "MerchantName": "Beispiel Laden", "TransactionType": "Unbilled",
                "IsPending": false})
        };
        let store = |t: Value| {
            let mut f = fixture();
            f["cards"][0]["transactions"] = json!([t]);
            super::super::store_fetch(
                &vault,
                ConnectorKind::Easybank,
                card,
                snapshot(&f.to_string()).unwrap(),
            )
            .unwrap();
        };
        // creates the account; then the row as the import stores it: the payment day
        // is its booking date, the posting day its value date
        store(entry("2026-11-15T00:00:00+00:00"));
        let db = vault.db().unwrap();
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, value_date,
                    amount_cents, currency, counterparty, purpose)
             SELECT account_id, 'mm-1', '2026-11-12', '2026-11-15', amount_cents, currency,
                    counterparty, purpose FROM transactions",
            [],
        )
        .unwrap();
        drop(db);
        store(entry("2026-11-15T00:00:00+00:00"));
        let db = vault.db().unwrap();
        let rows: Vec<String> = db
            .prepare("SELECT external_id FROM transactions WHERE deleted_ms IS NULL")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(!rows[0].starts_with("mm-"), "the bank's id is taken over");
    }

    #[test]
    fn import_twin_is_only_taken_for_a_payment_before_the_posting_and_within_two_days() {
        use crate::models::ConnectorKind;
        // (import booking date, posting date, payment date) → rows left after the fetch
        let rows_left = |import: &str, posting: &str, payment: &str| -> usize {
            let dir = crate::test_support::TempDir::new("easybank-twin-scenarios");
            let vault = crate::vault::Vault::open(
                dir.join("vault.db").to_string_lossy().into(),
                vec![7; 32],
            )
            .unwrap();
            let card = vault
                .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
                .unwrap();
            let entry = json!({"PostingDate": format!("{posting}T00:00:00+00:00"),
                "TransactionDate": format!("{payment}T08:00:00+00:00"),
                "TransactionNature": "Debit", "Amount": eur(3.5), "LocalCurrencyAmount": eur(3.5),
                "Description": "Beispiel Laden", "MerchantName": "Beispiel Laden", "TransactionType": "Unbilled",
                "IsPending": false});
            let store = || {
                let mut f = fixture();
                f["cards"][0]["transactions"] = json!([entry]);
                super::super::store_fetch(
                    &vault,
                    ConnectorKind::Easybank,
                    card,
                    snapshot(&f.to_string()).unwrap(),
                )
                .unwrap();
            };
            store();
            let db = vault.db().unwrap();
            db.execute(
                "UPDATE transactions SET external_id = 'mm-1', booking_date = ?1",
                [import],
            )
            .unwrap();
            drop(db);
            store();
            let n: i64 = vault
                .db()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM transactions WHERE deleted_ms IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            n as usize
        };
        // the same payment, posted three days later: one row
        assert_eq!(rows_left("2026-11-12", "2026-11-15", "2026-11-12"), 1);
        // the same payment a week earlier is another one: two rows
        assert_eq!(rows_left("2026-11-05", "2026-11-15", "2026-11-12"), 2);
        // a payment date after the posting is no hint for a twin: two rows
        assert_eq!(rows_left("2026-11-15", "2026-11-12", "2026-11-15"), 2);
    }

    #[test]
    fn recurring_identical_payments_keep_every_booking_once() {
        use crate::models::ConnectorKind;
        // five payments with the same amount and recipient on consecutive days (9.–13.11.),
        // posted three days later, `per_day` identical ones each day; `extra` more days of
        // bookings the import does not have.
        // `import_lag`: the import dates its rows by the payment day (0) or the posting day (3)
        let counts = |extra: u32,
                      import_lag: u32,
                      per_day: u32,
                      newest_first: bool|
         -> (u32, u32) {
            let dir = crate::test_support::TempDir::new("easybank-payment-series");
            let vault = crate::vault::Vault::open(
                dir.join("vault.db").to_string_lossy().into(),
                vec![7; 32],
            )
            .unwrap();
            let card = vault
                .add_bank_connection(ConnectorKind::Easybank, "Karte".into(), "max".into())
                .unwrap();
            let entry = |day: u32| {
                json!({"PostingDate": format!("2026-11-{:02}T00:00:00+00:00", day + 3),
                    "TransactionDate": format!("2026-11-{day:02}T08:00:00+00:00"),
                    "TransactionNature": "Debit", "Amount": eur(3.5),
                    "LocalCurrencyAmount": eur(3.5), "Description": "Beispiel Laden",
                    "MerchantName": "Beispiel Laden", "TransactionType": "Unbilled", "IsPending": false})
            };
            let store = |days: Vec<u32>| {
                let mut f = fixture();
                f["cards"][0]["transactions"] =
                    json!(days.into_iter().map(entry).collect::<Vec<_>>());
                super::super::store_fetch(
                    &vault,
                    ConnectorKind::Easybank,
                    card,
                    snapshot(&f.to_string()).unwrap(),
                )
                .unwrap();
            };
            store(vec![9]);
            let db = vault.db().unwrap();
            db.execute(
                "UPDATE transactions SET external_id = 'mm-9-0', import_fp = 'fp', booking_date = ?1",
                [format!("2026-11-{:02}", 9 + import_lag)],
            )
            .unwrap();
            for day in 9..=13 {
                for n in 0..per_day {
                    if (day, n) == (9, 0) {
                        continue;
                    }
                    db.execute(
                        "INSERT INTO transactions(account_id, external_id, import_fp, booking_date, value_date,
                                amount_cents, currency, counterparty, purpose)
                         SELECT account_id, ?1, import_fp, ?2, ?3, amount_cents, currency, counterparty, purpose
                           FROM transactions WHERE external_id = 'mm-9-0'",
                        rusqlite::params![
                            format!("mm-{day}-{n}"),
                            format!("2026-11-{:02}", day + import_lag),
                            format!("2026-11-{:02}", day + 3)
                        ],
                    )
                    .unwrap();
                }
            }
            drop(db);
            let mut days: Vec<u32> = (9..=13 + extra)
                .flat_map(|d| std::iter::repeat_n(d, per_day as usize))
                .collect();
            if newest_first {
                days.reverse();
            }
            store(days);
            let db = vault.db().unwrap();
            let total: u32 = db
                .query_row(
                    "SELECT count(*) FROM transactions WHERE deleted_ms IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let imported: u32 = db
                .query_row(
                    "SELECT count(*) FROM transactions
                      WHERE deleted_ms IS NULL AND external_id LIKE 'mm-%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (total, imported)
        };
        // every bank booking finds its imported row: nothing doubled, nothing left over
        for newest_first in [false, true] {
            for per_day in [1, 3] {
                let bookings = 5 * per_day;
                // an import dated by the posting day was matched before and still is
                assert_eq!(counts(0, 3, per_day, newest_first), (bookings, 0));
                assert_eq!(
                    counts(2, 3, per_day, newest_first),
                    (bookings + 2 * per_day, 0)
                );
                // an import dated by the payment day: no booking is lost, bookings the
                // import lacks are new rows, and at most one day's rows stay unmatched
                for extra in [0, 2] {
                    let (total, left) = counts(extra, 0, per_day, newest_first);
                    assert_eq!(total, bookings + extra * per_day + left, "{newest_first}");
                    assert!(left <= per_day, "{newest_first}: {left} imported rows left");
                }
            }
            // as many bookings as imported rows, newest first (as a bank may list them)
        }
        assert_eq!(counts(0, 0, 1, true), (5, 0));
        assert_eq!(counts(0, 0, 3, true), (15, 0));
    }

    #[test]
    fn statements_have_stable_source_and_remembered_dates() {
        let d = statement_document(
            "card:1234567890",
            "1234567890",
            "2026-11-10",
            b"%PDF-1.4".to_vec(),
        );
        assert_eq!(d.source_url, "easybank:statement:1234567890:2026-11-10");
        assert_eq!(
            (d.doc_type.as_str(), d.date.as_str()),
            ("kontoauszug", "2026-11-10")
        );
        assert_eq!(d.account_ref, "card:1234567890");
        let state = json!({"cookies": ["c=1"], "statements": {"card:1234567890": ["2026-10-10"]}});
        let stored = stored_state(&state.clone().into());
        assert_eq!(stored.statements["card:1234567890"], ["2026-10-10"]);
        assert_eq!(serde_json::to_value(&stored).unwrap(), state);
        assert!(stored_state(&SecretJson::default()).statements.is_empty());
    }

    #[test]
    fn finds_cards_in_initial_calls() {
        let flow = json!({"InitialCallResponses": [
            {"Config": {"Url": "vbm/execute/GetOpenCycleInfoTransaction"}, "Response": {"Item": {}}},
            {"Config": {"Url": "CustomAccount/GetAccountList"},
             "Response": {"Item": {"AccountList": [{"Number": "1234567890"}]}}}
        ]});
        assert_eq!(initial_account_list(&flow).len(), 1);
        assert!(initial_account_list(&json!({})).is_empty());
    }

    #[test]
    fn query_has_paging_and_range() {
        let q = transactions_query(&json!({"Number": "1"}), 30, 2);
        assert_eq!(
            (q["PageIndex"].as_u64(), q["Skip"].as_u64()),
            (Some(2), Some(100))
        );
        assert_eq!(q["TransactionTypeIndicator"], json!(0));
        assert!(q["StartDate"].as_str().unwrap() < q["EndDate"].as_str().unwrap());
        assert_eq!(days_since("1999-01-01"), MAX_DAYS);
        assert_eq!(days_since(&super::super::today()), 1);
    }
}
