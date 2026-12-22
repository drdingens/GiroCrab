//! Sparkasse e-Postfach fallback for FinTS logins (#2633).
//!
//! Many Sparkassen do not offer PDF statements over FinTS (`HKEKA`/`HKEKP`
//! absent in BPD/UPD or rejected with 9370 or `"Unerlaubter Wert für das
//! Auszugsformat"`); statements and mailbox notices live only in the
//! online-banking e-Postfach. When a FinTS statement fetch finds that the bank
//! offers none over FinTS and its BLZ is in [`portals::PORTALS`],
//! [`fetch_with_portal`] runs directly against the bank's portal using the same
//! FinTS login name and PIN:
//!
//! 1. `GET /de/home/onlinebanking/e_postfach.html` serves a two-step (or
//!    one-step) login form (`Anmeldename` → `Weiter`, `PIN` → `Anmelden`).
//! 2. Checking "Dieses Gerät speichern und künftig schneller anmelden" routes
//!    a first login through `DEVICE_REGISTRATION` → `SCA_LEGITIMATION`: one
//!    pushTAN approval (via [`FetchPrompt`], ADR 0002) sets a long-lived
//!    `DeviceID` cookie and `IF_SPKDE*` trust cookies (~1 year). Subsequent
//!    logins go straight to `NBF_POSTBOX_INBOX` without a TAN.
//! 3. `Posteingang.html` lists mailbox rows (`postbox-message-row`) with
//!    document links and checkboxes. Selecting unseen rows for the requested
//!    account(s) and posting the positively-identified `Herunterladen` button
//!    enters `NBF_POSTBOX_MULTIDOWNLOAD` (`Senden` → `Speichern` → ZIP/PDF).
//!
//! Safety invariants:
//! - Only hosts listed in [`portals::PORTALS`] are contacted, with strict
//!   `url::Url` same-origin checks on every redirect and form action.
//! - Every form submission positively identifies its submit button by label
//!   (or numeric/arrow pager value inside the bounded `pagerbuttons` block).
//!   There is never a fallback to the last submit button, because the inbox
//!   form also contains a destructive "Löschen" action.
//! - Quiet background syncs (`ctx.prompt.is_none()`) never submit
//!   `DEVICE_REGISTRATION` or trigger a pushTAN.
//! - Only trust cookies (`DeviceID`, `IF_SPKDE*`) and downloaded row ids are
//!   persisted (inside `FinTsState.postfach`), never session cookies. The
//!   filter is by cookie *name* (a heuristic), not by cookie type.
//! - Documents obey the same account filter whether they come from a matched
//!   row or from an unmatched file (bundles, name-resolved PDFs): they are
//!   stored only for wanted, non-skipped accounts.
//!
//! Security notes:
//! - The persisted `DeviceID` cookie together with the PIN replaces the
//!   pushTAN approval for later mailbox logins. It is stored encrypted in the
//!   vault (`SecretJson`), like the other connection secrets.
//! - Every interactive login ticks "Gerät speichern", so it registers a new
//!   trusted device in the customer's online banking (visible in the bank's
//!   device list). Quiet background syncs never do this.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use icu_normalizer::ComposingNormalizerBorrowed;
use regex::Regex;
use reqwest::cookie::CookieStore;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroize;

use super::html::{self, FORM, INPUT, LINK};
use super::{
    Challenge, ChallengeKind, ConnectContext, MAX_DOC_BYTES, Phase, PromptAnswer, broker_documents,
    client_builder, read_body_limited, read_text_limited,
};
use crate::{
    documents::{RemoteDocument, account_document_type},
    error::{CoreError, CoreResult},
    i18n::{tr, trf},
    iban::normalize_iban,
    secret::SecretJson,
};

mod portals;
#[cfg(test)]
mod tests;

/// Direct unit tests of [`forget_missing`]; the delete-driven end-to-end proof lives in
/// `tests.rs` over the pre-fix interface (`Vault::delete_document`).
#[cfg(test)]
mod forget_direct;

pub(crate) use portals::portal_for_blz;

const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
    AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

const ENTRY: &str = "/de/home/onlinebanking/e_postfach.html";
const INBOX: &str = "/de/home/onlinebanking/e_postfach/Posteingang.html";
/// Process-abort link on parked workflow pages.
const ABORT: &str = "/de/home/onlinebanking/finanzuebersicht.html?n=true&stref=close";
const SCA_STATUS_PATH: &str = "/if/restapi/process";

const MAX_REDIRECTS: usize = 10;
const MAX_LOGIN_STEPS: usize = 5;
const MAX_PAGES: usize = 10;
const MAX_KNOWN_DOCS: usize = 2000;
const MAX_ZIP_ENTRIES: usize = 500;
const MAX_ZIP_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const SCA_TIMEOUT: Duration = Duration::from_secs(180);

// ------------------------------------------------------------------ state

/// Persisted e-Postfach state stored inside `FinTsState.postfach`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PostfachState {
    /// Trust cookies only (`DeviceID`, `IF_SPKDE*`) — never session cookies.
    #[serde(default)]
    pub(crate) cookies: Vec<(String, String)>,
    /// Stable mailbox row ids (`"<title>|<YYYY-MM-DD>"`) already fetched.
    #[serde(default)]
    pub(crate) documents: Vec<String>,
}

impl Drop for PostfachState {
    fn drop(&mut self) {
        for (name, value) in &mut self.cookies {
            name.zeroize();
            value.zeroize();
        }
    }
}

impl fmt::Debug for PostfachState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostfachState")
            .field("cookies", &self.cookies.len())
            .field("documents", &self.documents.len())
            .finish()
    }
}

impl PostfachState {
    pub(crate) fn has_trust_cookie(&self) -> bool {
        self.cookies
            .iter()
            .any(|(n, v)| n == "DeviceID" && !v.is_empty())
    }

    fn contains_doc(&self, id: &str) -> bool {
        self.documents.iter().any(|d| d == id)
    }

    fn insert_doc(&mut self, id: String) {
        if self.contains_doc(&id) {
            return;
        }
        self.documents.push(id);
        if self.documents.len() > MAX_KNOWN_DOCS {
            let excess = self.documents.len() - MAX_KNOWN_DOCS;
            self.documents.drain(0..excess);
        }
    }

    fn clear_cookies(&mut self) {
        for (name, value) in &mut self.cookies {
            name.zeroize();
            value.zeroize();
        }
        self.cookies.clear();
    }

    fn set_trust_cookies(&mut self, cookies: Vec<(String, String)>) {
        let trust = filter_trust_cookies(cookies);
        if !trust.is_empty() {
            self.clear_cookies();
            self.cookies = trust;
        }
    }
}

/// `source_url` prefix of a stored e-Postfach document (`content_source_url`).
pub(crate) const SOURCE_PREFIX: &str = "broker:spk-postfach:";

/// Title and date of a remembered mailbox row id (`"<title>|<date>"`, `#<n>` after the date).
fn row_title_date(id: &str) -> Option<(&str, &str)> {
    let (title, date) = id.rsplit_once('|')?;
    Some((title, date.split('#').next().unwrap_or(date)))
}

/// `state` of a FinTS login without the remembered mailbox rows whose document is no longer in
/// the vault (the user deleted it): the list must match the vault, or a deleted statement is
/// never fetched again. A stored document belongs to a row of the same date whose title it
/// carries; a bundle row's files are titled after the file, which contains the row's title (as
/// when they were matched). `None` when nothing had to go. Cookies and other keys stay.
pub(crate) fn forget_missing(
    db: &rusqlite::Connection,
    connection_id: i64,
    state: &SecretJson,
) -> CoreResult<Option<SecretJson>> {
    state.with_value(|v| {
        let Some(known) = v
            .get_mut("postfach")
            .and_then(|p| p.get_mut("documents"))
            .and_then(serde_json::Value::as_array_mut)
            .filter(|known| !known.is_empty())
        else {
            return Ok(None);
        };
        // date -> (title, normalised title) of the stored documents of this login
        let mut stored: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut st = db.prepare(
            "SELECT title, doc_date FROM booking_documents INDEXED BY booking_documents_info
              WHERE source_url >= ?1 AND source_url < ?2
                AND (account_id IS NULL
                     OR account_id IN (SELECT id FROM accounts WHERE connection_id = ?3))",
        )?;
        // `;` follows `:`: the range is every source_url with the prefix
        let upper = format!("{}{}", &SOURCE_PREFIX[..SOURCE_PREFIX.len() - 1], ';');
        for row in st.query_map(
            rusqlite::params![SOURCE_PREFIX, upper, connection_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )? {
            let (title, date) = row?;
            let norm = norm_key(&title);
            stored.entry(date).or_default().push((title, norm));
        }
        let before = known.len();
        known.retain(|id| {
            let Some((title, date)) = id.as_str().and_then(row_title_date) else {
                return true;
            };
            let norm = norm_key(title);
            stored.get(date).is_some_and(|docs| {
                docs.iter()
                    .any(|(t, n)| t == title || (norm.len() >= 12 && n.contains(&norm)))
            })
        });
        Ok(if known.len() != before {
            Some(SecretJson::encode(v)?)
        } else {
            None
        })
    })
}

/// [`forget_missing`] for every FinTS login of a bank with an e-Postfach, stored: after a
/// document was deleted.
pub(crate) fn forget_missing_for_logins(db: &rusqlite::Connection) -> CoreResult<()> {
    let logins: Vec<(i64, String, SecretJson)> = db
        .prepare(
            "SELECT id, connector, state_json FROM bank_connections
              WHERE connector LIKE 'fints:%' AND deleted_ms IS NULL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (id, key, state) in logins {
        if crate::models::ConnectorKind::fints_blz(&key)
            .and_then(portal_for_blz)
            .is_none()
        {
            continue;
        }
        if let Some(pruned) = forget_missing(db, id, &state)? {
            crate::vault::connections::store_state(db, id, &pruned)?;
        }
    }
    Ok(())
}

/// Keeps only long-lived trust cookies (`DeviceID` and `IF_SPKDE*`), zeroizing
/// every dropped session cookie (`JSESSIONID`, `SESSION`, `TS*`, `IFCLONE`).
fn filter_trust_cookies(cookies: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut kept = Vec::new();
    for (mut name, mut value) in cookies {
        if !value.is_empty() && (name == "DeviceID" || name.starts_with("IF_SPKDE")) {
            kept.push((name, value));
        } else {
            name.zeroize();
            value.zeroize();
        }
    }
    kept
}

// ------------------------------------------------------------------ FinTS account mapping

/// FinTS account reference data used to map `"zu Konto <nr>"` rows directly
/// onto the login's existing FinTS accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LoginAccount {
    pub(crate) external_ref: String,
    pub(crate) iban: String,
    pub(crate) number: String,
}

impl LoginAccount {
    pub(crate) fn new(external_ref: String, iban: &str, account_number: &str) -> Self {
        Self {
            external_ref,
            iban: normalize_iban(iban),
            number: strip_leading_zeros(account_number),
        }
    }

    /// Resolves a mailbox account number (digits without leading zeros, or a
    /// normalized masked card number like `"1234********5678"`) to an existing
    /// FinTS account's `external_ref`. When `accounts` is non-empty, numbers
    /// that belong to no account of this login return `None` (so `store_fetch`
    /// never falls back to an unrelated account).
    fn resolve(accounts: &[Self], blz: &str, raw_number: &str) -> Option<String> {
        let trimmed = raw_number.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.contains('*') {
            let mut hits = accounts
                .iter()
                .filter(|a| matches_masked_card(&a.number, trimmed));
            return match (hits.next(), hits.next()) {
                (Some(only), None) => Some(only.external_ref.clone()),
                _ => None,
            };
        }
        let number = strip_leading_zeros(trimmed);
        if number.is_empty() {
            return None;
        }
        if accounts.is_empty() {
            return german_iban(blz, &number);
        }
        let mut hits = accounts.iter().filter(|a| {
            (!a.number.is_empty() && a.number == number)
                || (a.iban.len() == 22
                    && a.iban
                        .get(12..)
                        .is_some_and(|tail| strip_leading_zeros(tail) == number))
        });
        match (hits.next(), hits.next()) {
            (Some(only), None) => Some(only.external_ref.clone()),
            _ => None,
        }
    }
}

/// Extracts a partially masked credit-card number (e.g. `"1234********5678"`,
/// `"1234 **** **** 5678"`, `"1234XXXXXXXX5678"`, `"1234________5678"`) and
/// normalizes mask characters to `'*'` without spaces (length 12..=19).
fn masked_card_number(text: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[^0-9A-Za-z])(\d{4,6}(?:\s?[*Xx_]){4,10}\s?\d{4})(?:$|[^0-9A-Za-z])")
            .expect("valid regex")
    });
    for cap in RE.captures_iter(text) {
        let norm: String = cap[1]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .map(|c| {
                if matches!(c, '*' | 'X' | 'x' | '_') {
                    '*'
                } else {
                    c
                }
            })
            .collect();
        if (12..=19).contains(&norm.len()) {
            return Some(norm);
        }
    }
    None
}

