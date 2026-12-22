//! FinTS 3.0 PIN/TAN connector (HBCI+), clean-room implementation of the
//! public DK specification ("FinTS 3.0 Formals", "Sicherheitsverfahren
//! PIN/TAN", "Messages – Multibankfähige Geschäftsvorfälle").
//!
//! Flow:
//!   1. Synchronisation dialog (first run only): HKIDN/HKVVB/HKSYN with
//!      security function 999 -> customer system ID, bank parameters (BPD) and
//!      the TAN methods allowed for this user (code 3920).
//!   2. Authenticated dialog: HKIDN/HKVVB + HKTAN process 4 (PSD2 SCA).
//!      The bank answers with
//!        * 3955 -> decoupled: approve in the app; poll with HKTAN process S
//!        * 0030 -> enter TAN; send HKTAN process 2 + PIN:TAN in HNSHA
//!        * 3076 / success -> no SCA needed.
//!   3. Accounts from the UPD (HIUPD, incl. the business transactions each
//!      account allows) merged with HKSPA; per account only what the bank
//!      allows: HKSAL (balance) and statements via HKCAZ (camt.052, preferred)
//!      or HKKAZ (MT940, fallback). Loan accounts get statements only if their HIUPD allows it.
//!      Depots (Kontoart 30-39/60-69) get their value from HKWPD (MT535 holdings).
//!      Segment versions are negotiated from the BPD ("HIxxxS" parameter
//!      segments): always the highest version both sides support.
//!   4. Any 9xxx return code is reported with the code and the offending
//!      segment ("9050 [HKKAZ #3] Auftragsart wird nicht unterstützt").
//!   5. Transfers: HKCCS (regular SEPA) or HKIPZ (SEPA Instant), each with
//!      HKTAN process 4. An instant transfer the bank does not offer or rejects
//!      (on submission or after the approval) is reported as declined; nothing
//!      is resent automatically. The app may offer a regular transfer, which
//!      is a new order with its own approval. Ambiguous replies and lost
//!      connections after submission mean "outcome unknown".
//!   6. Name check (Verification of Payee), where the BPD (HIVPPS) requires it
//!      for the order: HKVPP goes in front of the order; the bank answers with
//!      HIVPP (VOP-ID + result, possibly after polling). A match continues to
//!      the approval (HKVPA is sent with the TAN). Anything else is shown to
//!      the user; on confirmation, HKVPA + order + HKTAN is sent again. Cancel
//!      ends the dialog without HKVPA, so the order is never approved.
//!
//! The registration-bound product ID is never hardcoded; it comes from
//! Settings (`fints.product_id`).
//!
//! This file holds the connector state, the types the submodules share and the
//! `BankConnector` entry points. The other `impl FinTsConnector` blocks are split
//! by topic: `dialog`, `bpd`, `accounts`, `statements`, `standing`, `transfer`,
//! `debit` and `standing_order`.

mod accounts;
pub mod bank_keys;
mod bpd;
pub(crate) use bpd::IMPLEMENTED as IMPLEMENTED_SEGMENTS;
pub mod camt;
mod debit;
mod dialog;
pub mod keyfile;
pub mod kku;
pub mod mt535;
pub mod mt940;
pub mod pain008;
pub mod product_id;
pub(crate) mod rah10;
mod scheduled;
pub mod sepa;
mod standing;
mod standing_order;
pub(crate) use bpd::offered_tan_functions;
pub(crate) use standing_order::limits_from_state as standing_limits_from_state;
mod statements;
pub mod syntax;
mod transfer;

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use base64::Engine;
use serde::{Deserialize, Serialize};

use self::accounts::{account_label, kind_from_code};
use self::dialog::{
    approval_pending, demands_sca, has_so_prefix, is_comdirect, period_hint,
    tan_beyond_free_period, tan_demanded,
};
use self::syntax::Segment;
use super::{
    BankConnector, BatchTransferJob, Challenge, ChallengeResponse, ConnectContext, DebitJob,
    FetchResult, PayeeMatch, Phase, RemoteAccount, StandingOrderJob, TransferJob, TransferResult,
};
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::models::AccountKind;
use crate::secret::SecretJson;

const COUNTRY: &str = "280";

/// Setting with the TAN method code the user chose for a login (#2047); empty = automatic.
pub(crate) fn tan_function_key(connection_id: i64) -> String {
    format!("fints.tan_function.{connection_id}")
}

/// `state` without its customer system ID, `None` if it holds none: the address that
/// assigned it is no longer used, so the next login synchronises again.
pub(crate) fn without_system_id(state: &SecretJson) -> Option<SecretJson> {
    let mut st: FinTsState = state.decode().ok()?;
    if st.system_id.is_empty() {
        return None;
    }
    st.system_id.clear();
    SecretJson::encode(&st).ok()
}

/// Forgets the customer system IDs of every login of `connector` (one FinTS bank code, so one
/// address) after its address moved (`replacement_for_retired_url`, #1023).
pub(crate) fn forget_system_ids(db: &rusqlite::Connection, connector: &str) -> CoreResult<()> {
    let rows: Vec<(i64, SecretJson)> = db
        .prepare(
            "SELECT id, state_json FROM bank_connections
             WHERE connector = ?1 AND deleted_ms IS NULL",
        )?
        .query_map([connector], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, state) in rows {
        if let Some(state) = without_system_id(&state) {
            crate::vault::connections::store_state(db, id, &state)?;
        }
    }
    Ok(())
}

