//! comdirect – official REST API (developer.comdirect.de, public PDF
//! "comdirect REST API Dokumentation").
//!
//!  1. POST /oauth/token  grant_type=password            -> pre-session token
//!  2. GET  /api/session/clients/user/v1/sessions          -> session identifier
//!  3. POST .../sessions/{id}/validate                     -> header x-once-authentication-info
//!     typ P_TAN_PUSH (decoupled) | P_TAN (photoTAN image) | M_TAN (SMS)
//!  4. PATCH .../sessions/{id} (+ x-once-authentication: TAN for P_TAN/M_TAN)
//!  5. POST /oauth/token  grant_type=cd_secondary          -> banking token
//!  6. GET  /api/banking/clients/user/v2/accounts/balances
//!     GET  /api/banking/v1/accounts/{accountId}/transactions
//!     GET  /api/brokerage/clients/user/v3/depots (+ positions)

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use super::{
    BankConnector, Challenge, ChallengeKind, ChallengeResponse, ConnectContext, FetchResult, Phase,
    RemoteAccount, RemoteTransaction, http_client_same_host, paginate,
};
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::models::AccountKind;
use crate::money::{json_number_to_cents, json_number_to_cents_rounded};
use crate::secret::SecretString;

const BASE: &str = "https://api.comdirect.de";
/// Provisional (not yet booked) bookings; removed once the bank no longer lists them.
const HOLD_PREFIX: &str = "pending-hold-comdirect-";

pub struct ComdirectConnector {
    client: Option<reqwest::Client>,
    token: SecretString,
    session_uuid: String,
    session_identifier: String,
    challenge_id: String,
    challenge_link: Option<String>,
    challenge: Option<Challenge>,
}

impl ComdirectConnector {
    pub fn new() -> Self {
        ComdirectConnector {
            client: None,
            token: SecretString::default(),
            session_uuid: uuid::Uuid::new_v4().simple().to_string(),
            session_identifier: String::new(),
            challenge_id: String::new(),
            challenge_link: None,
            challenge: None,
        }
    }

    fn client(&mut self) -> CoreResult<reqwest::Client> {
        if self.client.is_none() {
            self.client = Some(http_client_same_host()?);
        }
        Ok(self.client.clone().unwrap())
    }

    fn request_info(&self) -> String {
        let req_id = jiff::ZonedDateTime::now().strftime("%H%M%S%3f").to_string();
        json!({"clientRequestId": {"sessionId": self.session_uuid, "requestId": req_id}})
            .to_string()
    }

    async fn json_or_error(
        resp: reqwest::Response,
    ) -> CoreResult<(reqwest::header::HeaderMap, Value)> {
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = super::read_text_limited(resp).await?;
        if !status.is_success() {
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let msg = v["messages"][0]["message"]
                .as_str()
                .or(v["error_description"].as_str())
                .unwrap_or(&text)
                .to_string();
            return Err(if status.as_u16() == 401 {
                CoreError::Authentication { message: msg }
            } else {
                CoreError::Bank {
                    code: status.as_u16().to_string(),
                    message: msg,
                }
            });
        }
        Ok((
            headers,
            if text.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&text)?
            },
        ))
    }

    async fn secondary_token(&mut self, ctx: &ConnectContext) -> CoreResult<()> {
        let client = self.client()?;
        let resp = client
            .post(format!("{BASE}/oauth/token"))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", ctx.setting("comdirect.client_id")?),
                ("client_secret", ctx.setting("comdirect.client_secret")?),
                ("grant_type", "cd_secondary"),
                ("token", self.token.expose()),
            ])
            .send()
            .await?;
        let (_, v) = Self::json_or_error(resp).await?;
        self.token = SecretString::new(v["access_token"].as_str().unwrap_or_default().to_string());
        Ok(())
    }

    async fn activate_session(&mut self, tan: Option<&str>) -> CoreResult<()> {
        let client = self.client()?;
        let mut req = client
            .patch(format!("{BASE}/api/session/clients/user/v1/sessions/{}", self.session_identifier))
            .bearer_auth(self.token.expose())
            .header("Accept", "application/json")
            .header("x-http-request-info", self.request_info())
            .header("x-once-authentication-info", json!({"id": self.challenge_id}).to_string())
            .json(&json!({"identifier": self.session_identifier, "sessionTanActive": true, "activated2FA": true}));
        if let Some(t) = tan {
            req = req.header("x-once-authentication", t);
        }
        Self::json_or_error(req.send().await?).await?;
        Ok(())
    }

    /// Booked transactions of one account since `since`; a failing page fails
    /// the sync (see [`super::Paged::complete`]).
    async fn booked(&self, account_id: &str, since: &str) -> CoreResult<Vec<Value>> {
        paginate(TX_MAX_PAGES, 0, |first| async move {
            let page = self
                .get(&format!(
                    "/api/banking/v1/accounts/{account_id}/transactions?transactionState=BOOKED&paging-first={first}&paging-count={TX_PAGE}&min-bookingDate={since}"
                ))
                .await?;
            Ok(next_page(page, first, TX_PAGE))
        })
        .await?
        .complete()
    }

    /// GET after `begin` (which creates the client).
    async fn get(&self, path: &str) -> CoreResult<Value> {
        if !is_api_path(path) {
            return Err(CoreError::invalid("unsafe comdirect API path"));
        }
        let client = self.client.as_ref().ok_or(CoreError::SessionClosed)?;
        let resp = client
            .get(format!("{BASE}{path}"))
            .bearer_auth(self.token.expose())
            .header("Accept", "application/json")
            .header("x-http-request-info", self.request_info())
            .send()
            .await?;
        Ok(Self::json_or_error(resp).await?.1)
    }
}