/// Checks whether a FinTS card/account number (full digits or also masked)
/// matches a normalized masked card number (`"1234********5678"`) of identical
/// length with at least 4 matching digits.
fn matches_masked_card(account_number: &str, masked: &str) -> bool {
    let acc: String = account_number
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect();
    if acc.len() != masked.len() || !(12..=19).contains(&acc.len()) {
        return false;
    }
    let mut matched_digits = 0usize;
    for (a, m) in acc.bytes().zip(masked.bytes()) {
        if m == b'*' {
            continue;
        }
        if a == m && a.is_ascii_digit() {
            matched_digits += 1;
        } else if !matches!(a, b'*' | b'X' | b'x') {
            return false;
        }
    }
    matched_digits >= 4
}

fn strip_leading_zeros(s: &str) -> String {
    let trimmed = s.trim().trim_start_matches('0');
    if trimmed.is_empty() && s.trim().bytes().any(|b| b == b'0') {
        "0".into()
    } else {
        trimmed.into()
    }
}

/// German IBAN from an 8-digit BLZ and 1..=10-digit account number (ISO 7064).
fn german_iban(blz: &str, number: &str) -> Option<String> {
    let number = number.trim();
    if blz.len() != 8
        || number.is_empty()
        || number.len() > 10
        || !blz.bytes().all(|b| b.is_ascii_digit())
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let padded = format!("{number:0>10}");
    let digits = format!("{blz}{padded}131400");
    let rem = crate::iban::mod97(digits.chars());
    Some(format!("DE{:02}{blz}{padded}", 98 - rem))
}

// ------------------------------------------------------------------ public fallback entry point

/// Outcome of a Sparkasse e-Postfach fallback fetch.
#[derive(Debug, Default)]
pub(crate) struct PostfachFetchResult {
    pub(crate) documents: Vec<RemoteDocument>,
    pub(crate) incomplete: bool,
    pub(crate) warnings: Vec<String>,
    pub(crate) hints: Vec<String>,
    pub(crate) fetched: bool,
    pub(crate) approval_skipped: bool,
}

/// Fetches statements/documents from the Sparkasse myif e-Postfach for the
/// FinTS accounts listed in `wanted_refs` (each an `external_ref` of `accounts`)
/// over an abstract [`Portal`] (`HttpPortal` in production, mock in unit tests).
/// `default_account` is the login's sole Girokonto (if unambiguous, mirroring
/// `comdirect_postbox` / `norisbank_postbox`) and receives general mailbox
/// documents that name no account; `None` leaves them unassigned.
///
/// Updates `state` immediately after login (so trust cookies survive a later
/// download error) and after each downloaded page.
pub(crate) async fn fetch_with_portal(
    ctx: &ConnectContext,
    blz: &str,
    portal: &dyn Portal,
    accounts: &[LoginAccount],
    wanted_refs: &[&str],
    default_account: Option<&str>,
    state: &mut Option<PostfachState>,
) -> CoreResult<PostfachFetchResult> {
    check_cancelled(ctx)?;
    if ctx.login_name.trim().is_empty() || ctx.secret.is_empty() {
        return Err(CoreError::Authentication {
            message: tr("Anmeldename und PIN werden benötigt.").into(),
        });
    }

    // In a quiet (background) sync without trust cookies, skip without creating
    // empty postfach state or contacting the portal (which would push a TAN).
    if ctx.prompt.is_none() && !state.as_ref().is_some_and(PostfachState::has_trust_cookie) {
        crate::depot_debug::log("sparkasse postfach: quiet sync skipped (no trust cookie)");
        return Ok(PostfachFetchResult {
            approval_skipped: true,
            hints: vec![
                tr("Für das Sparkassen-Postfach ist eine pushTAN-Freigabe erforderlich – bitte Kontoauszüge manuell abrufen.")
                    .into(),
            ],
            ..Default::default()
        });
    }

    let had_state = state.is_some();
    let saved_docs = state
        .as_ref()
        .map(|s| s.documents.clone())
        .unwrap_or_default();
    let mut working = state.clone().unwrap_or_default();
    portal.seed_cookies(&working.cookies);
    let mut runner = Runner {
        blz,
        portal,
        accounts,
        wanted_refs: wanted_refs.iter().copied().collect(),
        default_account,
        state: &mut working,
        logout_page: None,
    };

    let outcome = runner.run(ctx).await;
    // Best-effort logout so the portal session does not stay open for 30 min.
    runner.logout().await;
    drop(runner);

    match &outcome {
        Ok(_) => {
            if had_state || !working.cookies.is_empty() || !working.documents.is_empty() {
                *state = Some(working);
            }
        }
        Err(_) => {
            // Roll back document ids on failure (their PDFs were not stored),
            // while keeping fresh or cleared trust cookies so pushTAN approvals
            // are not lost and expired cookies do not repeat.
            working.documents = saved_docs;
            if had_state || !working.cookies.is_empty() || !working.documents.is_empty() {
                *state = Some(working);
            }
        }
    }
    outcome
}

fn check_cancelled(ctx: &ConnectContext) -> CoreResult<()> {
    if ctx.cancelled.is_set() {
        Err(CoreError::SessionClosed)
    } else {
        Ok(())
    }
}

struct Runner<'a> {
    blz: &'a str,
    portal: &'a dyn Portal,
    accounts: &'a [LoginAccount],
    wanted_refs: HashSet<&'a str>,
    /// Login's sole Girokonto (if unambiguous); general mailbox documents without
    /// "zu Konto …" land here, otherwise unassigned (`""`).
    default_account: Option<&'a str>,
    state: &'a mut PostfachState,
    logout_page: Option<String>,
}

enum LoginOutcome {
    Inbox(Page),
    /// Quiet sync needed pushTAN (stale cookie cleared) or user clicked skip.
    Skipped {
        interactive: bool,
    },
}

enum Reopen {
    Page(Page),
    EndOfPages,
    Interrupted(String),
}

enum RowAccount {
    Assigned(String),
    General,
    UnresolvedNamed,
}

impl<'a> Runner<'a> {
    async fn run(&mut self, ctx: &ConnectContext) -> CoreResult<PostfachFetchResult> {
        let inbox_page = match self.login(ctx).await? {
            LoginOutcome::Inbox(p) => p,
            LoginOutcome::Skipped { interactive } => {
                let hint = if interactive {
                    tr("Die Freigabe für das Sparkassen-Postfach wurde übersprungen.")
                } else {
                    tr(
                        "Für das Sparkassen-Postfach ist eine pushTAN-Freigabe erforderlich – bitte Kontoauszüge manuell abrufen.",
                    )
                };
                return Ok(PostfachFetchResult {
                    approval_skipped: true,
                    hints: vec![hint.into()],
                    ..Default::default()
                });
            }
        };
        // Persist trust cookies immediately after login so a failed download
        // never loses the fresh DeviceID approval.
        self.state.set_trust_cookies(self.portal.cookies());
        self.logout_page = Some(inbox_page.body.clone());
        self.fetch_inbox(ctx, inbox_page).await
    }

    async fn logout(&self) {
        let Some(body) = self.logout_page.as_deref() else {
            return;
        };
        if let Some((action, fields)) = logout_form_fields(body) {
            let _ = self.portal.post(&action, &fields).await;
        }
    }

    async fn followed(&self, ctx: &ConnectContext, mut page: Page) -> CoreResult<Page> {
        for _ in 0..MAX_REDIRECTS {
            let Some(loc) = page.location else {
                return Ok(page);
            };
            check_cancelled(ctx)?;
            page = self.portal.get(&loc).await?;
        }
        Err(CoreError::protocol(tr(
            "Zu viele Weiterleitungen der Bank.",
        )))
    }

    /// Logs in (2-step or 1-step) and resolves `DEVICE_REGISTRATION` /
    /// `SCA_LEGITIMATION` if needed.
    async fn login(&mut self, ctx: &ConnectContext) -> CoreResult<LoginOutcome> {
        check_cancelled(ctx)?;
        let mut page = self.followed(ctx, self.portal.get(ENTRY).await?).await?;

        // Already authenticated in this session?
        if page.is_inbox() {
            return Ok(LoginOutcome::Inbox(page));
        }
        if page.is_authenticated() && login_form(&page.body).is_none() {
            self.followed(ctx, self.portal.get(ABORT).await?).await?;
            page = self.followed(ctx, self.portal.get(ENTRY).await?).await?;
            if page.is_inbox() {
                return Ok(LoginOutcome::Inbox(page));
            }
        }

        let mut form = login_form(&page.body)
            .ok_or_else(|| CoreError::protocol(tr("Login-Formular der Bank nicht gefunden")))?;
        // In interactive mode, always tick "Gerät speichern" when the bank
        // offers the checkbox (so an expired trust cookie gets renewed).
        let ask_device_trust = ctx.prompt.is_some();

        // 1-step Sparkasse portal: both login name and password on one form.
        if form.kind == FormKind::Pin {
            form.set_login_name(ctx.login_name.trim());
            form.set_pin(ctx.secret.expose());
            if ask_device_trust {
                form.check_save_device();
            } else {
                form.uncheck_save_device();
            }
            form.click_named_submit(&["Anmelden", "Weiter"])?;
            check_cancelled(ctx)?;
            let next = self
                .followed(ctx, self.portal.post(&form.action, &form.fields).await?)
                .await?;
            return self.after_login(ctx, next).await;
        }

        // Standard 2-step login: step 1 = login name -> "Weiter".
        form.set_login_name(ctx.login_name.trim());
        form.click_named_submit(&["Weiter", "Anmelden"])?;
        check_cancelled(ctx)?;
        let step2 = self
            .followed(ctx, self.portal.post(&form.action, &form.fields).await?)
            .await?;

        let mut pin_form = login_form(&step2.body)
            .filter(|f| f.kind == FormKind::Pin)
            .ok_or_else(|| {
                if let Some(msg) = step2.error_text() {
                    CoreError::Authentication { message: msg }
                } else {
                    CoreError::protocol(tr("PIN-Schritt des Logins nicht gefunden"))
                }
            })?;
        pin_form.set_pin(ctx.secret.expose());
        if ask_device_trust {
            pin_form.check_save_device();
        } else {
            pin_form.uncheck_save_device();
        }
        pin_form.click_named_submit(&["Anmelden", "Weiter"])?;
        check_cancelled(ctx)?;
        let after = self
            .followed(
                ctx,
                self.portal.post(&pin_form.action, &pin_form.fields).await?,
            )
            .await?;
        self.after_login(ctx, after).await
    }