/// Persisted between syncs (in bank_connections.state_json).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FinTsState {
    system_id: String,
    /// Chosen two-step security function (e.g. "946"), "999" = one-step.
    sec_func: String,
    tan_method_name: String,
    tan_medium: String,
    /// Two-step functions the bank allows this user (3920) with their names, in the bank's
    /// order: what the login falls back to when it refuses our HKTAN (9110, #1641).
    #[serde(default)]
    tan_functions: Vec<(String, String)>,
    /// `sec_func` is the TAN method the user chose for this login (#2047): without that
    /// choice the automatic order picks again.
    #[serde(default)]
    tan_function_chosen: bool,
    /// The bank refuses HKTAN in the dialog init (9110) but takes the init without it under
    /// the two-step signature; orders still carry HKTAN (#1641).
    #[serde(default)]
    init_without_hktan: bool,
    /// Two-step function -> the HITANS version that describes it: HKTAN goes out in that
    /// version (Sparkasse: chipTAN only in v6, v7 only pushTAN; v7 with 913 is 9110, #1641).
    #[serde(default)]
    tan_function_versions: HashMap<String, u32>,
    /// Two-step function -> DK method and app-approval polling limits from HITANS (#2188);
    /// replaced by a new BPD version like `tan_function_versions`.
    #[serde(default)]
    tan_methods: HashMap<String, bpd::TanMethod>,
    /// Supported versions per business transaction (from BPD "...S" segments).
    versions: HashMap<String, Vec<u32>>,
    /// HKxxx -> TAN required (HIPINS).
    tan_required: HashMap<String, bool>,
    /// Jobs the bank answered with a TAN demand (0030) or an app approval (3955/3956) the last time
    /// they were sent outside an approved dialog (#1828). Automatic syncs leave them out.
    #[serde(default)]
    sca_seen: std::collections::BTreeSet<String>,
    /// camt descriptors from HICAZS, best first.
    #[serde(default)]
    camt_formats: Vec<String>,
    /// Statement formats HIEKAS offers per HKEKA version ("1" MT940, "2" ISO 8583, "3" PDF).
    /// Sparkassen offer only MT940 there and PDF through HKEKP (#2575). Replaced by a new BPD version.
    #[serde(default)]
    hkeka_formats: HashMap<u32, Vec<String>>,
    /// Receipt codes (hex) of statements stored with this state; acknowledged
    /// with HKQTG at the next statements fetch, so the bank stops re-sending
    /// them. Saved in the same transaction as the PDFs (`store_fetch`).
    #[serde(default)]
    pending_receipts: Vec<String>,
    /// The bank accepted the TAN medium only as `SO:<name>` (BestSign security
    /// object); the user enters the plain device name.
    #[serde(default)]
    tan_medium_so: bool,
    /// HIKKUS (card transactions): the bank takes no date range / no account.
    #[serde(default)]
    kku_no_date_range: bool,
    #[serde(default)]
    kku_no_account: bool,
    /// HIKKUS: days of card history the bank keeps (0 = unknown).
    #[serde(default)]
    kku_storage_days: i64,
    /// HIKAZS (MT940) / HICAZS (camt): days of bookings the bank keeps (0 = unknown).
    #[serde(default)]
    kaz_storage_days: i64,
    #[serde(default)]
    caz_storage_days: i64,
    /// pain.001 descriptors per transfer transaction (HKCCS/HKIPZ/HKCSE) from the BPD
    /// parameter segments HICCSS / HIIPZS / HICSES and HISPAS. Valid for `bpd_version`:
    /// a new BPD version replaces them (a withdrawn schema must stop being chosen).
    #[serde(default)]
    pain_formats: HashMap<String, Vec<String>>,
    /// BPD version (HIBPA) the `pain_formats` were learned from, "" = unknown.
    #[serde(default)]
    bpd_version: String,
    /// Batch transfer parameters from HICCMS; `None` = not offered.
    #[serde(default)]
    batch_params: Option<transfer::BatchParams>,
    /// Limits for creating and changing standing orders (HICDES / HICDNS).
    #[serde(default)]
    standing_params: standing_order::StandingParams,
    /// Collection parameters per HKDME/HKDMC/HKBME from the BPD (HIDMES, …).
    #[serde(default)]
    debit_params: HashMap<String, debit::DebitParams>,
    /// Payment status report format for the name check (HIVPPS), "" = none.
    #[serde(default)]
    vop_format: String,
    /// Orders that need a name check first (HIVPPS), e.g. HKCCS, HKIPZ.
    #[serde(default)]
    vop_orders: Vec<String>,
    /// The bank rejected the two-step dialog init (900 + HKTAN) with 9010; from then on
    /// the dialog is opened with the one-step function 999 and without HKTAN.
    #[serde(default)]
    single_step: bool,
    /// comdirect: the bank code this login is known under when it differs from
    /// the connector's (taken from an IBAN). Found by [`FinTsConnector::login`]
    /// after a 9210 "Bankleitzahl passt nicht zum Benutzer"; "" = the connector's.
    #[serde(default)]
    login_blz: String,
    /// Sparkasse e-Postfach fallback state (trust cookies + known document ids, #2633).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    postfach: Option<super::sparkasse_postfach::PostfachState>,
    /// Account refs where FinTS confirmed no PDF statements are offered (HIUPD omits
    /// HKEKA/HKEKP, or bank rejected with 9370 or `"Unerlaubter Wert für das
    /// Auszugsformat"`). Lets Sparkasse `StatementsOnly` fetches go directly to the
    /// e-Postfach without opening a FinTS dialog first (#2633).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fints_statements_denied: Vec<String>,
    /// The login's sole Girokonto (if unambiguous), learned from `HIUPD`/account list
    /// so `postfach_only` fetches assign general mailbox notices to it (#2633).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_postfach_account: Option<String>,
    /// Persisted account identities (external_ref, IBAN, account number) from the
    /// last FinTS account list, reused by `postfach_only` fetches (#2633).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    postfach_accounts: Vec<super::sparkasse_postfach::LoginAccount>,
}

/// Account from the user parameter data (HIUPD).
#[derive(Debug, Clone, Default)]
struct UpdAccount {
    iban: String,
    account_number: String,
    sub_account: String,
    blz: String,
    kind_code: u32,
    currency: String,
    owner: String,
    product: String,
    /// Business transactions allowed for this account (empty = unknown, all).
    allowed: HashSet<String>,
}

impl UpdAccount {
    fn allows(&self, tx: &str) -> bool {
        self.allowed.is_empty() || self.allowed.contains(tx)
    }
}

/// Consorsbank (BNP Paribas): see `docs/consorsbank-connector.md`.
const CONSORSBANK_BLZ: &str = "76030080";

/// FinTS date `YYYYMMDD` → `YYYY-MM-DD`; `None` unless exactly 8 digits naming a real day.
fn fints_date(d: &str) -> Option<String> {
    if d.len() != 8 {
        return None;
    }
    crate::dates::parse_yyyymmdd(d).map(crate::dates::iso)
}

#[derive(Debug, Clone)]
struct SepaAccount {
    iban: String,
    bic: String,
    account_number: String,
    sub_account: String,
    blz: String,
    /// The bank wants the account in KTI as IBAN:BIC:Konto:Unterkonto:280:BLZ (Postbank, #1702).
    full_kti: bool,
}

#[derive(Debug, Clone)]
struct BankReply {
    segments: Vec<Segment>,
    /// (code, reference segment number, text, params)
    codes: Vec<(String, Option<u32>, String, Vec<String>)>,
    /// Segment number -> segment id of the request (for error messages).
    sent: HashMap<u32, String>,
}

impl BankReply {
    fn has(&self, code: &str) -> bool {
        self.codes.iter().any(|c| c.0 == code)
    }
    fn code(&self, code: &str) -> Option<&(String, Option<u32>, String, Vec<String>)> {
        self.codes.iter().find(|c| c.0 == code)
    }
    fn errors(&self) -> Vec<&(String, Option<u32>, String, Vec<String>)> {
        self.codes.iter().filter(|c| c.0.starts_with('9')).collect()
    }
    fn first(&self, id: &str) -> Option<&Segment> {
        self.segments.iter().find(|s| s.id() == id)
    }
    fn all<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Segment> + 'a {
        self.segments.iter().filter(move |s| s.id() == id)
    }
    /// "9050 [HKKAZ #3] Auftragsart wird nicht unterstützt"
    fn describe(&self, code: &(String, Option<u32>, String, Vec<String>)) -> String {
        let seg = match code.1 {
            Some(n) => format!(
                "[{} #{n}]",
                self.sent
                    .get(&n)
                    .cloned()
                    .unwrap_or_else(|| "Segment".into())
            ),
            None => "[Nachricht]".into(),
        };
        let params = if code.3.is_empty() {
            String::new()
        } else {
            format!(" ({})", code.3.join(", "))
        };
        format!("{} {} {}{}", code.0, seg, code.2, params)
    }

    fn check(&self) -> CoreResult<()> {
        let errs = self.errors();
        if let Some(e) = errs.first() {
            return Err(CoreError::Bank {
                code: e.0.clone(),
                message: errs
                    .iter()
                    .map(|e| self.describe(e))
                    .collect::<Vec<_>>()
                    .join(" / "),
            });
        }
        Ok(())
    }
}