impl ComdirectConnector {
    async fn get_bytes(&mut self, path: &str, accept: &str) -> CoreResult<Vec<u8>> {
        let client = self.client()?;
        let resp = client
            .get(format!("{BASE}{path}"))
            .bearer_auth(self.token.expose())
            .header("Accept", accept)
            .header("x-http-request-info", self.request_info())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(CoreError::Bank {
                code: resp.status().as_u16().to_string(),
                message: format!("Download {path}"),
            });
        }
        super::read_body_limited(resp, super::MAX_DOC_BYTES).await
    }

    /// PostBox PDFs created on or after `since` (`YYYY-MM-DD`, empty = all),
    /// without an account (`account_ref` empty). `None` when the listing
    /// failed, so the caller does not take an empty PostBox for a fetched one.
    pub(crate) async fn postbox_documents(
        &mut self,
        since: &str,
    ) -> Option<Vec<crate::documents::RemoteDocument>> {
        let entries = self.postbox_entries(since).await?;
        let mut out = Vec::new();
        for e in &entries {
            if let Some(d) = self.postbox_download(e).await {
                out.push(d);
            }
        }
        Some(out)
    }

    /// The PostBox PDFs created on or after `since` (empty = all), as listed by
    /// the bank; advertisements are left out. `None` when the listing failed.
    pub(crate) async fn postbox_entries(&self, since: &str) -> Option<Vec<Value>> {
        // A later page failing keeps the earlier ones. The cursor carries the
        // route: v2 may be missing for some contracts, so the first page picks it.
        let listed = paginate(POSTBOX_MAX_PAGES, (None, 0), |(route, first)| async move {
            let (route, page) = match route {
                Some(r) => (r, self.get(&postbox_path(r, first)).await?),
                None => match self.get(&postbox_path(POSTBOX_V2, first)).await {
                    Ok(page) => (POSTBOX_V2, page),
                    Err(_) => (
                        POSTBOX_V1,
                        self.get(&postbox_path(POSTBOX_V1, first)).await?,
                    ),
                },
            };
            let (values, next) = next_page(page, first, POSTBOX_PAGE);
            Ok((values, next.map(|next| (Some(route), next))))
        })
        .await
        .ok()?;
        let mut entries = listed.items;
        entries.retain(|d| {
            // the window is about delivery: a report delivered in it counts, whatever its date
            let date = delivery_date(d);
            d["mimeType"].as_str().unwrap_or("application/pdf") == "application/pdf"
                && !d["advertisement"].as_bool().unwrap_or(false)
                && (date.is_empty() || date.as_str() >= since)
                && !d["documentId"].as_str().unwrap_or_default().is_empty()
        });
        Some(entries)
    }

    /// Downloads one listed PostBox PDF (without an account). The API allows
    /// only a few requests per second: a refused download is tried again
    /// after a pause.
    pub(crate) async fn postbox_download(
        &mut self,
        d: &Value,
    ) -> Option<crate::documents::RemoteDocument> {
        let id = d["documentId"].as_str()?.to_string();
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(attempt)).await;
            }
            let mut last = String::new();
            for path in [
                format!("/api/messages/v2/documents/{id}"),
                format!("/api/messages/v1/documents/{id}"),
            ] {
                match self.get_bytes(&path, "application/pdf").await {
                    Ok(b) if b.starts_with(b"%PDF") => {
                        let mut doc = postbox_stub(d)?;
                        doc.bytes = b;
                        return Some(doc);
                    }
                    Ok(_) => last = "no PDF".into(),
                    Err(CoreError::Bank { code, .. }) => last = code,
                    Err(_) => last = "network".into(),
                }
            }
            crate::depot_debug::log(&format!(
                "comdirect postbox: download failed ({last}), attempt {}",
                attempt + 1
            ));
            if last == "no PDF" {
                break;
            }
        }
        None
    }
}

/// A listed PostBox document without its bytes (title, type, date, key).
/// Without bytes it is not stored, but a stored copy still gets its account.
pub(crate) fn postbox_stub(d: &Value) -> Option<crate::documents::RemoteDocument> {
    let id = d["documentId"].as_str().filter(|s| !s.is_empty())?;
    let date = postbox_date(d);
    let name = d["name"].as_str().unwrap_or("Postbox-Dokument").to_string();
    Some(crate::documents::RemoteDocument {
        delivered: delivery_date(d),
        account_ref: String::new(),
        booking_external_id: None,
        title: name.clone(),
        doc_type: crate::documents::account_document_type(&name).into(),
        mime_type: "application/pdf".into(),
        file_name: format!("{}_{}.pdf", date, name.replace(' ', "_")),
        bytes: Vec::new(),
        source_url: format!("comdirect:postbox:{id}"),
        date,
    })
}

/// Date (`YYYY-MM-DD`) of a PostBox entry, empty if unknown: the reporting date a title names
/// ("Finanzreport Nr. 11 per 01.12.2026"), else the day comdirect delivered it (`dateCreation`),
/// which for a Finanzreport is days later and may fall into the next month or year.
fn postbox_date(d: &Value) -> String {
    d["name"]
        .as_str()
        .and_then(date_named_in_title)
        .unwrap_or_else(|| delivery_date(d))
}

/// The day comdirect delivered a PostBox entry (`YYYY-MM-DD`), empty if unknown.
fn delivery_date(d: &Value) -> String {
    d["dateCreation"]
        .as_str()
        .unwrap_or("")
        .chars()
        .take(10)
        .collect()
}

/// `per DD.MM.YYYY` in a PostBox title as `YYYY-MM-DD`, if it is a real date.
fn date_named_in_title(title: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = title[from..].find("per ") {
        let rest = &title[from + i + 4..];
        from += i + 4;
        // "per" as a word of its own ("Super 01.01.2020" names no date)
        if title[..from - 4]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let candidate: String = rest.chars().take(10).collect();
        // no further digit after the year ("01.12.20260")
        if rest.chars().nth(10).is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let parts: Vec<&str> = candidate.split('.').collect();
        if let [d, m, y] = parts.as_slice()
            && d.len() == 2
            && m.len() == 2
            && y.len() == 4
            && [d, m, y]
                .iter()
                .all(|p| p.chars().all(|c| c.is_ascii_digit()))
        {
            let iso = format!("{y}-{m}-{d}");
            if crate::dates::parse_iso(&iso).is_some() {
                return Some(iso);
            }
        }
    }
    None
}

impl Default for ComdirectConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn strip_line_numbers(info: &str) -> String {
    // comdirect sends fixed-width lines (35 characters) prefixed "01", "02", ...
    // A line shorter than that is padded with spaces, a full one is directly
    // followed by the next number ("…Re02chnungsnummer …").
    const LINE: usize = 35;
    if !info.starts_with("01") {
        return info.trim().to_string();
    }
    let chars: Vec<char> = info.chars().collect();
    let mut out = String::new();
    let mut pos = 2;
    let mut n = 2;
    loop {
        let marker: Vec<char> = format!("{n:02}").chars().collect();
        let rest = &chars[pos..];
        // a space followed by the next number ends a padded line ...
        let spaced =
            (0..rest.len()).find(|&i| rest[i] == ' ' && rest[i + 1..].starts_with(&marker));
        // ... a full line is directly followed by it and may end mid-word
        let full = (rest.len() >= LINE + marker.len() && rest[LINE..].starts_with(&marker))
            .then_some(LINE);
        let (end, skip, is_full) = match (spaced, full) {
            (Some(i), Some(f)) if i < f => (i, 1 + marker.len(), false),
            (_, Some(f)) => (f, marker.len(), true),
            (Some(i), None) => (i, 1 + marker.len(), false),
            (None, None) => {
                out.extend(rest);
                break;
            }
        };
        let line: String = rest[..end].iter().collect();
        if is_full {
            out.push_str(&line); // the line breaks are arbitrary: join without a gap
        } else {
            out.push_str(line.trim_end());
            out.push(' ');
        }
        pos += end + skip;
        n += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[async_trait]
impl BankConnector for ComdirectConnector {
    async fn begin(&mut self, ctx: &ConnectContext) -> CoreResult<Phase> {
        let client = self.client()?;
        // 1. password grant
        let resp = client
            .post(format!("{BASE}/oauth/token"))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", ctx.setting("comdirect.client_id")?),
                ("client_secret", ctx.setting("comdirect.client_secret")?),
                ("grant_type", "password"),
                ("username", ctx.login_name.as_str()),
                ("password", ctx.secret.expose()),
            ])
            .send()
            .await?;
        let (_, v) = Self::json_or_error(resp).await?;
        self.token = SecretString::new(
            v["access_token"]
                .as_str()
                .ok_or_else(|| CoreError::Authentication {
                    message: "no access token".into(),
                })?
                .to_string(),
        );
        // 2. session status
        let sessions = self.get("/api/session/clients/user/v1/sessions").await?;
        self.session_identifier = sessions[0]["identifier"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        // 3. validate -> TAN challenge
        let resp = client
            .post(format!("{BASE}/api/session/clients/user/v1/sessions/{}/validate", self.session_identifier))
            .bearer_auth(self.token.expose())
            .header("Accept", "application/json")
            .header("x-http-request-info", self.request_info())
            .json(&json!({"identifier": self.session_identifier, "sessionTanActive": true, "activated2FA": true}))
            .send()
            .await?;
        let (headers, _) = Self::json_or_error(resp).await?;
        let info: Value = headers
            .get("x-once-authentication-info")
            .and_then(|h| h.to_str().ok())
            .map(serde_json::from_str)
            .transpose()?
            .ok_or_else(|| CoreError::protocol("missing x-once-authentication-info"))?;
        self.challenge_id = info["id"].as_str().unwrap_or_default().to_string();
        self.challenge_link = info["link"]["href"].as_str().map(|s| s.to_string());
        let typ = info["typ"].as_str().unwrap_or("");
        let c = match typ {
            "P_TAN_PUSH" => Challenge {
                kind: ChallengeKind::DecoupledPush,
                title: tr("In der comdirect photoTAN-App freigeben").into(),
                message: tr("Öffnen Sie die photoTAN-App und geben Sie die Session-TAN frei.")
                    .into(),
                method_name: "photoTAN push".into(),
                redirect_url: None,
                image: None,
                expires_in_seconds: Some(300),
                poll_interval_seconds: 2,
            },
            "P_TAN" => Challenge {
                kind: ChallengeKind::ImageCode,
                title: tr("photoTAN-Grafik scannen").into(),
                message: tr(
                    "Scannen Sie die Grafik mit der photoTAN-App und geben Sie die TAN ein.",
                )
                .into(),
                method_name: "photoTAN".into(),
                redirect_url: None,
                image: info["challenge"]
                    .as_str()
                    .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()),
                expires_in_seconds: Some(300),
                poll_interval_seconds: 0,
            },
            "M_TAN" => Challenge {
                kind: ChallengeKind::Code,
                title: tr("mobileTAN eingeben").into(),
                message: trf(
                    "Eine TAN wurde an {0} gesendet.",
                    &[&info["challenge"].as_str().unwrap_or(tr("Ihr Telefon"))],
                ),
                method_name: "mobileTAN".into(),
                redirect_url: None,
                image: None,
                expires_in_seconds: Some(300),
                poll_interval_seconds: 0,
            },
            other => {
                return Err(CoreError::protocol(format!(
                    "unsupported comdirect TAN type '{other}'"
                )));
            }
        };
        self.challenge = Some(c.clone());
        Ok(Phase::Challenge(c))
    }