    async fn after_login(
        &mut self,
        ctx: &ConnectContext,
        mut page: Page,
    ) -> CoreResult<LoginOutcome> {
        let mut pre_sca_sent = false;
        for _ in 0..MAX_LOGIN_STEPS {
            check_cancelled(ctx)?;
            crate::depot_debug::log(&format!(
                "sparkasse postfach: after_login wfid={}",
                page.wfid()
            ));
            match page.wfid() {
                "NBF_POSTBOX_INBOX" => return Ok(LoginOutcome::Inbox(page)),
                "DEVICE_REGISTRATION" | "SCA_LEGITIMATION" => {
                    let Some(prompt) = &ctx.prompt else {
                        // A stored trust cookie expired or the bank demanded SCA:
                        // wipe the stale cookie so later quiet syncs skip cleanly.
                        self.state.clear_cookies();
                        crate::depot_debug::log(
                            "sparkasse postfach: pushTAN needed in quiet sync, cleared stale trust cookie",
                        );
                        return Ok(LoginOutcome::Skipped { interactive: false });
                    };
                    let mut form = workflow_form(&page.body).ok_or_else(|| {
                        CoreError::protocol(tr("Legitimations-Formular nicht gefunden"))
                    })?;
                    // Both DEVICE_REGISTRATION and SCA_LEGITIMATION already carry an
                    // active decoupled pushTAN challenge when `pushTanDecoupledStatus`
                    // is present on the page: poll BEFORE submitting "Senden" so we
                    // never trigger a duplicate pushTAN notification.
                    if page.body.contains("pushTanDecoupledStatus")
                        || page.wfid() == "SCA_LEGITIMATION"
                    {
                        let sca_action = sp_ac_of(&form.action).ok_or_else(|| {
                            CoreError::protocol(tr("Legitimations-Formular nicht gefunden"))
                        })?;
                        let challenge = push_challenge();
                        let started = Instant::now();
                        loop {
                            check_cancelled(ctx)?;
                            if started.elapsed() > SCA_TIMEOUT {
                                return Err(CoreError::Authentication {
                                    message: tr("Die pushTAN-Freigabe ist abgelaufen.").into(),
                                });
                            }
                            match prompt.ask(Phase::Pending(challenge.clone())).await? {
                                PromptAnswer::Skip => {
                                    // The portal demanded SCA, so any stored trust cookie is
                                    // stale; clear it so later syncs do not re-trigger pushTAN.
                                    self.state.clear_cookies();
                                    return Ok(LoginOutcome::Skipped { interactive: true });
                                }
                                PromptAnswer::Poll | PromptAnswer::Code(_) => {}
                            }
                            check_cancelled(ctx)?;
                            match self.portal.sca_status(&sca_action).await? {
                                ScaStatus::Pending => continue,
                                ScaStatus::Approved => break,
                                ScaStatus::Rejected(code) => {
                                    return Err(CoreError::Authentication {
                                        message: trf(
                                            "Die pushTAN-Freigabe wurde abgelehnt oder abgebrochen ({0}).",
                                            &[&code],
                                        ),
                                    });
                                }
                                ScaStatus::ProtocolError => {
                                    return Err(CoreError::protocol(tr(
                                        "Sitzung abgelaufen – bitte den Zugang erneut abrufen.",
                                    )));
                                }
                            }
                        }
                        form.click_named_submit(&["Senden"])?;
                        check_cancelled(ctx)?;
                        page = self
                            .followed(ctx, self.portal.post(&form.action, &form.fields).await?)
                            .await?;
                        // Capture fresh DeviceID right after SCA confirmation.
                        self.state.set_trust_cookies(self.portal.cookies());
                        crate::depot_debug::log(&format!(
                            "sparkasse postfach: after SCA submit wfid={} has_trust={}",
                            page.wfid(),
                            self.state.has_trust_cookie()
                        ));
                        // After DEVICE_REGISTRATION approval the confirmation screen
                        // ("Gerät wurde gespeichert") still carries wfid=DEVICE_REGISTRATION
                        // without another `pushTanDecoupledStatus` challenge: open INBOX directly.
                        if !page.is_inbox() && !page.body.contains("pushTanDecoupledStatus") {
                            page = self.followed(ctx, self.portal.get(INBOX).await?).await?;
                        }
                    } else {
                        // Pre-SCA device registration screen: advance at most ONCE to avoid
                        // triggering repeated pushTANs if the portal omits the polling marker.
                        if pre_sca_sent {
                            return Err(CoreError::protocol(tr(
                                "Anmeldung konnte nicht abgeschlossen werden.",
                            )));
                        }
                        pre_sca_sent = true;
                        form.click_named_submit(&["Senden"])?;
                        page = self
                            .followed(ctx, self.portal.post(&form.action, &form.fields).await?)
                            .await?;
                    }
                }
                "POSTBOX_PROXY_SHOW_MESSAGES" => {
                    return Err(CoreError::Authentication {
                        message: page
                            .error_text()
                            .unwrap_or_else(|| tr("PIN wurde nicht akzeptiert.").into()),
                    });
                }
                other => {
                    let step = other.to_string();
                    if page.is_authenticated() {
                        self.followed(ctx, self.portal.get(ABORT).await?).await?;
                        page = self.followed(ctx, self.portal.get(INBOX).await?).await?;
                        if page.is_inbox() {
                            return Ok(LoginOutcome::Inbox(page));
                        }
                    }
                    return Err(CoreError::protocol(trf(
                        "Unbekannter Anmeldeschritt der Bank ({0}).",
                        &[&step],
                    )));
                }
            }
        }
        Err(CoreError::protocol(tr(
            "Anmeldung konnte nicht abgeschlossen werden.",
        )))
    }