pub struct FinTsConnector {
    blz: String,
    url: String,
    client: Option<reqwest::Client>,
    rah: Option<rah10::Rah10>,
    requires_rah10: bool,
    rah_stream: Option<tokio::net::TcpStream>,
    dialog_id: String,
    msg_no: u32,
    st: FinTsState,
    task_reference: Option<String>,
    challenge: Option<Challenge>,
    tan_for_next: Option<String>,
    product_id: String,
    product_version: String,
    /// Accounts from the user parameter data (HIUPD).
    upd: Vec<UpdAccount>,
    /// A SEPA transfer (HKCCS/HKIPZ) is awaiting its TAN.
    transferring: bool,
    /// TAN medium name entered by the user (e.g. Postbank BestSign `SO:Gerät`);
    /// wins over the HKTAB lookup.
    tan_medium_override: String,
    /// GroupBanking: names of several active TAN media seen in this login while the user
    /// chose none; the login then ends with the error `TANMEDIUM` (names, one per line).
    tan_media_seen: Vec<String>,
    /// GroupBanking: the app asks for the TAN media list (`fints.ask_tan_media.<id>` = "1",
    /// set after a 9370 without a medium): HKTAB goes out in the authenticated dialog.
    ask_tan_media: bool,
    /// GroupBanking: accounts the app leaves out of this fetch because their own interval
    /// is not due yet (`fints.skip_accounts.<id>`: account labels, one per line).
    skip_accounts: std::collections::HashSet<String>,
    /// TAN method code the user chose for this login (`fints.tan_function.<id>`, #2047);
    /// empty = automatic.
    tan_function_override: String,
    /// The bank answered a statement request with 3997 ("nur teilweise
    /// ausgeführt"): it delivered less than the requested period.
    partial_statements: bool,
    /// A statement request still had pages left after the last one GiroCrab
    /// reads: the list is not complete (#1043).
    truncated_statements: bool,
    /// A TAN or an approval the bank asked for in this dialog was given and accepted (not when
    /// it was only asked, skipped or refused): a later reply without SCA (a further page,
    /// another job) says nothing about the next sync (#1828).
    sca_in_dialog: bool,
    /// HKTAN version of an init that carried HKTAN: the whole dialog keeps it, a version
    /// learned from the init reply's BPD applies from the next dialog on (#2276).
    dialog_hktan_version: Option<u32>,
    /// The user skipped the TAN for this account's bookings (#1828): the late HKSAL is not sent either.
    tan_skipped: bool,
    /// An approval the bank demanded was left out (`SCA_NOT_ASKED`) or waited
    /// for in vain (`3956`) during this fetch (#1997): the result says so, so
    /// the UI keeps its scheduled-sync back-off.
    approval_skipped: bool,
    /// `sca_seen` changed during this connector's requests: a fetch that fails still hands the
    /// state back (`state_after_failed_fetch`, #1828).
    sca_seen_changed: bool,
    /// `st.postfach` trust cookies or `fints_statements_denied` changed during the Sparkasse
    /// e-Postfach fallback: keep them even if a later download step fails (#2633).
    postfach_changed: bool,
    /// `begin()` skipped the FinTS dialog because `StatementsOnly` goes straight to the
    /// Sparkasse e-Postfach fallback (#2633).
    postfach_only: bool,
    /// Optional mock portal for deterministic unit tests of the Sparkasse e-Postfach fallback.
    #[cfg(test)]
    postfach_portal: Option<std::sync::Arc<dyn super::sparkasse_postfach::Portal>>,
    /// Jobs that demanded a TAN or an approval during this connector's requests: another
    /// account's reply without SCA does not forget them in the same fetch (#1828).
    sca_asked: HashSet<String>,
    /// Jobs whose TAN or app approval the bank accepted in this dialog (#1828): an automatic
    /// sync sends their further pages; an approval for one job lets no other job through.
    sca_approved: HashSet<String>,
    /// The state as `begin` read it from storage: a failed fetch keeps only the receipt codes
    /// found here (codes of dropped PDFs must not be stored, #1828).
    stored: FinTsState,
    /// The order was handed to the bank: from here on, an unclear reply or a
    /// lost connection means "result unknown", never "not executed".
    order_submitted: bool,
    result: TransferResult,
    /// The order being sent.
    order: Option<PreparedOrder>,
    /// Segment number of the order in the last order message (the name check
    /// segment shifts it), to read the bank's per-segment confirmation.
    order_seg_no: u32,
    /// VOP-ID from HIVPP, sent back with HKVPA.
    vop_id: Option<Vec<u8>>,
    /// Name matched: send HKVPA along with the TAN.
    vop_with_tan: bool,
    /// Name-check result shown to the user, awaiting confirmation.
    vop_pending: Option<PayeeMatch>,
    /// The bank answered the order with 3091 ("VOP-Ausführungsauftrag nicht
    /// benötigt"): it has accepted the order already and issued its challenge
    /// (the flag says whether that approval is a pending decoupled one). After
    /// the user's confirmation this challenge continues; HKVPA and the order
    /// are not sent again, a second order in the same dialog is rejected.
    vop_resume: Option<(Challenge, bool)>,
    /// The last dialog init was rejected because the bank code does not
    /// belong to this login (9210, see [`blz_mismatch`]).
    blz_rejected: bool,
}

/// A transfer order ready to send (segment number set at send time).
#[derive(Clone)]
struct PreparedOrder {
    seg_id: &'static str,
    kti: String,
    descriptor: &'static str,
    xml: String,
    instant: bool,
    recipient_name: String,
    recipient_iban: String,
    /// HKCCM only: control sum in cents and "one booking per payment".
    batch: Option<(i64, bool)>,
    /// Direct debit batches: (send Summenfeld, send single-booking flag),
    /// from the BPD; `None` = read the transfer `batch_params`.
    debit_layout: Option<(bool, bool)>,
    /// Standing orders (HKCDE/HKCDN/HKCDL): order id and schedule after the pain.001.
    standing: Option<standing_order::StandingTail>,
}

/// Name-check part of an order message.
enum Vop {
    None,
    /// HKVPP + order + HKTAN: the first name check request.
    Check,
    /// HKVPP only, with the polling ID (and the continuation point from
    /// 3040): asks again while the result is pending. Never carries the
    /// order or HKTAN, so polling cannot create a second order.
    Poll {
        polling_id: Vec<u8>,
        touchdown: Option<String>,
    },
    /// HKVPA with the VOP-ID.
    Execute,
}

impl FinTsConnector {
    pub fn new(blz: &str) -> Self {
        FinTsConnector {
            blz: blz.to_string(),
            url: String::new(),
            client: None,
            rah: None,
            requires_rah10: false,
            rah_stream: None,
            dialog_id: "0".into(),
            msg_no: 1,
            st: FinTsState::default(),
            task_reference: None,
            challenge: None,
            tan_for_next: None,
            product_id: String::new(),
            product_version: String::new(),
            upd: Vec::new(),
            transferring: false,
            tan_medium_override: String::new(),
            tan_media_seen: Vec::new(),
            ask_tan_media: false,
            skip_accounts: Default::default(),
            tan_function_override: String::new(),
            partial_statements: false,
            truncated_statements: false,
            sca_in_dialog: false,
            tan_skipped: false,
            approval_skipped: false,
            sca_seen_changed: false,
            postfach_changed: false,
            postfach_only: false,
            #[cfg(test)]
            postfach_portal: None,
            sca_asked: HashSet::new(),
            sca_approved: HashSet::new(),
            dialog_hktan_version: None,
            stored: FinTsState::default(),
            order_submitted: false,
            result: TransferResult::default(),
            order: None,
            order_seg_no: 3,
            vop_id: None,
            vop_with_tan: false,
            vop_pending: None,
            vop_resume: None,
            blz_rejected: false,
        }
    }

    pub fn for_key(key: &str) -> Self {
        let mut connector = Self::new(crate::models::ConnectorKind::fints_blz(key).unwrap_or(""));
        connector.requires_rah10 = key.ends_with(":rah10");
        connector
    }

    /// Portal host for the Sparkasse e-Postfach fallback, if this FinTS login
    /// belongs to a known Sparkasse (#2633).
    fn sparkasse_postfach_host(&self) -> Option<&'static str> {
        super::sparkasse_postfach::portal_for_blz(&self.blz)
    }

    async fn run_sparkasse_postfach(
        &mut self,
        ctx: &ConnectContext,
        host: &str,
        login_accounts: &[super::sparkasse_postfach::LoginAccount],
        wanted_refs: &[&str],
        default_account: Option<&str>,
    ) -> CoreResult<super::sparkasse_postfach::PostfachFetchResult> {
        // Close the FinTS dialog before running HTTP calls or waiting for a pushTAN.
        let sec = self.sec();
        self.end_dialog(ctx, &sec).await;
        let before = self.st.postfach.clone();
        #[cfg(test)]
        let test_portal = self.postfach_portal.clone();
        #[cfg(not(test))]
        let test_portal: Option<std::sync::Arc<dyn super::sparkasse_postfach::Portal>> = None;
        let portal = match test_portal {
            Some(p) => p,
            None => std::sync::Arc::new(super::sparkasse_postfach::HttpPortal::new(host)?),
        };
        let res = super::sparkasse_postfach::fetch_with_portal(
            ctx,
            &self.blz,
            portal.as_ref(),
            login_accounts,
            wanted_refs,
            default_account,
            &mut self.st.postfach,
        )
        .await;
        if self.st.postfach != before {
            self.postfach_changed = true;
        }
        res
    }

    fn note_fints_statements_denied(&mut self, account_ref: &str) {
        if !self
            .st
            .fints_statements_denied
            .iter()
            .any(|r| r == account_ref)
        {
            self.st
                .fints_statements_denied
                .push(account_ref.to_string());
            self.postfach_changed = true;
        }
    }
}

fn to_login_accounts(
    accounts: &[(SepaAccount, Option<UpdAccount>)],
) -> Vec<super::sparkasse_postfach::LoginAccount> {
    accounts
        .iter()
        .map(|(a, _)| {
            super::sparkasse_postfach::LoginAccount::new(
                account_label(a),
                &a.iban,
                &a.account_number,
            )
        })
        .collect()
}