    async fn respond(
        &mut self,
        ctx: &ConnectContext,
        response: ChallengeResponse,
    ) -> CoreResult<Phase> {
        match response {
            ChallengeResponse::Poll => {
                if let Some(link) = self.challenge_link.clone() {
                    let status = self.get(&link).await?;
                    if status["status"].as_str() == Some("PENDING") {
                        return Ok(Phase::Pending(
                            self.challenge.clone().ok_or(CoreError::SessionClosed)?,
                        ));
                    }
                }
                // Only the status GET above can be repeated, never the PATCH or token POST.
                self.activate_session(None)
                    .await
                    .map_err(super::after_approval_error)?;
                self.secondary_token(ctx)
                    .await
                    .map_err(super::after_approval_error)?;
            }
            ChallengeResponse::Code(tan) => {
                self.activate_session(Some(tan.expose())).await?;
                self.secondary_token(ctx).await?;
            }
            ChallengeResponse::ConfirmPayee => {
                return Err(CoreError::protocol(
                    "comdirect: no payee confirmation pending",
                ));
            }
        }
        Ok(Phase::Ready)
    }

    async fn fetch(&mut self, ctx: &ConnectContext) -> CoreResult<FetchResult> {
        let mut out = FetchResult::default();
        let mut holds_ok = true;
        let balances = self
            .get("/api/banking/clients/user/v2/accounts/balances")
            .await?;
        for item in balances["values"].as_array().cloned().unwrap_or_default() {
            let acc = &item["account"];
            let id = item["accountId"]
                .as_str()
                .or(acc["accountId"].as_str())
                .unwrap_or_default()
                .to_string();
            let type_text = acc["accountType"]["text"]
                .as_str()
                .unwrap_or("Konto")
                .to_string();
            let key = acc["accountType"]["key"].as_str().unwrap_or("");
            let lower = type_text.to_lowercase();
            let kind = if lower.contains("visa") || lower.contains("kredit") || key == "CCA" {
                AccountKind::CreditCard
            } else if lower.contains("tagesgeld") || lower.contains("spar") || key == "DAS" {
                AccountKind::Savings
            } else {
                AccountKind::Checking
            };
            out.accounts.push(RemoteAccount {
                external_ref: id.clone(),
                name: type_text,
                owner: String::new(),
                iban: acc["iban"].as_str().unwrap_or_default().to_string(),
                account_number: acc["accountDisplayId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                currency: item["balance"]["unit"]
                    .as_str()
                    .unwrap_or("EUR")
                    .to_string(),
                kind,
                balance_cents: json_number_to_cents(&item["balance"]["value"]).unwrap_or(0),
                balance_date: super::today(),
            });
            let mut ids = super::ContentIds::default();
            let booked = match self.booked(&id, &ctx.since).await {
                Ok(booked) => booked,
                // the bank refused the start date (#1043): once more with 90 days
                Err(e) => {
                    let since = super::history::retry_since(&ctx.since, ctx.full_fetch, e)?;
                    let booked = self.booked(&id, &since).await?;
                    out.warnings
                        .push(super::history::refused_warning(&id, &since));
                    booked
                }
            };
            for t in &booked {
                out.transactions.push(booked_transaction(t, &id, &mut ids));
            }
            // Not yet booked (card holds, pending transfers). Best effort: an error or a
            // missing right just means no holds; the booked bookings stay untouched.
            if let Ok(page) = self
                .get(&format!(
                    "/api/banking/v1/accounts/{id}/transactions?transactionState=NOTBOOKED&paging-first=0&paging-count=500"
                ))
                .await
            {
                let mut hold_ids = super::ContentIds::default();
                for t in page["values"].as_array().cloned().unwrap_or_default() {
                    out.transactions
                        .push(hold_transaction(&t, &id, &mut hold_ids));
                }
            } else {
                holds_ok = false;
            }
        }
        // Securities accounts (value only)
        crate::depot_debug::log("comdirect REST: fetching depots");
        let depots_res = self.get("/api/brokerage/clients/user/v3/depots").await;
        if let Err(e) = &depots_res {
            crate::depot_debug::log(&format!(
                "comdirect REST: depots request failed ({})",
                e.to_string().chars().take(60).collect::<String>()
            ));
        }
        if let Ok(depots) = depots_res {
            crate::depot_debug::log(&format!(
                "comdirect REST: {} depots",
                depots["values"].as_array().map(|a| a.len()).unwrap_or(0)
            ));
            for d in depots["values"].as_array().cloned().unwrap_or_default() {
                let depot_id = d["depotId"].as_str().unwrap_or_default().to_string();
                let pos_res = self
                    .get(&format!("/api/brokerage/v3/depots/{depot_id}/positions"))
                    .await;
                if let Err(e) = &pos_res {
                    crate::depot_debug::log(&format!(
                        "comdirect REST: positions request failed ({})",
                        e.to_string().chars().take(60).collect::<String>()
                    ));
                }
                // A failed request must not report the depot as 0 (store_fetch
                // would overwrite the known balance); skip it until next sync.
                let Ok(pos) = pos_res else { continue };
                let holdings = parse_positions(&pos);
                crate::depot_debug::log(&format!(
                    "comdirect REST: positions values={} parsed={}",
                    pos["values"].as_array().map(|a| a.len()).unwrap_or(0),
                    holdings.len()
                ));
                let Some((balance_cents, currency)) = depot_value(&pos) else {
                    crate::depot_debug::log("comdirect REST: depot value unknown, depot skipped");
                    continue;
                };
                let external_ref = format!("depot:{depot_id}");
                // Securities transactions (#314). The endpoint has no paging, only a
                // window (default 180 days): ask for the longest one first and fall back
                // to the default when the bank refuses it. A failure only skips them.
                let tx_url = |window: &str| {
                    format!("/api/brokerage/v3/depots/{depot_id}/transactions{window}")
                };
                let tx_res = match self.get(&tx_url("?min-bookingDate=-3650d")).await {
                    Ok(v) => Ok(v),
                    Err(_) => self.get(&tx_url("")).await,
                };
                match tx_res {
                    Ok(v) => {
                        let list = parse_security_transactions(&v, &external_ref);
                        crate::depot_debug::log(&format!(
                            "comdirect REST: depot transactions={}",
                            list.len()
                        ));
                        out.security_transactions.extend(list);
                    }
                    Err(e) => crate::depot_debug::log(&format!(
                        "comdirect REST: depot transactions failed ({})",
                        e.to_string().chars().take(60).collect::<String>()
                    )),
                }
                for h in holdings {
                    out.holdings.push(super::RemoteHolding {
                        classification: Default::default(),
                        direct_crypto: false,

                        account_ref: external_ref.clone(),
                        holding: h,
                    });
                }
                out.accounts.push(RemoteAccount {
                    external_ref,
                    name: "Depot".into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: d["depotDisplayId"].as_str().unwrap_or_default().to_string(),
                    currency,
                    kind: AccountKind::Brokerage,
                    balance_cents,
                    balance_date: super::today(),
                });
            }
        }
        // Claim the hold list as complete only when every NOTBOOKED request worked;
        // otherwise the stored holds stay as they are.
        if holds_ok {
            out.hold_prefix = Some(HOLD_PREFIX.into());
        }
        // The PostBox is fetched once the list includes both cash and securities accounts.
        if ctx.documents.enabled() && !out.accounts.is_empty() {
            let mut docs = self.postbox_documents(&ctx.since).await.unwrap_or_default();
            let accounts: Vec<_> = out
                .accounts
                .iter()
                .filter(|a| !ctx.skipped_accounts.contains(&a.external_ref))
                .collect();
            super::comdirect_postbox::assign_documents(&mut docs, &accounts);
            out.documents.extend(docs);
        }
        Ok(out)
    }

    async fn finish(&mut self, _ctx: &ConnectContext) {
        if !self.token.is_empty()
            && let Ok(c) = self.client()
        {
            let _ = c
                .delete(format!("{BASE}/oauth/revoke"))
                .bearer_auth(self.token.expose())
                .send()
                .await;
        }
        self.token = SecretString::default();
    }
}

const TX_PAGE: usize = 500;
/// Upper bound for booking pages per account (100,000 bookings).
const TX_MAX_PAGES: usize = 200;
const POSTBOX_PAGE: usize = 50;
/// Upper bound for PostBox listing pages (500 documents).
const POSTBOX_MAX_PAGES: usize = 10;
const POSTBOX_V2: &str = "/api/messages/clients/user/v2/documents";
const POSTBOX_V1: &str = "/api/messages/v1/documents";

fn postbox_path(route: &str, first: usize) -> String {
    format!("{route}?paging-first={first}&paging-count={POSTBOX_PAGE}")
}

/// The entries of one offset-paged answer that started at `first`, and the
/// offset of the next page (`None` after the last one). Without
/// `paging.matches` a full page means "maybe more" (the next request then
/// ends with an empty page). A body that is not an object (array, string,
/// error page) counts as an empty last page.
fn next_page(mut page: Value, first: usize, page_size: usize) -> (Vec<Value>, Option<usize>) {
    // `get_mut`, not `page["values"]`: `IndexMut` panics on a non-object
    let Some(Value::Array(values)) = page.get_mut("values").map(Value::take) else {
        return (Vec::new(), None);
    };
    let fetched = first + values.len();
    let more = !values.is_empty()
        && match page["paging"]["matches"].as_u64() {
            Some(total) => (fetched as u64) < total,
            None => values.len() >= page_size,
        };
    (values, more.then_some(fetched))
}

/// A SEPA reference; the placeholder `NOTPROVIDED` counts as "unknown".
fn sepa_ref(v: &Value) -> String {
    let s = v.as_str().unwrap_or_default().trim();
    if s.eq_ignore_ascii_case("NOTPROVIDED") {
        String::new()
    } else {
        s.to_string()
    }
}

/// Maps one `/accounts/{id}/transactions` entry. Not yet booked entries have no
/// `reference` and often no `bookingDate`; the caller fills in an id and date.
fn map_transaction(t: &Value, account_ref: &str) -> RemoteTransaction {
    let amount = json_number_to_cents(&t["amount"]["value"]).unwrap_or(0);
    let party = if amount < 0 {
        &t["creditor"]
    } else {
        &t["remitter"]
    };
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    RemoteTransaction {
        account_ref: account_ref.to_string(),
        external_id: text(&t["reference"]),
        booking_date: text(&t["bookingDate"]),
        value_date: text(&t["valutaDate"]),
        amount_cents: amount,
        currency: t["amount"]["unit"].as_str().unwrap_or("EUR").to_string(),
        counterparty: text(&party["holderName"]),
        counterparty_iban: text(&party["iban"]),
        purpose: strip_line_numbers(t["remittanceInfo"].as_str().unwrap_or_default()),
        booking_text: text(&t["transactionType"]["text"]),
        end_to_end_id: sepa_ref(&t["endToEndReference"]),
        mandate_id: sepa_ref(&t["directDebitMandateId"]),
        creditor_id: sepa_ref(&t["directDebitCreditorId"]),
        ..Default::default()
    }
}

/// Gives an outgoing booking without counterparty the name in `remitter`. A
/// transfer names its payee as `creditor`; for a direct debit or a cash
/// withdrawal comdirect sends no `creditor` and names the payee as `remitter`.
/// Call it after the id is set: content ids include the counterparty.
fn fill_remitter(t: &mut RemoteTransaction, raw: &Value) {
    if t.amount_cents < 0
        && t.counterparty.trim().is_empty()
        && let Some(name) = raw["remitter"]["holderName"].as_str()
    {
        t.counterparty = name.split_whitespace().collect::<Vec<_>>().join(" ");
    }
}

/// A booked entry with its id: the bank's `reference`, else a content id.
/// Card merchant and remitter are filled in only afterwards, so the id stays
/// the one earlier versions stored (#1135).
fn booked_transaction(
    t: &Value,
    account_ref: &str,
    ids: &mut super::ContentIds,
) -> RemoteTransaction {
    let mut rt = map_transaction(t, account_ref);
    if rt.external_id.is_empty() {
        rt.external_id = ids.next(&rt);
    }
    fill_card_merchant(&mut rt);
    fill_remitter(&mut rt, t);
    rt
}

/// A not yet booked entry (card hold, pending transfer) with its hold id and a
/// date and text to show. Like [`booked_transaction`], card merchant and
/// remitter come after the id.
fn hold_transaction(
    t: &Value,
    account_ref: &str,
    ids: &mut super::ContentIds,
) -> RemoteTransaction {
    let mut rt = map_transaction(t, account_ref);
    if rt.booking_date.is_empty() {
        rt.booking_date = if rt.value_date.is_empty() {
            super::today()
        } else {
            rt.value_date.clone()
        };
    }
    if rt.booking_text.is_empty() {
        rt.booking_text = tr("Vorgemerkt").into();
    }
    rt.external_id = format!("{HOLD_PREFIX}{}", ids.next(&rt));
    fill_card_merchant(&mut rt);
    fill_remitter(&mut rt, t);
    rt
}

/// The merchant of a comdirect Visa debit card payment. Neither the REST API
/// nor FinTS name a counterparty for these bookings (GitHub #1135); the
/// purpose reads `<merchant>, <place …> … comdirect Visa-Debitkarte <time>`.
/// Returns the text before the first comma, `None` for any other purpose or
/// when that comma does not come before the card note.
pub(crate) fn visa_debit_merchant(purpose: &str) -> Option<String> {
    const CARD: &str = "visa-debitkarte";
    let (head, rest) = purpose.split_once(',')?;
    if head.to_lowercase().contains(CARD) || !rest.to_lowercase().contains(CARD) {
        return None;
    }
    let name = head.trim();
    (name.chars().count() <= 60 && name.chars().any(char::is_alphabetic)).then(|| name.to_string())
}

/// Gives a booking without counterparty the merchant of its card payment
/// (see [`visa_debit_merchant`]); a counterparty from the bank stays. Call it
/// after the id is set: content ids include the counterparty.
pub(crate) fn fill_card_merchant(t: &mut RemoteTransaction) {
    if t.counterparty.trim().is_empty()
        && let Some(merchant) = visa_debit_merchant(&t.purpose)
    {
        t.counterparty = merchant;
    }
}

/// Depot total and currency: `aggregated.currentValue`, else the sum of the
/// position values. `None` when neither is complete (an unreadable value or
/// mixed currencies), so a partial sum never replaces the stored balance.
fn depot_value(pos: &Value) -> Option<(i64, String)> {
    let unit = |v: &Value| v["unit"].as_str().unwrap_or("EUR").to_string();
    let agg = &pos["aggregated"]["currentValue"];
    if let Ok(c) = json_number_to_cents_rounded(&agg["value"]) {
        return Some((c, unit(agg)));
    }
    let mut total = 0i64;
    let mut currency: Option<String> = None;
    for p in pos["values"].as_array()? {
        let v = &p["currentValue"];
        let u = unit(v);
        if currency.get_or_insert_with(|| u.clone()) != &u {
            return None;
        }
        total = total.checked_add(json_number_to_cents_rounded(&v["value"]).ok()?)?;
    }
    Some((total, currency.unwrap_or_else(|| "EUR".into())))
}

/// Parses `/brokerage/v3/depots/{id}/positions` into holdings (amounts in cents).
/// Prices and computed values carry up to 4+ decimals (fractional savings-plan
/// shares), so they are rounded rather than rejected.
pub(crate) fn parse_positions(pos: &Value) -> Vec<crate::models::Holding> {
    let cents = |v: &Value| json_number_to_cents_rounded(&v["value"]).unwrap_or(0);
    // optional amount: absent stays unknown instead of becoming 0
    let opt_cents = |v: &Value| {
        v.get("value")
            .filter(|x| !x.is_null())
            .and_then(|x| json_number_to_cents_rounded(x).ok())
    };
    pos["values"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|p| {
            let ins = &p["instrument"];
            let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
            let first = |a: String, b: String| if a.is_empty() { b } else { a };
            let qty = &p["quantity"]["value"];
            let quantity = qty
                .as_f64()
                .or_else(|| qty.as_str().and_then(|x| x.parse().ok()))
                .unwrap_or(0.0);
            crate::models::Holding {
                isin: first(s(&ins["isin"]), s(&p["isin"])),
                wkn: first(s(&p["wkn"]), s(&ins["wkn"])),
                name: first(s(&ins["name"]), s(&ins["shortName"])),
                quantity,
                current_price_cents: cents(&p["currentPrice"]["price"]),
                purchase_price_cents: cents(&p["purchasePrice"]),
                value_cents: cents(&p["currentValue"]),
                prev_day_price_cents: opt_cents(&p["prevDayPrice"]["price"]),
                prev_day_value_cents: opt_cents(&p["prevDayValue"]),
                profit_loss_purchase_cents: opt_cents(&p["profitLossPurchaseAbs"]),
                profit_loss_purchase_rel: percent(&p["profitLossPurchaseRel"]),
                profit_loss_prev_day_cents: opt_cents(&p["profitLossPrevDayAbs"]),
                profit_loss_prev_day_rel: percent(&p["profitLossPrevDayRel"]),
                custody_type: s(&p["custodyType"]),
                ..Default::default()
            }
        })
        .collect()
}

/// A `PercentageString` (`percentString`, or `preDecimalPlaces` + `decimalPlaces`).
fn percent(v: &Value) -> Option<f64> {
    if let Some(t) = v["percentString"].as_str() {
        let t = t.trim().trim_end_matches('%').trim().replace(',', ".");
        return t.parse().ok();
    }
    let pre = v["preDecimalPlaces"].as_str()?;
    let dec = v["decimalPlaces"].as_str().unwrap_or("0");
    format!("{pre}.{dec}").parse().ok()
}

/// First number of an FX string such as "1,1752 USD (1 EUR)".
fn fx_number(v: &Value) -> Option<f64> {
    let t = v["value"].as_str().or_else(|| v.as_str())?;
    t.split_whitespace().next()?.replace(',', ".").parse().ok()
}

/// Parses `/brokerage/v3/depots/{id}/transactions` (#314). The API reports no
/// fees or taxes: BUY/SELL carry quantity, execution price and value;
/// transfers and everything else become [`SecurityDirection::Other`] with the
/// API type as booking text. Rows without a quantity and value are skipped.
pub(crate) fn parse_security_transactions(
    res: &Value,
    account_ref: &str,
) -> Vec<super::RemoteSecurityTransaction> {
    use crate::models::{SecurityDirection, SecurityTransaction};
    let amount = |v: &Value| json_number_to_cents_rounded(&v["value"]).ok();
    let num = |v: &Value| {
        let x = &v["value"];
        x.as_f64()
            .or_else(|| x.as_str().and_then(|t| t.replace(',', ".").parse().ok()))
    };
    res["values"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|t| t["bookingStatus"].as_str() != Some("NOTBOOKED"))
        .filter_map(|t| {
            let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
            let ins = &t["instrument"];
            let quantity = num(&t["quantity"]).unwrap_or(0.0).abs();
            let value = amount(&t["transactionValue"]).unwrap_or(0).abs();
            if quantity == 0.0 && value == 0 {
                return None;
            }
            let kind = s(&t["transactionType"]);
            let direction = match kind.as_str() {
                "BUY" => SecurityDirection::Buy,
                "SELL" => SecurityDirection::Sell,
                _ => SecurityDirection::Other,
            };
            let booking_date = s(&t["bookingDate"]["date"]);
            let settlement = s(&t["settlementDate"]["dateTime"]);
            let settlement_date = settlement.get(..10).unwrap_or_default().to_string();
            let isin = s(&ins["isin"]);
            let price_cents = amount(&t["executionPrice"]).unwrap_or(0);
            let external_id = match s(&t["transactionId"]) {
                id if !id.is_empty() => id,
                _ => format!("{booking_date}|{isin}|{kind}|{quantity}|{value}"),
            };
            let currency = t["transactionValue"]["unit"]
                .as_str()
                .filter(|c| !c.is_empty())
                .unwrap_or("EUR")
                .to_string();
            Some(super::RemoteSecurityTransaction {
                account_ref: account_ref.to_string(),
                external_id,
                cash_external_id: String::new(),
                transaction: SecurityTransaction {
                    booking_date,
                    settlement_date,
                    isin,
                    wkn: s(&ins["wkn"]),
                    name: if s(&ins["name"]).is_empty() {
                        s(&ins["shortName"])
                    } else {
                        s(&ins["name"])
                    },
                    direction,
                    quantity,
                    price_cents,
                    currency,
                    value_cents: value,
                    fx_rate: fx_number(&t["fxRate"]["bid"]),
                    booking_text: kind,
                    ..Default::default()
                },
            })
        })
        .collect()
}

/// A path that stays on the comdirect host when appended to `BASE`: starts
/// with `/api/`, no `..`, `//`, userinfo (`@`), backslash, whitespace or
/// control characters.
fn is_api_path(path: &str) -> bool {
    path.starts_with("/api/")
        && !path.contains("..")
        && !path.contains('@')
        && !path.contains("//")
        && !path.contains('\\')
        && !path.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod api_path_tests {
    use super::is_api_path;

    #[test]
    fn only_plain_api_paths_are_sent() {
        assert!(is_api_path("/api/something/v1/sessions/1?x=2"));
        for bad in [
            "",
            "api/x",
            "/v1/x",
            "@evil.com/api/x",
            "/api/x@evil.com",
            "//evil.com/api/x",
            "/api//evil.com",
            "https://evil.com/api/x",
            "/api/../x",
            "/api/x\\y",
            "/api/x y",
            "/api/x\n",
        ] {
            assert!(!is_api_path(bad), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_position_extras() {
        let j = serde_json::json!({"values": [{
            "wkn": "A0RPWH", "custodyType": "Wertpapierrechnung",
            "instrument": {"isin": "IE00B4L5Y983", "name": "iShares"},
            "quantity": {"value": "2", "unit": "XXX"},
            "currentPrice": {"price": {"value": "50.00", "unit": "EUR"}},
            "purchasePrice": {"value": "40.00", "unit": "EUR"},
            "currentValue": {"value": "100.00", "unit": "EUR"},
            "prevDayPrice": {"price": {"value": "49.00", "unit": "EUR"}},
            "prevDayValue": {"value": "98.00", "unit": "EUR"},
            "profitLossPurchaseAbs": {"value": "-20.00", "unit": "EUR"},
            "profitLossPurchaseRel": {"percentString": "-20,00 %"},
            "profitLossPrevDayAbs": {"value": "2.00", "unit": "EUR"},
            "profitLossPrevDayRel": {"preDecimalPlaces": "2", "decimalPlaces": "04"}
        }, {"wkn": "X", "instrument": {"isin": "DE0000000001"}}]});
        let h = super::parse_positions(&j);
        assert_eq!(h[0].prev_day_price_cents, Some(4_900));
        assert_eq!(h[0].prev_day_value_cents, Some(9_800));
        assert_eq!(h[0].profit_loss_purchase_cents, Some(-2_000));
        assert_eq!(h[0].profit_loss_purchase_rel, Some(-20.0));
        assert_eq!(h[0].profit_loss_prev_day_cents, Some(200));
        assert_eq!(h[0].profit_loss_prev_day_rel, Some(2.04));
        assert_eq!(h[0].custody_type, "Wertpapierrechnung");
        // fields the bank omits stay unknown instead of 0
        assert_eq!(h[1].prev_day_value_cents, None);
        assert_eq!(h[1].profit_loss_purchase_rel, None);
        assert_eq!(h[1].custody_type, "");
    }

    #[test]
    fn parses_depot_transactions() {
        use crate::models::SecurityDirection;
        let j = serde_json::json!({"values": [
            {"transactionId": "T1", "bookingStatus": "BOOKED",
             "bookingDate": {"date": "2026-11-05"},
             "settlementDate": {"dateTime": "2026-11-07T00:00:00+01"},
             "quantity": {"value": "2.5", "unit": "XXX"},
             "instrument": {"isin": "US0378331005", "wkn": "865985", "name": "Apple"},
             "executionPrice": {"value": "160.5", "unit": "USD"},
             "transactionValue": {"value": "-401.25", "unit": "USD"},
             "transactionDirection": "IN", "transactionType": "BUY",
             "fxRate": {"bid": {"value": "1,1752 USD (1 EUR)"}}},
            {"transactionId": "T2", "bookingStatus": "BOOKED",
             "bookingDate": {"date": "2026-11-06"},
             "quantity": {"value": "10"}, "instrument": {"isin": "DE0001"},
             "transactionValue": {"value": "50.00", "unit": "EUR"},
             "transactionType": "TRANSFER_IN"},
            {"transactionId": "T3", "bookingStatus": "NOTBOOKED",
             "quantity": {"value": "1"}, "transactionType": "SELL"},
            {"bookingStatus": "BOOKED", "bookingDate": {"date": "2026-11-07"}}
        ]});
        let r = super::parse_security_transactions(&j, "depot:D1");
        assert_eq!(r.len(), 2, "NOTBOOKED and empty rows are skipped");
        assert_eq!(r[0].account_ref, "depot:D1");
        assert_eq!(r[0].external_id, "T1");
        let t = &r[0].transaction;
        assert_eq!(t.direction, SecurityDirection::Buy);
        assert_eq!(
            (t.quantity, t.price_cents, t.value_cents),
            (2.5, 16_050, 40_125)
        );
        assert_eq!(
            (t.currency.as_str(), t.isin.as_str(), t.wkn.as_str()),
            ("USD", "US0378331005", "865985")
        );
        assert_eq!(
            (t.booking_date.as_str(), t.settlement_date.as_str()),
            ("2026-11-05", "2026-11-07")
        );
        assert_eq!(t.fx_rate, Some(1.1752));
        assert_eq!(r[1].transaction.direction, SecurityDirection::Other);
        assert_eq!(r[1].transaction.booking_text, "TRANSFER_IN");
    }

    #[test]
    fn paging_continues_without_matches_only_on_full_page() {
        let next = |first: usize, got: usize, matches: Option<u64>| {
            let page = serde_json::json!({
                "values": vec![serde_json::json!({}); got],
                "paging": {"matches": matches},
            });
            let (values, next) = super::next_page(page, first, 500);
            assert_eq!(values.len(), got);
            next
        };
        assert_eq!(next(0, 500, Some(1200)), Some(500));
        assert_eq!(next(500, 500, Some(1200)), Some(1000));
        assert_eq!(next(0, 500, Some(500)), None);
        assert_eq!(next(0, 500, None), Some(500));
        assert_eq!(next(0, 120, None), None);
        assert_eq!(next(500, 0, None), None);
    }

    #[test]
    fn paging_ends_on_a_body_that_is_not_an_object() {
        for page in [
            serde_json::json!([{"values": []}]),
            serde_json::json!("<html>Wartung</html>"),
            serde_json::json!(42),
            serde_json::json!(null),
            serde_json::json!({"values": "x"}),
        ] {
            let (values, next) = super::next_page(page, 0, 500);
            assert!(values.is_empty());
            assert_eq!(next, None);
        }
    }

    #[test]
    fn postbox_path_pages_by_offset() {
        assert_eq!(
            super::postbox_path(super::POSTBOX_V2, 100),
            "/api/messages/clients/user/v2/documents?paging-first=100&paging-count=50"
        );
    }

    #[test]
    fn maps_sepa_references_of_a_direct_debit() {
        let j: serde_json::Value = serde_json::from_str(
            r#"{"reference":"R1","bookingDate":"2026-01-05","amount":{"value":"-9.99","unit":"EUR"},
            "creditor":{"holderName":"Stadtwerke"},
            "endToEndReference":"NOTPROVIDED","directDebitMandateId":" M-123 ",
            "directDebitCreditorId":"DE98ZZZ09999999999","remittanceInfo":"Strom"}"#,
        )
        .unwrap();
        let t = super::map_transaction(&j, "acc");
        assert_eq!(t.end_to_end_id, "");
        assert_eq!(t.mandate_id, "M-123");
        assert_eq!(t.creditor_id, "DE98ZZZ09999999999");
    }

    #[test]
    fn parses_depot_positions() {
        let j: serde_json::Value = serde_json::from_str(
            r#"{"values":[
          {"positionId":"1","wkn":"A0RPWH","quantity":{"value":"12.5","unit":"XXX"},
           "currentPrice":{"price":{"value":"61.34","unit":"EUR"}},
           "purchasePrice":{"value":"55.10","unit":"EUR"},
           "currentValue":{"value":"766.75","unit":"EUR"},
           "instrument":{"name":"iShares Physical Gold","isin":"IE00B4ND3602"}}],
          "aggregated":{"currentValue":{"value":"766.75"}}}"#,
        )
        .unwrap();
        let h = super::parse_positions(&j);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].wkn, "A0RPWH");
        assert_eq!(h[0].isin, "IE00B4ND3602");
        assert_eq!(h[0].name, "iShares Physical Gold");
        assert_eq!(h[0].quantity, 12.5);
        assert_eq!(h[0].current_price_cents, 6134);
        assert_eq!(h[0].purchase_price_cents, 5510);
        assert_eq!(h[0].value_cents, 76675);
    }