    async fn fetch_inbox(
        &mut self,
        ctx: &ConnectContext,
        mut page: Page,
    ) -> CoreResult<PostfachFetchResult> {
        if !page.is_inbox() {
            page = self.followed(ctx, self.portal.get(INBOX).await?).await?;
        }
        if !page.is_inbox() {
            if login_form(&page.body).is_some() {
                return Err(CoreError::Authentication {
                    message: tr("Sitzung abgelaufen – bitte den Zugang erneut abrufen.").into(),
                });
            }
            return Err(CoreError::protocol(trf(
                "Posteingang nicht erreichbar (Schritt {0}).",
                &[&page.wfid()],
            )));
        }

        let mut out = PostfachFetchResult {
            fetched: true,
            ..Default::default()
        };
        // Track seen page signatures (ordered base ids) to detect a stuck pager,
        // and count (title|date) occurrences scan-wide so two identical notices
        // split across different pages both receive distinct, shift-invariant ids.
        let mut seen_pages: HashSet<Vec<String>> = HashSet::new();
        let mut seen_base: HashMap<String, usize> = HashMap::new();

        for page_index in 0..MAX_PAGES {
            check_cancelled(ctx)?;
            self.logout_page = Some(page.body.clone());
            let (mut rows, next) = inbox_rows_raw(&page.body);
            if rows.is_empty() {
                break;
            }
            let page_sig: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
            if !seen_pages.insert(page_sig) {
                if next.is_some() {
                    out.incomplete = true;
                    out.warnings.push(
                        tr("Nicht alle Postfach-Dokumente konnten heruntergeladen werden – bitte erneut abrufen.")
                            .into(),
                    );
                }
                break;
            }
            assign_occurrence_ids(&mut rows, &mut seen_base);

            let wanted: Vec<&InboxRow> = rows
                .iter()
                .filter(|r| !self.state.contains_doc(&r.id))
                .filter(|r| self.row_wanted(ctx, r))
                .collect();
            crate::depot_debug::log(&format!(
                "sparkasse postfach: page={} rows={} wanted={} has_next={}",
                page_index + 1,
                rows.len(),
                wanted.len(),
                next.is_some()
            ));

            let mut downloaded_this_page = false;
            if !wanted.is_empty() {
                downloaded_this_page = true;
                match self.download_batch(ctx, &page, &wanted).await {
                    Ok((docs, covered)) => {
                        for id in &covered {
                            self.state.insert_doc(id.clone());
                        }
                        out.documents.extend(docs);
                        if wanted.iter().any(|r| !covered.contains(&r.id)) {
                            // Keep uncovered rows unknown so the next sync retries them.
                            out.incomplete = true;
                            out.warnings.push(
                                tr("Nicht alle Postfach-Dokumente konnten heruntergeladen werden – bitte erneut abrufen.")
                                    .into(),
                            );
                        }
                    }
                    Err(e) => {
                        out.incomplete = true;
                        out.warnings.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&e.to_string()],
                        ));
                    }
                }
            }

            let Some((action, fields)) = next else {
                break;
            };
            if page_index + 1 >= MAX_PAGES {
                out.incomplete = true;
                break;
            }
            if downloaded_this_page {
                // Sammeldownload leaves NBF_POSTBOX_INBOX and rotates sp:ac tokens:
                // reopen INBOX and step forward to page_index + 1.
                match self.reopen_inbox_at(ctx, page_index + 1).await {
                    Ok(Reopen::Page(next_page)) => page = next_page,
                    Ok(Reopen::EndOfPages) => break,
                    Ok(Reopen::Interrupted(reason)) => {
                        out.incomplete = true;
                        out.warnings.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&reason],
                        ));
                        break;
                    }
                    Err(e) => {
                        out.incomplete = true;
                        out.warnings.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&e.to_string()],
                        ));
                        break;
                    }
                }
            } else {
                let next_res = async {
                    let p = self.portal.post(&action, &fields).await?;
                    self.followed(ctx, p).await
                }
                .await;
                match next_res {
                    Ok(next_page) if next_page.is_inbox() => page = next_page,
                    Ok(other) => {
                        let reason = if login_form(&other.body).is_some() {
                            tr("Sitzung abgelaufen – bitte den Zugang erneut abrufen.").to_string()
                        } else {
                            trf(
                                "Posteingang nicht erreichbar (Schritt {0}).",
                                &[&other.wfid()],
                            )
                        };
                        if out.documents.is_empty() {
                            return Err(if login_form(&other.body).is_some() {
                                CoreError::Authentication { message: reason }
                            } else {
                                CoreError::protocol(reason)
                            });
                        }
                        out.incomplete = true;
                        out.warnings.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&reason],
                        ));
                        break;
                    }
                    Err(CoreError::SessionClosed) => return Err(CoreError::SessionClosed),
                    Err(e) if !out.documents.is_empty() => {
                        // Already downloaded earlier pages: return them as partial rather
                        // than failing the whole call and losing them.
                        out.incomplete = true;
                        out.warnings.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&e.to_string()],
                        ));
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        self.state.set_trust_cookies(self.portal.cookies());
        Ok(out)
    }

    /// Reopens `INBOX` after a bulk download and advances `steps` pages via
    /// the positively-identified pager buttons.
    async fn reopen_inbox_at(&self, ctx: &ConnectContext, steps: usize) -> CoreResult<Reopen> {
        check_cancelled(ctx)?;
        let mut page = self.followed(ctx, self.portal.get(INBOX).await?).await?;
        if !page.is_inbox() && page.is_authenticated() {
            self.followed(ctx, self.portal.get(ABORT).await?).await?;
            page = self.followed(ctx, self.portal.get(INBOX).await?).await?;
        }
        if !page.is_inbox() {
            let reason = if login_form(&page.body).is_some() {
                tr("Sitzung abgelaufen – bitte den Zugang erneut abrufen.").to_string()
            } else {
                trf(
                    "Posteingang nicht erreichbar (Schritt {0}).",
                    &[&page.wfid()],
                )
            };
            return Ok(Reopen::Interrupted(reason));
        }
        for _ in 0..steps {
            check_cancelled(ctx)?;
            let (_, Some((action, fields))) = inbox_rows(&page.body) else {
                return Ok(Reopen::EndOfPages);
            };
            page = self
                .followed(ctx, self.portal.post(&action, &fields).await?)
                .await?;
            if !page.is_inbox() {
                let reason = if login_form(&page.body).is_some() {
                    tr("Sitzung abgelaufen – bitte den Zugang erneut abrufen.").to_string()
                } else {
                    trf(
                        "Posteingang nicht erreichbar (Schritt {0}).",
                        &[&page.wfid()],
                    )
                };
                return Ok(Reopen::Interrupted(reason));
            }
        }
        Ok(Reopen::Page(page))
    }

    /// Classifies which account a mailbox row belongs to:
    /// - `RowAccount::Assigned(r)`: resolved to an account of this login, or a
    ///   general notice without `"zu Konto …"` mapped to the login's sole Girokonto.
    /// - `RowAccount::General`: no account named and no sole Girokonto (stays unassigned).
    /// - `RowAccount::UnresolvedNamed`: row explicitly names an account that does not
    ///   belong to this login (never assigned to `default_account` and not fetched).
    fn classify_row(&self, row: &InboxRow) -> RowAccount {
        match row.account_number.as_deref() {
            Some(n) => match LoginAccount::resolve(self.accounts, self.blz, n) {
                Some(r) => RowAccount::Assigned(r),
                None => RowAccount::UnresolvedNamed,
            },
            None => match self.default_account {
                Some(def) => RowAccount::Assigned(def.to_string()),
                None => RowAccount::General,
            },
        }
    }

    fn row_wanted(&self, ctx: &ConnectContext, row: &InboxRow) -> bool {
        match self.classify_row(row) {
            RowAccount::Assigned(ref r) => self.account_ref_wanted(ctx, r),
            RowAccount::General => !self.wanted_refs.is_empty(),
            RowAccount::UnresolvedNamed => false,
        }
    }

    /// Whether a document destined for `account_ref` may be stored. An empty
    /// ref is a general (unassigned) document, which needs at least one
    /// wanted account; a named ref must be wanted and not skipped.
    fn account_ref_wanted(&self, ctx: &ConnectContext, account_ref: &str) -> bool {
        if account_ref.is_empty() {
            return !self.wanted_refs.is_empty();
        }
        self.wanted_refs.contains(account_ref)
            && !ctx.skipped_accounts.iter().any(|s| s == account_ref)
    }

    /// Bulk-downloads `rows` belonging to `inbox_page`:
    /// inbox POST (`Herunterladen`) → `NBF_POSTBOX_MULTIDOWNLOAD` (`Senden`) →
    /// multipart (`Speichern`) → ZIP or single PDF.
    async fn download_batch(
        &self,
        ctx: &ConnectContext,
        inbox_page: &Page,
        rows: &[&InboxRow],
    ) -> CoreResult<(Vec<RemoteDocument>, HashSet<String>)> {
        check_cancelled(ctx)?;
        if !inbox_page.is_inbox() {
            return Err(CoreError::protocol(tr(
                "Posteingang-Formular nicht gefunden",
            )));
        }
        let form = inbox_form(&inbox_page.body)
            .ok_or_else(|| CoreError::protocol(tr("Posteingang-Formular nicht gefunden")))?;
        let dl_btn = download_button(&form)
            .ok_or_else(|| CoreError::protocol(tr("Herunterladen-Schalter nicht gefunden")))?;

        let mut fields = form.base_fields_without_checkboxes();
        for row in rows {
            fields.push((row.checkbox_name.clone(), row.checkbox_value.clone()));
        }
        fields.push(dl_btn);

        let sammel = self
            .followed(ctx, self.portal.post(&form.action, &fields).await?)
            .await?;
        if sammel.wfid() != "NBF_POSTBOX_MULTIDOWNLOAD" {
            return Err(CoreError::protocol(tr("Workflow-Formular nicht gefunden")));
        }

        let mut send_form = workflow_form(&sammel.body)
            .ok_or_else(|| CoreError::protocol(tr("Workflow-Formular nicht gefunden")))?;
        send_form.click_named_submit(&["Senden"])?;

        check_cancelled(ctx)?;
        let resp = self
            .portal
            .post_binary(&send_form.action, &send_form.fields)
            .await?;
        let resp = self.follow_binary(ctx, resp).await?;

        let raw = if broker_documents::is_pdf(&resp.bytes) || is_zip(&resp.bytes) {
            resp
        } else {
            let html = crate::text::decode_bank_bytes(&resp.bytes);
            if wfid_of(&html) != "NBF_POSTBOX_MULTIDOWNLOAD" {
                return Err(CoreError::protocol(tr("Speichern-Formular nicht gefunden")));
            }
            let mut save_form = multipart_form(&html)
                .ok_or_else(|| CoreError::protocol(tr("Speichern-Formular nicht gefunden")))?;
            save_form.click_named_submit(&["Speichern"])?;
            check_cancelled(ctx)?;
            let r = self
                .portal
                .post_multipart(&save_form.action, &save_form.fields)
                .await?;
            self.follow_binary(ctx, r).await?
        };

        let (mut docs, covered) = extract_documents(
            self.blz,
            self.accounts,
            self.default_account,
            &raw.bytes,
            &raw.content_type,
            rows,
        )?;
        // Files without a matching row (bundles, unmatched PDFs) resolve their
        // account from the file name; they must obey the same wanted/skipped
        // filter as rows (`row_wanted`).
        docs.retain(|d| self.account_ref_wanted(ctx, &d.account_ref));
        Ok((docs, covered))
    }

    async fn follow_binary(&self, ctx: &ConnectContext, mut resp: Binary) -> CoreResult<Binary> {
        for _ in 0..MAX_REDIRECTS {
            let Some(loc) = resp.location else {
                return Ok(resp);
            };
            check_cancelled(ctx)?;
            resp = self.portal.get_binary(&loc).await?;
        }
        Err(CoreError::protocol(tr(
            "Zu viele Weiterleitungen der Bank.",
        )))
    }
}

fn push_challenge() -> Challenge {
    Challenge {
        kind: ChallengeKind::DecoupledPush,
        title: tr("Freigabe erforderlich").into(),
        message: tr("Bitte bestätigen Sie die Anmeldung in der pushTAN-App der Sparkasse.").into(),
        method_name: "pushTAN".into(),
        redirect_url: None,
        image: None,
        expires_in_seconds: Some(180),
        poll_interval_seconds: 2,
    }
}

// ------------------------------------------------------------------ portal abstraction

#[derive(Debug, Clone, Default)]
pub(crate) struct Page {
    pub(crate) body: String,
    pub(crate) location: Option<String>,
}

impl Page {
    fn wfid(&self) -> &str {
        wfid_of(&self.body)
    }

    fn is_inbox(&self) -> bool {
        self.wfid() == "NBF_POSTBOX_INBOX"
    }

    fn is_authenticated(&self) -> bool {
        self.body.contains("nav-logout") || self.body.contains("name=\"logout\"")
    }

    fn error_text(&self) -> Option<String> {
        static ERR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?is)<div[^>]*class="[^"]*msgerror[^"]*"[^>]*>(.*?)</div>"#)
                .expect("valid regex")
        });
        ERR.captures(&self.body)
            .map(|c| html::text(&c[1]))
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Binary {
    pub(crate) bytes: Vec<u8>,
    pub(crate) content_type: String,
    pub(crate) location: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScaStatus {
    Approved,
    Pending,
    Rejected(String),
    ProtocolError,
}

#[async_trait]
pub(crate) trait Portal: Send + Sync {
    fn seed_cookies(&self, cookies: &[(String, String)]);
    fn cookies(&self) -> Vec<(String, String)>;
    async fn get(&self, path: &str) -> CoreResult<Page>;
    async fn post(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Page>;
    async fn post_binary(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Binary>;
    async fn post_multipart(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Binary>;
    async fn get_binary(&self, path: &str) -> CoreResult<Binary>;
    async fn sca_status(&self, action: &str) -> CoreResult<ScaStatus>;
}

pub(crate) struct HttpPortal {
    host: String,
    base: Url,
    jar: Arc<reqwest::cookie::Jar>,
    client: reqwest::Client,
}

impl HttpPortal {
    pub(crate) fn new(host: &str) -> CoreResult<Self> {
        if !portals::is_known_host(host) {
            return Err(CoreError::invalid(tr("Kein Sparkassen-Portal-Host")));
        }
        let base = Url::parse(&format!("https://{host}/"))
            .map_err(|_| CoreError::invalid(tr("Kein Sparkassen-Portal-Host")))?;
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let client = client_builder(Duration::from_secs(60))
            .user_agent(BROWSER_UA)
            .cookie_provider(jar.clone())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            host: host.to_string(),
            base,
            jar,
            client,
        })
    }

    /// Resolves `path` against `self.base` and strictly enforces same-origin
    /// HTTPS without non-default ports or userinfo.
    fn resolve_url(&self, path: &str) -> CoreResult<Url> {
        resolve_same_host(&self.base, &self.host, path)
    }

    fn check_status(status: reqwest::StatusCode) -> CoreResult<()> {
        if status.is_redirection() || status.is_success() {
            return Ok(());
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err(CoreError::Authentication {
                message: tr("Sitzung abgelaufen – bitte den Zugang erneut abrufen.").into(),
            });
        }
        if status.as_u16() == 429 || status.is_server_error() {
            return Err(CoreError::Network {
                message: trf(
                    "Das Online-Banking der Sparkasse ist vorübergehend nicht erreichbar (HTTP {0}).",
                    &[&status.as_u16()],
                ),
            });
        }
        Err(CoreError::protocol(trf(
            "Unerwartete Antwort der Sparkasse (HTTP {0}).",
            &[&status.as_u16()],
        )))
    }

    fn resolve_redirect(&self, resp: &reqwest::Response) -> CoreResult<Option<String>> {
        let loc = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok());
        resolve_redirect_url(resp.status(), resp.url(), &self.host, loc)
    }

    async fn read_page(&self, resp: reqwest::Response) -> CoreResult<Page> {
        Self::check_status(resp.status())?;
        let location = self.resolve_redirect(&resp)?;
        let body = if location.is_some() {
            String::new()
        } else {
            read_text_limited(resp).await?
        };
        Ok(Page { body, location })
    }

    async fn read_binary(&self, resp: reqwest::Response) -> CoreResult<Binary> {
        Self::check_status(resp.status())?;
        let location = self.resolve_redirect(&resp)?;
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = if location.is_some() {
            Vec::new()
        } else {
            read_body_limited(resp, MAX_ARCHIVE_BYTES).await?
        };
        Ok(Binary {
            bytes,
            content_type,
            location,
        })
    }
}

fn resolve_redirect_url(
    status: reqwest::StatusCode,
    request_url: &Url,
    host: &str,
    location: Option<&str>,
) -> CoreResult<Option<String>> {
    if !status.is_redirection() {
        return Ok(None);
    }
    let Some(loc) = location else {
        return Ok(None);
    };
    Ok(Some(resolve_same_host(request_url, host, loc)?.into()))
}

fn resolve_same_host(base: &Url, host: &str, path: &str) -> CoreResult<Url> {
    let url = base
        .join(path)
        .map_err(|_| CoreError::protocol(tr("Bank verwies auf ungültige Adresse.")))?;
    if url.scheme() != "https"
        || url.host_str() != Some(host)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CoreError::protocol(tr("Bank verwies auf fremden Host.")));
    }
    Ok(url)
}