/// The login's sole Girokonto (mirroring `comdirect_postbox::default_account`),
/// or its sole account if there is no Girokonto. Several checking accounts stay
/// `None` so general mailbox notices are never filed on an arbitrary account.
fn default_postfach_account(accounts: &[(SepaAccount, Option<UpdAccount>)]) -> Option<String> {
    let mut checking = accounts
        .iter()
        .filter(|(_, u)| {
            u.as_ref()
                .map(|u| kind_from_code(u.kind_code))
                .unwrap_or(AccountKind::Checking)
                == AccountKind::Checking
        })
        .map(|(a, _)| account_label(a));
    match (checking.next(), checking.next()) {
        (Some(only), None) => Some(only),
        (None, _) if accounts.len() == 1 => accounts.first().map(|(a, _)| account_label(a)),
        _ => None,
    }
}

/// FinTS bank errors on Sparkassen indicating that PDF statements (`HKEKA`/`HKEKP`)
/// are not authorized or PDF format 3 is not offered for this account.
/// `BankReply::check` stores the first message-level code (often `9050`), while
/// segment-level codes such as `9370 [HKEKA #3]` appear in `message`.
/// Non-Sparkasse refusals (including 9130/9140) are surfaced unchanged (#2619).
fn is_sparkasse_statement_unsupported(err: &CoreError) -> bool {
    let CoreError::Bank { code, message } = err else {
        return false;
    };
    let has_code = |c: &str| code == c || message.contains(&format!("{c} ["));
    has_code("9370") || message.contains("Unerlaubter Wert für das Auszugsformat")
}

#[async_trait]
impl BankConnector for FinTsConnector {
    async fn begin(&mut self, ctx: &ConnectContext) -> CoreResult<Phase> {
        let keyfile_setting = format!("fints.rah10.private.{}", ctx.connection_id);
        let keyfile = ctx.setting_or(&keyfile_setting, "");
        if self.requires_rah10 && keyfile.is_empty() {
            return Err(CoreError::MissingSetting {
                key: "RAH-10-Schlüsseldatei fehlt auf diesem Gerät; Zugang hier neu importieren."
                    .into(),
            });
        }
        if self.requires_rah10 {
            let bytes = zeroize::Zeroizing::new(
                base64::engine::general_purpose::STANDARD
                    .decode(keyfile)
                    .map_err(|_| {
                        CoreError::invalid(tr("Ungültige gespeicherte Schlüsseldatei."))
                    })?,
            );
            let mut file = keyfile::KeyFile::open(&bytes, ctx.secret.expose().as_bytes())?;
            let saved = ctx.setting_or(&format!("fints.rah10.bank_keys.{}", ctx.connection_id), "");
            if !saved.is_empty() {
                let keys: bank_keys::SavedBankKeys = serde_json::from_str(saved)?;
                let verified =
                    bank_keys::confirmed_keys(&self.blz, &keys.candidates, &keys.expected)?;
                file.bank_keys.retain(|key| key.blz != self.blz);
                file.bank_keys.extend(verified);
            }
            let first: u64 = ctx
                .setting("fints.rah10.counter_start")?
                .parse()
                .map_err(|_| CoreError::SessionClosed)?;
            self.rah = Some(rah10::Rah10::new(
                file,
                &ctx.login_name,
                first,
                first + 10_000,
            )?);
            if self.rah.as_ref().is_none_or(|r| r.identity.blz != self.blz) {
                return Err(CoreError::SessionClosed);
            }
        } else {
            let url_key = format!("fints.url.{}", self.blz);
            // no address that reaches the bank: it shut down FinTS (#2020)
            if crate::connectors::fints_directory::fints_discontinued(
                &self.blz,
                ctx.setting_or(&url_key, ""),
            ) {
                return Err(CoreError::invalid(tr(
                    "Diese Bank bietet kein FinTS mehr an. Über diesen Zugang lassen sich keine Konten abrufen.",
                )));
            }
            self.url = ctx.setting(&url_key)?.to_string();
        }
        self.product_id = ctx.setting("fints.product_id")?.to_string();
        self.product_version = ctx.setting_or("fints.product_version", "0.1").to_string();
        if ctx.secret.is_empty() {
            return Err(CoreError::Authentication {
                message: tr("PIN ist leer").into(),
            });
        }
        if let Ok(st) = ctx.state.decode::<FinTsState>() {
            self.stored = st.clone();
            self.st = st;
        }
        // comdirect: log in under the bank code found last time (the address
        // above is the same for all of comdirect's codes)
        if self.rah.is_none() && is_comdirect(&self.blz) && is_comdirect(&self.st.login_blz) {
            self.blz = self.st.login_blz.clone();
        }
        if let Some(rah) = &self.rah {
            if self.st.system_id.is_empty() {
                self.st.system_id = rah.identity.system_id.clone();
            }
            self.st.sec_func = "999".into();
        }
        self.tan_medium_override = ctx
            .setting_or(&format!("fints.tan_medium.{}", ctx.connection_id), "")
            .trim()
            .to_string();
        if !self.tan_medium_override.is_empty() {
            self.st.tan_medium =
                if self.st.tan_medium_so && !has_so_prefix(&self.tan_medium_override) {
                    format!("SO:{}", self.tan_medium_override)
                } else {
                    self.tan_medium_override.clone()
                };
        }
        self.ask_tan_media = ctx
            .setting_or(&format!("fints.ask_tan_media.{}", ctx.connection_id), "")
            .trim()
            == "1";
        self.skip_accounts = ctx
            .setting_or(&format!("fints.skip_accounts.{}", ctx.connection_id), "")
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        self.tan_function_override = ctx
            .setting_or(&tan_function_key(ctx.connection_id), "")
            .trim()
            .to_string();
        if self.rah.is_none() {
            self.apply_tan_function_choice();
        }
        // Sparkasse `StatementsOnly` when we already know FinTS does not offer
        // statements for this specific account: skip the FinTS dialog completely
        // and fetch straight from the e-Postfach portal.
        if let super::Documents::StatementsOnly(wanted) = &ctx.documents
            && self.sparkasse_postfach_host().is_some()
            && self.st.fints_statements_denied.iter().any(|r| r == wanted)
        {
            self.postfach_only = true;
            return Ok(Phase::Ready);
        }
        self.login(ctx).await
    }

    async fn respond(
        &mut self,
        ctx: &ConnectContext,
        response: ChallengeResponse,
    ) -> CoreResult<Phase> {
        if let ChallengeResponse::ConfirmPayee = response {
            return self.confirm_payee(ctx).await;
        }
        let task = self
            .task_reference
            .clone()
            .ok_or_else(|| CoreError::protocol("no pending TAN task"))?;
        let sec = self.sec();
        // Name matched: HKVPA (VOP-ID) goes along with the approval.
        let mut payload = Vec::new();
        // Only with the first step after the name check, not with the
        // following decoupled status polls.
        let with_vop = std::mem::take(&mut self.vop_with_tan);
        if with_vop {
            payload.push(self.hkvpa(3)?);
        }
        let n = 3 + payload.len() as u32;
        match response {
            ChallengeResponse::ConfirmPayee => unreachable!(),
            ChallengeResponse::Poll => {
                payload.push(self.hktan_status(n, &task));
                let reply = match self.send(ctx, payload, &sec, None).await {
                    Ok(reply) => reply,
                    Err(e) => {
                        // Der Status-Poll darf nach einem Netzfehler wiederholt werden
                        // (sync_session.rs hält den Login dafür offen): das HKVPA gehört zum
                        // ersten Schritt und muss dann wieder mit.
                        if with_vop {
                            self.vop_with_tan = true;
                        }
                        return Err(e);
                    }
                };
                if approval_pending(&reply) {
                    let c = self.challenge.clone().ok_or(CoreError::SessionClosed)?;
                    return Ok(Phase::Pending(c));
                }
                // accepted by the bank (a refusal returns below, a new TAN or approval
                // demanded is none): this dialog is approved (#1828)
                let accepted = !demands_sca(&reply);
                let phase = self.after_approval(ctx, reply).await?;
                self.sca_in_dialog |= accepted;
                Ok(phase)
            }
            ChallengeResponse::Code(tan) => {
                self.tan_for_next = None;
                payload.push(self.hktan_with_tan(n, &task));
                let reply = self.send(ctx, payload, &sec, Some(tan.expose())).await?;
                let accepted = !demands_sca(&reply);
                let phase = self.after_approval(ctx, reply).await?;
                self.sca_in_dialog |= accepted;
                Ok(phase)
            }
        }
    }

