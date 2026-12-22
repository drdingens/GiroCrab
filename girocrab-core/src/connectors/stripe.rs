//! Stripe (GroupBanking): the balance of a Stripe account and its balance
//! transactions via the official Stripe API (<https://docs.stripe.com/api>).
//! Authentication is a restricted API key (`rk_…`) with reading permissions
//! only, sent as `Authorization: Bearer`. A secret key (`sk_…`) can move money
//! and is refused.
//!
//!  GET /v1/balance              -> `available[]`, `pending[]`: `amount`, `currency`
//!  GET /v1/balance_transactions?limit=100[&created[gte]=…][&starting_after=…]
//!                                 [&expand[]=data.source]
//!                               -> `data[]`: `id`, `amount` (gross), `fee`, `net`,
//!                                  `currency`, `created`, `available_on`, `type`,
//!                                  `description`, `source`; newest first; `has_more`
//!
//! One account per currency; its balance is available plus pending, which is
//! what the balance transactions add up to. A balance transaction becomes one
//! booking of its gross amount and, when Stripe took a fee, a second one of
//! the fee, so a payment shows with the amount the customer paid.
//! Only `https://api.stripe.com` receives the key. A 429 is waited out and retried.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::Value;

use super::{
    BankConnector, CancelFlag, ChallengeResponse, ConnectContext, FetchResult, Phase,
    RemoteAccount, RemoteTransaction,
};
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::models::AccountKind;
use crate::secret::SecretString;

const BASE: &str = "https://api.stripe.com";
/// External ref of an account: this prefix and the ISO currency code.
pub(crate) const ACCOUNT_PREFIX: &str = "stripe:";
const COUNTERPARTY: &str = "Stripe";
const PAGE_SIZE: &str = "100";
/// Upper bound against an endless list: 100 000 balance transactions.
const MAX_PAGES: usize = 1000;
const RATE_LIMIT_TRIES: u32 = 4;
const RATE_LIMIT_WAIT_CAP: u64 = 10;

fn incomplete() -> CoreError {
    CoreError::protocol(tr(
        "Stripe: Unvollständige Daten in der Antwort. Es wurden keine Daten übernommen.",
    ))
}

fn text(v: &Value) -> &str {
    v.as_str().map(str::trim).unwrap_or("")
}

fn retry_wait(retry_after: Option<&str>) -> u64 {
    retry_after
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, RATE_LIMIT_WAIT_CAP)
}