#[async_trait]
impl Portal for HttpPortal {
    fn seed_cookies(&self, cookies: &[(String, String)]) {
        for (name, value) in cookies {
            if name.is_empty()
                || name.contains([';', '\r', '\n', '='])
                || value.contains([';', '\r', '\n'])
            {
                continue;
            }
            self.jar
                .add_cookie_str(&format!("{name}={value}; Path=/; Secure"), &self.base);
        }
    }

    fn cookies(&self) -> Vec<(String, String)> {
        let mut by_name: HashMap<String, String> = HashMap::new();
        let entry_url = self.base.join(ENTRY).ok();
        for url in std::iter::once(&self.base).chain(entry_url.as_ref()) {
            if let Some(hdr) = self.jar.cookies(url)
                && let Ok(s) = hdr.to_str()
            {
                for part in s.split(';') {
                    if let Some((k, v)) = part.trim().split_once('=') {
                        let k = k.trim();
                        let v = v.trim();
                        if !v.is_empty()
                            && (k == "DeviceID" || k.starts_with("IF_SPKDE"))
                            && let Some(mut old) = by_name.insert(k.to_string(), v.to_string())
                        {
                            old.zeroize();
                        }
                    }
                }
            }
        }
        let mut out: Vec<(String, String)> = by_name.into_iter().collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    async fn get(&self, path: &str) -> CoreResult<Page> {
        let resp = self.client.get(self.resolve_url(path)?).send().await?;
        self.read_page(resp).await
    }

    async fn post(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Page> {
        let resp = self
            .client
            .post(self.resolve_url(path)?)
            .form(fields)
            .send()
            .await?;
        self.read_page(resp).await
    }

    async fn post_binary(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Binary> {
        let resp = self
            .client
            .post(self.resolve_url(path)?)
            .form(fields)
            .send()
            .await?;
        self.read_binary(resp).await
    }

    async fn post_multipart(&self, path: &str, fields: &[(String, String)]) -> CoreResult<Binary> {
        let (boundary, body) = encode_multipart(fields);
        let resp = self
            .client
            .post(self.resolve_url(path)?)
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await?;
        self.read_binary(resp).await
    }

    async fn get_binary(&self, path: &str) -> CoreResult<Binary> {
        let resp = self.client.get(self.resolve_url(path)?).send().await?;
        self.read_binary(resp).await
    }

    async fn sca_status(&self, action: &str) -> CoreResult<ScaStatus> {
        if action.trim().is_empty() {
            return Err(CoreError::protocol(tr(
                "Legitimations-Formular nicht gefunden",
            )));
        }
        let payload = serde_json::json!({
            "apiVersion": "1.0",
            "process": {
                "processModule": "ifaemsignature",
                "processName": "pushTanDecoupledStatus",
                "processMethod": "",
                "processInput": {
                    "processParameter": [{"name": "action", "value": action}]
                }
            }
        });
        let resp = self
            .client
            .post(self.resolve_url(SCA_STATUS_PATH)?)
            .json(&payload)
            .send()
            .await?;
        Self::check_status(resp.status())?;
        let text = read_text_limited(resp).await?;
        let status = parse_sca_status(&text);
        crate::depot_debug::log(&format!("sparkasse postfach: sca_status={status:?}"));
        Ok(status)
    }
}

/// Parses the `/if/restapi/process` (`pushTanDecoupledStatus`) JSON response.
///
/// The gateway returns `process.processResult.processResultData` with
/// `rmCode` (`"0000"` = ok/polling, `"3016"` = refused, `"3015"` = fallback,
/// `"3017"` = method change, `"9900"` = error) and `orderApproved: bool`.
fn parse_sca_status(body: &str) -> ScaStatus {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return ScaStatus::ProtocolError;
    };
    if let Some(data) = v.pointer("/process/processResult/processResultData") {
        let rm_owned = data.get("rmCode").and_then(|c| {
            c.as_str()
                .map(String::from)
                .or_else(|| c.as_u64().map(|n| format!("{n:04}")))
        });
        let approved = data.get("orderApproved").and_then(|b| b.as_bool());
        return match (rm_owned.as_deref(), approved) {
            (Some("0000"), Some(true)) => ScaStatus::Approved,
            (Some("0000"), Some(false) | None) => ScaStatus::Pending,
            (Some(code), _) => ScaStatus::Rejected(code.to_string()),
            (None, _) => ScaStatus::ProtocolError,
        };
    }
    let code = v
        .pointer("/process/processOutput/resultCode")
        .or_else(|| v.pointer("/resultCode"))
        .and_then(|c| c.as_str());
    match code {
        Some("OK") => ScaStatus::Approved,
        Some("POLL_AGAIN" | "ONGOING") => ScaStatus::Pending,
        Some(other) => ScaStatus::Rejected(other.to_string()),
        None => ScaStatus::ProtocolError,
    }
}

fn encode_multipart(fields: &[(String, String)]) -> (String, Vec<u8>) {
    let mut boundary = format!("----GiroCrabSpk{:016x}", rand::random::<u64>());
    while fields
        .iter()
        .any(|(k, v)| k.contains(&boundary) || v.contains(&boundary))
    {
        boundary = format!("----GiroCrabSpk{:016x}", rand::random::<u64>());
    }
    let mut body = Vec::new();
    for (name, val) in fields {
        let safe_name: String = name
            .chars()
            .filter(|c| !matches!(c, '"' | '\r' | '\n'))
            .collect();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{safe_name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(val.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

// ------------------------------------------------------------------ HTML / form parsing

static WFID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-wfid="([^"]+)""#).expect("valid regex"));
static BUTTON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<button\b([^>]*)>(.*?)</button\s*>").expect("valid regex"));
static LABEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<label\b([^>]*)>(.*?)</label\s*>").expect("valid regex"));
static ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<tr\b[^>]*postbox-message-row[^>]*>(.*?)</tr\s*>").expect("valid regex")
});
static KONTO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)zu\s+Konto\s+(\d{5,12})").expect("valid regex"));
static SP_AC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sp:ac=([^&]+)").expect("valid regex"));

fn wfid_of(html: &str) -> &str {
    WFID_RE
        .captures(html)
        .and_then(|c| c.get(1))
        .map_or("", |m| m.as_str())
}

fn sp_ac_of(action: &str) -> Option<String> {
    if let Ok(base) = Url::parse("https://example.invalid/")
        && let Ok(url) = base.join(action)
        && let Some((_, val)) = url.query_pairs().find(|(k, _)| k == "sp:ac")
        && !val.is_empty()
    {
        return Some(val.into_owned());
    }
    SP_AC_RE
        .captures(action)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, PartialEq, Eq)]
enum FormKind {
    Name,
    Pin,
    Other,
}

struct SpkForm {
    action: String,
    enctype: String,
    kind: FormKind,
    fields: Vec<(String, String)>,
    text_fields: Vec<(usize, String)>,
    pin_index: Vec<usize>,
    /// `(name, value, initially_checked, label)` for every non-disabled checkbox.
    checkboxes: Vec<(String, String, bool, String)>,
    /// Enabled `<input type="submit">` elements in DOM order: `(name, value)`.
    submits: Vec<(String, String)>,
    /// Submit `<button>` elements (including initially `disabled` bulk action
    /// buttons enabled by JS when rows are ticked): `(name, label, value)`.
    buttons: Vec<(String, String, String)>,
}

impl Drop for SpkForm {
    fn drop(&mut self) {
        for (k, v) in &mut self.fields {
            k.zeroize();
            v.zeroize();
        }
    }
}

impl SpkForm {
    fn set_login_name(&mut self, name: &str) {
        // Sparkasse pre-fills the login-name field with "-"; identify it by label.
        if let Some((idx, _)) = self.text_fields.iter().find(|(_, label)| {
            let l = label.to_lowercase();
            l.contains("anmeldename") || l.contains("legitimations") || l.contains("benutzer")
        }) {
            self.fields[*idx].1 = name.to_string();
            return;
        }
        if let Some((idx, _)) = self
            .text_fields
            .iter()
            .find(|(i, _)| matches!(self.fields[*i].1.as_str(), "" | "-"))
        {
            self.fields[*idx].1 = name.to_string();
        }
    }

    fn set_pin(&mut self, pin: &str) {
        if let Some(&idx) = self.pin_index.first() {
            self.fields[idx].1 = pin.to_string();
        }
    }

    fn save_device_checkbox_name(&self) -> Option<&str> {
        self.checkboxes
            .iter()
            .find(|(_, _, _, label)| {
                let l = label.to_lowercase();
                l.contains("gerät") || l.contains("geraet") || l.contains("speichern")
            })
            .or_else(|| (self.checkboxes.len() == 1).then(|| &self.checkboxes[0]))
            .map(|(n, _, _, _)| n.as_str())
    }

    fn check_save_device(&mut self) {
        let target = self
            .checkboxes
            .iter()
            .find(|(_, _, _, label)| {
                let l = label.to_lowercase();
                l.contains("gerät") || l.contains("geraet") || l.contains("speichern")
            })
            .or_else(|| (self.checkboxes.len() == 1).then(|| &self.checkboxes[0]));
        if let Some((name, val, already_checked, _)) = target
            && !already_checked
        {
            self.fields.push((
                name.clone(),
                if val.is_empty() {
                    "on".into()
                } else {
                    val.clone()
                },
            ));
        }
    }

    /// Removes any bank-prechecked save-device checkbox from `fields` so quiet
    /// background syncs never opt into device registration.
    fn uncheck_save_device(&mut self) {
        if let Some(name) = self.save_device_checkbox_name().map(str::to_string) {
            self.fields.retain(|(k, _)| k != &name);
        }
    }

    /// Positively identifies a submit input whose trimmed value matches one
    /// of `allowed` (case-insensitive) and never matches destructive labels.
    /// Fails closed if none matches — NEVER falls back to `submits.last()`.
    fn click_named_submit(&mut self, allowed: &[&str]) -> CoreResult<()> {
        for wanted in allowed {
            if let Some((name, val)) = self.submits.iter().find(|(_, v)| {
                let t = v.trim();
                !is_destructive_label(t) && t.eq_ignore_ascii_case(wanted)
            }) {
                self.fields.push((name.clone(), val.clone()));
                return Ok(());
            }
        }
        Err(CoreError::protocol(trf(
            "Erwarteter Formular-Schalter ({0}) nicht gefunden.",
            &[&allowed.join("/")],
        )))
    }