    #[test]
    fn rounds_depot_values_with_extra_decimals() {
        // Issue #339: a fractional savings-plan position (4-decimal value)
        // used to be read as 0, and with it the aggregated depot total.
        let j: serde_json::Value = serde_json::from_str(
            r#"{"values":[
          {"wkn":"A0RPWH","quantity":{"value":"3.2871","unit":"XXX"},
           "currentPrice":{"price":{"value":"125.4562","unit":"EUR"}},
           "purchasePrice":{"value":"98.1234","unit":"EUR"},
           "currentValue":{"value":"412.3871","unit":"EUR"},
           "instrument":{"isin":"IE00B4L5Y983","name":"ETF"}},
          {"wkn":"716460","quantity":{"value":"10","unit":"XXX"},
           "currentPrice":{"price":{"value":"50.00","unit":"EUR"}},
           "currentValue":{"value":"500.00","unit":"EUR"},
           "instrument":{"isin":"DE0007164600","name":"SAP"}}],
          "aggregated":{"currentValue":{"value":"912.3871","unit":"EUR"}}}"#,
        )
        .unwrap();
        let h = super::parse_positions(&j);
        assert_eq!(h[0].value_cents, 41239);
        assert_eq!(h[0].current_price_cents, 12546);
        assert_eq!(h[0].purchase_price_cents, 9812);
        let eur = |c: i64| Some((c, "EUR".to_string()));
        assert_eq!(super::depot_value(&j), eur(91239));
        // No usable aggregate: sum of the positions.
        let mut j = j;
        j["aggregated"] = serde_json::Value::Null;
        assert_eq!(super::depot_value(&j), eur(91239));
        // An unreadable position value makes the sum unknown, not too low.
        let mut bad = j.clone();
        bad["values"][1]["currentValue"]["value"] = "n/a".into();
        assert_eq!(super::depot_value(&bad), None);
        // Mixed currencies are not summed.
        let mut mixed = j.clone();
        mixed["values"][1]["currentValue"]["unit"] = "USD".into();
        assert_eq!(super::depot_value(&mixed), None);
        // Failed request (no body) vs. an empty depot.
        assert_eq!(super::depot_value(&serde_json::Value::Null), None);
        assert_eq!(
            super::depot_value(&serde_json::json!({"values": []})),
            eur(0)
        );
        // The aggregate's currency wins.
        let usd =
            serde_json::json!({"aggregated":{"currentValue":{"value":"10.005","unit":"USD"}}});
        assert_eq!(super::depot_value(&usd), Some((1001, "USD".to_string())));
    }

    #[test]
    fn strips_remittance_line_numbers() {
        assert_eq!(
            super::strip_line_numbers("01Miete Januar                     02Wohnung 3"),
            "Miete Januar Wohnung 3"
        );
        assert_eq!(super::strip_line_numbers("Kartenzahlung"), "Kartenzahlung");
        // full 35-character lines carry no padding before the next number
        assert_eq!(
            super::strip_line_numbers(
                "01easybell.de Kundennummer 4077068 Re02chnungsnummer R2026003619640 03End-to-End-Ref.: 04R2026003619640 05CORE / Mandatsref.: 06MND-2841562-1 07Gläubiger-ID: 08DE74ZZZ00000150248"
            ),
            "easybell.de Kundennummer 4077068 Rechnungsnummer R2026003619640 End-to-End-Ref.: R2026003619640 CORE / Mandatsref.: MND-2841562-1 Gläubiger-ID: DE74ZZZ00000150248"
        );
    }

    #[test]
    fn maps_not_booked_transaction_without_reference() {
        let j: serde_json::Value = serde_json::from_str(
            r#"{"bookingDate":null,"valutaDate":"2026-11-12",
                "amount":{"value":"-12.50","unit":"EUR"},
                "creditor":{"holderName":"REWE"},
                "remittanceInfo":"01Kartenzahlung",
                "transactionType":{"key":"CARD","text":"Kartenumsatz"}}"#,
        )
        .unwrap();
        let t = super::map_transaction(&j, "acc1");
        assert_eq!(t.amount_cents, -1250);
        assert_eq!(t.counterparty, "REWE");
        assert_eq!(t.booking_date, "");
        assert_eq!(t.value_date, "2026-11-12");
        assert!(t.external_id.is_empty());
    }

    /// A Visa debit card payment as comdirect sends it (#1135): no creditor
    /// name, the merchant first in 35-character remittance lines.
    fn card_payment(creditor: &str, lines: &[&str]) -> serde_json::Value {
        let info: String = lines
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{:02}{l:<35}", i + 1))
            .collect();
        serde_json::json!({
            "reference": "R1", "bookingDate": "2026-11-14", "valutaDate": "2026-11-14",
            "amount": {"value": "-23.40", "unit": "EUR"},
            "creditor": {"holderName": creditor},
            "remittanceInfo": info.trim_end(),
            "transactionType": {"key": "DIRECT_DEBIT", "text": "Lastschrift / Belastung"}
        })
    }

    #[test]
    fn visa_debit_payment_gets_its_merchant_as_counterparty() {
        let lines = [
            "Beispielladen GmbH, Musterstadt DE",
            "Kartenzahlung am 14.11.2026",
            "comdirect Visa-Debitkarte 12:34:56",
        ];
        let mut ids = crate::connectors::ContentIds::default();
        let t = super::booked_transaction(&card_payment("", &lines), "acc1", &mut ids);
        assert_eq!(t.counterparty, "Beispielladen GmbH");
        assert_eq!(t.external_id, "R1");
        // the purpose stays as the bank sent it
        assert_eq!(
            t.purpose,
            "Beispielladen GmbH, Musterstadt DE Kartenzahlung am 14.11.2026 comdirect Visa-Debitkarte 12:34:56"
        );
        // a name from the bank is kept
        let named =
            super::booked_transaction(&card_payment("Muster Markt", &lines), "acc1", &mut ids);
        assert_eq!(named.counterparty, "Muster Markt");
    }

    /// comdirect names the payee of a direct debit and of a cash withdrawal in
    /// `remitter`, without any `creditor`; a transfer has a `creditor`.
    #[test]
    fn direct_debit_gets_its_payee_from_the_remitter() {
        let entry = |amount: &str, parties: serde_json::Value| {
            let mut t = serde_json::json!({
                "reference": "R1", "bookingDate": "2026-11-14", "valutaDate": "2026-11-14",
                "amount": {"value": amount, "unit": "EUR"},
                "directDebitCreditorId": "DE98ZZZ09999999999", "directDebitMandateId": "M-123",
                "remittanceInfo": "01Abschlag Strom",
                "transactionType": {"key": "DIRECT_DEBIT", "text": "Direct Debit"}
            });
            t.as_object_mut()
                .unwrap()
                .extend(parties.as_object().unwrap().clone());
            t
        };
        let party = |t: &serde_json::Value| {
            let mut ids = crate::connectors::ContentIds::default();
            super::booked_transaction(t, "acc1", &mut ids).counterparty
        };
        let remitter = serde_json::json!({"remitter": {"holderName": "Stadtwerke  Musterstadt "}});
        assert_eq!(party(&entry("-49.00", remitter)), "Stadtwerke Musterstadt");
        // a transfer: the creditor is the payee
        let both = serde_json::json!({
            "creditor": {"holderName": "Vermieter"}, "remitter": {"holderName": "Max Muster"}
        });
        assert_eq!(party(&entry("-49.00", both)), "Vermieter");
        assert_eq!(party(&entry("-49.00", serde_json::json!({}))), "");

        // without the bank's reference the id stays the one stored before
        let mut no_ref = entry(
            "-49.00",
            serde_json::json!({"remitter": {"holderName": "Stadtwerke"}}),
        );
        no_ref["reference"] = serde_json::Value::Null;
        let before =
            crate::connectors::ContentIds::default().next(&super::map_transaction(&no_ref, "acc1"));
        let mut ids = crate::connectors::ContentIds::default();
        let booked = super::booked_transaction(&no_ref, "acc1", &mut ids);
        assert_eq!(
            (booked.external_id, booked.counterparty),
            (before, "Stadtwerke".into())
        );
        let mut ids = crate::connectors::ContentIds::default();
        let hold = super::hold_transaction(&no_ref, "acc1", &mut ids);
        assert_eq!(hold.counterparty, "Stadtwerke");
    }

    #[test]
    fn card_merchant_does_not_change_content_ids() {
        // ids without the bank's reference come from the content, which includes
        // the counterparty: they must stay the ones stored before #1135
        let lines = [
            "Beispielladen GmbH, Musterstadt DE",
            "comdirect Visa-Debitkarte 12:34:56",
        ];
        let mut no_ref = card_payment("", &lines);
        no_ref["reference"] = serde_json::Value::Null;
        let before = |t: &serde_json::Value| {
            let mut ids = crate::connectors::ContentIds::default();
            ids.next(&super::map_transaction(t, "acc1"))
        };
        let booked = super::booked_transaction(
            &no_ref,
            "acc1",
            &mut crate::connectors::ContentIds::default(),
        );
        assert_eq!(booked.counterparty, "Beispielladen GmbH");
        assert_eq!(booked.external_id, before(&no_ref));
        // a hold: the date it gets is part of its id, the merchant is not
        no_ref["bookingDate"] = serde_json::Value::Null;
        let hold = super::hold_transaction(
            &no_ref,
            "acc1",
            &mut crate::connectors::ContentIds::default(),
        );
        assert_eq!(hold.counterparty, "Beispielladen GmbH");
        let mut unnamed = super::map_transaction(&no_ref, "acc1");
        unnamed.booking_date = "2026-11-14".into();
        unnamed.booking_text = "Lastschrift / Belastung".into();
        let id = crate::connectors::ContentIds::default().next(&unnamed);
        assert_eq!(hold.external_id, format!("{}{id}", super::HOLD_PREFIX));
    }

    #[test]
    fn visa_debit_merchant_only_for_card_payments() {
        use super::visa_debit_merchant as merchant;
        assert_eq!(
            merchant("PAYPAL *SHOP, 4029357733 DE ... comdirect Visa-Debitkarte 08:15:00")
                .as_deref(),
            Some("PAYPAL *SHOP")
        );
        // no card payment, no comma, or nothing readable before the comma
        assert_eq!(merchant("Miete Januar, Wohnung 3"), None);
        assert_eq!(
            merchant("Beispielladen comdirect Visa-Debitkarte 12:34:56"),
            None
        );
        assert_eq!(
            merchant("1234, Musterstadt comdirect Visa-Debitkarte"),
            None
        );
        assert_eq!(merchant(", Musterstadt comdirect Visa-Debitkarte"), None);
        // the only comma comes after the card note: no merchant from that part
        assert_eq!(
            merchant("Beispielladen Musterstadt comdirect Visa-Debitkarte 12:34:56, Ref 1"),
            None
        );
    }

    #[test]
    fn a_postbox_title_with_a_reporting_date_dates_the_document() {
        let entry = |name: &str| serde_json::json!({"documentId": "D1", "name": name, "dateCreation": "2026-12-07T10:15:00+01:00"});
        let report = crate::connectors::comdirect::postbox_stub(&entry(
            "Finanzreport Nr. 11 per 01.12.2026",
        ))
        .unwrap();
        assert_eq!(report.date, "2026-12-01");
        assert_eq!(
            report.file_name,
            "2026-12-01_Finanzreport_Nr._11_per_01.12.2026.pdf"
        );
        // a report for the year's end delivered in January keeps its year
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry(
                "Finanzreport Nr. 12 per 31.12.2025"
            ))
            .unwrap()
            .date,
            "2025-12-31"
        );
        // no or no valid date in the title: the day of delivery
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Information zu Ihrem Konto"))
                .unwrap()
                .date,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Abrechnung per 31.02.2026"))
                .unwrap()
                .date,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Super 01.01.2020"))
                .unwrap()
                .date,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Ausweis Super 01.01.2020"))
                .unwrap()
                .date,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Abrechnung per 01.12.20260"))
                .unwrap()
                .date,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Abrechnung (per 30.11.2026)"))
                .unwrap()
                .date,
            "2026-11-30"
        );
        // the day it came stays known: it decides whether it arrives unread (Codex 21.12.2026)
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Abrechnung (per 30.11.2026)"))
                .unwrap()
                .delivered,
            "2026-12-07"
        );
        assert_eq!(
            crate::connectors::comdirect::postbox_stub(&entry("Kapital per Ende"))
                .unwrap()
                .date,
            "2026-12-07"
        );
    }
}