/// Stripe's message without anything that looks like a key: Stripe names the
/// key (masked, with its last characters) in permission errors.
fn without_keys(message: &str) -> String {
    message
        .split_whitespace()
        .filter(|w| {
            let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            !(w.contains("rk_") || w.contains("sk_") || w.contains("pk_"))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Amount in Stripe's smallest unit as cents. Stripe counts currencies
/// without decimals in whole units and three-decimal ones in thousandths
/// (always a multiple of ten).
fn cents(amount: i64, currency: &str) -> Option<i64> {
    match currency {
        // UGX is not in this list: Stripe keeps counting it in hundredths.
        "BIF" | "CLP" | "DJF" | "GNF" | "JPY" | "KMF" | "KRW" | "MGA" | "PYG" | "RWF" | "VND"
        | "VUV" | "XAF" | "XOF" | "XPF" => amount.checked_mul(100),
        "BHD" | "JOD" | "KWD" | "OMR" | "TND" => (amount % 10 == 0).then_some(amount / 10),
        _ => Some(amount),
    }
}

/// Only a balance Stripe states as live data counts.
fn is_live(balance: &Value) -> bool {
    balance["livemode"].as_bool() == Some(true)
}

/// Balance per currency (ISO code, upper case) in cents: available plus pending.
fn balances(v: &Value) -> CoreResult<BTreeMap<String, i64>> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    let available = v["available"].as_array().ok_or_else(incomplete)?;
    // Stripe always sends both lists; a missing one would understate the balance.
    let pending = v["pending"].as_array().ok_or_else(incomplete)?;
    for b in available.iter().chain(pending) {
        let currency = text(&b["currency"]).to_ascii_uppercase();
        let amount = b["amount"].as_i64().ok_or_else(incomplete)?;
        if currency.is_empty() {
            return Err(incomplete());
        }
        let c = cents(amount, &currency).ok_or_else(incomplete)?;
        let total = out.entry(currency).or_default();
        *total = total.checked_add(c).ok_or_else(incomplete)?;
    }
    Ok(out)
}

/// German label of a balance transaction type; unknown types keep Stripe's name.
fn label(kind: &str) -> String {
    match kind {
        "charge" | "payment" => tr("Zahlung").into(),
        "refund" | "payment_refund" => tr("Erstattung").into(),
        "payment_failure_refund" | "payment_reversal" => tr("Rückbuchung").into(),
        "payout" => tr("Auszahlung").into(),
        "payout_cancel" | "payout_failure" => tr("Auszahlung zurück").into(),
        "stripe_fee" | "stripe_fx_fee" | "tax_fee" | "network_cost" => tr("Stripe-Gebühr").into(),
        "adjustment" => tr("Korrektur").into(),
        "topup" => tr("Aufladung").into(),
        "transfer" => tr("Übertrag").into(),
        other => other.replace('_', " "),
    }
}

fn local_day(unix: i64) -> Option<String> {
    let ts = jiff::Timestamp::from_second(unix).ok()?;
    Some(crate::dates::iso(crate::dates::local_date(ts)))
}

/// `created[gte]` for a start date (YYYY-MM-DD): the day before at midnight
/// UTC, so no local day is cut.
fn since_unix(since: &str) -> Option<i64> {
    let d: jiff::civil::Date = since.trim().parse().ok()?;
    let ts = jiff::tz::TimeZone::UTC
        .to_timestamp(d.at(0, 0, 0, 0))
        .ok()?;
    Some(ts.as_second() - 86_400)
}

/// Who paid: the name on the payment, else its e-mail address.
fn payer(source: &Value) -> &str {
    let b = &source["billing_details"];
    [
        text(&b["name"]),
        text(&b["email"]),
        text(&source["receipt_email"]),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or("")
}

/// The bookings of one balance transaction: its gross amount and, when there
/// is a fee, the fee as a booking of its own (`…:fee`). Together they are the
/// net amount that changed the balance.
fn bookings(t: &Value) -> CoreResult<Vec<RemoteTransaction>> {
    let id = text(&t["id"]);
    let currency = text(&t["currency"]).to_ascii_uppercase();
    if id.is_empty() || currency.is_empty() {
        return Err(incomplete());
    }
    let amount = t["amount"].as_i64().ok_or_else(incomplete)?;
    // Stripe always states the fee and the net amount; what does not add up is not booked.
    let fee = t["fee"].as_i64().ok_or_else(incomplete)?;
    let net = t["net"].as_i64().ok_or_else(incomplete)?;
    if amount.checked_sub(fee) != Some(net) {
        return Err(incomplete());
    }
    // Only the payments balance is shown; issuing and reserves are balances of their own.
    if !matches!(text(&t["balance_type"]), "" | "payments") {
        return Ok(Vec::new());
    }
    let day = local_day(t["created"].as_i64().ok_or_else(incomplete)?).ok_or_else(incomplete)?;
    let value_day = t["available_on"]
        .as_i64()
        .and_then(local_day)
        .unwrap_or_else(|| day.clone());
    let kind = text(&t["type"]);
    let booking_text = label(kind);
    let source = &t["source"];
    let incoming = matches!(kind, "charge" | "payment");
    let who = if incoming { payer(source) } else { "" };
    let described = [text(&source["description"]), text(&t["description"])]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let purpose = if described.is_empty() || described == booking_text {
        booking_text.clone()
    } else if incoming {
        described.to_string()
    } else {
        trf("{0}: {1}", &[&booking_text, &described])
    };
    let account_ref = format!("{ACCOUNT_PREFIX}{currency}");
    let mut out = Vec::with_capacity(2);
    let amount_cents = cents(amount, &currency).ok_or_else(incomplete)?;
    if amount_cents != 0 {
        out.push(RemoteTransaction {
            account_ref: account_ref.clone(),
            external_id: format!("stripe:{id}"),
            booking_date: day.clone(),
            value_date: value_day.clone(),
            amount_cents,
            currency: currency.clone(),
            counterparty: if who.is_empty() {
                COUNTERPARTY.into()
            } else {
                who.into()
            },
            purpose: purpose.clone(),
            booking_text: booking_text.clone(),
            ..Default::default()
        });
    }
    let fee_cents = cents(fee, &currency).ok_or_else(incomplete)?;
    if fee_cents != 0 {
        let fee_text: String = tr("Stripe-Gebühr").into();
        out.push(RemoteTransaction {
            account_ref,
            external_id: format!("stripe:{id}:fee"),
            booking_date: day,
            value_date: value_day,
            amount_cents: fee_cents.checked_neg().ok_or_else(incomplete)?,
            currency,
            counterparty: COUNTERPARTY.into(),
            purpose: if who.is_empty() {
                trf("{0}: {1}", &[&fee_text, &purpose])
            } else {
                trf("{0}: {1}", &[&fee_text, &who])
            },
            booking_text: fee_text,
            ..Default::default()
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------ connector

#[derive(Default)]
pub struct StripeConnector {
    client: Option<reqwest::Client>,
    key: SecretString,
    balance: Option<Value>,
}

/// What one GET failed with, so the caller can tell a missing permission
/// from a refused key.
enum Failure {
    Forbidden(String),
    Other(CoreError),
}

impl From<CoreError> for Failure {
    fn from(e: CoreError) -> Self {
        Failure::Other(e)
    }
}

impl Failure {
    fn into_error(self) -> CoreError {
        match self {
            Failure::Forbidden(message) => CoreError::Authentication {
                message: trf(
                    "Stripe: Dem Schlüssel fehlt ein Leserecht. Stripe meldet: {0}",
                    &[&message],
                ),
            },
            Failure::Other(e) => e,
        }
    }
}

impl StripeConnector {
    pub fn new() -> Self {
        Self::default()
    }

    /// One GET; nothing is sent once the user cancelled the sync.
    async fn get(
        &self,
        cancelled: &CancelFlag,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, Failure> {
        let client = self.client.as_ref().ok_or(CoreError::SessionClosed)?;
        let mut tries = 0;
        let resp = loop {
            if cancelled.is_set() {
                return Err(CoreError::SessionClosed.into());
            }
            let resp = client
                .get(format!("{BASE}{path}"))
                .query(query)
                .bearer_auth(self.key.expose())
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(CoreError::from)?;
            tries += 1;
            if resp.status().as_u16() != 429 || tries >= RATE_LIMIT_TRIES {
                break resp;
            }
            let wait = retry_wait(
                resp.headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|h| h.to_str().ok()),
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        };
        let status = resp.status().as_u16();
        let v = super::read_json_or_null(resp).await;
        match status {
            200..=299 if v.is_object() => Ok(v),
            401 => Err(CoreError::Authentication {
                message: tr("Stripe: Der API-Schlüssel ist ungültig oder wurde widerrufen. Bitte im Stripe-Dashboard unter Entwickler → API-Schlüssel prüfen.").into(),
            }
            .into()),
            403 => Err(Failure::Forbidden(without_keys(text(&v["error"]["message"])))),
            429 | 500..=599 => Err(CoreError::Network {
                message: trf(
                    "Stripe: Die API antwortet nicht (HTTP {0}). Bitte später erneut versuchen.",
                    &[&status],
                ),
            }
            .into()),
            _ => Err(CoreError::protocol(trf(
                "Stripe: Unerwartete Antwort der API (HTTP {0}).",
                &[&status],
            ))
            .into()),
        }
    }

    /// Every balance transaction created since `since` (unix), newest first.
    /// `expand` asks for the payment behind each one (the payer's name).
    async fn transactions(
        &self,
        cancelled: &CancelFlag,
        since: Option<i64>,
        expand: bool,
    ) -> Result<Vec<RemoteTransaction>, Failure> {
        let since = since.map(|s| s.to_string());
        let mut out: Vec<RemoteTransaction> = Vec::new();
        let mut after = String::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..MAX_PAGES {
            let mut q: Vec<(&str, &str)> = vec![("limit", PAGE_SIZE)];
            if expand {
                q.push(("expand[]", "data.source"));
            }
            if let Some(s) = &since {
                q.push(("created[gte]", s.as_str()));
            }
            if !after.is_empty() {
                q.push(("starting_after", after.as_str()));
            }
            let v = self.get(cancelled, "/v1/balance_transactions", &q).await?;
            let page = v["data"].as_array().ok_or_else(incomplete)?;
            // turned into bookings page by page: the expanded payments are not kept
            for t in page {
                out.extend(bookings(t)?);
            }
            match (&v["has_more"], page.last()) {
                (Value::Bool(false), _) => return Ok(out),
                (Value::Bool(true), Some(last))
                    if !text(&last["id"]).is_empty()
                        && seen.insert(text(&last["id"]).to_string()) =>
                {
                    after = text(&last["id"]).to_string();
                }
                _ => return Err(incomplete().into()),
            }
        }
        Err(CoreError::protocol(tr(
            "Stripe: Die Liste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten.",
        ))
        .into())
    }
}

#[async_trait]
impl BankConnector for StripeConnector {
    async fn begin(&mut self, ctx: &ConnectContext) -> CoreResult<Phase> {
        let key = ctx.secret.expose().trim();
        if key.is_empty() {
            return Err(CoreError::Authentication {
                message: tr("Stripe: API-Schlüssel erforderlich.").into(),
            });
        }
        if key.starts_with("rk_test_") {
            return Err(CoreError::Authentication {
                message: tr("Stripe: Das ist ein Schlüssel aus dem Testmodus. Bitte einen Schlüssel aus dem Live-Modus verwenden.").into(),
            });
        }
        if !key.starts_with("rk_") {
            // a secret key can refund and pay out: it does not belong in a reading app
            return Err(CoreError::Authentication {
                message: tr("Stripe: Bitte einen eingeschränkten Schlüssel verwenden (beginnt mit „rk_“), nur mit Leserechten. Ein geheimer Schlüssel („sk_“) wird nicht angenommen.").into(),
            });
        }
        self.key = SecretString::new(key.to_string());
        self.client = Some(
            super::client_builder(std::time::Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        );
        // checks the key; the answer is the first part of the fetch
        let balance = self
            .get(&ctx.cancelled, "/v1/balance", &[])
            .await
            .map_err(Failure::into_error)?;
        // test data must not land in the account that holds the real bookings
        if !is_live(&balance) {
            self.client = None;
            self.key = SecretString::default();
            return Err(CoreError::Authentication {
                message: tr("Stripe: Das ist ein Schlüssel aus dem Testmodus. Bitte einen Schlüssel aus dem Live-Modus verwenden.").into(),
            });
        }
        self.balance = Some(balance);
        Ok(Phase::Ready)
    }

    async fn respond(&mut self, _ctx: &ConnectContext, _r: ChallengeResponse) -> CoreResult<Phase> {
        Ok(Phase::Ready)
    }

    async fn fetch(&mut self, ctx: &ConnectContext) -> CoreResult<FetchResult> {
        let cancelled = &ctx.cancelled;
        let balance = match self.balance.take() {
            Some(v) => v,
            None => self
                .get(cancelled, "/v1/balance", &[])
                .await
                .map_err(Failure::into_error)?,
        };
        if !is_live(&balance) {
            return Err(CoreError::Authentication {
                message: tr("Stripe: Das ist ein Schlüssel aus dem Testmodus. Bitte einen Schlüssel aus dem Live-Modus verwenden.").into(),
            });
        }
        let mut by_currency = balances(&balance)?;
        let since = since_unix(&ctx.since);

        let mut out = FetchResult::default();
        let txs = match self.transactions(cancelled, since, true).await {
            Ok(t) => t,
            // the key may not read payments: the bookings come without the payers' names
            Err(Failure::Forbidden(_)) => {
                let t = self
                    .transactions(cancelled, since, false)
                    .await
                    .map_err(Failure::into_error)?;
                out.warnings.push(
                    tr("Stripe: Der Schlüssel darf Zahlungen nicht lesen. Die Umsätze kommen ohne die Namen der Zahlenden.").into(),
                );
                t
            }
            Err(e) => return Err(e.into_error()),
        };
        // the request reaches one UTC day further back; what lies before the wanted day stays out
        let from = ctx.since.trim();
        for b in txs {
            if !from.is_empty() && b.booking_date.as_str() < from {
                continue;
            }
            // a currency Stripe no longer lists holds nothing
            by_currency.entry(b.currency.clone()).or_default();
            out.transactions.push(b);
        }
        for (currency, balance_cents) in by_currency {
            let account_ref = format!("{ACCOUNT_PREFIX}{currency}");
            out.accounts.push(RemoteAccount {
                external_ref: account_ref.clone(),
                name: if currency == "EUR" {
                    "Stripe".into()
                } else {
                    format!("Stripe ({currency})")
                },
                owner: String::new(),
                iban: String::new(),
                account_number: String::new(),
                currency,
                kind: AccountKind::PaymentService,
                balance_cents,
                balance_date: super::today(),
            });
            out.balances_reported.push(account_ref);
        }
        Ok(out)
    }

    async fn finish(&mut self, _ctx: &ConnectContext) {
        self.client = None;
        self.key = SecretString::default();
        self.balance = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn balance_is_available_plus_pending_per_currency() {
        let v = json!({
            "available": [{"amount": 12_345, "currency": "eur"}, {"amount": 500, "currency": "usd"}],
            "pending": [{"amount": -345, "currency": "eur"}],
        });
        let b = balances(&v).unwrap();
        assert_eq!(b["EUR"], 12_000);
        assert_eq!(b["USD"], 500);
    }

    #[test]
    fn a_payment_is_booked_gross_with_its_fee_as_a_second_booking() {
        let t = json!({
            "id": "txn_1", "amount": 5_000, "fee": 175, "net": 4_825, "currency": "eur",
            "created": 1_797_000_000, "available_on": 1_797_300_000, "type": "charge",
            "description": "Ordernumber: 1001",
            "source": {"id": "ch_1", "description": "Ordernumber: 1001",
                       "billing_details": {"name": "Erika Muster"}},
        });
        let b = bookings(&t).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].amount_cents, 5_000);
        assert_eq!(b[0].counterparty, "Erika Muster");
        assert_eq!(b[0].purpose, "Ordernumber: 1001");
        assert_eq!(b[0].external_id, "stripe:txn_1");
        assert_eq!(b[0].account_ref, "stripe:EUR");
        assert_eq!(b[1].amount_cents, -175);
        assert_eq!(b[1].counterparty, "Stripe");
        assert_eq!(b[1].external_id, "stripe:txn_1:fee");
        assert_eq!(b[0].amount_cents + b[1].amount_cents, 4_825);
    }

    #[test]
    fn a_payout_is_one_negative_booking_without_a_fee() {
        let t = json!({
            "id": "txn_2", "amount": -48_250, "fee": 0, "net": -48_250, "currency": "eur",
            "created": 1_797_000_000, "available_on": 1_797_000_000, "type": "payout",
            "description": "STRIPE PAYOUT", "source": "po_1",
        });
        let b = bookings(&t).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].amount_cents, -48_250);
        assert_eq!(b[0].counterparty, "Stripe");
        assert_eq!(b[0].booking_text, "Auszahlung");
    }

    #[test]
    fn what_does_not_add_up_or_is_another_balance_is_not_booked() {
        let base = json!({"id": "txn_9", "amount": 5_000, "fee": 175, "net": 4_825, "currency": "eur",
                          "created": 1_797_000_000, "type": "charge"});
        assert_eq!(bookings(&base).unwrap().len(), 2);
        let mut wrong_net = base.clone();
        wrong_net["net"] = json!(5_000);
        assert!(bookings(&wrong_net).is_err());
        let mut odd_fee = base.clone();
        odd_fee["fee"] = json!("175");
        assert!(bookings(&odd_fee).is_err());
        let mut issuing = base.clone();
        issuing["balance_type"] = json!("issuing");
        assert!(bookings(&issuing).unwrap().is_empty());
        let mut payments = base;
        payments["balance_type"] = json!("payments");
        assert_eq!(bookings(&payments).unwrap().len(), 2);
    }

    #[test]
    fn special_currencies_and_keys_in_messages() {
        assert_eq!(cents(500, "UGX"), Some(500));
        assert_eq!(cents(500, "JPY"), Some(50_000));
        assert_eq!(cents(1_230, "KWD"), Some(123));
        assert_eq!(cents(1_234, "KWD"), None);
        assert!(
            !without_keys("Permission denied for key=rk_live_BEISPIEL123 here")
                .contains("BEISPIEL")
        );
        assert!(balances(&json!({"available": [], "pending": "x"})).is_err());
        assert!(balances(&json!({"available": [], "pending": null})).is_err());
        assert!(balances(&json!({"available": []})).is_err());
        assert!(is_live(&json!({"livemode": true})));
        assert!(!is_live(&json!({"livemode": "false"})));
        assert!(!is_live(&json!({})));
        let mut no_fee = json!({"id": "txn_8", "amount": 5_000, "net": "4825", "currency": "eur", "created": 1_797_000_000, "type": "charge"});
        assert!(bookings(&no_fee).is_err());
        no_fee["fee"] = json!(null);
        assert!(bookings(&no_fee).is_err());
    }

    #[test]
    fn a_transaction_without_id_or_amount_rejects_the_fetch() {
        assert!(bookings(&json!({"amount": 1, "currency": "eur", "created": 1})).is_err());
        assert!(bookings(&json!({"id": "txn_3", "currency": "eur", "created": 1})).is_err());
    }

    #[test]
    fn currencies_without_decimals_are_counted_in_whole_units() {
        assert_eq!(cents(1_000, "JPY"), Some(100_000));
        assert_eq!(cents(1_230, "KWD"), Some(123));
        assert_eq!(cents(1_234, "EUR"), Some(1_234));
    }

    #[test]
    fn keys_are_cut_from_stripes_messages() {
        let m = without_keys(
            "The provided key 'rk_live_****abcd' does not have the required permissions.",
        );
        assert!(!m.contains("rk_live"));
        assert!(m.contains("required permissions"));
    }

    #[test]
    fn the_start_date_reaches_one_day_further_back() {
        assert_eq!(since_unix("1970-01-03"), Some(86_400));
        assert_eq!(since_unix(""), None);
    }

    #[tokio::test]
    async fn a_secret_key_is_refused_before_anything_is_sent() {
        let mut c = StripeConnector::new();
        let ctx = ConnectContext {
            secret: SecretString::new("sk_live_x".into()),
            ..Default::default()
        };
        assert!(matches!(
            c.begin(&ctx).await,
            Err(CoreError::Authentication { .. })
        ));
        assert!(c.client.is_none());
    }
}