    /// All non-checkbox base fields of this form (hidden tokens, filter values).
    fn base_fields_without_checkboxes(&self) -> Vec<(String, String)> {
        let cb_names: HashSet<&str> = self
            .checkboxes
            .iter()
            .map(|(n, _, _, _)| n.as_str())
            .collect();
        self.fields
            .iter()
            .filter(|(k, _)| !cb_names.contains(k.as_str()))
            .cloned()
            .collect()
    }
}

fn is_destructive_label(label: &str) -> bool {
    let l = label.to_lowercase();
    l.contains("löschen")
        || l.contains("loeschen")
        || l.contains("entfernen")
        || l.contains("abbrechen")
        || l.contains("delete")
}

fn parse_labels(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for c in LABEL_RE.captures_iter(body) {
        let a = html::attrs(&c[1]);
        if let Some(target) = html::attr(&a, "for")
            && !target.is_empty()
        {
            map.insert(target.to_string(), html::text(&c[2]));
        }
    }
    map
}

fn parse_form(form_attrs: &str, body: &str) -> Option<SpkForm> {
    let fa = html::attrs(form_attrs);
    let action = html::attr(&fa, "action")?.to_string();
    let enctype = html::attr(&fa, "enctype")
        .unwrap_or("")
        .to_ascii_lowercase();
    let labels = parse_labels(body);

    let mut f = SpkForm {
        action,
        enctype,
        kind: FormKind::Other,
        fields: Vec::new(),
        text_fields: Vec::new(),
        pin_index: Vec::new(),
        checkboxes: Vec::new(),
        submits: Vec::new(),
        buttons: Vec::new(),
    };

    for m in INPUT.captures_iter(body) {
        let a = html::attrs(&m[1]);
        if a.iter().any(|(k, _)| k == "disabled") {
            continue;
        }
        let Some(name) = html::attr(&a, "name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let kind = html::attr(&a, "type")
            .unwrap_or("text")
            .to_ascii_lowercase();
        let val = html::attr(&a, "value").unwrap_or("").to_string();
        let checked = a.iter().any(|(k, _)| k == "checked");

        match kind.as_str() {
            "button" | "reset" | "image" | "file" => {}
            "submit" => f.submits.push((name.to_string(), val)),
            "checkbox" => {
                let label = html::attr(&a, "id")
                    .and_then(|id| labels.get(id))
                    .cloned()
                    .unwrap_or_default();
                f.checkboxes
                    .push((name.to_string(), val.clone(), checked, label));
                if checked {
                    f.fields.push((
                        name.to_string(),
                        if val.is_empty() { "on".into() } else { val },
                    ));
                }
            }
            "radio" => {
                if checked {
                    f.fields.push((name.to_string(), val));
                }
            }
            "password" => {
                f.pin_index.push(f.fields.len());
                f.fields.push((name.to_string(), val));
            }
            "text" => {
                let label = html::attr(&a, "id")
                    .and_then(|id| labels.get(id))
                    .cloned()
                    .unwrap_or_default();
                f.text_fields.push((f.fields.len(), label));
                f.fields.push((name.to_string(), val));
            }
            _ => f.fields.push((name.to_string(), val)),
        }
    }

    for m in BUTTON_RE.captures_iter(body) {
        let a = html::attrs(&m[1]);
        let Some(name) = html::attr(&a, "name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let btype = html::attr(&a, "type")
            .unwrap_or("submit")
            .to_ascii_lowercase();
        if btype != "submit" {
            continue;
        }
        let raw_val = html::attr(&a, "value").unwrap_or("").to_string();
        let text = html::text(&m[2]);
        let label = if !text.is_empty() {
            text
        } else {
            raw_val.clone()
        };
        let value = if !raw_val.is_empty() {
            raw_val
        } else {
            label.clone()
        };
        f.buttons.push((name.to_string(), label, value));
    }

    let has_anmelden = f
        .submits
        .iter()
        .any(|(_, v)| v.trim().eq_ignore_ascii_case("Anmelden"));
    let has_weiter = f
        .submits
        .iter()
        .any(|(_, v)| v.trim().eq_ignore_ascii_case("Weiter"));
    // Step 1 of Sparkasse's 2-step login includes a hidden password input alongside
    // "Weiter" (no "Anmelden" button); only treat a form as the PIN step when
    // "Anmelden" is offered (or no "Weiter" step precedes it).
    f.kind = if !f.pin_index.is_empty() && (has_anmelden || !has_weiter) {
        FormKind::Pin
    } else if !f.text_fields.is_empty() {
        FormKind::Name
    } else {
        FormKind::Other
    };
    Some(f)
}

fn is_logout_form(f: &SpkForm) -> bool {
    f.action.to_lowercase().contains("logout")
        || f.fields
            .iter()
            .any(|(k, v)| k == "logout" || (k == "stref" && v == "logout"))
}

fn is_workflow_action(action: &str) -> bool {
    action.contains("sp:ac=")
}

fn login_form(body: &str) -> Option<SpkForm> {
    let mut forms: Vec<SpkForm> = FORM
        .captures_iter(body)
        .filter_map(|c| parse_form(&c[1], &c[2]))
        .filter(|f| {
            is_workflow_action(&f.action) && !is_logout_form(f) && f.kind != FormKind::Other
        })
        .collect();
    if let Some(i) = forms.iter().position(|f| f.kind == FormKind::Pin) {
        return Some(forms.swap_remove(i));
    }
    forms.into_iter().next()
}

fn workflow_form(body: &str) -> Option<SpkForm> {
    FORM.captures_iter(body)
        .filter_map(|c| parse_form(&c[1], &c[2]))
        .find(|f| is_workflow_action(&f.action) && !is_logout_form(f))
}

fn inbox_form(body: &str) -> Option<SpkForm> {
    let mut forms: Vec<SpkForm> = FORM
        .captures_iter(body)
        .filter_map(|c| parse_form(&c[1], &c[2]))
        .filter(|f| is_workflow_action(&f.action) && !is_logout_form(f))
        .collect();
    if let Some(i) = forms
        .iter()
        .position(|f| f.action.contains("Posteingang") && !f.checkboxes.is_empty())
    {
        return Some(forms.swap_remove(i));
    }
    forms.into_iter().find(|f| f.action.contains("Posteingang"))
}

fn multipart_form(body: &str) -> Option<SpkForm> {
    FORM.captures_iter(body)
        .filter_map(|c| parse_form(&c[1], &c[2]))
        .find(|f| {
            is_workflow_action(&f.action)
                && !is_logout_form(f)
                && f.enctype.contains("multipart/form-data")
        })
}

/// Builds the logout POST strictly fail-closed: requires an explicit
/// `"Abmelden"` submit (`<button>` or `<input type="submit">`) on a form with
/// no checkboxes and no destructive labels.
fn logout_form_fields(body: &str) -> Option<(String, Vec<(String, String)>)> {
    for c in FORM.captures_iter(body) {
        let Some(mut f) = parse_form(&c[1], &c[2]) else {
            continue;
        };
        if !is_logout_form(&f) || !f.checkboxes.is_empty() {
            continue;
        }
        let has_destructive = f.buttons.iter().any(|(_, l, _)| is_destructive_label(l))
            || f.submits.iter().any(|(_, v)| is_destructive_label(v));
        if has_destructive {
            continue;
        }
        let abmelden = f
            .buttons
            .iter()
            .find(|(_, l, _)| l.trim().eq_ignore_ascii_case("Abmelden"))
            .map(|(n, _, v)| (n.clone(), v.clone()))
            .or_else(|| {
                f.submits
                    .iter()
                    .find(|(_, v)| v.trim().eq_ignore_ascii_case("Abmelden"))
                    .cloned()
            });
        let Some((name, val)) = abmelden else {
            continue;
        };
        f.fields.push((name, val));
        return Some((f.action.clone(), f.fields.clone()));
    }
    None
}

/// Positively identifies the inbox "Herunterladen" button. Never matches any
/// button mentioning delete/cancel and never falls back to another submit.
fn download_button(form: &SpkForm) -> Option<(String, String)> {
    if let Some((name, _, val)) = form.buttons.iter().find(|(_, label, _)| {
        let t = label.trim();
        !is_destructive_label(t) && t.eq_ignore_ascii_case("Herunterladen")
    }) {
        return Some((name.clone(), val.clone()));
    }
    form.submits
        .iter()
        .find(|(_, val)| {
            let t = val.trim();
            !is_destructive_label(t) && t.eq_ignore_ascii_case("Herunterladen")
        })
        .cloned()
}

// ------------------------------------------------------------------ inbox rows & pagination

#[derive(Debug, Clone)]
pub(crate) struct InboxRow {
    id: String,
    title: String,
    date: String,
    /// Account number without leading zeros, if `"zu Konto <nr>"` appears in the title.
    account_number: Option<String>,
    checkbox_name: String,
    checkbox_value: String,
}

/// Assigns scan-wide `#2`, `#3`, … suffixes when multiple mailbox rows share
/// the same `title|date` base id (including across page boundaries).
fn assign_occurrence_ids(rows: &mut [InboxRow], seen_base: &mut HashMap<String, usize>) {
    for r in rows {
        let occ = seen_base
            .entry(r.id.clone())
            .and_modify(|n| *n += 1)
            .or_insert(1);
        if *occ > 1 {
            r.id = format!("{}#{occ}", r.id);
        }
    }
}

/// Parses mailbox rows with base `title|date` ids and (if another page
/// follows) the next-page POST `(action, fields)`.
fn inbox_rows_raw(body: &str) -> (Vec<InboxRow>, Option<(String, Vec<(String, String)>)>) {
    let mut rows = Vec::new();
    for row in ROW_RE.captures_iter(body) {
        let frag = &row[1];
        let Some((cb_name, cb_val)) = row_checkbox(frag) else {
            continue;
        };
        let mut title = String::new();
        for link in LINK.captures_iter(frag) {
            let a = html::attrs(&link[1]);
            if html::attr(&a, "class").is_some_and(|c| {
                c.split_whitespace()
                    .any(|c| c == "postbox-message" || c == "postbox-message-direct-download")
            }) {
                let t = html::text(&link[2]);
                title = if !t.is_empty() {
                    t
                } else {
                    html::attr(&a, "title").unwrap_or("").to_string()
                };
                if !title.is_empty() {
                    break;
                }
            }
        }
        let title = clean_title(&title);
        if title.is_empty() {
            continue;
        }
        let date = crate::dates::find_de_date(&title)
            .or_else(|| crate::dates::find_de_date(&clean_title(&html::text(frag))))
            .map(crate::dates::iso)
            .unwrap_or_default();
        let account_number = KONTO_RE
            .captures(&title)
            .map(|c| strip_leading_zeros(&c[1]))
            .filter(|n| !n.is_empty() && n.len() <= 10)
            .or_else(|| masked_card_number(&title));
        let id = format!("{title}|{date}");
        rows.push(InboxRow {
            id,
            title,
            date,
            account_number,
            checkbox_name: cb_name,
            checkbox_value: cb_val,
        });
    }

    let next = next_page_button(body).and_then(|(btn_name, btn_val)| {
        let form = inbox_form(body)?;
        let mut fields = form.base_fields_without_checkboxes();
        fields.push((btn_name, btn_val));
        Some((form.action.clone(), fields))
    });
    (rows, next)
}

/// Parses a single inbox page with page-local duplicate disambiguation (used by
/// unit tests and `reopen_inbox_at`).
fn inbox_rows(body: &str) -> (Vec<InboxRow>, Option<(String, Vec<(String, String)>)>) {
    let (mut rows, next) = inbox_rows_raw(body);
    assign_occurrence_ids(&mut rows, &mut HashMap::new());
    (rows, next)
}

/// Finds the enabled row-selection checkbox inside a `<tr>` using `html::attrs`
/// (independent of attribute order, quote style, and HTML entities).
fn row_checkbox(row_html: &str) -> Option<(String, String)> {
    for inp in INPUT.captures_iter(row_html) {
        let a = html::attrs(&inp[1]);
        if a.iter().any(|(k, _)| k == "disabled") {
            continue;
        }
        if html::attr(&a, "type").is_some_and(|t| t.eq_ignore_ascii_case("checkbox"))
            && let (Some(name), Some(val)) = (html::attr(&a, "name"), html::attr(&a, "value"))
            && !name.is_empty()
            && !val.is_empty()
        {
            return Some((name.to_string(), val.to_string()));
        }
    }
    None
}

/// Finds the inner HTML of `<div ... class="...pagerbuttons...">...</div>`
/// using nested `<div>` depth counting (each pager button is wrapped in its own
/// `<div>`). Fails closed (`None`) when no closing boundary exists.
fn pagerbuttons_block(body: &str) -> Option<&str> {
    static PAGER_OPEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<div\b[^>]*class=["'][^"']*\bpagerbuttons\b[^"']*["'][^>]*>"#)
            .expect("valid regex")
    });
    let m = PAGER_OPEN.find(body)?;
    let tail = &body[m.end()..];
    let lower = tail.to_ascii_lowercase();
    let find_open = |mut from: usize| {
        while let Some(i) = lower[from..].find("<div").map(|i| from + i) {
            let end = i + 4;
            if lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric())
            {
                return Some(i);
            }
            from = end;
        }
        None
    };
    let mut depth = 1usize;
    let mut pos = 0usize;
    while pos < lower.len() {
        let next_close = lower[pos..].find("</div").map(|i| pos + i)?;
        match find_open(pos) {
            Some(o) if o < next_close => {
                depth += 1;
                pos = o + 4;
            }
            _ => {
                depth -= 1;
                if depth == 0 {
                    let block = &tail[..next_close];
                    return Some(match block.find("bterm") {
                        Some(b) => &block[..b],
                        None => block,
                    });
                }
                pos = next_close + 5;
            }
        }
    }
    None
}