    async fn fetch(&mut self, ctx: &ConnectContext) -> CoreResult<FetchResult> {
        self.approval_skipped = false;
        if self.postfach_only
            && let super::Documents::StatementsOnly(wanted) = &ctx.documents
            && let Some(host) = self.sparkasse_postfach_host()
        {
            let login_accounts = if !self.st.postfach_accounts.is_empty() {
                self.st.postfach_accounts.clone()
            } else if crate::iban::validate_iban(wanted) {
                vec![super::sparkasse_postfach::LoginAccount::new(
                    wanted.clone(),
                    wanted,
                    "",
                )]
            } else {
                let num = wanted.split('-').next().unwrap_or("");
                vec![super::sparkasse_postfach::LoginAccount::new(
                    wanted.clone(),
                    "",
                    num,
                )]
            };
            let default_acc = self.st.default_postfach_account.clone();
            let spk = self
                .run_sparkasse_postfach(
                    ctx,
                    host,
                    &login_accounts,
                    &[wanted.as_str()],
                    default_acc.as_deref(),
                )
                .await?;
            return Ok(FetchResult {
                documents: spk.documents,
                documents_incomplete: spk.incomplete,
                warnings: spk.warnings,
                hints: spk.hints,
                approval_skipped: spk.approval_skipped,
                single_account: true,
                state: Some(SecretJson::encode(&self.st)?),
                ..Default::default()
            });
        }
        let accounts::AccountList {
            accounts,
            error: list_error,
            complete: inventory_complete,
            splits,
        } = self.account_list(ctx).await;
        if self.sparkasse_postfach_host().is_some() && !accounts.is_empty() {
            self.st.default_postfach_account = default_postfach_account(&accounts);
            self.st.postfach_accounts = to_login_accounts(&accounts);
        }
        // A rejected HKSPA only matters when the UPD lists no account either: flatex
        // answers it with 9380 on every sync and serves all accounts anyway (#1083).
        let mut errors: Vec<String> = list_error
            .filter(|_| accounts.is_empty())
            .into_iter()
            .collect();
        let mut result = FetchResult::default();
        let mut ok_any = false;
        // what the bank does not offer: said, but no failure of the sync (#1743)
        let mut not_offered: Vec<String> = Vec::new();
        // a TAN was demanded for more statements than banks serve without one (#1627)
        let mut period_too_long = false;
        // not yet booked entries ("vorgemerkt"), see `camt::HOLD_PREFIX`
        let (mut holds_listed, mut holds_complete) = (false, true);
        // Explicit statements fetch (Vault::fetch_account_statements): HKEKA of one account only.
        let auto_statements = ctx.documents.due_statements();
        if let super::Documents::StatementsOnly(wanted) = &ctx.documents {
            let Some((acc, upd)) = accounts.iter().find(|(a, _)| account_label(a) == *wanted)
            else {
                return Err(CoreError::NotFound {
                    what: trf("Konto {0}", &[wanted]),
                });
            };
            // HKEKA when it offers PDF, else HKEKP (DKB #449, Sparkassen #2575)
            let tx = self.statement_tx();
            let upd_allows = upd.as_ref().map(|u| u.allows(tx.unwrap_or("HKEKA")));
            self.log_statement_support(upd_allows);
            let spk_host = self.sparkasse_postfach_host();
            let fin_ts_tx = tx.filter(|_| upd_allows.unwrap_or(true));
            if let Some(tx) = fin_ts_tx {
                match self.statements_pdf(ctx, acc, wanted).await {
                    Ok(d) => {
                        result.documents = d;
                        result.state = Some(SecretJson::encode(&self.st)?);
                        return Ok(result);
                    }
                    Err(e) if spk_host.is_some() && is_sparkasse_statement_unsupported(&e) => {
                        crate::depot_debug::log(&format!(
                            "statements: {tx} unsupported ({})",
                            e.to_string().chars().take(120).collect::<String>()
                        ));
                    }
                    // A refusal is shown like any other (#2413/#2619).
                    Err(e) => return Err(e),
                }
            } else {
                crate::depot_debug::log("statements: no PDF statements offered for this account");
            }
            if let Some(host) = spk_host {
                self.note_fints_statements_denied(wanted);
                let login_accounts = to_login_accounts(&accounts);
                let default_acc = self.st.default_postfach_account.clone();
                let spk = self
                    .run_sparkasse_postfach(
                        ctx,
                        host,
                        &login_accounts,
                        &[wanted.as_str()],
                        default_acc.as_deref(),
                    )
                    .await?;
                result.documents = spk.documents;
                result.documents_incomplete = spk.incomplete;
                result.warnings = spk.warnings;
                result.hints = spk.hints;
                result.approval_skipped = spk.approval_skipped;
                result.single_account = true;
                result.state = Some(SecretJson::encode(&self.st)?);
                return Ok(result);
            }
            // Not an error (#449), but said as it is (#2280): "no new statements" would
            // suggest that later fetches might bring some.
            result.hints.push(
                tr("Die Bank bietet für dieses Konto keine elektronischen Kontoauszüge per FinTS an.")
                    .into(),
            );
            result.state = Some(SecretJson::encode(&self.st)?);
            return Ok(result);
        }
        // Accounts whose automatic weekly statements fall back to the Sparkasse e-Postfach.
        let mut postfach_due: Vec<String> = Vec::new();
        // One account (#1124): ask the bank only for it.
        let labels: Vec<String> = accounts.iter().map(|(a, _)| account_label(a)).collect();
        let only = ctx.only_among(&labels);
        if inventory_complete && !labels.is_empty() && ctx.only_account.is_none() {
            result.account_inventory = Some(labels.iter().cloned().collect());
        }
        for ((acc, upd), label) in accounts.iter().zip(&labels) {
            // the depot half of one bank entry is read with its cash half, unless switched off
            let with_cash = |o: &str| {
                !ctx.skipped_accounts.contains(label)
                    && splits.iter().any(|s| s.cash == o && s.depot == *label)
            };
            if only.is_some_and(|o| o != label && !with_cash(o)) {
                continue;
            }
            // GroupBanking: not due yet by the app's per-account interval
            if only.is_none() && self.skip_accounts.contains(label) {
                continue;
            }
            let allowed = |tx: &str| upd.as_ref().is_none_or(|u| u.allows(tx));
            let mut kind = upd
                .as_ref()
                .map(|u| kind_from_code(u.kind_code))
                .unwrap_or(AccountKind::Checking);
            // Some banks report depots with a generic Kontoart; trust the product name, unless
            // the bank's list of what the account allows leaves out HKWPD. comdirect's depot
            // (Kontoart 1) allows it (#805); Deutsche Bank's "maxblue Depotkonto" (Kontoart 1,
            // HKCAZ/HKSAL) is the depot's cash account and must not get its holdings (#2040).
            if kind == AccountKind::Checking
                && allowed("HKWPD")
                && (upd
                    .as_ref()
                    .is_some_and(|u| u.product.to_lowercase().contains("depot"))
                    || label.to_lowercase().contains("depot"))
            {
                kind = AccountKind::Brokerage;
            }
            crate::depot_debug::log(&format!(
                "fints account: kind={kind:?} kind_code={:?} allowed=[{}] is_depot={} upd_found={} hkwpd_allowed={} bank_supports_hkwpd={}",
                upd.as_ref().map(|u| u.kind_code),
                upd.as_ref()
                    .map(|u| {
                        let mut a: Vec<&str> = u.allowed.iter().map(String::as_str).collect();
                        a.sort_unstable();
                        a.join(",")
                    })
                    .unwrap_or_default(),
                kind == AccountKind::Brokerage,
                upd.is_some(),
                allowed("HKWPD"),
                self.bank_supports("HKWPD")
            ));
            let mut currency = upd
                .as_ref()
                .map(|u| u.currency.clone())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| "EUR".into());
            let mut balance: Option<i64> = None;
            let mut balance_date = super::today();
            // Holdings asked for and not read, or none offered: no other figure (HKSAL, the
            // closing balance of the bookings) stands in for the value of a depot (#1743).
            let mut depot_value_unknown = false;
            // ... except the HKSAL balance of a Fonds-Depot the bank serves without HKWPD (#2832)
            let mut balance_is_value = false;
            let mut hksal_balance = None;
            // the 0 set here for a debit card (#967) is not the bank's figure
            let mut debit_card = false;

            // --- Balance (HKSAL), only if the account allows it
            let hksal = self.bank_supports("HKSAL") && allowed("HKSAL");
            // #1828: the bank wants a TAN for the balance: the bookings' closing balance may save it
            let balance_late = hksal && self.st.sca_seen.contains("HKSAL");
            if hksal && !balance_late {
                apply_balance(
                    self.balance(ctx, acc).await,
                    label,
                    &mut balance,
                    &mut currency,
                    &mut balance_date,
                    &mut ok_any,
                    &mut errors,
                );
                hksal_balance = balance;
            }

            // --- Depot value (HKWPD / MT535), only for depots that allow it. A Sparkasse
            // lists HKWPD in its BPD but leaves it out of the HIUPD of a Deka depot, and
            // answers it there with 9010 "Konto nicht zugeordnet" (#2778).
            if kind == AccountKind::Brokerage && self.bank_supports("HKWPD") && allowed("HKWPD") {
                match self.holdings(ctx, acc).await {
                    Ok(st) => {
                        crate::depot_debug::log(&format!(
                            "fints holdings parsed: {} positions, value_derivable={}",
                            st.holdings.len(),
                            st.value_cents().is_some()
                        ));
                        // Positions are always kept, even when the total can't be derived.
                        if let Some(c) = st
                            .holdings
                            .iter()
                            .map(|h| h.currency.clone())
                            .find(|c| !c.is_empty())
                        {
                            currency = c;
                        }
                        for h in &st.holdings {
                            result.holdings.push(super::RemoteHolding {
                                classification: Default::default(),
                                direct_crypto: false,

                                account_ref: label.clone(),
                                holding: h.to_model(),
                            });
                        }
                        match st.value_cents() {
                            Some(v) => {
                                balance = Some(v);
                                if let Some(d) = st.latest_date() {
                                    balance_date = d;
                                }
                                ok_any = true;
                            }
                            None => {
                                if !st.holdings.is_empty() {
                                    ok_any = true;
                                }
                                errors.push(trf(
                                    "{0}: Depotbestand (HKWPD) – Wert einzelner Positionen fehlt",
                                    &[&label],
                                ))
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(trf("{0}: Depotbestand (HKWPD) – {1}", &[&label, &e]));
                        depot_value_unknown = true;
                    }
                }
            } else if kind == AccountKind::Brokerage {
                // a depot, by its Kontoart or its product name as it is stored: its value stays
                // as it was, and the user is told (#1743).
                // A hint, not a warning: there is nothing to fix, and a login with only this
                // depot must not fail at every sync.
                depot_value_unknown = true;
                // A Sparkasse's Deka depot (Kontoart 60) allows HKSAL, not HKWPD, and its
                // online banking shows that balance as the depot's value (#2832).
                balance_is_value = upd
                    .as_ref()
                    .is_some_and(|u| (60..=69).contains(&u.kind_code));
                not_offered.push(trf(
                    "{0}: Depotbestand (HKWPD) – von der Bank nicht angeboten",
                    &[&label],
                ));
            }

            // only a TAN skipped for the bookings leaves out the late HKSAL (#1828)
            self.tan_skipped = false;
            // --- Statements: camt (HKCAZ) first, MT940 (HKKAZ) as fallback. Loans are
            // included only when HIUPD permits it (or lists nothing); every request is
            // its own FinTS message, so a 9050 on one loan is just collected in `errors`.
            let mut txs = Vec::new();
            // Cards the bank serves through HKKKU or DKKKU (explicitly allowed in
            // HIUPD). comdirect reports its credit cards with Kontoart 1 (#807);
            // debit cards stay Kontokorrent (#967).
            if let Some(card_tx) = self.card_tx(upd.as_ref()) {
                let product = upd.as_ref().map_or("", |u| u.product.as_str());
                kind = accounts::card_account_kind(kind, &[product, label.as_str()]);
                match self
                    .statements_card(ctx, card_tx, acc, label, &currency)
                    .await
                {
                    Ok((t, bal, all_read)) => {
                        // card holds ("Vorgemerkt", #2113) share the FinTS hold list; an
                        // incomplete card list keeps only the card's holds (#2155)
                        holds_listed = true;
                        let truncated = std::mem::take(&mut self.truncated_statements);
                        if truncated {
                            errors.push(statements::truncated_warning(label));
                        }
                        if all_read && !truncated {
                            // an empty list proves no day: a reply without card data
                            // would otherwise retire every old hold since the start
                            let since = self.card_since(ctx);
                            if !since.is_empty() && !t.is_empty() {
                                result.holds_since.insert(label.clone(), since);
                            }
                        } else {
                            result.holds_incomplete.push(label.clone());
                        }
                        txs = t;
                        if let Some(b) = bal {
                            balance = Some(b.cents);
                            if !b.currency.is_empty() {
                                currency = b.currency;
                            }
                            if !b.date.is_empty() {
                                balance_date = b.date;
                            }
                        }
                        ok_any = true;
                    }
                    Err(e) => {
                        // the card's stored holds stay as they are (#2155)
                        result.holds_incomplete.push(label.clone());
                        errors.push(trf(
                            "{0}: Kartenumsätze ({1}) – {2}",
                            &[&label, &card_tx, &e],
                        ))
                    }
                }
                // a debit card adds nothing to the overview and the totals (#967)
                balance = accounts::card_balance(kind, balance);
                debit_card = kind == AccountKind::Checking;
            } else {
                let can_camt = self.bank_supports("HKCAZ")
                    && allowed("HKCAZ")
                    && !self.st.camt_formats.is_empty();
                let can_mt940 = self.bank_supports("HKKAZ") && allowed("HKKAZ");
                let mut done = false;
                if can_camt {
                    match self.statements_camt(ctx, acc, label).await {
                        Ok((t, closing)) => {
                            holds_listed = true;
                            // Loan sub-accounts ("Darlehen") often answer camt with an empty
                            // list; then MT940 is tried before giving up.
                            let empty_loan = kind == AccountKind::Loan && t.is_empty() && can_mt940;
                            txs = t;
                            if balance.is_none()
                                && let Some(c) = closing
                            {
                                balance = Some(c.cents);
                                if let Some(d) = c.date {
                                    balance_date = d;
                                }
                            }
                            done = !empty_loan;
                            ok_any = true;
                            if std::mem::take(&mut self.truncated_statements) {
                                // unread pages may list holds: the stored ones stay
                                holds_complete = false;
                                errors.push(statements::truncated_warning(label));
                            }
                        }
                        Err(e) => {
                            // the stored holds of this login stay as they are
                            holds_complete = false;
                            // MT940 would only send another TAN to the app (#1083)
                            done = tan_demanded(&e);
                            period_too_long |= tan_beyond_free_period(ctx, &e);
                            errors.push(trf("{0}: Umsätze (HKCAZ/camt.052) – {1}", &[&label, &e]))
                        }
                    }
                }
                if !done && can_mt940 {
                    match self.statements_mt940(ctx, acc, label, &currency).await {
                        Ok((t, closing)) => {
                            if !t.is_empty() || txs.is_empty() {
                                txs = t;
                                result.mt940_accounts.push(label.clone());
                            }
                            if balance.is_none()
                                && let Some(c) = closing
                            {
                                balance = Some(c.cents);
                                if let Some(d) = c.date {
                                    balance_date = d;
                                }
                            }
                            ok_any = true;
                            if std::mem::take(&mut self.partial_statements) {
                                errors.push(trf(
                                    "{0}: Die Bank hat nur einen Teil des angeforderten Zeitraums geliefert (Rückmeldung 3997).",
                                    &[&label],
                                ));
                            }
                            if std::mem::take(&mut self.truncated_statements) {
                                errors.push(statements::truncated_warning(label));
                            }
                        }
                        Err(e) => {
                            period_too_long |= tan_beyond_free_period(ctx, &e);
                            errors.push(trf("{0}: Umsätze (HKKAZ/MT940) – {1}", &[&label, &e]))
                        }
                    }
                }
            }
            // comdirect names no counterparty for Visa debit card payments (#1135);
            // the ids are set by now, so content ids stay as stored
            if is_comdirect(&self.blz) {
                txs.iter_mut()
                    .for_each(super::comdirect::fill_card_merchant);
            }
            result.transactions.extend(txs);
            // A closing balance is no Fonds-Depot's value (#2832): a sync the user started still
            // asks HKSAL. An automatic one would only leave it out and back off (#1828).
            let fonds_value_missing = balance_is_value && ctx.prompt.is_some();
            if balance_late && (balance.is_none() || fonds_value_missing) && !self.tan_skipped {
                apply_balance(
                    self.balance(ctx, acc).await,
                    label,
                    &mut hksal_balance,
                    &mut currency,
                    &mut balance_date,
                    &mut ok_any,
                    &mut errors,
                );
                balance = hksal_balance.or(balance);
            }

            // --- Standing orders (HKCDB), read-only. Sent right after the statements,
            // in the same dialog: a bank that wants SCA for it usually accepts the
            // approval just given. A decoupled (push) approval is handled by `request`.
            if kind == AccountKind::Checking && self.bank_supports("HKCDB") && allowed("HKCDB") {
                match self.standing_orders(ctx, acc, label).await {
                    Ok((orders, unreadable)) => {
                        // read: the warning below must not fail the sync (#1902)
                        ok_any = true;
                        // a list without them would look complete (#1902)
                        if unreadable > 0 {
                            let of = unreadable + orders.len();
                            let what = trf(
                                "{0} von {1} Aufträgen der Bank konnten nicht gelesen werden.",
                                &[&unreadable, &of],
                            );
                            errors.push(trf("{0}: Daueraufträge – {1}", &[&label, &what]));
                        }
                        result.standing_orders.extend(orders);
                        result.standing_orders_fetched.push(label.clone());
                    }
                    // a hint, not a warning (#3310): the stored list stays as it is. The
                    // bank's own wording is kept, it names the code and the segment.
                    Err(e) if standing::refused_for_this_dialog(&e) => {
                        let said = match &e {
                            CoreError::Bank { message, .. } => message.clone(),
                            other => other.to_string(),
                        };
                        not_offered.push(trf(
                            "{0}: Daueraufträge – Die Bank hat diesen Abruf nicht freigegeben ({1}). Die gespeicherten Daueraufträge bleiben unverändert.",
                            &[&label, &said],
                        ));
                    }
                    Err(e) => errors.push(trf("{0}: Daueraufträge – {1}", &[&label, &e])),
                }
            }

            // --- Scheduled transfers (HKCSB), read-only, in the same dialog like the standing
            // orders: orders placed elsewhere show up, and the bank's order id is kept for later.
            if kind == AccountKind::Checking && self.bank_supports("HKCSB") && allowed("HKCSB") {
                match self.scheduled_transfers(ctx, acc, label).await {
                    Ok((orders, unreadable, ended)) => {
                        ok_any = true;
                        if unreadable > 0 {
                            let of = unreadable + orders.len();
                            let what = trf(
                                "{0} von {1} Aufträgen der Bank konnten nicht gelesen werden.",
                                &[&unreadable, &of],
                            );
                            errors.push(trf("{0}: Terminüberweisungen – {1}", &[&label, &what]));
                        }
                        if !ended {
                            let what =
                                tr("Die Bank lieferte die Terminüberweisungen nicht vollständig.");
                            errors.push(trf("{0}: Terminüberweisungen – {1}", &[&label, &what]));
                        }
                        result.scheduled_transfers.extend(orders);
                        // only a complete list settles the orders missing from it (#3660)
                        if unreadable == 0 && ended {
                            result.scheduled_transfers_fetched.push(label.clone());
                        }
                    }
                    Err(e) if scheduled::refused_for_this_dialog(&e) => {
                        let said = match &e {
                            CoreError::Bank { message, .. } => message.clone(),
                            other => other.to_string(),
                        };
                        not_offered.push(trf(
                            "{0}: Terminüberweisungen – Die Bank hat diesen Abruf nicht freigegeben ({1}). Die gespeicherten Terminüberweisungen bleiben unverändert.",
                            &[&label, &said],
                        ));
                    }
                    Err(e) => errors.push(trf("{0}: Terminüberweisungen – {1}", &[&label, &e])),
                }
            }

            // Keep `fints_statements_denied` in sync with HIUPD so Sparkasse accounts
            // without FinTS statements skip FinTS on later "Kontoauszüge abrufen" calls,
            // and clear a denial only when HIUPD explicitly lists `statement_tx()`
            // (an empty HIUPD allowed list is no positive evidence of restored support).
            if self.sparkasse_postfach_host().is_some()
                && let Some(u) = upd.as_ref()
            {
                if !u.allowed.is_empty()
                    && self.statement_tx().is_some_and(|tx| u.allowed.contains(tx))
                {
                    self.st.fints_statements_denied.retain(|r| r != label);
                } else if !self.statement_tx().is_some_and(allowed) {
                    self.note_fints_statements_denied(label);
                }
            }
            // Opt-in (GitHub #57): PDF statements, at most weekly per account. A failure
            // never fails the sync; the explicit fetch reports errors instead.
            if auto_statements.contains(label) {
                let tx = self.statement_tx();
                let upd_ok = tx.is_some_and(allowed);
                self.log_statement_support(Some(upd_ok));
                if upd_ok {
                    let approval_before = self.approval_skipped;
                    match self.statements_pdf(ctx, acc, label).await {
                        Ok(docs) => {
                            crate::depot_debug::log(&format!(
                                "statements: auto fetch ok, {} PDF(s)",
                                docs.len()
                            ));
                            result.documents.extend(docs);
                            result.statements_fetched.push(label.clone());
                        }
                        Err(e) => {
                            if self.sparkasse_postfach_host().is_some()
                                && is_sparkasse_statement_unsupported(&e)
                            {
                                self.note_fints_statements_denied(label);
                                postfach_due.push(label.clone());
                            }
                            crate::depot_debug::log(&format!(
                                "statements: auto fetch failed: {}",
                                e.to_string().chars().take(160).collect::<String>()
                            ));
                        }
                    }
                    // #1997: a skipped automatic statement is only logged, it does not back the scheduled sync off
                    self.approval_skipped = approval_before;
                } else if self.sparkasse_postfach_host().is_some() {
                    postfach_due.push(label.clone());
                }
            }
            if depot_value_unknown {
                balance = hksal_balance.filter(|_| balance_is_value);
            }
            // Not read this time (#1083): the stored balance stays instead of
            // becoming 0. Cards without one get theirs derived when storing.
            if balance.is_none() && kind != AccountKind::CreditCard {
                result.balances_unknown.push(label.clone());
            }
            // also a 0: a settled card must not keep the amount it showed before
            if balance.is_some() && !debit_card {
                result.balances_reported.push(label.clone());
            }
            let name = upd
                .as_ref()
                .map(|u| u.product.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| match kind {
                    AccountKind::Loan => "Darlehen".into(),
                    AccountKind::Savings => "Sparkonto".into(),
                    AccountKind::TimeDeposit => "Festgeld".into(),
                    AccountKind::BuildingSavings => "Bausparvertrag".into(),
                    AccountKind::CreditCard => "Kreditkarte".into(),
                    AccountKind::Brokerage => "Depot".into(),
                    _ => "Girokonto".into(),
                });
            result.accounts.push(RemoteAccount {
                external_ref: label.clone(),
                name,
                owner: upd.as_ref().map(|u| u.owner.clone()).unwrap_or_default(),
                iban: acc.iban.clone(),
                account_number: acc.account_number.clone(),
                currency,
                kind,
                balance_cents: balance.unwrap_or(0),
                balance_date,
            });
        }
        result.depot_splits = splits;
        // said once for the sync, not after every account
        let mut hints: Vec<String> = period_too_long
            .then(|| period_hint().into())
            .into_iter()
            .chain(not_offered)
            .collect();
        if !ok_any && !errors.is_empty() {
            errors.extend(hints);
            // #1997: the app records the 24-h back-off only from codes that name
            // the approval ("SCA", "0030", "3956"). A scheduled sync whose jobs
            // were all left out must not come back as the aggregate code, or it
            // would log in to the bank again at every interval.
            let code = if self.approval_skipped {
                dialog::SCA_NOT_ASKED
            } else {
                "FinTS"
            };
            return Err(CoreError::Bank {
                code: code.into(),
                message: errors.join(" / "),
            });
        }
        // Something worked: the sync is done, and says what did not (#1083).
        // Auto-statements in a regular sync only contact the Sparkasse e-Postfach
        // when a trust cookie is already present, so manual account refreshes never
        // surprise the user with a web-portal pushTAN; initial authorization happens
        // through explicit "Kontoauszüge abrufen" (`StatementsOnly`).
        if !postfach_due.is_empty()
            && let Some(host) = self.sparkasse_postfach_host()
        {
            let has_trust = self
                .st
                .postfach
                .as_ref()
                .is_some_and(super::sparkasse_postfach::PostfachState::has_trust_cookie);
            if has_trust {
                let login_accounts = to_login_accounts(&accounts);
                let wanted: Vec<&str> = postfach_due.iter().map(String::as_str).collect();
                let default_acc = self.st.default_postfach_account.clone();
                match self
                    .run_sparkasse_postfach(
                        ctx,
                        host,
                        &login_accounts,
                        &wanted,
                        default_acc.as_deref(),
                    )
                    .await
                {
                    Ok(spk) => {
                        result.documents.extend(spk.documents);
                        result.documents_incomplete |= spk.incomplete;
                        let had_warnings = !spk.warnings.is_empty();
                        errors.extend(spk.warnings);
                        if spk.incomplete && !had_warnings {
                            errors.push(
                                tr("Nicht alle Postfach-Dokumente konnten heruntergeladen werden – bitte erneut abrufen.")
                                    .into(),
                            );
                        }
                        if spk.approval_skipped {
                            // Stale trust cookie was cleared on skip; surface the hint once
                            // without setting `result.approval_skipped` (#2125).
                            hints.extend(spk.hints);
                        } else if spk.fetched && !spk.incomplete {
                            result.statements_fetched.extend(postfach_due);
                        }
                    }
                    Err(e) => {
                        result.documents_incomplete = true;
                        errors.push(trf(
                            "Postfach-Dokumente konnten nicht geladen werden: {0}",
                            &[&e.to_string()],
                        ));
                        crate::depot_debug::log(&format!(
                            "statements: sparkasse postfach auto fetch failed: {}",
                            e.to_string().chars().take(160).collect::<String>()
                        ));
                    }
                }
            } else {
                crate::depot_debug::log(
                    "statements: sparkasse postfach auto fetch skipped (no trust cookie)",
                );
            }
        }
        result.warnings = errors;
        result.hints = hints;
        result.approval_skipped = self.approval_skipped;
        // Claim the hold list as complete only when every camt request worked.
        if holds_listed && holds_complete {
            result.hold_prefix = Some(camt::HOLD_PREFIX.into());
        }
        result.state = Some(SecretJson::encode(&self.st)?);
        Ok(result)
    }

    async fn finish(&mut self, ctx: &ConnectContext) {
        let sec = self.sec();
        self.end_dialog(ctx, &sec).await;
    }

    /// A bank that wants a TAN for every job fails the whole fetch (nothing was read), and the
    /// next automatic sync would send the same jobs again: the jobs this fetch found out about
    /// are kept (#1828). So are the TAN methods the login learned: after a failed first fetch
    /// the user can choose another one before the next (#2047, #1023). Receipt codes and
    /// e-Postfach document ids that are new since `begin` are dropped: their PDFs went with
    /// the error, so they must never be acknowledged or marked known.
    fn state_after_failed_fetch(&self) -> Option<SecretJson> {
        let tan_functions_changed = self.st.tan_functions != self.stored.tan_functions;
        if !self.sca_seen_changed && !self.postfach_changed && !tan_functions_changed {
            return None;
        }
        let mut kept = self.st.clone();
        kept.pending_receipts
            .retain(|code| self.stored.pending_receipts.contains(code));
        if let Some(pf) = kept.postfach.as_mut() {
            pf.documents = self
                .stored
                .postfach
                .as_ref()
                .map(|s| s.documents.clone())
                .unwrap_or_default();
        }
        SecretJson::encode(&kept).ok()
    }

    async fn send_transfer(
        &mut self,
        ctx: &ConnectContext,
        job: &TransferJob,
    ) -> CoreResult<Phase> {
        if self.rah.is_some() {
            return Err(CoreError::invalid(tr(
                "RAH-10 unterstützt zunächst nur Kontoabrufe.",
            )));
        }
        self.begin_order();
        let r = self.start_transfer(ctx, job).await;
        if r.is_err() {
            self.transferring = false;
        }
        r
    }

    async fn send_batch_transfer(
        &mut self,
        ctx: &ConnectContext,
        job: &BatchTransferJob,
    ) -> CoreResult<Phase> {
        self.begin_order();
        let r = self.start_batch(ctx, job).await;
        if r.is_err() {
            self.transferring = false;
        }
        r
    }

    async fn send_standing_order(
        &mut self,
        ctx: &ConnectContext,
        job: &StandingOrderJob,
    ) -> CoreResult<Phase> {
        self.begin_order();
        let r = self.start_standing_order(ctx, job).await;
        if r.is_err() {
            self.transferring = false;
        }
        r
    }

    async fn send_direct_debit(
        &mut self,
        ctx: &ConnectContext,
        job: &DebitJob,
    ) -> CoreResult<Phase> {
        self.begin_order();
        let r = self.start_direct_debit(ctx, job).await;
        if r.is_err() {
            self.transferring = false;
        }
        r
    }

    fn transfer_result(&self) -> TransferResult {
        self.result.clone()
    }

    fn order_submitted(&self) -> bool {
        self.order_submitted
    }
}

#[cfg(test)]
mod invariant_tests;
/// Takes the answer of an `HKSAL` request into the account's balance, or its error into `errors`.
#[allow(clippy::too_many_arguments)]
fn apply_balance(
    read: CoreResult<Option<(i64, String, String)>>,
    label: &str,
    balance: &mut Option<i64>,
    currency: &mut String,
    date: &mut String,
    ok_any: &mut bool,
    errors: &mut Vec<String>,
) {
    match read {
        Ok(Some((b, cur, d))) => {
            *balance = Some(b);
            *currency = cur;
            *date = d;
            *ok_any = true;
        }
        Ok(None) => {}
        Err(e) => errors.push(trf("{0}: Saldo – {1}", &[&label, &e])),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sca_seen_tests {
    use super::*;

    fn reply(codes: &[&str]) -> BankReply {
        BankReply {
            segments: Vec::new(),
            codes: codes
                .iter()
                .map(|c| (c.to_string(), Some(3), String::new(), Vec::new()))
                .collect(),
            sent: HashMap::new(),
        }
    }

    #[test]
    fn a_failed_fetch_keeps_the_learned_tan_jobs_but_no_new_receipt_codes() {
        let mut c = FinTsConnector::new("12345678");
        c.stored.pending_receipts = vec!["aa".into()];
        c.st = c.stored.clone();
        // a PDF page read before the error: its receipt code went into the state
        c.st.pending_receipts.push("bb".into());
        assert!(c.learn_sca("HKCAZ", &reply(&["0030"])));
        let kept: FinTsState = c
            .state_after_failed_fetch()
            .expect("sca_seen changed")
            .decode::<FinTsState>()
            .unwrap();
        assert!(kept.sca_seen.contains("HKCAZ"));
        assert_eq!(kept.pending_receipts, vec!["aa".to_string()]);
    }

    #[test]
    fn a_failed_fetch_that_learned_nothing_stores_nothing() {
        let c = FinTsConnector::new("12345678");
        assert!(c.state_after_failed_fetch().is_none());
    }

    #[test]
    fn a_reply_without_sca_forgets_a_job_from_an_earlier_fetch() {
        let mut c = FinTsConnector::new("12345678");
        c.st.sca_seen.insert("HKSAL".into());
        assert!(!c.learn_sca("HKSAL", &reply(&["0020"])));
        assert!(!c.st.sca_seen.contains("HKSAL"));
        assert!(c.sca_seen_changed);
    }

    #[test]
    fn another_account_without_sca_does_not_forget_a_job_that_asked_in_this_fetch() {
        let mut c = FinTsConnector::new("12345678");
        assert!(c.learn_sca("HKCAZ", &reply(&["0030"])));
        assert!(!c.learn_sca("HKCAZ", &reply(&["0020"])));
        assert!(c.st.sca_seen.contains("HKCAZ"));
    }

    #[test]
    fn a_status_reply_that_asks_for_a_tan_again_is_no_approval() {
        // ends the polling (not pending) but must not mark the dialog approved
        let r = reply(&["0010", "0030"]);
        assert!(!dialog::approval_pending(&r));
        assert!(dialog::demands_sca(&r));
    }
}