/// Finds the next-page submit button strictly inside the bounded
/// `pagerbuttons` container. Fails closed (`None`) if the container boundary
/// is absent, prefers numeric page numbers after the active page, and falls
/// back to `>` / `>>` only when no numeric page follows.
fn next_page_button(body: &str) -> Option<(String, String)> {
    let block = pagerbuttons_block(body)?;

    let mut past_active = false;
    let mut arrow_fallback: Option<(String, String)> = None;
    for inp in INPUT.captures_iter(block) {
        let a = html::attrs(&inp[1]);
        if !html::attr(&a, "type").is_some_and(|t| t.eq_ignore_ascii_case("submit")) {
            continue;
        }
        let disabled = a.iter().any(|(k, _)| k == "disabled");
        if disabled {
            past_active = true;
            continue;
        }
        if !past_active {
            continue;
        }
        let name = html::attr(&a, "name").unwrap_or("");
        let val = html::attr(&a, "value").unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        if !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()) {
            return Some((name.to_string(), val.to_string()));
        }
        if matches!(val, ">" | ">>") && arrow_fallback.is_none() {
            arrow_fallback = Some((name.to_string(), val.to_string()));
        }
    }
    arrow_fallback
}

// ------------------------------------------------------------------ ZIP & file -> row matching

fn is_zip(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06")
}

/// Strips soft-hyphen artifacts (`&shy; `, `\u{00AD}`) that Sparkasse inserts
/// inside long German words, removes ASCII control characters (e.g. `0x1A`),
/// repairs any Latin-1/UTF-8 mojibake, and collapses whitespace.
fn clean_title(raw: &str) -> String {
    let without_shy = raw
        .replace("&shy; ", "")
        .replace("&shy;", "")
        .replace("\u{00AD} ", "")
        .replace('\u{00AD}', "");
    let repaired = crate::text::fix_mojibake(&without_shy);
    let no_ctrl: String = repaired
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    no_ctrl.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Resolves the destination `account_ref` for a row/file:
/// - If an account number is explicitly named (`Some(n)`), resolve strictly
///   against the login's accounts (returning `""` if unresolved/ambiguous —
///   NEVER falling back to `default_account`).
/// - Only when NO account number is named (`None`) may `default_account` apply.
fn resolve_doc_account(
    accounts: &[LoginAccount],
    blz: &str,
    named_number: Option<&str>,
    default_account: Option<&str>,
) -> String {
    match named_number {
        Some(n) => LoginAccount::resolve(accounts, blz, n).unwrap_or_default(),
        None => default_account.unwrap_or_default().to_string(),
    }
}

/// Extracts PDF documents from a bulk-download ZIP or single PDF and pairs each
/// file with its matching mailbox row. Returns `(documents, covered_row_ids)`
/// where `covered_row_ids` contains every row that produced a matched file or
/// a bundle file.
fn extract_documents(
    blz: &str,
    accounts: &[LoginAccount],
    default_account: Option<&str>,
    bytes: &[u8],
    content_type: &str,
    rows: &[&InboxRow],
) -> CoreResult<(Vec<RemoteDocument>, HashSet<String>)> {
    let single_pdf = broker_documents::is_pdf(bytes);
    if single_pdf && rows.len() > 1 {
        // A bare PDF without a ZIP filename cannot reliably be attributed among
        // multiple requested rows; fail the batch so rows stay retryable.
        return Err(CoreError::protocol(trf(
            "Bank lieferte kein Dokument ({0} Bytes, Typ {1})",
            &[&bytes.len(), &content_type],
        )));
    }
    let files: Vec<(String, Vec<u8>)> = if single_pdf {
        let name = rows
            .first()
            .map(|r| sanitize_file_name(&format!("{}.pdf", r.title)))
            .unwrap_or_else(|| "Kontoauszug.pdf".into());
        vec![(name, bytes.to_vec())]
    } else if is_zip(bytes) {
        unzip(bytes)?
    } else {
        return Err(CoreError::protocol(trf(
            "Bank lieferte kein Dokument ({0} Bytes, Typ {1})",
            &[&bytes.len(), &content_type],
        )));
    };

    let mut valid_files: Vec<(String, String, Vec<u8>)> = Vec::new();
    for (raw_name, data) in files {
        let base = raw_name.rsplit(['/', '\\']).next().unwrap_or(&raw_name);
        if base.is_empty() || data.is_empty() {
            continue;
        }
        if !broker_documents::is_pdf(&data) {
            crate::depot_debug::log("sparkasse postfach: skipped non-PDF entry in archive");
            continue;
        }
        let safe_name = sanitize_file_name(base);
        let stem = strip_pdf_ext(base).to_string();
        valid_files.push((safe_name, stem, data));
    }

    // Special case: a single PDF response for a single requested row pairs directly.
    if single_pdf && valid_files.len() == 1 && rows.len() == 1 {
        let (safe_name, _, data) = valid_files.pop().expect("checked len");
        let row = rows[0];
        let account_ref = resolve_doc_account(
            accounts,
            blz,
            row.account_number.as_deref(),
            default_account,
        );
        let source_url = broker_documents::content_source_url("spk-postfach", "", &data);
        let doc_type = account_document_type(&row.title).into();
        let mut covered = HashSet::new();
        covered.insert(row.id.clone());
        return Ok((
            vec![RemoteDocument {
                delivered: String::new(),
                account_ref,
                booking_external_id: None,
                doc_type,
                title: row.title.clone(),
                mime_type: "application/pdf".into(),
                file_name: safe_name,
                bytes: data,
                source_url,
                date: row.date.clone(),
            }],
            covered,
        ));
    }

    // Score every (file, row) pair and assign globally best matches first so
    // an earlier weak match cannot steal a statement row from its true PDF.
    let mut pairs: Vec<(u32, usize, usize)> = Vec::new();
    for (fi, (_, stem, _)) in valid_files.iter().enumerate() {
        for (ri, row) in rows.iter().enumerate() {
            let s = match_score(stem, row);
            if s >= 3 {
                pairs.push((s, fi, ri));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut assigned_row: Vec<Option<usize>> = vec![None; valid_files.len()];
    let mut used_rows: HashSet<usize> = HashSet::new();
    for (_, fi, ri) in pairs {
        if assigned_row[fi].is_none() && used_rows.insert(ri) {
            assigned_row[fi] = Some(ri);
        }
    }

    let mut out = Vec::with_capacity(valid_files.len());
    let mut covered = HashSet::new();
    for ((safe_name, stem, data), matched) in valid_files.into_iter().zip(assigned_row) {
        let (title, date, account_ref) = match matched {
            Some(ri) => {
                let r = rows[ri];
                covered.insert(r.id.clone());
                let acc = resolve_doc_account(
                    accounts,
                    blz,
                    r.account_number.as_deref(),
                    default_account,
                );
                (r.title.clone(), r.date.clone(), acc)
            }
            None => {
                // Multi-file bundle row: inherit date & account from a row whose
                // title is a prefix of the file name (e.g. Kontoeröffnungs-Unterlagen).
                let file_norm = norm_key(&stem);
                let bundle = rows.iter().find(|r| {
                    let t = norm_key(&r.title);
                    t.len() >= 12 && file_norm.contains(&t)
                });
                let (date, account_ref) = bundle
                    .map(|r| {
                        covered.insert(r.id.clone());
                        (
                            r.date.clone(),
                            resolve_doc_account(
                                accounts,
                                blz,
                                r.account_number.as_deref(),
                                default_account,
                            ),
                        )
                    })
                    .unwrap_or_else(|| {
                        let date = crate::dates::find_de_date(&stem.replace('_', "."))
                            .map(crate::dates::iso)
                            .or_else(|| {
                                file_month_year(&file_norm)
                                    .map(|(y, m)| format!("{y:04}-{m:02}-01"))
                            })
                            .unwrap_or_default();
                        let named = file_account(&stem);
                        let acc =
                            resolve_doc_account(accounts, blz, named.as_deref(), default_account);
                        (date, acc)
                    });
                (clean_title(&stem.replace('_', " ")), date, account_ref)
            }
        };
        let source_url = broker_documents::content_source_url("spk-postfach", "", &data);
        let doc_type = account_document_type(&title).into();
        out.push(RemoteDocument {
            delivered: String::new(),
            account_ref,
            booking_external_id: None,
            doc_type,
            title,
            mime_type: "application/pdf".into(),
            file_name: safe_name,
            bytes: data,
            source_url,
            date,
        });
    }
    Ok((out, covered))
}

fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Dokument.pdf".into()
    } else {
        trimmed.into()
    }
}

fn strip_pdf_ext(name: &str) -> &str {
    let split = name.len().saturating_sub(4);
    if name.len() >= 4 && name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(".pdf")
    {
        &name[..split]
    } else {
        name
    }
}

/// NFC-normalised ASCII key: German umlauts transliterated (`ä` -> `ae`, `ß` -> `ss`),
/// lower-cased, non-alphanumerics stripped.
fn norm_key(s: &str) -> String {
    let nfc = ComposingNormalizerBorrowed::new_nfc().normalize(s);
    let mut out = String::with_capacity(nfc.len());
    for c in nfc.chars() {
        match c {
            'ä' | 'Ä' => out.push_str("ae"),
            'ö' | 'Ö' => out.push_str("oe"),
            'ü' | 'Ü' => out.push_str("ue"),
            'ß' => out.push_str("ss"),
            c if c.is_ascii_alphanumeric() => out.push(c.to_ascii_lowercase()),
            _ => {}
        }
    }
    out
}

/// Normalised word tokens (`len >= 4`, excluding generic boilerplate words).
fn norm_tokens(s: &str) -> HashSet<String> {
    let nfc = ComposingNormalizerBorrowed::new_nfc().normalize(s);
    let mut tokens = HashSet::new();
    let mut cur = String::new();
    for c in nfc.chars() {
        match c {
            'ä' | 'Ä' => cur.push_str("ae"),
            'ö' | 'Ö' => cur.push_str("oe"),
            'ü' | 'Ü' => cur.push_str("ue"),
            'ß' => cur.push_str("ss"),
            c if c.is_ascii_alphanumeric() => cur.push(c.to_ascii_lowercase()),
            _ => {
                if cur.len() >= 4 && !matches!(cur.as_str(), "konto" | "vom" | "fuer" | "und") {
                    tokens.insert(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
        }
    }
    if cur.len() >= 4 && !matches!(cur.as_str(), "konto" | "vom" | "fuer" | "und") {
        tokens.insert(cur);
    }
    tokens
}

/// Statement number & year from a row title: `"Kontoauszug 11/2026"` -> `(11, 2026)`.
fn auszug_no(title: &str) -> Option<(u32, i32)> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\d{1,4})\s*/\s*(20\d{2})").expect("valid regex"));
    let c = RE.captures(title)?;
    Some((c[1].parse().ok()?, c[2].parse().ok()?))
}

/// Statement number & year from a Sparkasse file name:
/// `"Konto_0012345678-Auszug_2026_0011"` -> `(11, 2026)`.
fn auszug_file(norm: &str) -> Option<(u32, i32)> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"auszug(20\d{2})(\d{1,4})").expect("valid regex"));
    let c = RE.captures(norm)?;
    Some((c[2].parse().ok()?, c[1].parse().ok()?))
}

fn de_month(norm: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "januar",
        "februar",
        "maerz",
        "april",
        "mai",
        "juni",
        "juli",
        "august",
        "september",
        "oktober",
        "november",
        "dezember",
    ];
    MONTHS
        .iter()
        .position(|m| norm.contains(m))
        .map(|i| i as u32 + 1)
}

fn year_in(norm: &str) -> Option<i32> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"20\d{2}").expect("valid regex"));
    RE.find(norm)?.as_str().parse().ok()
}

/// `(year, month)` from a file name (strictly validating month in `1..=12`).
fn file_month_year(norm: &str) -> Option<(i32, u32)> {
    if let (Some(y), Some(m)) = (year_in(norm), de_month(norm)) {
        return Some((y, m));
    }
    if let Some((num, y)) = auszug_file(norm)
        && (1..=12).contains(&num)
    {
        return Some((y, num));
    }
    None
}

/// Account number from `"Konto_0012345678..."` without leading zeros, or a
/// normalized masked card number (`"1234********5678"`).
fn file_account(stem: &str) -> Option<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)konto[_-]?(\d{5,12})").expect("valid regex"));
    if let Some(cap) = RE.captures(stem) {
        let n = strip_leading_zeros(&cap[1]);
        if !n.is_empty() && n.len() <= 10 {
            return Some(n);
        }
    }
    masked_card_number(stem)
}

fn accounts_compatible(a: &str, b: &str) -> bool {
    a == b
        || (b.contains('*') && matches_masked_card(a, b))
        || (a.contains('*') && matches_masked_card(b, a))
}

fn match_score(file_stem: &str, row: &InboxRow) -> u32 {
    let file = norm_key(file_stem);
    let title = norm_key(&row.title);
    let mut score = 0u32;

    match (file_account(file_stem), row.account_number.as_deref()) {
        // Conflicting account numbers must never match.
        (Some(fa), Some(ra)) if !accounts_compatible(&fa, ra) => return 0,
        (Some(_), Some(_)) => score += 4,
        (None, Some(ra)) if file.contains(ra) => score += 4,
        _ => {}
    }
    if !title.is_empty() {
        if file == title {
            score += 10;
        } else if file.contains(&title) || title.contains(&file) {
            score += 2;
        }
    }
    // Token overlap disambiguates two rows for the same account + month.
    let f_tok = norm_tokens(file_stem);
    let r_tok = norm_tokens(&row.title);
    let shared = f_tok.intersection(&r_tok).count() as u32;
    score += shared.min(4) * 2;

    if let Some((an, ay)) = auszug_no(&row.title)
        && let Some((fn_, fy)) = auszug_file(&file)
        && an == fn_
        && ay == fy
    {
        score += 12;
    }
    if let (Some(fm), Some(fy)) = (de_month(&file), year_in(&file)) {
        if de_month(&title) == Some(fm) && year_in(&title) == Some(fy) {
            score += 8;
        } else if row.date.len() >= 7
            && let (Ok(ry), Ok(rm)) = (row.date[0..4].parse::<i32>(), row.date[5..7].parse::<u32>())
        {
            let prev = if rm == 1 { (ry - 1, 12) } else { (ry, rm - 1) };
            if (fy, fm) == (ry, rm) || (fy, fm) == prev {
                score += 3;
            }
        }
    }
    score
}

// ------------------------------------------------------------------ safe ZIP reader

/// Bounds-checked minimal ZIP reader (stored + deflate via `miniz_oxide`),
/// enforcing per-file (`MAX_DOC_BYTES`), total (`MAX_ZIP_TOTAL_BYTES`), and
/// entry-count (`MAX_ZIP_ENTRIES`) limits.
fn unzip(zip: &[u8]) -> CoreResult<Vec<(String, Vec<u8>)>> {
    let tail_start = zip.len().saturating_sub(65_557);
    let tail = &zip[tail_start..];
    let eocd_rel = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(zip_err)?;
    let eocd = tail
        .get(eocd_rel..eocd_rel.checked_add(22).ok_or_else(zip_err)?)
        .ok_or_else(zip_err)?;
    let count = u16::from_le_bytes([eocd[10], eocd[11]]) as usize;
    if count > MAX_ZIP_ENTRIES {
        return Err(zip_err());
    }
    let mut pos = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as usize;
    let mut total_uncompressed = 0usize;
    let mut out = Vec::with_capacity(count.min(64));

    for _ in 0..count {
        let cd_end = pos.checked_add(46).ok_or_else(zip_err)?;
        let cd = zip.get(pos..cd_end).ok_or_else(zip_err)?;
        if &cd[0..4] != b"PK\x01\x02" {
            return Err(zip_err());
        }
        let flags = u16::from_le_bytes([cd[8], cd[9]]);
        let method = u16::from_le_bytes([cd[10], cd[11]]);
        let comp_size = u32::from_le_bytes([cd[20], cd[21], cd[22], cd[23]]) as usize;
        let uncomp_size = u32::from_le_bytes([cd[24], cd[25], cd[26], cd[27]]) as usize;
        let nlen = u16::from_le_bytes([cd[28], cd[29]]) as usize;
        let xlen = u16::from_le_bytes([cd[30], cd[31]]) as usize;
        let clen = u16::from_le_bytes([cd[32], cd[33]]) as usize;
        let lfh_off = u32::from_le_bytes([cd[42], cd[43], cd[44], cd[45]]) as usize;

        let name_end = cd_end.checked_add(nlen).ok_or_else(zip_err)?;
        let name_bytes = zip.get(cd_end..name_end).ok_or_else(zip_err)?;
        let name = decode_zip_name(name_bytes, (flags & 0x0800) != 0);

        let next_pos = name_end
            .checked_add(xlen)
            .and_then(|v| v.checked_add(clen))
            .ok_or_else(zip_err)?;
        pos = next_pos;

        if name.ends_with('/') {
            continue;
        }
        if uncomp_size > MAX_DOC_BYTES {
            // Isolate oversized entries so other valid PDFs in the archive are
            // still extracted while the oversized row stays uncovered/incomplete.
            crate::depot_debug::log("sparkasse postfach: skipped oversized ZIP entry");
            continue;
        }

        let lfh_end = lfh_off.checked_add(30).ok_or_else(zip_err)?;
        let lfh = zip.get(lfh_off..lfh_end).ok_or_else(zip_err)?;
        if &lfh[0..4] != b"PK\x03\x04" {
            return Err(zip_err());
        }
        let lnlen = u16::from_le_bytes([lfh[26], lfh[27]]) as usize;
        let lxlen = u16::from_le_bytes([lfh[28], lfh[29]]) as usize;
        let data_start = lfh_end
            .checked_add(lnlen)
            .and_then(|v| v.checked_add(lxlen))
            .ok_or_else(zip_err)?;
        let data_end = data_start.checked_add(comp_size).ok_or_else(zip_err)?;
        let raw = zip.get(data_start..data_end).ok_or_else(zip_err)?;

        let bytes = match method {
            0 => {
                if raw.len() > MAX_DOC_BYTES {
                    crate::depot_debug::log("sparkasse postfach: skipped oversized ZIP entry");
                    continue;
                }
                raw.to_vec()
            }
            8 => match miniz_oxide::inflate::decompress_to_vec_with_limit(raw, MAX_DOC_BYTES) {
                Ok(b) => b,
                Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
                    crate::depot_debug::log("sparkasse postfach: skipped oversized ZIP entry");
                    continue;
                }
                Err(_) => return Err(zip_err()),
            },
            _ => return Err(zip_err()),
        };
        total_uncompressed = total_uncompressed
            .checked_add(bytes.len())
            .ok_or_else(zip_err)?;
        if total_uncompressed > MAX_ZIP_TOTAL_BYTES {
            return Err(zip_err());
        }
        out.push((name, bytes));
    }
    Ok(out)
}

fn zip_err() -> CoreError {
    CoreError::protocol(tr("Ungültiges Dokumentenarchiv der Sparkasse."))
}

/// Decodes a ZIP entry name: UTF-8 when general-purpose bit 11 is set, else
/// IBM CP437 (handling German umlauts & `ß` used by legacy ZIP writers).
fn decode_zip_name(raw: &[u8], utf8: bool) -> String {
    if utf8 || std::str::from_utf8(raw).is_ok() {
        return String::from_utf8_lossy(raw).into_owned();
    }
    const CP437_HIGH: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ',
        'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú',
        'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡',
        '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟',
        '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘',
        '┌', '█', '▄', '▌', '▐', '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ',
        '∞', 'φ', 'ε', '∩', '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²',
        '■', '\u{00A0}',
    ];
    raw.iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                CP437_HIGH[(b - 0x80) as usize]
            }
        })
        .collect()
}
