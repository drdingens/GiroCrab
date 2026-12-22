//! MoneyMoney migration straight from MoneyMoney's own SQLCipher database.
//!
//! The file is opened **read-only** with the MoneyMoney password (SQLCipher
//! defaults, fallback `cipher_compatibility = 3` for older versions); nothing is
//! ever written to it. Only explicit, harmless columns are selected – login
//! secrets (`banks.credential`, keys, BPD/UPD, `accounts.cred` …) are never
//! read, and neither is the `pins` table.
//!
//! Bookings go through the same pipeline as the CSV/XML import
//! ([`moneymoney_import::merge_rows`]): fingerprint de-duplication, category
//! tree, notes. Accounts are recognised again by IBAN or by the stored
//! MoneyMoney account id, so a second run changes nothing.
//!
//! Balance: MoneyMoney keeps the balance it displays in `accounts.balances`
//! (a length-prefixed text blob such as `11:4094.320000,3:EUR,`); that value is
//! used whenever present (it is the only source for depots, which have no
//! bookings). Without it: `balance = initial balance + Σ booked bookings`,
//! where the initial balance is the newest `balances.initial_balance` row of
//! the account/currency (then only bookings from its date on are added),
//! falling back to `accounts.initial_balance` (all bookings). Only bookings in
//! the account currency count. Pending
//! bookings (`booked = 0`) are neither imported nor counted – GiroCrab has no
//! "vorgemerkt" state and the bank delivers them again once they are booked.
//!
//! Depots: the positions in `securities` (ISIN, quantity, price, cost basis,
//! value) are copied into `holdings`, replacing earlier positions of the same
//! account on every run.
//!
//! Statements and bank documents: the `statements` table only lists them
//! (account, bank folder, file name, date, SHA-256); the PDFs are plain files
//! in `Statements/<bank folder>/` next to the database. So the import takes
//! either MoneyMoney's data folder (database and PDFs are found in it) or a
//! single database file, e.g. a backup, plus optionally a folder with the
//! PDFs. A file is looked up by its original path, then by its name, then by
//! its SHA-256 anywhere in that folder – a renamed or re-sorted manual backup
//! still matches, and a wrong file never does. Files are read one at a time.
//!
//! Transfer templates: rows of type 12 in `payments`, see [`templates`]; the
//! blobs of sent orders in that table are never read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use zeroize::Zeroizing;

use super::moneymoney_import::{
    KnownKeys, MmRow, MmSplit, Stats, categories_named, find_or_create_category, merge_rows,
    with_known_parts,
};
use crate::asset_classification::{AssetClass, ClassificationValues, InstrumentKind};
use crate::connectors::bank_directory::{self, Psd2Bank, match_psd2_bank, psd2_catalog};
use crate::connectors::fints_directory::{MILES_AND_MORE_BLZ, digits};
use crate::connectors::group_for;
use crate::dates::now_ms;
use crate::depot_values::observations::{self, ObservedValue};
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::iban::{normalize_iban, validate_iban};
use crate::models::{AccountKind, ConnectorKind, Holding};
use crate::money::format_cents;
use crate::secret::SecretString;
use crate::sync_log::SyncLogOutcome;
use crate::vault::Vault;

mod templates;
use templates::SrcTemplate;

/// `accounts.external_ref` prefix of accounts created by this importer.
const EXT_PREFIX: &str = "moneymoney-db:";

/// Bit of `accounts.refresh` that MoneyMoney sets for a closed account
/// (found with a real database: ticking and unticking the checkbox flips only it).
const MM_CLOSED: i64 = 16;

/// Imported accounts whose archive state nobody chose (`accounts.archive_unknown`, ordered by
/// id): the next import gives them MoneyMoney's. The #998 repair (schema step 38) reactivates
/// accounts the import of v0.8.5 archived wrongly, and some of them are closed in MoneyMoney
/// after all. Until then a sync's takeover prefers the other accounts (#816). The mark belongs
/// to the archive state: the vault merge carries it with `archived_ms`, and every archive
/// choice ends it ([`crate::user_groups::set_archived_inner`]).
pub(crate) fn archive_unknown(conn: &Connection) -> CoreResult<Vec<i64>> {
    Ok(conn
        .prepare("SELECT id FROM accounts WHERE archive_unknown != 0 ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Marks `ids` as step 38 does (tests set the state up with it).
#[cfg(test)]
pub(crate) fn note_archive_unknown(conn: &Connection, ids: &[i64]) -> CoreResult<()> {
    for id in ids {
        conn.execute(
            "UPDATE accounts SET archive_unknown = 1 WHERE id = ?1",
            [id],
        )?;
    }
    Ok(())
}

/// Archives an account closed in MoneyMoney (offline, stays readable).
fn archive_closed(conn: &Connection, account_id: i64) -> CoreResult<()> {
    crate::user_groups::set_archived_inner(conn, account_id, true)?;
    Ok(())
}

// ------------------------------------------------------------------ FFI types

/// One MoneyMoney account as found in the database.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbAccount {
    pub mm_id: i64,
    pub name: String,
    pub iban: String,
    pub account_number: String,
    pub currency: String,
    pub bank_code: String,
    pub bank_name: String,
    pub owner: String,
    /// MoneyMoney sidebar group (taken over with `import_groups`); nested
    /// groups as a path, e.g. "Immobilien › ETW Neckarsulm".
    pub group_name: String,
    pub mm_bank_id: Option<i64>,
    pub is_portfolio: bool,
    /// Best guess; the user can override it per account.
    pub suggested_kind: AccountKind,
    /// GiroCrab account with the same IBAN (or imported from this MoneyMoney
    /// account before) – the suggested merge target.
    pub existing_account_id: Option<i64>,
    pub existing_account_name: Option<String>,
    /// The IBAN fits several GiroCrab accounts equally well, or one that MoneyMoney accounts
    /// in other currencies fit too (#1993): no suggestion, the user picks the target, a new
    /// account or leaves the account out.
    #[uniffi(default = false)]
    pub target_needs_choice: bool,
    /// Booked bookings that would be imported (a split booking once, #877).
    pub booking_count: u32,
    /// Bookings with confidently recognised source text changes at the suggested target.
    #[uniffi(default = 0)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub changed_booking_count: u32,
    /// Bookings unmatched at the suggested target.
    #[uniffi(default = 0)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub new_booking_count: u32,
    /// Pending (vorgemerkte) bookings – not imported.
    pub pending_count: u32,
    /// Securities positions (depots) that would be imported.
    pub holding_count: u32,
    /// Values of the depot history (total and positions per day) that would be imported.
    #[uniffi(default = 0)]
    pub value_history_count: u32,
    pub notes_count: u32,
    pub first_date: Option<String>,
    pub last_date: Option<String>,
    /// Statements / bank documents MoneyMoney lists for this account.
    pub statement_count: u32,
    /// Balance GiroCrab will show (see module docs for the assumption).
    pub computed_balance_cents: i64,
    /// Where the starting value of the balance came from (German, for the UI).
    pub balance_source: String,
    /// Closed in MoneyMoney: imported archived. A login whose imported
    /// accounts are all closed gets no connection unless chosen (#1437).
    pub closed: bool,
    /// The live account an earlier import created or was folded into.
    pub reused_account_id: Option<i64>,
    /// Category paths that name no single category only because of this account's
    /// bookings (the transfer category of its uncategorised own-account bookings):
    /// like `MoneyMoneyDbPreview::ambiguous_category_paths`, but only while the
    /// account is imported (#2133).
    #[uniffi(default = [])]
    #[cfg_attr(feature = "serde", serde(default))]
    pub ambiguous_category_paths: Vec<String>,
}

/// One bank login in MoneyMoney. Secrets are never part of this record.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbBank {
    pub mm_id: i64,
    pub bank_code: String,
    pub name: String,
    pub login_name: String,
    pub customer_id: String,
    /// GiroCrab connector for this bank, `None` = not supported (skipped).
    pub connector: Option<ConnectorKind>,
    pub existing_connection_id: Option<i64>,
    pub account_count: u32,
    /// Every way GiroCrab can connect to this bank, best first: FinTS, then
    /// the bank's own API, then Enable Banking (from the PSD2 catalogue; the
    /// app may add one from the live list, `match_psd2_bank_by_name`). The
    /// first entry is the default. Empty = not supported.
    pub connection_options: Vec<MoneyMoneyDbConnectionOption>,
}

/// How a bank login is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MoneyMoneyDbConnectionVia {
    FinTs,
    /// The bank's own API (comdirect, bunq, PayPal, Trade Republic, …).
    OwnApi,
    /// PSD2 through the user's Enable Banking application.
    EnableBanking,
}

/// One way to connect a bank login.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbConnectionOption {
    pub via: MoneyMoneyDbConnectionVia,
    pub connector: ConnectorKind,
    /// Connector key as stored (`fints:<blz>`, `comdirect`,
    /// `enablebanking:<CC>:<bank>`).
    pub key: String,
    /// The Enable Banking bank (only for `EnableBanking`).
    pub psd2_bank: Option<Psd2Bank>,
}

impl MoneyMoneyDbConnectionOption {
    fn direct(kind: ConnectorKind, key: String) -> Self {
        let via = match kind {
            ConnectorKind::FinTsGeneric
            | ConnectorKind::VolksbankKasselGoettingen
            | ConnectorKind::Direkt1822 => MoneyMoneyDbConnectionVia::FinTs,
            ConnectorKind::EnableBanking => MoneyMoneyDbConnectionVia::EnableBanking,
            _ => MoneyMoneyDbConnectionVia::OwnApi,
        };
        Self {
            via,
            connector: kind,
            key,
            psd2_bank: None,
        }
    }

    fn enable_banking(bank: Psd2Bank) -> Self {
        Self {
            via: MoneyMoneyDbConnectionVia::EnableBanking,
            connector: ConnectorKind::EnableBanking,
            key: ConnectorKind::enable_banking_key(&bank.country, &bank.aspsp),
            psd2_bank: Some(bank),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbPreview {
    pub accounts: Vec<MoneyMoneyDbAccount>,
    pub banks: Vec<MoneyMoneyDbBank>,
    /// Category paths ("Haushalt › Lebensmittel").
    pub category_paths: Vec<String>,
    pub total_bookings: u32,
    pub pending_bookings: u32,
    pub notes_count: u32,
    /// Parts of split bookings imported as bookings of their own (#877): their
    /// sum differs from the split booking's, a part has another currency, or the
    /// split booking itself is not imported (pending).
    pub split_parts: u32,
    pub date_range_start: Option<String>,
    pub date_range_end: Option<String>,
    /// The vault has no bookings yet, so MoneyMoney's categories replace
    /// GiroCrab's starter categories (and their rules) instead of being added.
    pub replaces_starter_categories: bool,
    /// Category paths shared by multiple source categories, a source category and
    /// a source group, or multiple vault categories when keeping the vault's tree.
    /// The import compares names ignoring case and refuses these paths while
    /// categories are imported (#1992, #2229). Paths that only some accounts'
    /// bookings use are in `MoneyMoneyDbAccount::ambiguous_category_paths`.
    pub ambiguous_category_paths: Vec<String>,
    /// Every category of the database in MoneyMoney order, with what its
    /// bookings look like, for checking and reordering them before the
    /// import (#2260). Duplicates are separate entries.
    #[uniffi(default = [])]
    #[cfg_attr(feature = "serde", serde(default))]
    pub categories: Vec<MoneyMoneyDbCategory>,
    /// Paths of the database's category groups, outermost first, including
    /// empty ones: where `category_edits` can move a category (#2260).
    #[uniffi(default = [])]
    #[cfg_attr(feature = "serde", serde(default))]
    pub category_group_paths: Vec<Vec<String>>,
    /// The database file that was read (inside the folder, if one was given).
    pub database_path: String,
    /// Statements / bank documents (PDF) listed in the database.
    pub statement_count: u32,
    /// Folder the PDFs are taken from: the one passed in, else `Statements`
    /// in the MoneyMoney folder. `None` = no folder, documents are left out.
    pub statements_dir: Option<String>,
    /// Of `statement_count`, files found in `statements_dir` …
    pub statements_found: u32,
    /// … and their total size in bytes.
    pub statements_bytes: u64,
    /// File names of the listed PDFs found nowhere (each once), for a search
    /// on the computer whose hits go to `extra_statement_files` (#2260).
    #[cfg_attr(feature = "serde", serde(default))]
    pub missing_statement_filenames: Vec<String>,
    /// Transfer templates GiroCrab can take over (recipient and valid IBAN,
    /// euro).
    pub transfer_template_count: u32,
    /// GiroCrab accounts an earlier import created and still owns. An account imported
    /// into a new one or one of these links its login; one merged into a bank-synced
    /// account brings its bookings only, and its login gets no connection for it (#1437).
    pub owned_account_ids: Vec<i64>,
    /// Those of [`Self::owned_account_ids`] already under a bank login: only their own
    /// MoneyMoney account (`reused_account_id`) links them again, another one merged
    /// into them leaves them where they are.
    pub connected_account_ids: Vec<i64>,
}

/// One category of the database (#2260). Two categories with the same path
/// are told apart by `source_id` and by their bookings.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbCategory {
    /// The category's row in the database; `MoneyMoneyDbCategoryEdit` names it by this.
    pub source_id: i64,
    /// Its path, outermost group first.
    pub path: Vec<String>,
    /// Bookings of the database in it (split parts and pending ones included).
    pub booking_count: u32,
    pub first_date: Option<String>,
    pub last_date: Option<String>,
    /// It has an assignment rule the import takes over.
    pub has_rule: bool,
    /// Accounts with bookings in it, the most bookings first. The editor
    /// sums them per account group (`MoneyMoneyDbAccount::group_name`).
    pub accounts: Vec<MoneyMoneyDbCategoryAccount>,
    /// The most frequent counterparties of its bookings (at most 3).
    pub counterparties: Vec<String>,
}

/// Bookings of one category in one account of the database (#2260).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbCategoryAccount {
    /// `MoneyMoneyDbAccount::mm_id`
    pub mm_id: i64,
    pub booking_count: u32,
}

/// Where one category of the database goes (#2260): its new path, outermost
/// group first. Groups missing in the vault are created. Its bookings, rule,
/// colour and role go with it. The import still refuses paths that name no
/// single category afterwards (#1992).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbCategoryEdit {
    /// `MoneyMoneyDbCategory::source_id`
    pub source_id: i64,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbAccountChoice {
    pub mm_id: i64,
    pub import: bool,
    pub kind: AccountKind,
    /// `None` = new account. A live previous target must be selected explicitly.
    pub target_account_id: Option<i64>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbImportOptions {
    /// Accounts not listed here are not imported.
    pub accounts: Vec<MoneyMoneyDbAccountChoice>,
    pub import_categories: bool,
    pub import_notes: bool,
    pub create_connections: bool,
    /// Put the accounts into GiroCrab groups named like their MoneyMoney
    /// groups (created if missing, nested and ordered like in MoneyMoney).
    /// Accounts the user already placed keep their group (or "Ohne
    /// Gruppe"); groups that already exist stay where the user put them.
    pub import_groups: bool,
    /// Copy statements / bank documents (PDF) into the document archive.
    pub import_statements: bool,
    /// Folder with the PDFs, for a database without MoneyMoney's folder
    /// around it (backup). `None` = `Statements` in the MoneyMoney folder.
    pub statements_dir: Option<String>,
    /// How to connect each bank login (only with `create_connections`). A
    /// bank without an entry gets its default (FinTS / own API; never
    /// Enable Banking unasked).
    pub bank_choices: Vec<MoneyMoneyDbBankChoice>,
    /// Take over MoneyMoney's transfer templates (recipient, IBAN, BIC,
    /// amount, purpose). A template that already exists is left alone.
    pub import_transfer_templates: bool,
    /// Single PDFs found elsewhere on the computer (#2260), e.g. by a search
    /// for `MoneyMoneyDbPreview::missing_statement_filenames`. A listed
    /// document takes one with its file name (ignoring case and accents)
    /// whose checksum matches; several of the same name are each checked.
    #[cfg_attr(feature = "serde", serde(default))]
    pub extra_statement_files: Vec<String>,
    /// New paths for categories of the database (#2260), only with
    /// `import_categories`. Categories without an entry keep theirs.
    #[uniffi(default = [])]
    #[cfg_attr(feature = "serde", serde(default))]
    pub category_edits: Vec<MoneyMoneyDbCategoryEdit>,
}

/// The connection chosen for one MoneyMoney bank login.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbBankChoice {
    pub mm_bank_id: i64,
    /// `None` = don't set up a connection for this login.
    pub connection: Option<MoneyMoneyDbConnectionOption>,
}

/// An Enable Banking connection the import set up, with the accounts that
/// must be linked to the user's Enable Banking application before the
/// first consent (restricted applications only see linked accounts).
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbPsd2Connection {
    pub connection_id: i64,
    pub bank_name: String,
    /// `false`: the connection existed already (an earlier import or set up
    /// by hand).
    pub created: bool,
    pub accounts: Vec<MoneyMoneyDbPsd2Account>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbPsd2Account {
    pub name: String,
    pub iban: String,
    pub account_number: String,
}

/// Check of one imported account after the import: does GiroCrab now hold
/// what MoneyMoney showed? Read back from the vault, independent of the
/// import's own counting.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbAccountCheck {
    pub mm_id: i64,
    pub account_id: i64,
    pub name: String,
    pub currency: String,
    /// Booked bookings MoneyMoney has for the account (a split booking once,
    /// #877) – what the import had to bring over.
    pub mm_bookings: u32,
    /// Of those, found in the GiroCrab account.
    pub found_bookings: u32,
    /// Of those, found but deleted in GiroCrab earlier (they stay deleted).
    pub deleted_bookings: u32,
    /// Bookings in the GiroCrab account that MoneyMoney doesn't have (e.g.
    /// fetched from the bank before) – informational.
    pub other_bookings: u32,
    /// Balance as MoneyMoney shows it (or computed, see `mm_balance_shown`).
    pub mm_balance_cents: i64,
    /// `mm_balance_cents` is MoneyMoney's own displayed balance; `false` =
    /// computed from opening balance + bookings.
    pub mm_balance_shown: bool,
    pub girocrab_balance_cents: i64,
    /// The account is synced with a bank in GiroCrab, which keeps the
    /// bank's balance – a difference is expected then.
    pub balance_from_bank: bool,
    /// Every MoneyMoney booking is there and the balances agree (or the
    /// balance comes from the bank).
    pub ok: bool,
}

/// Why a booking of the database did not come over as MoneyMoney has it.
///
/// The parts of a split booking come as bookings of their own, unless the booking is
/// in the account already, taken whole by an earlier import: then they stay out. The
/// kind names the cause in both cases; that the parts stayed out says only the
/// Abrufprotokoll (`issues_note`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MoneyMoneyDbIssueKind {
    /// No readable date or amount: not imported.
    MissingDateOrAmount,
    /// The parts of a split booking do not add up to it: the parts are imported as
    /// bookings of their own (#877).
    SplitSumDiffers,
    /// A part of a split booking is in another currency: parts as bookings of their own.
    SplitCurrencyDiffers,
    /// The split booking itself is not imported (pending, no date or amount): its parts
    /// as bookings of their own.
    SplitWithoutBooking,
    /// The parts an import before #877 left as bookings stay so: one cannot be told
    /// apart from another booking with its date and amount.
    OldPartsAmbiguous,
    /// … the user deleted or split one of them.
    OldPartsChanged,
    /// … one has a stored document or a loan link.
    OldPartsLinked,
    /// … the booking already here (e.g. from the bank) is deleted or split.
    BookingChanged,
    /// … another booking of the database takes one of them for its own.
    OldPartsTaken,
    /// … only some of the parts are here as bookings (one deleted for good, or changed
    /// in MoneyMoney since): the missing ones are not imported, or the split booking
    /// comes in next to the old parts that are here. The user has to check.
    OldPartsIncomplete,
}

/// A booking of the database the import could not bring over as MoneyMoney has it.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbBookingIssue {
    /// Source account identity as text, so JSON clients preserve all 64 bits.
    pub mm_account_key: String,
    /// MoneyMoney's name of the account.
    pub account: String,
    /// "" when the booking has no readable date.
    pub booking_date: String,
    /// `None` when the booking has no readable amount.
    pub amount_cents: Option<i64>,
    pub currency: String,
    /// Counterparty, else purpose ("" when neither).
    pub name: String,
    pub kind: MoneyMoneyDbIssueKind,
}

#[derive(Debug, Clone, Default, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbImportResult {
    pub accounts_created: u32,
    pub accounts_merged: u32,
    /// GiroCrab groups created from MoneyMoney groups.
    pub groups_created: u32,
    pub bookings_new: u32,
    pub bookings_duplicates: u32,
    /// Existing bookings that received a category and/or note.
    pub bookings_enriched: u32,
    pub pending_skipped: u32,
    pub notes_imported: u32,
    pub categories_created: u32,
    pub connections_created: u32,
    pub connections_existing: u32,
    pub banks_skipped_unsupported: u32,
    /// Names of those bank logins (MoneyMoney's bank name), same order as
    /// in the database.
    pub banks_skipped_names: Vec<String>,
    /// PDF statements / documents newly stored in the document archive.
    pub documents_imported: u32,
    /// Already in the archive from an earlier run.
    pub documents_existing: u32,
    /// Listed in the database, but no file found (or no folder given).
    pub documents_missing: u32,
    /// File found, but its content differs from the database's checksum
    /// or it is not a PDF: not imported.
    pub documents_mismatched: u32,
    /// Larger than the per-file limit: not imported.
    pub documents_too_large: u32,
    /// PDFs in the folder that the database doesn't list (not imported:
    /// they belong to no account).
    pub documents_unlisted: u32,
    /// Securities positions stored for depot accounts (replaced per account).
    pub holdings_imported: u32,
    /// Values of the depot history taken over (total and positions per day, #578).
    #[uniffi(default = 0)]
    pub value_history_imported: u32,
    /// Category rules taken over as search-expression rules.
    pub rules_created: u32,
    /// Of those, switched off: unsupported fields, account restriction or
    /// invalid syntax.
    pub rules_disabled: u32,
    /// Transfer templates newly created.
    pub transfer_templates_created: u32,
    /// Already in GiroCrab (same recipient, IBAN, amount and purpose).
    pub transfer_templates_existing: u32,
    /// Not taken over: no recipient, invalid IBAN or not in euro.
    pub transfer_templates_skipped: u32,
    /// One check per imported account, in import order.
    pub account_checks: Vec<MoneyMoneyDbAccountCheck>,
    /// Enable Banking connections set up for banks without own connector.
    pub psd2_connections: Vec<MoneyMoneyDbPsd2Connection>,
    /// Bookings not brought over as MoneyMoney has them, by account: first those of the
    /// database's rows (without date or amount, split bookings whose parts do not fit,
    /// split bookings not imported), then those about old parts (#877).
    #[uniffi(default = [])]
    pub booking_issues: Vec<MoneyMoneyDbBookingIssue>,
}

/// Where a running import is, for a progress bar.
#[derive(Debug, Clone, Default, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoneyMoneyDbImportProgress {
    /// 0.0 ..= 1.0 over the whole import (bookings and documents weighted).
    pub fraction: f64,
    /// Account being imported, 1-based; 0 = still reading the database,
    /// `account_count + 1` = finishing (bank logins, groups).
    pub account_index: u32,
    pub account_count: u32,
    /// Name of the account being imported ("" before and after the accounts).
    pub account_name: String,
    pub bookings_done: u32,
    pub bookings_total: u32,
    /// Statements / bank documents handled so far (imported or skipped).
    pub documents_done: u32,
    pub documents_total: u32,
}

/// Receives the progress of `import_moneymoney_database_with_progress`.
/// Called on the importing thread, often (once per document).
#[uniffi::export(with_foreign)]
pub trait MoneyMoneyImportObserver: Send + Sync {
    /// Returns `false` to cancel: the import stops and nothing is stored.
    fn progress(&self, progress: MoneyMoneyDbImportProgress) -> bool;
}

/// One document counts as much as this many bookings (file read + checksum).
const DOCUMENT_WEIGHT: u64 = 25;

/// Tells the observer where the import is; turns its "cancel" into an error.
struct Reporter<'a> {
    observer: Option<&'a dyn MoneyMoneyImportObserver>,
    state: MoneyMoneyDbImportProgress,
}

impl Reporter<'_> {
    fn emit(&mut self) -> CoreResult<()> {
        let Some(observer) = self.observer else {
            return Ok(());
        };
        let p = &mut self.state;
        let total = p.bookings_total as u64 + DOCUMENT_WEIGHT * p.documents_total as u64;
        let done = p.bookings_done as u64 + DOCUMENT_WEIGHT * p.documents_done as u64;
        p.fraction = if total == 0 {
            0.0
        } else {
            (done as f64 / total as f64).min(1.0)
        };
        if observer.progress(p.clone()) {
            Ok(())
        } else {
            Err(cancelled())
        }
    }
}

fn cancelled() -> CoreError {
    CoreError::InvalidInput {
        message: tr("Import abgebrochen – es wurde nichts übernommen.").into(),
    }
}

// ------------------------------------------------------------------ source model

#[derive(Debug, Clone, Default)]
struct SrcAccount {
    id: i64,
    bank_key: Option<i64>,
    account: String,
    bankcode: String,
    portfolio: bool,
    iban: String,
    bic: String,
    currency: String,
    name: String,
    owner: String,
    initial_balance: Option<f64>,
    group_key: Option<i64>,
    /// Balance MoneyMoney displays (`accounts.balances` blob): (cents, currency).
    shown_balance: Option<(i64, String)>,
    balance_ts: Option<i64>,
    /// "Account is closed" in MoneyMoney's account settings: bit 16 of
    /// `accounts.refresh` (the low bits are its refresh settings). MoneyMoney
    /// keeps no date for it. Not `cancel_tsp`, a cancelled refresh (#998).
    closed: bool,
    /// The database has `refresh` (MoneyMoney always fills it): without the column
    /// `closed` is `false` for lack of knowledge, not because the account is in use.
    closed_known: bool,
}

#[derive(Debug, Clone, Default)]
struct SrcBank {
    id: i64,
    bankcode: String,
    username: String,
    customer: String,
    name: String,
    /// MoneyMoney's `banks.server` column: the FinTS/HBCI endpoint URL that
    /// MoneyMoney itself talks to. Empty for non-FinTS logins (PSD2, Trade
    /// Republic, PayPal, …) or when the column is missing in older schemas.
    server: String,
}

#[derive(Debug, Clone, Default)]
struct SrcTx {
    id: i64,
    account_key: i64,
    cp_account: String,
    cp_bankcode: String,
    amount: Option<f64>,
    currency: String,
    ts: Option<i64>,
    value_ts: Option<i64>,
    eref: String,
    mref: String,
    cred: String,
    comment: String,
    booked: bool,
    booking_text: String,
    purpose: String,
    name: String,
    checkmark: bool,
    split_key: Option<i64>,
    category_key: Option<i64>,
}

/// Statement / bank document listed in the MoneyMoney database (`statements`).
/// The PDF itself is a file: `Statements/<directory>/<filename>`.
#[derive(Debug, Clone, Default)]
struct SrcDoc {
    account_key: i64,
    directory: String,
    filename: String,
    created_ts: Option<i64>,
    /// SHA-256 of the file, lower-case hex ("" if MoneyMoney stored none).
    digest: String,
}

struct SrcHolding {
    holding: Holding,
    classification: ClassificationValues,
}

/// Correlated locally with MoneyMoney's named AppleScript exports (2.5.4).
/// These categories mix exposure and wrapper: ETF/fund do not imply equities,
/// and crypto does not prove direct coin ownership. Sonstige/unknown stay unset.
fn moneymoney_classification(value: Option<i64>) -> ClassificationValues {
    let mut result = ClassificationValues::default();
    match value {
        Some(1) => result.asset_class = Some(AssetClass::Equity),
        Some(2) => result.instrument = Some(InstrumentKind::Fund),
        Some(3) => result.asset_class = Some(AssetClass::Bond),
        Some(4) => result.asset_class = Some(AssetClass::RealEstate),
        Some(5) => result.asset_class = Some(AssetClass::Commodity),
        Some(6) => result.instrument = Some(InstrumentKind::Etf),
        Some(7) => result.asset_class = Some(AssetClass::Crypto),
        _ => {}
    }
    result
}

/// Category of uncategorised bookings to or from another own account (#94).
const TRANSFERS: &str = "Umbuchungen";

/// One MoneyMoney category row with everything that belongs to it, so a
/// renamed or moved category keeps its own rule, colour and role (#2260).
struct SrcCategory {
    /// `categories.rowid`, what bookings refer to
    id: i64,
    /// outermost group first
    path: Vec<String>,
    /// (rule expression, restricted to certain accounts); only a non-blank rule
    rule: Option<(String, bool)>,
    /// `#RRGGBB`
    color: Option<String>,
    /// `showInDiagrams = 0` → `CategoryRole::Neutral` (#931)
    neutral: bool,
}

/// Categories as paths of names, outermost group first.
#[derive(Default)]
struct SrcCategories {
    /// all categories in MoneyMoney order (uncategorised / invalid entries are absent)
    items: Vec<SrcCategory>,
    /// category rowid -> index into `items`
    by_id: HashMap<i64, usize>,
    /// paths of source category groups, including empty groups
    group_paths: Vec<Vec<String>>,
    /// (category-group path, `#RRGGBB`)
    group_colors: Vec<(Vec<String>, String)>,
}

impl SrcCategories {
    fn paths(&self) -> impl Iterator<Item = &Vec<String>> {
        self.items.iter().map(|c| &c.path)
    }
}

#[derive(Default)]
struct Source {
    docs: Vec<SrcDoc>,
    accounts: Vec<SrcAccount>,
    banks: Vec<SrcBank>,
    /// rowid -> (name, parent group rowid or 0, sort)
    account_groups: HashMap<i64, (String, i64, i64)>,
    categories: SrcCategories,
    txs: Vec<SrcTx>,
    /// newest `balances` row per (account, currency): (timestamp, initial balance)
    balances: HashMap<(i64, String), (i64, f64)>,
    /// securities positions per MoneyMoney account id (depots)
    holdings: HashMap<i64, Vec<SrcHolding>>,
    /// transfer templates (not deleted), in MoneyMoney order
    templates: Vec<SrcTemplate>,
    /// value history of depots per MoneyMoney account id (`portfolio_chart`, #578)
    value_history: HashMap<i64, Vec<ObservedValue>>,
}

// ------------------------------------------------------------------ helpers

fn vtext(v: Value) -> String {
    match v {
        Value::Text(s) => s.trim().to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Null | Value::Blob(_) => String::new(),
    }
}

fn vint(v: Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(i),
        Value::Real(f) if f.is_finite() => Some(f as i64),
        Value::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn vreal(v: Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(i as f64),
        Value::Real(f) => Some(f),
        Value::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn get(r: &Row, i: usize) -> rusqlite::Result<Value> {
    r.get::<_, Value>(i)
}

/// MoneyMoney stores amounts as REAL. Converted via the shortest decimal
/// representation, rounded half away from zero (0.285 → 29 cents, not 28).
pub(crate) fn real_to_cents(x: f64) -> Option<i64> {
    // f64 `Display` prints the shortest round-trip form and never an exponent;
    // NaN and infinities are no decimal.
    crate::money::decimal(&x.to_string(), '.').and_then(crate::money::cents_rounded)
}

/// MoneyMoney dates are Unix seconds at 12:00 UTC → `YYYY-MM-DD` (UTC).
pub(crate) fn unix_to_date(ts: i64) -> Option<String> {
    jiff::Timestamp::from_second(ts)
        .ok()
        .map(|t| crate::dates::iso(crate::dates::utc_date(t)))
}

/// GiroCrab's colour for categories nobody has given one.
const DEFAULT_CATEGORY_COLOR: &str = "#8E8E93";

/// MoneyMoney colour (`#rrggbb`, also `#rgb` / `#rrggbbaa`, optionally
/// quoted) → `#RRGGBB`; `None` when empty or not a colour.
fn mm_color(s: &str) -> Option<String> {
    let hex = s
        .trim()
        .trim_matches(['\'', '"'])
        .trim()
        .strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb: String = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        6 | 8 => hex[..6].to_string(),
        _ => return None,
    };
    Some(format!("#{}", rgb.to_ascii_uppercase()))
}

/// Gives imported categories MoneyMoney's colours – only where the category
/// still has GiroCrab's default grey, so colours chosen in GiroCrab stay.
/// Paths missing in the tree (e.g. empty category groups) are skipped.
fn apply_category_colors(
    conn: &Connection,
    src: &Source,
    cache: &HashMap<String, i64>,
) -> CoreResult<()> {
    // the colour is a field edit: stamp it, so a sync merge keeps it
    // ("newest edit wins") instead of reverting it to another device's grey
    let now = now_ms();
    let cats = &src.categories;
    let category_colors = cats
        .items
        .iter()
        .filter_map(|c| Some((&c.path, c.color.as_ref()?)));
    let group_colors = cats.group_colors.iter().map(|(p, c)| (p, c));
    for (path, color) in group_colors.chain(category_colors) {
        let key = super::moneymoney_import::category_cache_key(path);
        if let Some(id) = cache.get(&key) {
            conn.execute(
                "UPDATE categories SET color_hex = ?1, color_ms = ?4
                 WHERE id = ?2 AND upper(color_hex) = ?3 AND deleted_ms IS NULL",
                params![color, id, DEFAULT_CATEGORY_COLOR, now],
            )?;
        }
    }
    Ok(())
}

/// Marks categories hidden from MoneyMoney's diagrams (`showInDiagrams = 0`)
/// as `CategoryRole::Neutral` (#931) – only where no role choice (including an
/// explicit reset to inherit, which stamps `role_ms > 0`) was made in GiroCrab yet.
/// The role keeps stamp 0 like the seeded ones: it is no user choice, so any
/// choice on another device wins over it on sync.
fn apply_category_roles(
    conn: &Connection,
    src: &Source,
    cache: &HashMap<String, i64>,
) -> CoreResult<()> {
    // The creation cache's keys: length-prefixed names, so a name containing
    // the separator cannot resolve to a group of a different path.
    let key = super::moneymoney_import::category_cache_key;
    let groups: HashSet<String> = src
        .categories
        .paths()
        .flat_map(|path| (1..path.len()).map(|n| key(&path[..n])))
        .collect();
    let neutral = src.categories.items.iter().filter(|c| c.neutral);
    for path in neutral.map(|c| &c.path) {
        let key = key(path);
        if groups.contains(&key) {
            continue;
        }
        if let Some(id) = cache.get(&key) {
            conn.execute(
                "UPDATE categories SET role = 'neutral'
                 WHERE id = ?1 AND role IS NULL AND role_ms = 0 AND deleted_ms IS NULL",
                [id],
            )?;
        }
    }
    Ok(())
}

/// `11:4094.320000,3:EUR,` (length-prefixed fields) → (cents, currency).
fn parse_balances_blob(v: Value) -> Option<(i64, String)> {
    let text = match v {
        Value::Text(t) => t,
        Value::Blob(b) => crate::text::decode_bank_bytes(&b),
        _ => return None,
    };
    let mut fields = text
        .split(',')
        .filter(|f| !f.is_empty())
        .map(|f| f.split_once(':').map(|x| x.1).unwrap_or(f).trim());
    let amount: f64 = fields.next()?.parse().ok()?;
    let currency = fields.next().unwrap_or("").to_uppercase();
    Some((real_to_cents(amount)?, currency))
}

/// Account number / bank code for comparisons: alphanumerics only, upper
/// case, leading zeros of purely numeric values dropped.
fn norm_account_id(s: &str) -> String {
    let s: String = s
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s.trim_start_matches('0').to_string()
    } else {
        s
    }
}

/// (account number, BLZ) of a German IBAN, normalised like [`norm_account_id`].
fn de_iban_parts(iban: &str) -> Option<(String, String)> {
    let iban = normalize_iban(iban);
    if iban.len() != 22 || !iban.starts_with("DE") {
        return None;
    }
    let (blz, kto) = (iban.get(4..12)?, iban.get(12..22)?);
    Some((norm_account_id(kto), norm_account_id(blz)))
}

fn looks_like_bic(s: &str) -> bool {
    let s = s.trim();
    (s.len() == 8 || s.len() == 11)
        && s.chars().all(|c| c.is_ascii_alphanumeric())
        && s.chars().take(6).all(|c| c.is_ascii_alphabetic())
}

/// Low 32 bits of FNV-1a 64 as hex.
fn fnv(s: &str) -> String {
    format!("{:08x}", crate::fnv::fnv1a64(s) as u32)
}

fn ext_ref(a: &SrcAccount) -> String {
    format!(
        "{EXT_PREFIX}{}:{}",
        a.id,
        fnv(&format!("{}|{}", a.bankcode, a.account))
    )
}

fn has_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| hay.contains(n))
}

/// Suggested GiroCrab kind. MoneyMoney's `type` codes are undocumented, so the
/// guess uses `portfolio`, card-only bank codes and keywords in the account /
/// bank name.
fn suggest_kind(a: &SrcAccount, bank: Option<&SrcBank>) -> AccountKind {
    let name = a.name.to_lowercase();
    let bank_name = bank.map_or("", |b| b.name.as_str());
    let both = format!("{name} {}", bank_name.to_lowercase());
    if a.portfolio {
        AccountKind::Brokerage
    } else if has_any(&name, &["festgeld", "termingeld", "time deposit"]) {
        // before the card words, which are also searched in the bank name (#1002)
        AccountKind::TimeDeposit
    } else if bank.is_some_and(SrcBank::card_only)
        || has_any(
            &both,
            &[
                "kreditkarte",
                "credit card",
                "creditcard",
                "visa",
                "mastercard",
                "american express",
                "amex",
            ],
        )
    {
        AccountKind::CreditCard
    } else if has_any(&both, &["paypal"]) {
        AccountKind::PaymentService
    } else if has_any(
        &name,
        &[
            "tagesgeld",
            "sparkonto",
            "sparbuch",
            "geldmarkt",
            "savings",
            "extra-konto",
        ],
    ) {
        AccountKind::Savings
    } else if has_any(
        &name,
        &["darlehen", "baufinanzierung", "hypothek", "kredit", "loan"],
    ) {
        AccountKind::Loan
    } else if has_any(
        &name,
        &["bargeld", "kasse", "portemonnaie", "geldbörse", "cash"],
    ) {
        AccountKind::Cash
    } else if has_any(&name, &["depot", "wertpapier"]) {
        AccountKind::Brokerage
    } else if is_easybank_de_account(&a.bic, &a.iban, &a.bankcode)
        || bank.is_some_and(|b| is_easybank_de_account("", "", &b.bankcode))
    {
        // the German easybank issues cards, whatever the account is called (#2256)
        AccountKind::CreditCard
    } else {
        AccountKind::Checking
    }
}

/// GiroCrab connector for a MoneyMoney bank login: bank code first, name for
/// institutions without a German bank code.
#[cfg(test)]
fn connector_for(bankcode: &str, name: &str) -> Option<ConnectorKind> {
    connector_key_for(bankcode, name).map(|(k, _)| k)
}

/// Like `connector_for`, plus the stored connector key (`fints:<blz>` for
/// FinTS banks that have a preset, e.g. Postbank or Sparda).
fn connector_key_for(bankcode: &str, name: &str) -> Option<(ConnectorKind, String)> {
    let kind = connector_for_inner(bankcode, name)?;
    let code = digits(bankcode);
    let key = if kind == ConnectorKind::FinTsGeneric {
        ConnectorKind::fints_key(&code)
    } else {
        kind.as_str().to_string()
    };
    Some((kind, key))
}

/// GiroCrab connector for a MoneyMoney bank login, in this order of
/// preference:
///  1. FinTS – the bank code is in GiroCrab's FinTS directory (incl. the
///     dedicated FinTS connectors Volksbank Kassel Göttingen, 1822direkt);
///  2. the bank's own API or login, where GiroCrab has one (comdirect – not in
///     the FinTS directory on purpose –, bunq, PayPal, Trade Republic, …): by
///     bank code or brand name, as the bank search finds it (#2695);
///  3. otherwise `None`: the preview then suggests Enable Banking (PSD2)
///     from the catalogue (`MoneyMoneyDbBank::psd2_bank`).
fn connector_for_inner(bankcode: &str, name: &str) -> Option<ConnectorKind> {
    let code = digits(bankcode);
    match code.as_str() {
        "52090000" => return Some(ConnectorKind::VolksbankKasselGoettingen),
        "50050201" => return Some(ConnectorKind::Direkt1822),
        c if crate::connectors::fints_directory::COMDIRECT_BLZ.contains(&c) => {
            return Some(ConnectorKind::Comdirect);
        }
        // bunq's German branch code; GiroCrab talks to the bunq Public API.
        BUNQ_DE_BLZ => return Some(ConnectorKind::Bunq),
        _ => {}
    }
    // no FinTS access: GiroCrab's own logins, as the bank search routes them
    if let Some(kind) = bank_directory::own_login_for_blz(&code) {
        return Some(kind);
    }
    if code.len() == 8 && crate::connectors::fints_presets::known_fints_blz(&code) {
        return Some(ConnectorKind::FinTsGeneric);
    }
    // Brands MoneyMoney files under a pseudo bank code (Trade Republic:
    // 10012345) or none: the brand names of the bank search
    if let Some(kind) = bank_directory::own_login_for_name(name) {
        return Some(kind);
    }
    // cards GiroCrab connects through PSD2 (not in the bank search's list)
    let n = name.to_lowercase();
    if n.contains("american express") || n.contains("amex") {
        Some(ConnectorKind::AmericanExpress)
    } else if n.contains("amazon") {
        Some(ConnectorKind::AmazonVisa)
    } else if is_bunq_bic(bankcode) {
        Some(ConnectorKind::Bunq)
    } else if is_ayvens_bic(bankcode) {
        Some(ConnectorKind::AyvensBank)
    } else {
        None // incl. any other German bank with an 8-digit code
    }
}

/// A German easybank card account: MoneyMoney's login may carry no bank code
/// (or only the BIC), then the accounts' BIC, bank code or IBAN say it.
fn is_easybank_de_account(bic: &str, iban: &str, bankcode: &str) -> bool {
    let is_bic = |s: &str| s.trim().to_uppercase().starts_with("BARCDEHA");
    let iban = normalize_iban(iban);
    is_bic(bic)
        || is_bic(bankcode)
        || digits(bankcode) == EASYBANK_DE_BLZ
        || (iban.starts_with("DE") && iban.get(4..12) == Some(EASYBANK_DE_BLZ))
}

/// bunq's German bank code (BUNQDE82).
const BUNQ_DE_BLZ: &str = "37019000";
/// The German easybank cards (formerly Barclays), filed as "BAWAG
/// Niederlassung Deutschland". The Austrian BAWAG does not serve them (#2256).
const EASYBANK_DE_BLZ: &str = "20130600";

/// Open Bank S.A. (Santander, issuer of the Amazon Visa via Zinia): German
/// bank code 50034200 (OPENDEFF), or the login's name.
fn is_openbank(bankcode: &str, name: &str) -> bool {
    let code = digits(bankcode);
    let n = name.to_lowercase();
    code == "50034200" || n.contains("openbank") || n.contains("open bank") || n.contains("zinia")
}

/// Every bunq branch BIC starts with `BUNQ` (BUNQNL2A, BUNQDE82, BUNQFRP2,
/// BUNQESM2, BUNQITM2, …).
fn is_bunq_bic(s: &str) -> bool {
    let s = s.trim();
    (s.len() == 8 || s.len() == 11) && s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("BUNQ"))
}

/// Whether a MoneyMoney account is held at bunq, from its BIC, its bank code
/// or its IBAN: Dutch IBANs carry the bank's BIC prefix (`NLkk BUNQ …`),
/// German ones the bank code (`DEkk 37019000 …`). For other countries the
/// IBAN holds a numeric national code, so the BIC decides there.
fn is_bunq_account(bic: &str, iban: &str, bankcode: &str) -> bool {
    if is_bunq_bic(bic) || is_bunq_bic(bankcode) {
        return true;
    }
    let code = digits(bankcode);
    if code == BUNQ_DE_BLZ {
        return true;
    }
    let iban = normalize_iban(iban);
    match iban.get(..2) {
        Some("NL") => iban.get(4..8) == Some("BUNQ"),
        Some("DE") => iban.get(4..12) == Some(BUNQ_DE_BLZ),
        _ => false,
    }
}

/// Ayvens Bank N.V. (formerly LeasePlan Bank): BIC `LPLNNL2F` (#2665).
fn is_ayvens_bic(s: &str) -> bool {
    let s = s.trim();
    (s.len() == 8 || s.len() == 11) && s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("LPLN"))
}

/// Whether a MoneyMoney account is held at Ayvens Bank: by its BIC or its
/// Dutch IBAN, which carries the BIC prefix (`NLkk LPLN …`).
fn is_ayvens_account(bic: &str, iban: &str) -> bool {
    let iban = normalize_iban(iban);
    is_ayvens_bic(bic) || (iban.starts_with("NL") && iban.get(4..8) == Some("LPLN"))
}

fn wrong_password() -> CoreError {
    CoreError::Authentication {
        message: tr("Falsches Passwort oder keine unterstützte Datenbank.").into(),
    }
}

/// MoneyMoney holds a lock on its database while it runs; reading then fails
/// with `SQLITE_BUSY`, which is not a wrong password (#201).
fn locked_by_moneymoney() -> CoreError {
    CoreError::Authentication {
        message: tr("Die Datenbank ist noch in einem anderen Programm geöffnet und gesperrt. Beenden Sie dieses Programm vollständig und versuchen Sie es erneut.").into(),
    }
}

/// How long to wait for MoneyMoney's lock before reporting it.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Maps a failure while unlocking/probing the source: only "not a database"
/// (wrong key or no SQLite file) is a wrong password; a lock is reported as
/// such, anything else as what it is.
fn open_failure(e: rusqlite::Error) -> CoreError {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::NotADatabase) | None => wrong_password(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            locked_by_moneymoney()
        }
        Some(_) => CoreError::Database {
            message: e.to_string(),
        },
    }
}

/// MoneyMoney encrypts its database even when no database password is set
/// (with a key of its own that GiroCrab cannot know). Such a file can only
/// be read after the user sets a password in MoneyMoney.
fn encrypted_without_password() -> CoreError {
    CoreError::Authentication {
        message: tr("Die Datenbank ist mit einem programmeigenen Schlüssel verschlüsselt, weil kein Datenbank-Passwort festgelegt ist. Legen Sie in dem Programm, das die Datenbank erstellt hat (nicht in GiroCrab), ein Passwort fest, beenden Sie es und geben Sie das Passwort dann im Feld „Datenbank-Passwort“ dieses Dialogs ein.").into(),
    }
}

/// True if the file starts with the plain SQLite header, i.e. is not
/// encrypted (SQLCipher files start with a random salt instead).
fn is_plain_sqlite(path: &str) -> bool {
    use std::io::Read;
    let mut head = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|_| &head == b"SQLite format 3\0")
}

// ------------------------------------------------------------------ reading

/// Opens the MoneyMoney database read-only and unlocks it. The password is
/// only placed in a zeroized `PRAGMA key` statement and never logged.
fn open_source(path: &str, password: &SecretString) -> CoreResult<Connection> {
    if !std::path::Path::new(path).is_file() {
        return Err(CoreError::NotFound {
            what: tr("Datenbankdatei").into(),
        });
    }
    // Older MoneyMoney databases can be unencrypted: such a file is opened
    // without a key, whatever was typed into the password field. An
    // encrypted file without a password is MoneyMoney's own key (no database
    // password set in MoneyMoney) – say so instead of "wrong password".
    let plain = is_plain_sqlite(path);
    if password.is_empty() && !plain {
        return Err(encrypted_without_password());
    }
    if plain {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(open_failure)?;
        let _ = conn.busy_timeout(LOCK_WAIT);
        return conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|_| conn)
            .map_err(open_failure);
    }
    let mut pragma = Zeroizing::new(String::from("PRAGMA key = '"));
    for c in password.expose().chars() {
        if c == '\'' {
            pragma.push('\'');
        }
        pragma.push(c);
    }
    pragma.push_str("';");
    let mut failure = wrong_password();
    for compat in [None, Some(3)] {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(open_failure)?;
        let _ = conn.busy_timeout(LOCK_WAIT);
        // Errors of the key statement are swallowed: they must never carry the SQL.
        if conn.execute_batch(&pragma).is_err() {
            continue;
        }
        let _ = conn.query_row("PRAGMA cipher_log_level = NONE;", [], |_| Ok(()));
        // Not in unit tests, see `Vault::apply_key`.
        if !cfg!(test) {
            let _ = conn.query_row("PRAGMA cipher_memory_security = ON;", [], |_| Ok(()));
        }
        if let Some(v) = compat
            && conn
                .execute_batch(&format!("PRAGMA cipher_compatibility = {v};"))
                .is_err()
        {
            continue;
        }
        match conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        }) {
            Ok(_) => return Ok(conn),
            // MoneyMoney holds the file: another cipher setting would only
            // wait for the same lock again
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                return Err(locked_by_moneymoney());
            }
            Err(e) => failure = open_failure(e),
        }
    }
    Err(failure)
}

fn objects(conn: &Connection) -> CoreResult<HashSet<String>> {
    let mut st =
        conn.prepare("SELECT lower(name) FROM sqlite_master WHERE type IN ('table', 'view')")?;
    let names = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(names)
}

/// `SELECT <explicit columns> FROM <table>`; columns missing in older
/// MoneyMoney versions read as NULL. Never `SELECT *`.
fn select(conn: &Connection, table: &str, cols: &[&str], tail: &str) -> CoreResult<String> {
    let have: HashSet<String> = {
        let mut st = conn.prepare("SELECT lower(name) FROM pragma_table_info(?1)")?;

        st.query_map([table], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?
    };
    let list = cols
        .iter()
        .map(|c| {
            if *c == "rowid" || have.contains(*c) {
                format!("\"{c}\"")
            } else {
                "NULL".to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!("SELECT {list} FROM \"{table}\" {tail}"))
}

/// The daily value history of depots (`portfolio_chart`, #578) as MoneyMoney stores it: per
/// position (`securities_key` = its `securities` row, sold ones included) and the depot total
/// (key 0), one row per day at noon. Duplicates (two rows of one ISIN) and zeros are kept; the
/// derivation resolves them (`depot_values::observations::day_values`).
fn read_value_history(
    conn: &Connection,
    currencies: &HashMap<i64, String>,
) -> CoreResult<HashMap<i64, Vec<ObservedValue>>> {
    // rowid -> (account, position key, name)
    let mut positions: HashMap<i64, (i64, String, String)> = HashMap::new();
    {
        let sql = select(
            conn,
            "securities",
            &["rowid", "account_key", "ident", "isin"],
            "",
        )?;
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map([], |r| {
            Ok((
                vint(get(r, 0)?),
                vint(get(r, 1)?),
                vtext(get(r, 2)?),
                vtext(get(r, 3)?),
            ))
        })?;
        for row in rows {
            let (Some(id), Some(acc), ident, isin) = row? else {
                continue;
            };
            let name = crate::text::clean_bank_text(ident.trim());
            if let Some(key) = observations::position_key(&isin, &name) {
                positions.insert(id, (acc, key, name));
            }
        }
    }
    let sql = select(
        conn,
        "portfolio_chart",
        &[
            "account_key",
            "currency",
            "timestamp",
            "balance",
            "securities_key",
        ],
        "ORDER BY account_key, timestamp",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            vint(get(r, 0)?),
            vtext(get(r, 1)?).trim().to_uppercase(),
            vint(get(r, 2)?),
            vreal(get(r, 3)?),
            vint(get(r, 4)?).unwrap_or(0),
        ))
    })?;
    let mut out: HashMap<i64, Vec<ObservedValue>> = HashMap::new();
    for row in rows {
        let (Some(acc), currency, Some(ts), Some(balance), key) = row? else {
            continue;
        };
        let (Some(cents), Some(day)) = (real_to_cents(balance), unix_to_date(ts)) else {
            continue;
        };
        let currency = if currency.is_empty() {
            currencies
                .get(&acc)
                .cloned()
                .unwrap_or_else(|| "EUR".into())
        } else {
            currency
        };
        let (kind, position, source_ref, name) = if key == 0 {
            (
                observations::KIND_TOTAL,
                String::new(),
                String::new(),
                String::new(),
            )
        } else {
            match positions.get(&key) {
                Some((a, position, name)) if *a == acc => (
                    observations::KIND_POSITION,
                    position.clone(),
                    key.to_string(),
                    name.clone(),
                ),
                _ => continue,
            }
        };
        out.entry(acc).or_default().push(ObservedValue {
            kind,
            position,
            source_ref,
            name,
            currency,
            observed_ms: ts.saturating_mul(1000),
            value_date: day,
            value_cents: cents,
        });
    }
    Ok(out)
}

/// Reads everything the importer needs (never the `pins` table).
fn read_source(path: &str, password: &SecretString) -> CoreResult<Source> {
    let conn = open_source(path, password)?;
    let have = objects(&conn)?;
    if !["accounts", "transactions", "categories"]
        .iter()
        .all(|t| have.contains(*t))
    {
        return Err(wrong_password());
    }
    let mut src = Source {
        accounts: read_accounts(&conn)?,
        ..Default::default()
    };
    if have.contains("securities") {
        src.holdings = read_holdings(&conn)?;
    }
    if have.contains("portfolio_chart") && have.contains("securities") {
        let currencies = src
            .accounts
            .iter()
            .map(|a| (a.id, a.currency.clone()))
            .collect();
        src.value_history = read_value_history(&conn, &currencies)?;
    }
    if have.contains("banks") {
        src.banks = read_banks(&conn)?;
        for b in &mut src.banks {
            if is_deutsche_bank_card_login(b, &src.accounts) {
                b.bankcode = MILES_AND_MORE_BLZ.to_string();
            }
        }
    }
    if have.contains("account_groups") {
        src.account_groups = read_account_groups(&conn)?;
    }
    src.categories = read_categories(&conn, &have)?;
    src.txs = read_transactions(&conn)?;
    if have.contains("balances") {
        src.balances = read_balances(&conn)?;
    }
    src.docs = read_documents(&conn, &have)?;
    src.templates = templates::read_templates(&conn, &have)?;
    Ok(src)
}

/// Accounts – never cred / userdata / transientdata / web_ops.
fn read_accounts(conn: &Connection) -> CoreResult<Vec<SrcAccount>> {
    let closed_known: bool = conn.query_row(
        "SELECT count(*) > 0 FROM pragma_table_info('accounts') WHERE lower(name) = 'refresh'",
        [],
        |r| r.get(0),
    )?;
    let sql = select(
        conn,
        "accounts",
        &[
            "rowid",
            "bank_key",
            "account",
            "bankcode",
            "portfolio",
            "iban",
            "currency",
            "name",
            "owner",
            "initial_balance",
            "group_key",
            "balances",
            "balance_tsp",
            "bic",
            "refresh",
        ],
        "ORDER BY sort, rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok(SrcAccount {
            id: vint(get(r, 0)?).unwrap_or_default(),
            bank_key: vint(get(r, 1)?).filter(|k| *k > 0),
            account: vtext(get(r, 2)?),
            bankcode: vtext(get(r, 3)?),
            portfolio: vint(get(r, 4)?).unwrap_or(0) != 0,
            iban: normalize_iban(&vtext(get(r, 5)?)),
            currency: {
                let c = vtext(get(r, 6)?).to_uppercase();
                if c.is_empty() { "EUR".into() } else { c }
            },
            name: vtext(get(r, 7)?),
            owner: vtext(get(r, 8)?),
            initial_balance: vreal(get(r, 9)?),
            group_key: vint(get(r, 10)?).filter(|k| *k > 0),
            shown_balance: parse_balances_blob(get(r, 11)?),
            balance_ts: vint(get(r, 12)?).filter(|t| *t > 0),
            bic: vtext(get(r, 13)?),
            closed: vint(get(r, 14)?).is_some_and(|f| f & MM_CLOSED != 0),
            closed_known,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Securities positions of depots per account (no secrets in this table).
fn read_holdings(conn: &Connection) -> CoreResult<HashMap<i64, Vec<SrcHolding>>> {
    let sql = select(
        conn,
        "securities",
        &[
            "account_key",
            "ident",
            "isin",
            "wpn",
            "quantity",
            "amount",
            "purchase",
            "price",
            "deleted",
            "asset_class",
        ],
        "ORDER BY amount DESC, rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            vint(get(r, 0)?),
            vtext(get(r, 1)?),
            vtext(get(r, 2)?),
            vtext(get(r, 3)?),
            vreal(get(r, 4)?),
            vreal(get(r, 5)?),
            vreal(get(r, 6)?),
            vreal(get(r, 7)?),
            vint(get(r, 8)?).unwrap_or(0) != 0,
            vint(get(r, 9)?),
        ))
    })?;
    let mut holdings: HashMap<i64, Vec<SrcHolding>> = HashMap::new();
    for row in rows {
        let (acc, ident, isin, wpn, quantity, amount, purchase, price, deleted, asset_class) = row?;
        let (Some(acc), false) = (acc, deleted) else {
            continue;
        };
        let name = crate::text::clean_bank_text(ident.trim());
        if name.is_empty() && isin.trim().is_empty() {
            continue;
        }
        holdings.entry(acc).or_default().push(SrcHolding {
            holding: Holding {
                isin: isin.trim().to_uppercase(),
                wkn: wpn.trim().to_uppercase(),
                name,
                quantity: quantity.unwrap_or(0.0),
                current_price_cents: price.and_then(real_to_cents).unwrap_or(0),
                purchase_price_cents: purchase.and_then(real_to_cents).unwrap_or(0),
                value_cents: amount.and_then(real_to_cents).unwrap_or(0),
                ..Default::default()
            },
            classification: moneymoney_classification(asset_class),
        });
    }
    Ok(holdings)
}

/// Banks – never credential / keys / systemid / bpd / upd / local_storage / userdata.
fn read_banks(conn: &Connection) -> CoreResult<Vec<SrcBank>> {
    let sql = select(
        conn,
        "banks",
        &[
            "rowid", "bankcode", "username", "customer", "name", "server",
        ],
        "ORDER BY rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok(SrcBank {
            id: vint(get(r, 0)?).unwrap_or_default(),
            bankcode: vtext(get(r, 1)?),
            username: vtext(get(r, 2)?),
            customer: vtext(get(r, 3)?),
            name: vtext(get(r, 4)?),
            server: vtext(get(r, 5)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// MoneyMoney's bank code for the Miles & More card logins (#1017).
const MILES_AND_MORE_PSEUDO_CODE: &str = "Miles & More Credit Card";
/// DKB, the issuer of the Miles & More cards before 10/2025.
const DKB_BLZ: &str = "12030000";

impl SrcBank {
    fn has_miles_and_more_pseudo_code(&self) -> bool {
        self.bankcode
            .trim()
            .eq_ignore_ascii_case(MILES_AND_MORE_PSEUDO_CODE)
    }

    /// A login that holds credit cards only: the Miles & More pseudo code or
    /// the cards' own bank code.
    fn card_only(&self) -> bool {
        self.has_miles_and_more_pseudo_code() || digits(&self.bankcode) == MILES_AND_MORE_BLZ
    }
}

/// Since 10/2025 Deutsche Bank issues the Miles & More cards, over FinTS under
/// a bank code of their own; a login of the former issuer DKB keeps the pseudo
/// code (no connector): its name says so or its cards carry DKB's bank code.
/// The name alone is not enough, MoneyMoney lets the user rename the login.
fn is_deutsche_bank_card_login(b: &SrcBank, accounts: &[SrcAccount]) -> bool {
    b.has_miles_and_more_pseudo_code()
        && !b.name.to_lowercase().contains("dkb")
        && !accounts
            .iter()
            .any(|a| a.bank_key == Some(b.id) && digits(&a.bankcode) == DKB_BLZ)
}

fn read_account_groups(conn: &Connection) -> CoreResult<HashMap<i64, (String, i64, i64)>> {
    let sql = select(
        conn,
        "account_groups",
        &["rowid", "name", "group_key", "sort"],
        "",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            vint(get(r, 0)?).unwrap_or_default(),
            (
                vtext(get(r, 1)?).trim().to_string(),
                vint(get(r, 2)?).unwrap_or(0),
                vint(get(r, 3)?).unwrap_or(0),
            ),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Categories with their nested groups.
fn read_categories(conn: &Connection, have: &HashSet<String>) -> CoreResult<SrcCategories> {
    let mut cats = SrcCategories::default();
    // rowid -> (name, parent group rowid or 0, colour)
    let mut groups: HashMap<i64, (String, i64, Option<String>)> = HashMap::new();
    if have.contains("category_groups") {
        let sql = select(
            conn,
            "category_groups",
            &["rowid", "name", "group_key", "color"],
            "",
        )?;
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map([], |r| {
            Ok((
                vint(get(r, 0)?).unwrap_or_default(),
                (
                    vtext(get(r, 1)?),
                    vint(get(r, 2)?).unwrap_or(0),
                    mm_color(&vtext(get(r, 3)?)),
                ),
            ))
        })?;
        groups = rows.collect::<Result<_, _>>()?;
    }
    // names of a group and its parents, outermost first
    let group_path = |mut g: i64| -> Vec<String> {
        let mut path = Vec::new();
        let mut guard = 0;
        while g > 0 && guard < 32 {
            guard += 1;
            let Some((gname, parent, _)) = groups.get(&g) else {
                break;
            };
            if !gname.is_empty() {
                path.push(gname.clone());
            }
            g = *parent;
        }
        path.reverse();
        path
    };
    let mut group_ids: Vec<&i64> = groups.keys().collect();
    group_ids.sort();
    for g in group_ids {
        let path = group_path(*g);
        if path.is_empty() {
            continue;
        }
        if let Some(color) = &groups[g].2 {
            cats.group_colors.push((path.clone(), color.clone()));
        }
        cats.group_paths.push(path);
    }
    let sql = select(
        conn,
        "categories",
        &[
            "rowid",
            "name",
            "type",
            "group_key",
            "rules",
            "apply_to_account",
            "color",
            "showindiagrams",
            "show_in_diagrams",
        ],
        "ORDER BY group_key, sort, rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            vint(get(r, 0)?).unwrap_or_default(),
            vtext(get(r, 1)?),
            vint(get(r, 2)?),
            vint(get(r, 3)?).unwrap_or(0),
            vtext(get(r, 4)?),
            vtext(get(r, 5)?),
            mm_color(&vtext(get(r, 6)?)),
            vint(get(r, 7)?).or(vint(get(r, 8)?)),
        ))
    })?;
    for row in rows {
        let (id, name, typ, group, rules, apply_to_account, color, show_in_diagrams) = row?;
        // rowid 1 / type 0 / empty name = "Ohne Kategorie"
        if name.is_empty() || typ == Some(0) {
            continue;
        }
        let mut path = group_path(group);
        path.push(name);
        let rules = rules.trim();
        let rule = (!rules.is_empty()).then(|| {
            let restricted = !apply_to_account.trim().is_empty();
            (uppercase_operators(rules), restricted)
        });
        cats.by_id.insert(id, cats.items.len());
        cats.items.push(SrcCategory {
            id,
            path,
            rule,
            color,
            neutral: show_in_diagrams == Some(0),
        });
    }
    Ok(cats)
}

/// Transactions – counterparty, texts, references; `pn` unused.
fn read_transactions(conn: &Connection) -> CoreResult<Vec<SrcTx>> {
    let sql = select(
        conn,
        "transactions",
        &[
            "rowid",
            "local_account_key",
            "account",
            "bankcode",
            "amount",
            "currency",
            "timestamp",
            "value_timestamp",
            "eref",
            "mref",
            "cred",
            "comment",
            "booked",
            "unformatted_type",
            "unformatted_purpose",
            "name",
            "checkmark",
            "split_key",
            "category_key",
        ],
        "ORDER BY timestamp, rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok(SrcTx {
            id: vint(get(r, 0)?).unwrap_or_default(),
            account_key: vint(get(r, 1)?).unwrap_or_default(),
            cp_account: vtext(get(r, 2)?),
            cp_bankcode: vtext(get(r, 3)?),
            amount: vreal(get(r, 4)?),
            currency: vtext(get(r, 5)?).to_uppercase(),
            ts: vint(get(r, 6)?),
            value_ts: vint(get(r, 7)?).filter(|t| *t > 0),
            eref: vtext(get(r, 8)?),
            mref: vtext(get(r, 9)?),
            cred: vtext(get(r, 10)?),
            comment: vtext(get(r, 11)?),
            booked: vint(get(r, 12)?).unwrap_or(1) != 0,
            booking_text: vtext(get(r, 13)?),
            purpose: vtext(get(r, 14)?),
            name: vtext(get(r, 15)?),
            checkmark: vint(get(r, 16)?).unwrap_or(0) != 0,
            split_key: vint(get(r, 17)?).filter(|k| *k > 0),
            category_key: vint(get(r, 18)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn read_balances(conn: &Connection) -> CoreResult<HashMap<(i64, String), (i64, f64)>> {
    let sql = select(
        conn,
        "balances",
        &["account_key", "currency", "timestamp", "initial_balance"],
        "ORDER BY timestamp",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            vint(get(r, 0)?),
            vtext(get(r, 1)?).to_uppercase(),
            vint(get(r, 2)?).unwrap_or(0),
            vreal(get(r, 3)?),
        ))
    })?;
    let mut balances = HashMap::new();
    for row in rows {
        if let (Some(acc), cur, ts, Some(v)) = row? {
            // ordered by timestamp: the newest row wins
            balances.insert((acc, cur), (ts, v));
        }
    }
    Ok(balances)
}

/// PDFs above this size are skipped (never loaded into memory).
const MAX_PDF_BYTES: u64 = 25 * 1024 * 1024;
/// Files looked at when searching a folder by checksum.
const MAX_FOLDER_FILES: usize = 50_000;

/// The statements / bank documents MoneyMoney lists (not the files).
fn read_documents(conn: &Connection, have: &HashSet<String>) -> CoreResult<Vec<SrcDoc>> {
    if !have.contains("statements") {
        return Ok(Vec::new());
    }
    let sql = select(
        conn,
        "statements",
        &[
            "account_key",
            "directory",
            "filename",
            "created_tsp",
            "digest",
            "deleted",
        ],
        "ORDER BY rowid",
    )?;
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((
            SrcDoc {
                account_key: vint(get(r, 0)?).unwrap_or_default(),
                directory: vtext(get(r, 1)?),
                filename: vtext(get(r, 2)?),
                created_ts: vint(get(r, 3)?).filter(|t| *t > 0),
                digest: vtext(get(r, 4)?).trim().to_lowercase(),
            },
            vint(get(r, 5)?).unwrap_or(0) != 0,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (d, deleted) = row?;
        if !deleted && !d.filename.trim().is_empty() {
            out.push(d);
        }
    }
    Ok(out)
}

/// What the user pointed the import at: MoneyMoney's data folder or a single
/// database file. Returns the database file and, for a folder, its
/// `Statements` folder (if there is one).
fn locate(path: &str) -> CoreResult<(String, Option<PathBuf>)> {
    let p = Path::new(path);
    if !p.is_dir() {
        return Ok((path.to_string(), None));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in [p.join("Database"), p.to_path_buf()] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|f| {
                f.is_file()
                    && f.extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("sqlite"))
            })
            .collect();
        // "MoneyMoney.sqlite" first, then by name
        files.sort_by_key(|f| {
            let name = f
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            (name != "moneymoney.sqlite", name)
        });
        found.extend(files);
    }
    let db = found
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::NotFound {
            what: tr("Datenbankdatei").into(),
        })?;
    let statements = p.join("Statements");
    Ok((
        db.to_string_lossy().into_owned(),
        statements.is_dir().then_some(statements),
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A single, harmless path component (never "..", never a nested path).
fn component(s: &str) -> Option<&str> {
    let s = s.trim();
    let ok = !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0']);
    ok.then_some(s)
}

/// MoneyMoney's `directory` of a document below the statements folder: one
/// or more harmless components (`Bank/2023`), never `..` or an absolute path.
fn relative_dir(s: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = s.trim().trim_matches('/').split('/').collect();
    parts
        .iter()
        .all(|p| component(p).is_some())
        .then(|| parts.iter().map(|p| p.trim()).collect())
}

/// A file name for comparing (#2260): lowercase and in Unicode normal form C,
/// so a name stored decomposed (`u` + `¨`, as some file systems and sync
/// folders do) matches the database's `ü`.
fn name_key(name: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(&name.trim().to_lowercase())
        .into_owned()
}

/// Where the PDFs are taken from, and how to find a listed file there: the
/// statements folder and single files found elsewhere (#2260).
struct StatementFiles {
    root: Option<PathBuf>,
    /// `root` with all symlinks resolved; every file handed out lies below it.
    canonical_root: Option<PathBuf>,
    /// All PDFs below `root` (built on first use).
    all: Option<Vec<PathBuf>>,
    /// SHA-256 → file, for files not at their original place (built on first use).
    by_digest: Option<HashMap<String, PathBuf>>,
    /// Look for a file by checksum below `root` when it is not at its place
    /// (reads every PDF there once; a quick preview leaves it out).
    scan_checksums: bool,
    /// Single PDFs from elsewhere, by `name_key` of their name.
    extra: HashMap<String, Vec<PathBuf>>,
    /// SHA-256 of the extra files read so far (`None` = unreadable / too large).
    extra_digests: HashMap<PathBuf, Option<String>>,
    /// Files handed out by `find`.
    used: HashSet<PathBuf>,
    /// Told how many PDFs the checksum search has read (`documents_done` / `documents_total`).
    observer: Option<Arc<dyn MoneyMoneyImportObserver>>,
}

impl StatementFiles {
    fn new(root: Option<PathBuf>, extra_files: &[String], scan_checksums: bool) -> Self {
        let mut extra: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for f in extra_files.iter().map(PathBuf::from) {
            let pdf = f.extension().is_some_and(|x| x.eq_ignore_ascii_case("pdf"));
            if let (true, Some(name)) = (pdf, f.file_name()) {
                let list = extra.entry(name_key(&name.to_string_lossy())).or_default();
                if !list.contains(&f) {
                    list.push(f);
                }
            }
        }
        Self {
            canonical_root: root.as_ref().and_then(|r| std::fs::canonicalize(r).ok()),
            root,
            all: None,
            by_digest: None,
            scan_checksums,
            extra,
            extra_digests: HashMap::new(),
            used: HashSet::new(),
            observer: None,
        }
    }

    /// All PDFs below the folder (no symlinks, bounded depth and count).
    fn all(&mut self) -> &[PathBuf] {
        if self.all.is_none() {
            let mut out = Vec::new();
            let mut stack: Vec<(PathBuf, u32)> = self.root.iter().map(|r| (r.clone(), 0)).collect();
            while let Some((dir, depth)) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in entries.flatten() {
                    let Ok(kind) = e.file_type() else { continue };
                    let path = e.path();
                    if kind.is_dir() && depth < 6 {
                        stack.push((path, depth + 1));
                    } else if kind.is_file()
                        && path
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("pdf"))
                        && out.len() < MAX_FOLDER_FILES
                    {
                        out.push(path);
                    }
                }
            }
            out.sort();
            self.all = Some(out);
        }
        self.all.as_deref().unwrap_or_default()
    }

    /// A regular file that is not a symlink and, after resolving every link
    /// on the way, lies inside the selected folder (no escapes via a linked
    /// sub-folder or file).
    fn safe_file(&self, path: &Path) -> bool {
        let Some(root) = &self.canonical_root else {
            return false;
        };
        let plain = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
        plain && std::fs::canonicalize(path).is_ok_and(|c| c.starts_with(root))
    }

    /// The file of a listed document: at its original place, else by name
    /// directly in the folder, else among the extra files of its name (the
    /// first with its checksum), else by checksum anywhere below the folder.
    fn find(&mut self, d: &SrcDoc) -> Option<PathBuf> {
        let name = component(&d.filename)?;
        let mut hit = self.root.as_ref().and_then(|root| {
            let at_place = relative_dir(&d.directory).map(|dir| root.join(dir).join(name));
            at_place
                .into_iter()
                .chain([root.join(name)])
                .find(|c| self.safe_file(c))
        });
        if hit.is_none() {
            hit = self.extra_by_name(d, name);
        }
        if hit.is_none() && self.scan_checksums && !d.digest.is_empty() {
            if self.by_digest.is_none() {
                let mut map = HashMap::new();
                let all = self.all().to_vec();
                let total = all.len() as u32;
                for (i, f) in all.into_iter().enumerate() {
                    if let Some(o) = &self.observer {
                        // the answer is ignored: a preview has nothing to cancel
                        o.progress(MoneyMoneyDbImportProgress {
                            documents_done: i as u32,
                            documents_total: total,
                            ..Default::default()
                        });
                    }
                    if !self.safe_file(&f) {
                        continue;
                    }
                    let small = std::fs::metadata(&f).is_ok_and(|m| m.len() <= MAX_PDF_BYTES);
                    if let (true, Ok(bytes)) = (small, std::fs::read(&f)) {
                        map.entry(sha256_hex(&bytes)).or_insert(f);
                    }
                }
                // the reports above come before each read: say that the last one is done too
                if let Some(o) = &self.observer {
                    o.progress(MoneyMoneyDbImportProgress {
                        documents_done: total,
                        documents_total: total,
                        ..Default::default()
                    });
                }
                self.by_digest = Some(map);
            }
            hit = self
                .by_digest
                .as_ref()
                .and_then(|m| m.get(&d.digest))
                .cloned();
        }
        if let Some(h) = &hit {
            self.used.insert(h.clone());
        }
        hit
    }

    /// The extra file named like the document whose checksum it lists (any
    /// of them when it lists none). Each file is read once.
    fn extra_by_name(&mut self, d: &SrcDoc, name: &str) -> Option<PathBuf> {
        let candidates = self.extra.get(&name_key(name))?.clone();
        candidates.into_iter().find(|f| {
            let plain = std::fs::symlink_metadata(f).is_ok_and(|m| m.file_type().is_file());
            if !plain {
                return false;
            }
            if d.digest.is_empty() {
                // no checksum to compare: a file the import would refuse must not hide the next one
                return std::fs::metadata(f).is_ok_and(|m| m.len() <= MAX_PDF_BYTES);
            }
            let digest = self.extra_digests.entry(f.clone()).or_insert_with(|| {
                let small = std::fs::metadata(f).is_ok_and(|m| m.len() <= MAX_PDF_BYTES);
                small
                    .then(|| std::fs::read(f).ok())
                    .flatten()
                    .map(|b| sha256_hex(&b))
            });
            digest.as_deref() == Some(d.digest.as_str())
        })
    }

    /// PDFs in the folder that no listed document used.
    fn unlisted(&mut self) -> u32 {
        let all = self.all().to_vec();
        all.iter().filter(|f| !self.used.contains(*f)).count() as u32
    }
}

/// Archive section for a MoneyMoney document, from its file name (MoneyMoney
/// stores no document type): kontoauszug | abrechnung | steuer | postbox.
fn doc_type_for(file_name: &str) -> &'static str {
    let n = file_name.to_lowercase();
    if has_any(
        &n,
        &[
            "steuer",
            "jstb",
            "erträgnisaufstellung",
            "ertraegnisaufstellung",
        ],
    ) {
        "steuer"
    } else if has_any(&n, &["kontoauszug", "depotauszug"]) {
        "kontoauszug"
    } else if n.contains("abrechnung") {
        "abrechnung"
    } else {
        "postbox"
    }
}

// ------------------------------------------------------------------ rows

struct AccountRows {
    rows: Vec<MmRow>,
    pending: u32,
    split_parts: u32,
    /// Bookings not brought over as MoneyMoney has them (`account` left empty).
    issues: Vec<MoneyMoneyDbBookingIssue>,
    balance_cents: i64,
    /// `balance_cents` is MoneyMoney's displayed balance (not computed).
    balance_shown: bool,
    balance_source: String,
    balance_date: String,
    /// MoneyMoney has an opening balance ("Startsaldo") for the account: a
    /// usable balance-history row or the account's own initial balance.
    /// Carried over undated, its amount solved from `balance_cents` (#212).
    opening: bool,
}

impl AccountRows {
    /// Whether one of these bookings or split parts goes to [`TRANSFERS`]: one
    /// to or from another own account without a category (`mm_row`). Built from
    /// the rows the import stores, so pending and skipped bookings don't count.
    fn uses_transfer_category(&self) -> bool {
        let transfers = [TRANSFERS.to_string()];
        self.rows.iter().any(|r| {
            r.category_parts == transfers || r.splits.iter().any(|p| p.category_parts == transfers)
        })
    }
}

impl Source {
    /// The account groups from the top level down to `key`: (rowid, name).
    /// Groups without a name are skipped.
    fn group_chain(&self, key: Option<i64>) -> Vec<(i64, String)> {
        let mut chain = Vec::new();
        let mut next = key.unwrap_or(0);
        let mut seen = HashSet::new();
        while next > 0 && seen.insert(next) {
            let Some((name, parent, _)) = self.account_groups.get(&next) else {
                break;
            };
            if !name.is_empty() {
                chain.push((next, name.clone()));
            }
            next = *parent;
        }
        chain.reverse();
        chain
    }

    /// Position of every account group in MoneyMoney's sidebar order
    /// (a group, then its subgroups; siblings by `sort`).
    fn group_ranks(&self) -> HashMap<i64, usize> {
        let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
        for (id, (_, parent, _)) in &self.account_groups {
            // a parent that doesn't exist counts as top level
            let p = if self.account_groups.contains_key(parent) {
                *parent
            } else {
                0
            };
            children.entry(p).or_default().push(*id);
        }
        for list in children.values_mut() {
            // reversed: the stack below pops the first sibling first
            list.sort_by_key(|id| std::cmp::Reverse((self.account_groups[id].2, *id)));
        }
        let mut rank = HashMap::new();
        let mut stack = children.get(&0).cloned().unwrap_or_default();
        while let Some(id) = stack.pop() {
            if rank.contains_key(&id) {
                continue;
            }
            rank.insert(id, rank.len());
            stack.extend(children.get(&id).into_iter().flatten().copied());
        }
        rank
    }

    fn bank(&self, key: Option<i64>) -> Option<&SrcBank> {
        key.and_then(|k| self.banks.iter().find(|b| b.id == k))
    }

    /// GiroCrab connector (and stored key) for a MoneyMoney bank login. Like
    /// `connector_key_for`, but also looks at the login's accounts: bunq has
    /// branches in several countries (DE, NL, FR, ES, IT, …) and MoneyMoney
    /// may file the login under any of their codes, so a login whose accounts
    /// carry a bunq BIC or IBAN is mapped to the bunq connector.
    fn connector_key(&self, b: &SrcBank) -> Option<(ConnectorKind, String)> {
        let keyed = |k: ConnectorKind| (k, k.as_str().to_string());
        connector_key_for(&b.bankcode, &b.name).or_else(|| {
            let mut accounts = self.accounts.iter().filter(|a| a.bank_key == Some(b.id));
            if accounts
                .clone()
                .any(|a| is_bunq_account(&a.bic, &a.iban, &a.bankcode))
            {
                return Some(keyed(ConnectorKind::Bunq));
            }
            if accounts.clone().any(|a| is_ayvens_account(&a.bic, &a.iban)) {
                return Some(keyed(ConnectorKind::AyvensBank));
            }
            if is_easybank_de_account("", "", &b.bankcode)
                || accounts
                    .clone()
                    .any(|a| is_easybank_de_account(&a.bic, &a.iban, &a.bankcode))
            {
                return Some(keyed(ConnectorKind::Easybank));
            }
            // The Amazon Visa is issued by Open Bank (Zinia); MoneyMoney files
            // the login as "Openbank" (bank code 50034200). Open Bank also has
            // current accounts, so only a login holding the card maps to the
            // Amazon Visa connector.
            (is_openbank(&b.bankcode, &b.name)
                && accounts.any(|a| {
                    a.name.to_lowercase().contains("amazon")
                        || suggest_kind(a, Some(b)) == AccountKind::CreditCard
                }))
            .then(|| keyed(ConnectorKind::AmazonVisa))
        })
    }

    fn connector(&self, b: &SrcBank) -> Option<ConnectorKind> {
        self.connector_key(b).map(|(k, _)| k)
    }

    fn account_name(&self, a: &SrcAccount) -> String {
        if !a.name.is_empty() {
            return a.name.clone();
        }
        let bank = self.bank(a.bank_key).map(|b| b.name.as_str()).unwrap_or("");
        let s = format!("{bank} {}", a.account).trim().to_string();
        if s.is_empty() {
            format!("Konto {}", a.id)
        } else {
            s
        }
    }

    /// The other own MoneyMoney account a booking's counter account points to:
    /// by IBAN, or – for pre-SEPA bookings, cards and depots where MoneyMoney
    /// only has an account number – by account number (+ bank code / BIC when
    /// both sides have one), also against the BLZ/account number inside an
    /// own German IBAN.
    fn own_counter_account(
        &self,
        from: &SrcAccount,
        cp_account: &str,
        cp_bankcode: &str,
    ) -> Option<&SrcAccount> {
        let cp = norm_account_id(cp_account);
        if cp.len() < 4 {
            return None;
        }
        let cp_iban = validate_iban(cp_account).then(|| normalize_iban(cp_account));
        // (account number, bank code) as written in a German IBAN
        let cp_de = cp_iban.as_deref().and_then(de_iban_parts);
        let cp_bank = norm_account_id(cp_bankcode);
        let bank_ok = |own_bank: &str| {
            let own_bank = norm_account_id(own_bank);
            cp_bank.is_empty() || own_bank.is_empty() || own_bank == cp_bank
        };
        self.accounts.iter().filter(|o| o.id != from.id).find(|o| {
            if let Some(iban) = &cp_iban {
                if !o.iban.is_empty() {
                    return *iban == o.iban;
                }
                // own account without IBAN in MoneyMoney: compare the German
                // IBAN's account number / BLZ with it
                return cp_de.as_ref().is_some_and(|(kto, blz)| {
                    norm_account_id(&o.account) == *kto
                        && (o.bankcode.is_empty() || norm_account_id(&o.bankcode) == *blz)
                });
            }
            let own_acc = norm_account_id(&o.account);
            if !own_acc.is_empty()
                && own_acc == cp
                && (bank_ok(&o.bankcode) || (!o.bic.is_empty() && bank_ok(&o.bic)))
            {
                return true;
            }
            de_iban_parts(&o.iban).is_some_and(|(kto, blz)| kto == cp && bank_ok(&blz))
        })
    }

    /// Normalised bookings of one account: booked only, a split booking with its
    /// parts as splits (#877, see [`into_split`]), plus the balance (see module docs).
    fn rows_for(&self, a: &SrcAccount) -> AccountRows {
        let txs: Vec<&SrcTx> = self.txs.iter().filter(|t| t.account_key == a.id).collect();
        let ids: HashSet<i64> = txs.iter().map(|t| t.id).collect();
        let is_part = |t: &SrcTx| t.split_key.is_some_and(|k| k != t.id && ids.contains(&k));
        let parents: HashSet<i64> = txs
            .iter()
            .filter(|t| is_part(t))
            .filter_map(|t| t.split_key)
            .collect();
        let mut out = AccountRows {
            rows: Vec::new(),
            pending: 0,
            split_parts: 0,
            issues: Vec::new(),
            balance_cents: 0,
            balance_shown: false,
            balance_source: String::new(),
            balance_date: String::new(),
            opening: false,
        };
        // (date, cents) of the booked bookings that count for the balance:
        // parents (not their parts), account currency only.
        let mut counted: Vec<(String, i64)> = Vec::new();
        // rows in order, each with its id if it is a split booking; the parts by parent
        let mut staged: Vec<(MmRow, Option<i64>)> = Vec::new();
        let mut parts_of: BTreeMap<i64, Vec<MmRow>> = BTreeMap::new();
        let issue_of = |t: &SrcTx, date: Option<String>, cents, kind| MoneyMoneyDbBookingIssue {
            mm_account_key: String::new(),
            account: String::new(),
            booking_date: date.unwrap_or_default(),
            amount_cents: cents,
            currency: if t.currency.is_empty() {
                &a.currency
            } else {
                &t.currency
            }
            .clone(),
            name: [&t.name, &t.purpose]
                .into_iter()
                .map(|s| crate::text::clean_bank_text(s.trim()))
                .find(|s| !s.is_empty())
                .unwrap_or_default(),
            kind,
        };
        // split bookings that are not imported (pending, no date or amount), by id:
        // reported once with their parts, which come one by one
        let mut unsplit: HashMap<i64, MoneyMoneyDbBookingIssue> = HashMap::new();
        // the same bookings as rows: those pending, with date and amount
        let mut pending_whole: HashMap<i64, MmRow> = HashMap::new();
        for t in &txs {
            let date = t.ts.and_then(unix_to_date);
            let cents = t.amount.and_then(real_to_cents);
            let (Some(date), Some(cents)) = (date.clone(), cents) else {
                let kind = if t.booked {
                    MoneyMoneyDbIssueKind::MissingDateOrAmount
                } else {
                    MoneyMoneyDbIssueKind::SplitWithoutBooking
                };
                if parents.contains(&t.id) {
                    unsplit.insert(t.id, issue_of(t, date, cents, kind));
                } else if t.booked {
                    out.issues.push(issue_of(t, date, cents, kind));
                }
                continue;
            };
            if !t.booked {
                out.pending += 1;
                if parents.contains(&t.id) {
                    let kind = MoneyMoneyDbIssueKind::SplitWithoutBooking;
                    let row = self.mm_row(a, t, date, cents);
                    pending_whole.insert(t.id, row.clone());
                    unsplit.insert(t.id, row_issue(&row, Some(cents), kind));
                }
                continue;
            }
            let parent = t.split_key.filter(|_| is_part(t));
            if parent.is_none() && (t.currency.is_empty() || t.currency == a.currency) {
                counted.push((date.clone(), cents)); // the parent carries the full amount
            }
            let row = self.mm_row(a, t, date, cents);
            match parent {
                Some(k) => parts_of.entry(k).or_default().push(row),
                None => staged.push((row, parents.contains(&t.id).then_some(t.id))),
            }
        }
        for (mut row, split) in staged {
            let Some(id) = split else {
                out.rows.push(row);
                continue;
            };
            match into_split(&mut row, parts_of.remove(&id).unwrap_or_default()) {
                Ok(()) => out.rows.push(row),
                // no part to import (pending ones only): the booking as it is
                Err(parts) if parts.is_empty() => out.rows.push(row),
                Err(mut parts) => {
                    let sum = parts
                        .iter()
                        .try_fold(0i64, |acc, p| acc.checked_add(p.amount_cents));
                    let kind = if parts.iter().any(|p| p.currency != row.currency) {
                        Some(MoneyMoneyDbIssueKind::SplitCurrencyDiffers)
                    } else if sum != Some(row.amount_cents) {
                        Some(MoneyMoneyDbIssueKind::SplitSumDiffers)
                    } else {
                        None // every part 0.00, as is the booking: nothing is lost
                    };
                    out.issues
                        .extend(kind.map(|k| row_issue(&row, Some(row.amount_cents), k)));
                    out.split_parts += parts.len() as u32;
                    let whole = Arc::new(row);
                    for p in &mut parts {
                        p.whole = Some(whole.clone());
                    }
                    out.rows.extend(parts);
                }
            }
        }
        // parts of a parent that is not imported (pending, no date or amount)
        for (id, mut parts) in parts_of {
            // `is_part` keeps only parts whose parent is in this account
            if let Some(issue) = unsplit.remove(&id) {
                // a pending booking whose parts are all 0.00 adds nothing
                let lost = issue.kind == MoneyMoneyDbIssueKind::MissingDateOrAmount;
                if lost || parts.iter().any(|p| p.amount_cents != 0) {
                    out.issues.push(issue);
                }
            }
            if let Some(whole) = pending_whole.remove(&id) {
                let whole = Arc::new(whole);
                for p in &mut parts {
                    p.whole = Some(whole.clone());
                }
            }
            out.split_parts += parts.len() as u32;
            out.rows.extend(parts);
        }
        // a booked one without date or amount and no part to import is lost too
        let mut lost: Vec<_> = unsplit
            .into_iter()
            .filter(|(_, i)| i.kind == MoneyMoneyDbIssueKind::MissingDateOrAmount)
            .collect();
        lost.sort_by_key(|(id, _)| *id);
        out.issues.extend(lost.into_iter().map(|(_, i)| i));
        let last = out
            .rows
            .iter()
            .map(|r| r.booking_date.clone())
            .max()
            .unwrap_or_default();
        out.opening = match self.balances.get(&(a.id, a.currency.clone())) {
            Some((_, v)) => real_to_cents(*v).is_some(),
            None => a
                .initial_balance
                .filter(|v| *v != 0.0)
                .and_then(real_to_cents)
                .is_some(),
        };
        if let Some((cents, cur)) = &a.shown_balance
            && (cur.is_empty() || *cur == a.currency)
        {
            let d = a.balance_ts.and_then(unix_to_date).unwrap_or_default();
            out.balance_cents = *cents;
            out.balance_shown = true;
            out.balance_source = if d.is_empty() {
                tr("Saldo laut Datenbank").into()
            } else {
                trf("Saldo laut Datenbank ({0})", &[&d])
            };
            out.balance_date = last.max(d);
            return out;
        }
        let (base, source, base_date) = match self.balances.get(&(a.id, a.currency.clone())) {
            Some((ts, v)) => {
                let d = unix_to_date(*ts).unwrap_or_default();
                (
                    *v,
                    trf(
                        "Anfangssaldo laut Saldenverlauf der Datenbank ({0}) + Umsätze",
                        &[&d],
                    ),
                    d,
                )
            }
            None => match a.initial_balance {
                Some(v) if v != 0.0 => (
                    v,
                    tr("Anfangssaldo des Kontos + Umsätze").into(),
                    String::new(),
                ),
                _ => (0.0, tr("Summe der Umsätze").into(), String::new()),
            },
        };
        // An initial balance from the balance history applies from its date on:
        // earlier bookings are already part of it. (`base_date` is "" for the
        // account's own initial balance → every booking counts.)
        let sum: i64 = counted
            .iter()
            .filter(|(d, _)| *d >= base_date)
            .map(|(_, c)| c)
            .sum();
        out.balance_cents = real_to_cents(base).unwrap_or(0) + sum;
        out.balance_source = source;
        out.balance_date = last.max(base_date);
        out
    }

    /// One booked MoneyMoney booking as a row (`date` / `cents` already parsed).
    fn mm_row(&self, a: &SrcAccount, t: &SrcTx, date: String, cents: i64) -> MmRow {
        let clean = |s: &str| crate::text::clean_bank_text(s.trim());
        let own = self.own_counter_account(a, &t.cp_account, &t.cp_bankcode);
        let mut path = t
            .category_key
            .and_then(|k| self.categories.by_id.get(&k))
            .map(|&i| self.categories.items[i].path.clone())
            .unwrap_or_default();
        // Issue #94: a booking to / from another own account is a transfer,
        // also when MoneyMoney only has the account number (pre-SEPA,
        // cards, depots) – uncategorised ones go to "Umbuchungen".
        if own.is_some() && path.is_empty() {
            path = vec![TRANSFERS.to_string()];
        }
        let iban = if validate_iban(&t.cp_account) {
            normalize_iban(&t.cp_account)
        } else {
            own.map(|o| o.iban.clone())
                .filter(|i| validate_iban(i))
                .unwrap_or_default()
        };
        MmRow {
            booking_date: date,
            value_date: t.value_ts.and_then(unix_to_date).unwrap_or_default(),
            amount_cents: cents,
            currency: if t.currency.is_empty() {
                a.currency.clone()
            } else {
                t.currency.clone()
            },
            name: clean(&t.name),
            iban,
            bic: if looks_like_bic(&t.cp_bankcode) {
                t.cp_bankcode.to_uppercase()
            } else {
                String::new()
            },
            purpose: clean(&t.purpose),
            booking_text: clean(&t.booking_text),
            category: path.join("\\"),
            category_parts: path,
            note: t.comment.clone(),
            checkmark: t.checkmark,
            mandate_ref: t.mref.clone(),
            creditor_id: t.cred.clone(),
            end_to_end: t.eref.clone(),
            source_key: (t.id > 0).then(|| {
                // The rowid is local to the source DB. Include its account and
                // stable booking facts so reused rowids alone never match.
                let anchor = (
                    a.id,
                    &a.bankcode,
                    &a.account,
                    &a.iban,
                    &a.currency,
                    t.id,
                    t.ts,
                    t.amount.map(f64::to_bits),
                    &t.currency,
                    &t.cp_account,
                    &t.cp_bankcode,
                    &t.eref,
                    &t.mref,
                    &t.cred,
                    &t.name,
                );
                sha256_hex(&serde_json::to_vec(&anchor).expect("serializable booking identity"))
            }),
            ..Default::default()
        }
    }
}

/// The counterparty of `row`, else its purpose ("" when neither).
fn issue_name(row: &MmRow) -> &str {
    if row.name.trim().is_empty() {
        row.purpose.trim()
    } else {
        row.name.trim()
    }
}

/// An issue about the booking `row` (its date, currency and name) with `amount_cents`.
pub(crate) fn row_issue(
    row: &MmRow,
    amount_cents: Option<i64>,
    kind: MoneyMoneyDbIssueKind,
) -> MoneyMoneyDbBookingIssue {
    MoneyMoneyDbBookingIssue {
        mm_account_key: String::new(),
        account: String::new(),
        booking_date: row.booking_date.clone(),
        amount_cents,
        currency: row.currency.clone(),
        name: issue_name(row).to_string(),
        kind,
    }
}

impl MoneyMoneyDbBookingIssue {
    /// Whether it is about the booking `row` (as [`row_issue`] names one), whatever
    /// its reason.
    fn is_about(&self, row: &MmRow) -> bool {
        self.booking_date == row.booking_date
            && self.amount_cents == Some(row.amount_cents)
            && self.currency == row.currency
            && self.name == issue_name(row)
    }
}

/// #877: lets `row`, a MoneyMoney split booking, carry its `parts` as GiroCrab
/// splits; the booking itself keeps no category. GiroCrab needs the parts to
/// add up exactly to the booking, at least two of them ≠ 0: parts of 0 are
/// dropped, a single remaining part only passes on its category (and note).
/// Otherwise the parts come back, to be imported as bookings of their own (as
/// before #877). A part without a category takes the booking's. Only a split
/// keeps its parts ([`MmRow::parts`]): a plain booking matches a part imported
/// before by itself.
fn into_split(row: &mut MmRow, parts: Vec<MmRow>) -> Result<(), Vec<MmRow>> {
    let sum = parts
        .iter()
        .try_fold(0i64, |acc, p| acc.checked_add(p.amount_cents));
    let live: Vec<&MmRow> = parts.iter().filter(|p| p.amount_cents != 0).collect();
    if sum != Some(row.amount_cents)
        || live.is_empty()
        || parts.iter().any(|p| p.currency != row.currency)
    {
        return Err(parts);
    }
    let path = |p: &MmRow| {
        if p.category_parts.is_empty() {
            row.category_parts.clone()
        } else {
            p.category_parts.clone()
        }
    };
    if let [p] = live[..] {
        let (cat, note) = (path(p), p.note.clone());
        row.category = cat.join("\\");
        row.category_parts = cat;
        if row.note.trim().is_empty() {
            row.note = note;
        }
    } else {
        // the part's own name / purpose, where it says more than the booking's
        fn differs<'a>(own: &'a str, whole: &str) -> Option<&'a str> {
            let own = own.trim();
            (!own.is_empty() && !own.eq_ignore_ascii_case(whole.trim())).then_some(own)
        }
        let splits = live
            .iter()
            .map(|p| MmSplit {
                amount_cents: p.amount_cents,
                category_parts: path(p),
                note: p.note.trim().to_string(),
                text: [
                    differs(&p.name, &row.name),
                    differs(&p.purpose, &row.purpose),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
            })
            .collect();
        row.splits = splits;
        row.category.clear();
        row.category_parts.clear();
        row.parts = parts;
    }
    Ok(())
}

// ------------------------------------------------------------------ vault side

/// Live target of an earlier import, including a bank account a twin was folded into.
fn reused_account(conn: &Connection, a: &SrcAccount) -> CoreResult<Option<i64>> {
    let Some(id) = reused_by_ref(conn, &own_ref(conn, a)?)? else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT id FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
        [id],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn reused_by_ref(conn: &Connection, ext: &str) -> CoreResult<Option<i64>> {
    conn.query_row(
        "SELECT id FROM accounts WHERE external_ref = ?1 ORDER BY deleted_ms IS NOT NULL, id LIMIT 1",
        [ext],
        |r| r.get::<_, i64>(0),
    )
    .optional()?
    .map(|id| crate::sync_merge::twins::folded_into(conn, id).map(|bank| bank.unwrap_or(id)))
    .transpose()
}

/// The reference `a`'s account carries: [`ext_ref`], unless the account an earlier import
/// gave it (or the bank account that one was folded into) is now in another known currency
/// (#1993). Then `a` gets an account of its own under `<ext_ref>:<currency>`: one with the
/// same reference would be merged with the other one on the user's other devices.
/// Once that account exists, `a` stays in it, also when the old one is back in `a`'s
/// currency or has none (#2134): else its bookings would land in both.
fn own_ref(conn: &Connection, a: &SrcAccount) -> CoreResult<String> {
    let ext = ext_ref(a);
    let source = a.currency.trim().to_uppercase();
    let own = format!("{ext}:{source}");
    if reused_by_ref(conn, &own)?.is_some() {
        return Ok(own);
    }
    let Some(id) = reused_by_ref(conn, &ext)? else {
        return Ok(ext);
    };
    let cur: String = conn.query_row(
        "SELECT IFNULL(currency, '') FROM accounts WHERE id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let cur = cur.trim().to_uppercase();
    Ok(if cur.is_empty() || cur == source {
        ext
    } else {
        own
    })
}

/// The vault account each MoneyMoney account is merged into, keyed by its
/// MoneyMoney rowid. A vault account is claimed at most once: MoneyMoney keeps
/// closed / duplicate accounts with the same IBAN (issue #94), and without this
/// all of them would be merged into one account. Matches by `external_ref`
/// (an earlier import) win over IBAN matches. Also returns the MoneyMoney accounts
/// whose IBAN fits several vault accounts equally well (`match_by_iban`).
fn find_existing_accounts(
    conn: &Connection,
    src: &Source,
) -> CoreResult<(HashMap<i64, (i64, String)>, HashSet<i64>)> {
    let accounts = &src.accounts;
    let mut out: HashMap<i64, (i64, String)> = HashMap::new();
    let mut claimed: HashSet<i64> = HashSet::new();
    for a in accounts {
        if let Some(id) = reused_account(conn, a)? {
            let name = conn.query_row("SELECT name FROM accounts WHERE id = ?1", [id], |r| {
                r.get(0)
            })?;
            claimed.insert(id);
            out.insert(a.id, (id, name));
        }
    }
    let ambiguous = match_by_iban(conn, accounts, &mut out, &mut claimed)?;
    // a card already synced through a login the import links the bank to (`import_logins`,
    // set up by hand before): MoneyMoney has no IBAN for it, the number decides among the
    // cards of all those logins, so a number that fits cards on two of them is not guessed
    for b in &src.banks {
        let cards: Vec<&SrcAccount> = accounts
            .iter()
            .filter(|a| a.bank_key == Some(b.id) && a.iban.is_empty() && !out.contains_key(&a.id))
            .filter(|a| suggest_kind(a, Some(b)) == AccountKind::CreditCard)
            .collect();
        if cards.is_empty() {
            continue;
        }
        let mut logins = import_logins(conn, src, b, None)?;
        logins.sort_unstable();
        logins.dedup();
        // the cards `card_taken_over_from` accepts too: no IBAN (a typed one, #2607, does not
        // count), and below in `a`'s currency (a card in another currency is not `a`, not even
        // for a tie, #1976)
        let mut st = conn.prepare(
            "SELECT id, name, IFNULL(account_number, ''), upper(IFNULL(currency, '')) FROM accounts
             WHERE connection_id = ?1 AND kind = ?2 AND deleted_ms IS NULL
               AND external_ref NOT LIKE 'moneymoney-db:%'
               AND (replace(IFNULL(iban, ''), ' ', '') = '' OR iban_ms > 0)",
        )?;
        let mut synced: Vec<(i64, String, String, String)> = Vec::new();
        for login in logins {
            let rows = st.query_map(params![login, AccountKind::CreditCard.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            synced.extend(rows.collect::<Result<Vec<_>, _>>()?);
        }
        for a in cards {
            let currency = a.currency.trim().to_uppercase();
            let free = synced
                .iter()
                .enumerate()
                .filter(|(_, (id, _, _, cur))| {
                    !claimed.contains(id) && (cur.is_empty() || *cur == currency)
                })
                .map(|(i, (_, _, number, _))| (i, number.as_str()));
            if let CardMatch::One(i) = card_by_number(free, &a.account) {
                let (id, name, _, _) = &synced[i];
                claimed.insert(*id);
                out.insert(a.id, (*id, name.clone()));
            }
        }
    }
    Ok((out, ambiguous))
}

/// A vault account with a MoneyMoney account's IBAN that can take its bookings.
struct IbanCandidate {
    id: i64,
    name: String,
    /// In the MoneyMoney account's currency; otherwise the vault account has none.
    exact: bool,
    connected: bool,
}

/// The IBAN matches of [`find_existing_accounts`] (#1993). Wallets in several currencies
/// share one IBAN, so a vault account in another currency or a deleted one is never a
/// match, and one in the same currency comes before one without a currency. Of equally
/// good ones a bank-synced account comes first; two left name no target. MoneyMoney
/// accounts that want the same account (a closed and an open one with one IBAN, #94, or
/// wallets in several currencies) get none of it, so neither the order of the accounts
/// here nor in MoneyMoney decides. Returns the MoneyMoney accounts left without a target
/// that need a choice.
fn match_by_iban(
    conn: &Connection,
    accounts: &[SrcAccount],
    out: &mut HashMap<i64, (i64, String)>,
    claimed: &mut HashSet<i64>,
) -> CoreResult<HashSet<i64>> {
    let mut st = conn.prepare(
        "SELECT id, name, IFNULL(currency, ''), connection_id IS NOT NULL
           FROM accounts WHERE upper(replace(iban, ' ', '')) = ?1 AND deleted_ms IS NULL
          ORDER BY id",
    )?;
    let mut open: Vec<(i64, String, Vec<IbanCandidate>)> = Vec::new();
    for a in accounts
        .iter()
        .filter(|a| !a.iban.is_empty() && !out.contains_key(&a.id))
    {
        let currency = a.currency.trim().to_uppercase();
        let mut candidates = Vec::new();
        for row in st.query_map([&a.iban], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?))
        })? {
            let (id, name, cur, connected) = row?;
            // all whitespace, like the check in `target_account` (SQLite's trim takes only spaces)
            let cur = cur.trim().to_uppercase();
            if cur.is_empty() || cur == currency {
                let exact = !cur.is_empty();
                candidates.push(IbanCandidate {
                    id,
                    name,
                    exact,
                    connected,
                });
            }
        }
        open.push((a.id, currency, candidates));
    }
    let mut ambiguous = HashSet::new();
    for exact in [true, false] {
        loop {
            // (index into `open`, wanted vault account) of each account still open
            let mut wants: Vec<(usize, &IbanCandidate)> = Vec::new();
            for (i, (mm_id, _, candidates)) in open.iter().enumerate() {
                if out.contains_key(mm_id) || ambiguous.contains(mm_id) {
                    continue;
                }
                let free = candidates
                    .iter()
                    .filter(|c| c.exact == exact && !claimed.contains(&c.id));
                let synced = free.clone().any(|c| c.connected);
                let mut best = free.filter(|c| c.connected || !synced);
                match (best.next(), best.next()) {
                    (Some(c), None) => wants.push((i, c)),
                    (Some(_), Some(_)) => {
                        ambiguous.insert(*mm_id);
                    }
                    _ => {}
                }
            }
            if wants.is_empty() {
                break;
            }
            for &(i, c) in &wants {
                if wants.iter().any(|w| w.1.id == c.id && w.0 != i) {
                    ambiguous.insert(open[i].0);
                } else if claimed.insert(c.id) {
                    out.insert(open[i].0, (c.id, c.name.clone()));
                }
            }
        }
    }
    Ok(ambiguous)
}

/// Whether the vault account `id` is the MoneyMoney card `a` that a fetch took over by its
/// number (#1691): neither has an IBAN (one the user typed in, #2607, does not count), the
/// account is a card under the bank's reference on a login the import links `a`'s bank to
/// (`import_logins`), in `a`'s currency, and the number the import stored (a fetch never
/// replaces it) names `a` and no other MoneyMoney account. `chosen`: the way this import
/// connects `a`'s bank, if it sets one up.
fn card_taken_over_from(
    conn: &Connection,
    src: &Source,
    chosen: Option<&MoneyMoneyDbConnectionOption>,
    a: &SrcAccount,
    id: i64,
) -> CoreResult<bool> {
    let Some(b) = src.bank(a.bank_key).filter(|_| a.iban.is_empty()) else {
        return Ok(false);
    };
    let card: Option<(Option<i64>, String)> = conn
        .query_row(
            "SELECT connection_id, IFNULL(account_number, '') FROM accounts
             WHERE id = ?1 AND kind = ?2 AND external_ref NOT LIKE 'moneymoney-db:%'
               AND (replace(IFNULL(iban, ''), ' ', '') = '' OR iban_ms > 0)
               AND upper(IFNULL(currency, '')) IN ('', ?3)",
            params![
                id,
                AccountKind::CreditCard.as_str(),
                a.currency.trim().to_uppercase()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((Some(login), number)) = card else {
        return Ok(false);
    };
    if !import_logins(conn, src, b, chosen)?.contains(&login) {
        return Ok(false);
    }
    let numbers = src.accounts.iter().map(|x| (x.id, x.account.as_str()));
    Ok(card_by_number(numbers, &number) == CardMatch::One(a.id))
}

/// The existing logins the import links `b`'s accounts to (`connect_banks`): the one for
/// each way it offers to connect the bank (its own connector, the comdirect FinTS
/// alternative, Enable Banking) and for `chosen`, the way picked in this import.
fn import_logins(
    conn: &Connection,
    src: &Source,
    b: &SrcBank,
    chosen: Option<&MoneyMoneyDbConnectionOption>,
) -> CoreResult<Vec<i64>> {
    let offered = connection_options(src, b, &psd2_catalog());
    let mut out = Vec::new();
    for o in offered.iter().chain(chosen) {
        let login = match (o.via, &o.psd2_bank) {
            (MoneyMoneyDbConnectionVia::EnableBanking, Some(bank)) => {
                psd2_login(conn, &psd2_key(&bank.aspsp, &bank.country))?
            }
            (MoneyMoneyDbConnectionVia::EnableBanking, None) => None,
            _ => find_connection(conn, o.connector, &o.key, &b.username)?,
        };
        out.extend(login);
    }
    Ok(out)
}

fn find_connection(
    conn: &Connection,
    kind: ConnectorKind,
    key: &str,
    login: &str,
) -> CoreResult<Option<i64>> {
    let login = crate::vault::connections::normalize_login(kind, login);
    let mut st = conn
        .prepare("SELECT id, login_name FROM bank_connections WHERE connector = ?1 AND deleted_ms IS NULL ORDER BY id")?;
    let rows: Vec<(i64, String)> = st
        .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .find(|(_, l)| {
            crate::vault::connections::normalize_login(kind, l).eq_ignore_ascii_case(&login)
        })
        .map(|(id, _)| id))
}

/// #2817: the restored login kept its portal key, so the deleted row hid the
/// fresh import from normal adoption. Only the sole active card on that
/// login can take the released key, and only if its identifiers agree.
pub(crate) fn adopt_reimported_portal_card(
    conn: &Connection,
    connection_id: i64,
    retired: i64,
    external_ref: &str,
    currency: &str,
    retired_after: i64,
) -> CoreResult<Option<i64>> {
    // Both numbers came from the import. Matching only the last four digits
    // could hide a different prefix on a partially masked card.
    let candidate: Option<i64> = conn.query_row(
        "SELECT a.id
           FROM accounts a JOIN accounts old ON old.connection_id = a.connection_id
           JOIN bank_connections c ON c.id = a.connection_id
          WHERE old.id = ?1 AND old.deleted_ms <= c.created_ms AND old.kind = 'credit_card'
            AND upper(old.currency) = upper(?3)
            AND a.id = (SELECT min(id) FROM accounts WHERE connection_id = ?2
                         AND kind = 'credit_card' AND upper(currency) = upper(?3)
                         AND deleted_ms IS NULL AND archived_unix IS NULL HAVING count(*) = 1)
            AND a.external_ref LIKE 'moneymoney-db:%' AND a.external_ref NOT LIKE ?4 || '%'
            AND (IFNULL(a.account_number, '') = '' OR IFNULL(old.account_number, '') = ''
                 OR a.account_number = old.account_number)
            AND (a.iban_ms > 0 OR old.iban_ms > 0 OR IFNULL(a.iban, '') = '' OR IFNULL(old.iban, '') = ''
                 OR upper(replace(a.iban, ' ', '')) = upper(replace(old.iban, ' ', '')))",
        params![retired, connection_id, currency, crate::vault::connections::SWITCH_MARK],
        |r| r.get(0),
    ).optional()?;
    let Some(id) = candidate else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE accounts SET external_ref = ?1, created_ms = max(created_ms, ?2) WHERE id = ?3",
        params![external_ref, retired_after, id],
    )?;
    Ok(Some(id))
}

/// [`adopt_account_checked`] without the ambiguity flag (tests only).
#[cfg(test)]
pub(crate) fn adopt_account(
    conn: &Connection,
    connection_id: i64,
    external_ref: &str,
    iban: &str,
    account_number: &str,
    currency: &str,
    kind: AccountKind,
    fetched_cards: &[&str],
) -> CoreResult<Option<i64>> {
    let mut ambiguous = false;
    adopt_account_checked(
        conn,
        connection_id,
        external_ref,
        iban,
        account_number,
        currency,
        kind,
        fetched_cards,
        &mut ambiguous,
    )
}

/// Called by `store_fetch` when a synced account is not known yet: takes over
/// an account created by this importer instead of adding a second one. Matched
/// by IBAN; without one (credit cards, PayPal) by the card number among the
/// imported accounts of that kind linked to this bank login, else only when
/// exactly one of them is. `fetched_cards`: the numbers of every card (for a
/// depot: of every depot) in this fetch, so the fallback never takes a card
/// another fetched card matches. A depot is matched by its depot number; without
/// a match it takes the only imported one only when this fetch has no other
/// depot (#2112).
/// Without an IBAN the imported accounts of a never-synced login of the same
/// institution count too (#834: PayPal imported as a direct login, then set up
/// through Enable Banking), and a different currency never matches.
/// Scalable (`sc:*`, no IBAN): also imported accounts without a connection;
/// several candidates or several fetched accounts of that kind set `ambiguous`,
/// so `store_fetch` skips the `adopt_unlinked` fallback instead of guessing.
pub(crate) fn adopt_account_checked(
    conn: &Connection,
    connection_id: i64,
    external_ref: &str,
    iban: &str,
    account_number: &str,
    currency: &str,
    kind: AccountKind,
    fetched_cards: &[&str],
    ambiguous: &mut bool,
) -> CoreResult<Option<i64>> {
    let iban = normalize_iban(iban);
    // Scalable supplies no stable account number or IBAN. Never guess when
    // multiple accounts of the same kind are returned.
    let scalable = external_ref.starts_with("sc:");
    // „Abrufweg umstellen“ marked it: the same way back finds it by its old
    // reference, also without an IBAN (a depot next to a deleted twin, #537)
    let switched: Option<i64> = conn
        .query_row(
            "SELECT id FROM accounts WHERE connection_id = ?1 AND external_ref = ?2 AND deleted_ms IS NULL",
            params![connection_id, format!("{}{external_ref}", crate::vault::connections::SWITCH_MARK)],
            |r| r.get(0),
        )
        .optional()?;
    let id: Option<i64> = if switched.is_some() {
        switched
    } else if scalable && iban.is_empty() && fetched_cards.len() != 1 {
        *ambiguous = true;
        return Ok(None);
    } else if iban.is_empty() {
        // Prefer imported accounts without an IBAN; a connector that reports
        // none (Amazon Visa web login) may still find the card with the IBAN
        // MoneyMoney stored for it – if it is the only one of its kind here.
        // includes soft-deleted rows: `store_fetch` revives or skips them;
        // archived (closed in MoneyMoney) accounts are never guessed, or an old
        // card next to the active one would block the takeover (#816); nor are
        // those the #998 repair reactivated while another one fits (they may
        // be closed cards, too). An IBAN the user typed in (#2607) is no
        // IBAN of the bank: the account counts as one without.
        let unknown = archive_unknown(conn)?;
        let mut st = conn.prepare(
            "SELECT id, IFNULL(account_number, ''), replace(IFNULL(iban, ''), ' ', '') <> '' AND iban_ms = 0,
                    upper(IFNULL(currency, ''))
             FROM accounts WHERE connection_id = ?1 AND external_ref LIKE 'moneymoney-db:%'
               AND kind IN (?2, ?3) AND archived_unix IS NULL",
        )?;
        // a Bitpanda fiat wallet: MoneyMoney's import files "Bitpanda Cash (EUR)"
        // as cash because of its name
        let bitpanda_fiat = external_ref.starts_with(crate::connectors::bitpanda::FIAT_PREFIX);
        let also = if bitpanda_fiat {
            AccountKind::Cash
        } else {
            kind
        };
        let mut rows: Vec<(i64, String, bool, String)> = Vec::new();
        let mut own_ids: Vec<i64> = Vec::new();
        for login in
            std::iter::once(connection_id).chain(unsynced_twin_logins(conn, connection_id)?)
        {
            let found = st
                .query_map(params![login, kind.as_str(), also.as_str()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            if login == connection_id {
                own_ids.extend(found.iter().map(|r| r.0));
            }
            rows.extend(found);
        }
        if scalable {
            let mut unlinked = conn.prepare(
                "SELECT id, IFNULL(account_number, ''), replace(IFNULL(iban, ''), ' ', '') <> '' AND iban_ms = 0,
                        upper(IFNULL(currency, ''))
                 FROM accounts WHERE connection_id IS NULL
                   AND external_ref LIKE 'moneymoney-db:%'
                   AND lower(trim(bank_name)) = 'scalable capital'
                   AND kind = ?1 AND archived_unix IS NULL AND deleted_ms IS NULL",
            )?;
            rows.extend(
                unlinked
                    .query_map([kind.as_str()], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        // Connectors that omit the IBAN (e.g. Amazon Visa web login, Trade
        // Republic clearing account) may still adopt a single imported account
        // of the same kind and currency on this login (#1114); an account with
        // an IBAN of its own is otherwise never taken over without matching it
        let widen = scalable
            || kind == AccountKind::CreditCard
            || (kind == AccountKind::Checking && external_ref == "tr:cash")
            // one wallet per currency: the currency tells them apart
            || bitpanda_fiat;
        // only accounts in the fetched currency ("" = any) are candidates, by card
        // number or not: a card in another currency is never taken over. A depot
        // with an IBAN stays a candidate for its depot number: the import may
        // store the cash account's IBAN on it (#3304); without a number match
        // it is never guessed (`fits` below)
        let currency = currency.trim().to_uppercase();
        let depot_by_number = kind == AccountKind::Brokerage;
        let mut rows: Vec<_> = rows
            .into_iter()
            .filter(|(_, _, has_iban, cur)| {
                (widen || depot_by_number || !has_iban)
                    && (currency.is_empty() || cur.is_empty() || *cur == currency)
            })
            .collect();
        if scalable && rows.len() != 1 {
            *ambiguous = rows.len() > 1;
            return Ok(None);
        }
        if rows.iter().any(|r| own_ids.contains(&r.0)) {
            rows.retain(|r| own_ids.contains(&r.0));
        }
        let card = kind == AccountKind::CreditCard;
        let depot = kind == AccountKind::Brokerage;
        // cards compare by card number, depots by depot number (#2112)
        let same_number = |a: &str, b: &str| {
            if depot {
                same_depot_number(a, b)
            } else {
                same_card_number(a, b)
            }
        };
        // the other way reports a marked account under another reference
        // (FinTS `<number>-Depot`, REST its depot id): the only live one of
        // its kind and currency is it, deleted leftovers and archived ones
        // (the switch marks those too) don't count; a depot goes by its
        // number first, a switched-off one included
        let marked = {
            let mut st = conn.prepare(
                "SELECT id, IFNULL(account_number, '') FROM accounts WHERE connection_id = ?1 AND kind = ?2
                   AND external_ref LIKE ?4 || '%' AND deleted_ms IS NULL
                   AND archived_unix IS NULL
                   AND (replace(IFNULL(iban, ''), ' ', '') = '' OR iban_ms > 0)
                   AND (?3 = '' OR upper(IFNULL(currency, '')) IN ('', ?3)) LIMIT 2",
            )?;
            let live: Vec<(i64, String)> = st
                .query_map(
                    params![
                        connection_id,
                        kind.as_str(),
                        currency,
                        crate::vault::connections::SWITCH_MARK
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<Result<_, _>>()?;
            // a depot by its number first, also a switched-off one: with two
            // depots the only live one may be the other's (#3285)
            let by_number = if depot {
                marked_depot_by_number(conn, connection_id, &currency, account_number)?
            } else {
                None
            };
            // the only live one, unless its number names another fetched depot
            let names_other = |number: &str| {
                depot
                    && fetched_cards
                        .iter()
                        .any(|f| *f != account_number && depot_names(number, f))
            };
            match (by_number, live.as_slice()) {
                (Some(id), _) => Some(id),
                (None, [(only, number)]) if !names_other(number) => Some(*only),
                _ => None,
            }
        };
        // goes through the update below like any other match: the marker
        // is replaced, so no second account of this fetch finds it again
        if let Some(id) = marked {
            Some(id)
        } else {
            // several cards on one login (main and partner card) or several
            // depots: the number decides; other kinds have no number to compare
            let by_number = if card {
                card_by_number(
                    rows.iter().map(|(id, number, _, _)| (*id, number.as_str())),
                    account_number,
                )
            } else if depot {
                // depots without an IBAN first; one with an IBAN (#3304) only when
                // none of those has the number, and only when another account that
                // is no depot carries the same IBAN (the import copied it onto the
                // depot; that account may already be taken over by this fetch). A
                // cash account imported as a depot carries the same digits (#2283)
                // and its IBAN alone: it stays for the IBAN lookup.
                let mut copied = conn.prepare(
                    "SELECT EXISTS(SELECT 1 FROM accounts d JOIN accounts c
                        ON upper(replace(c.iban, ' ', '')) = upper(replace(d.iban, ' ', ''))
                      WHERE d.id = ?1 AND c.id <> d.id AND c.kind <> ?2
                        AND c.deleted_ms IS NULL)",
                )?;
                let mut iban_copied = Vec::new();
                for (id, _, has_iban, _) in &rows {
                    if *has_iban && copied.query_row(params![id, kind.as_str()], |r| r.get(0))? {
                        iban_copied.push(*id);
                    }
                }
                let by = |with_iban: bool| {
                    let mut hits = rows.iter().filter(|(id, number, has_iban, _)| {
                        *has_iban == with_iban
                            && (!with_iban || iban_copied.contains(id))
                            && same_depot_number(number, account_number)
                    });
                    match (hits.next(), hits.next()) {
                        (None, _) => CardMatch::None,
                        (Some((id, _, _, _)), None) => CardMatch::One(*id),
                        _ => CardMatch::Tie,
                    }
                };
                match by(false) {
                    CardMatch::None => by(true),
                    found => found,
                }
            } else {
                CardMatch::None
            };
            let tie = by_number == CardMatch::Tie;
            let by_number = match by_number {
                CardMatch::One(id) => Some(id),
                _ => None,
            };
            // an imported card that several fetched cards fit (`**** 1234` for two
            // cards ending in 1234) is not handed to whichever comes first
            let contested = by_number.is_some_and(|id| {
                rows.iter().any(|(row, number, _, _)| {
                    *row == id
                        && fetched_cards
                            .iter()
                            .filter(|fetched| same_number(number, fetched))
                            .count()
                            > 1
                })
            });
            // a number that fits several imported cards, or a contested one: no
            // guess at all, the fallback below would hand over an unrelated card.
            // The known-state preference below deliberately does not apply here: two
            // accounts with one number are duplicates of one card, and which of them is
            // the card is not for the archive state to decide
            if contested || tie {
                return Ok(None);
            }
            // several depots in this fetch or several imported ones, and none named
            // by its number: no guess, a visible twin beats history on the wrong
            // depot (#2112). One imported and one fetched still pass, whatever
            // their numbers.
            // (a depot with an IBAN counts only by its number, as before #3304)
            let guessable = rows.iter().filter(|r| widen || !r.2).count();
            if depot && by_number.is_none() && (fetched_cards.len() > 1 || guessable > 1) {
                return Ok(None);
            }
            // else the only one of its kind (also a replacement card with a new
            // number), preferring those without an IBAN; widened: the only one,
            // with or without an IBAN. In both those whose state is known first: a
            // card the #998 repair reactivated never wins over a known one. A card
            // that another card of this fetch matches by number waits for that one,
            // whatever the order.
            let taken_by_number = |number: &str| {
                (card || depot)
                    && fetched_cards
                        .iter()
                        .any(|fetched| same_number(number, fetched))
            };
            let fits = |number: &str, has_iban: bool, widened: bool| {
                !taken_by_number(number) && (widened || !has_iban)
            };
            let single = |widened: bool, known_only: bool| {
                unique(rows.iter().filter(|(id, number, has_iban, _)| {
                    fits(number, *has_iban, widened) && !(known_only && unknown.contains(id))
                }))
                .map(|(id, _, _, _)| *id)
            };
            // a reactivated card is the fallback only when no known one fits at all;
            // several known ones are ambiguous, not a reason to take it
            let known_fits = rows.iter().any(|(id, number, has_iban, _)| {
                fits(number, *has_iban, widen) && !unknown.contains(id)
            });
            by_number
                .or_else(|| single(false, true))
                .or_else(|| if widen { single(true, true) } else { None })
                .or_else(|| match known_fits {
                    true => None,
                    false => single(false, false)
                        .or_else(|| if widen { single(true, false) } else { None }),
                })
        }
    } else {
        // Wallets in several currencies can share one IBAN (Finom EUR/USD):
        // never take over one in another currency, prefer the exact currency.
        // The import puts each bank on a connection of its own; as long as that
        // one never synced, another connection of the same bank (a new FinTS
        // login, a direct connector instead of PSD2) takes its accounts over
        // instead of adding a second set (#2283). An IBAN the user typed in (#2607)
        // binds only an account of the fetched kind: it may be another account's.
        // A depot and its cash account can share one IBAN (the import stores it
        // on both): the fetched kind decides between them (#3304).
        let currency = currency.trim().to_uppercase();
        let mut st = conn.prepare(
            // includes soft-deleted rows
            "SELECT id, CASE WHEN connection_id = ?1 THEN 0 WHEN connection_id IS NULL THEN 1 ELSE 2 END,
                    upper(IFNULL(currency, '')) <> ?3, kind <> ?4
             FROM accounts WHERE (connection_id IS NULL OR connection_id = ?1
                    OR connection_id IN (SELECT id FROM bank_connections
                         WHERE id <> ?1 AND last_sync_unix IS NULL AND deleted_ms IS NULL))
               AND external_ref LIKE 'moneymoney-db:%' AND upper(replace(iban, ' ', '')) = ?2
               AND (?3 = '' OR upper(IFNULL(currency, '')) IN ('', ?3))
               AND (iban_ms = 0 OR kind = ?4)
             ORDER BY 2, 3, 4, id",
        )?;
        let hits: Vec<(i64, i64, bool, bool)> = st
            .query_map(params![connection_id, iban, currency, kind.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        // two imported accounts equally near to this fetch: no guess (#2283)
        match hits.as_slice() {
            [best, next, ..] if (best.1, best.2, best.3) == (next.1, next.2, next.3) => None,
            [best, ..] => Some(best.0),
            [] => None,
        }
    };
    if let Some(id) = id {
        // a deleted account that stays deleted keeps its sync key
        if crate::sync_merge::fetch_keeps_account_deleted(conn, connection_id, id)? {
            return Ok(Some(id));
        }
        conn.execute(
            "UPDATE accounts SET connection_id = ?1, external_ref = ?2 WHERE id = ?3",
            params![connection_id, external_ref, id],
        )?;
    }
    Ok(id)
}

/// Replace a deleted Scalable duplicate only when the imported account is
/// unambiguous across the current login, unused logins of the same bank and
/// unlinked Scalable imports.
///
/// Intended case: the first direct fetch created `sc:*` next to the MoneyMoney
/// import and the user deleted that duplicate. Only a row deleted on this very
/// login with exactly the fetched reference qualifies, and only when this fetch
/// returns a single account of that kind. The deleted row is never revived: it
/// is moved aside and the live imported row takes its reference. A deliberately
/// removed account cannot be told apart from such a duplicate (Scalable has no
/// stable number); the unique live import of the same kind and currency is
/// therefore taken as the account the user keeps.
pub(crate) fn adopt_deleted_scalable(
    conn: &Connection,
    connection_id: i64,
    deleted: i64,
    external_ref: &str,
    currency: &str,
    kind: AccountKind,
    fetched_count: usize,
) -> CoreResult<Option<i64>> {
    if fetched_count != 1
        || !matches!(
            kind,
            AccountKind::Checking | AccountKind::Brokerage | AccountKind::Savings
        )
        || !(external_ref.starts_with("sc:cash:")
            || external_ref.starts_with("sc:depot:")
            || external_ref.starts_with("sc:overnight:")
            || external_ref.starts_with("sc:fixedterm:"))
    {
        return Ok(None);
    }
    let own: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1 AND connection_id = ?2
          AND external_ref = ?3 AND deleted_ms IS NOT NULL)",
        params![deleted, connection_id, external_ref],
        |r| r.get(0),
    )?;
    if !own {
        return Ok(None);
    }
    let mut ids = Vec::new();
    let mut st = conn.prepare(
        "SELECT id FROM accounts WHERE connection_id = ?1 AND kind = ?2
          AND external_ref LIKE 'moneymoney-db:%' AND deleted_ms IS NULL
          AND archived_unix IS NULL AND upper(IFNULL(currency, '')) = ?3",
    )?;
    let currency = currency.trim().to_uppercase();
    for login in std::iter::once(connection_id).chain(unsynced_twin_logins(conn, connection_id)?) {
        ids.extend(
            st.query_map(params![login, kind.as_str(), currency], |r| {
                r.get::<_, i64>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?,
        );
    }
    let mut unlinked = conn.prepare(
        "SELECT id FROM accounts WHERE connection_id IS NULL
          AND external_ref LIKE 'moneymoney-db:%'
          AND lower(trim(bank_name)) = 'scalable capital'
          AND kind = ?1 AND archived_unix IS NULL
          AND deleted_ms IS NULL
          AND upper(IFNULL(currency, '')) = ?2",
    )?;
    ids.extend(
        unlinked
            .query_map(params![kind.as_str(), currency], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?,
    );
    let [id] = ids.as_slice() else {
        return Ok(None);
    };
    if archive_unknown(conn)?.contains(id) {
        return Ok(None);
    }
    conn.execute(
        "UPDATE accounts SET external_ref = ?1 WHERE id = ?2",
        params![format!("{external_ref}#deleted-{deleted}"), deleted],
    )?;
    conn.execute(
        "UPDATE accounts SET connection_id = ?1, external_ref = ?2, created_ms = ?3 WHERE id = ?4",
        params![connection_id, external_ref, crate::dates::now_ms(), id],
    )?;
    Ok(Some(*id))
}

/// Other logins of the same institution that never synced, e.g. the direct
/// PayPal login the import created next to a PayPal login through Enable
/// Banking (#834). Their imported accounts are not in use yet, so the first
/// fetch of the other way may take them over.
fn unsynced_twin_logins(conn: &Connection, connection_id: i64) -> CoreResult<Vec<i64>> {
    let own: Option<String> = conn
        .query_row(
            "SELECT connector FROM bank_connections WHERE id = ?1",
            [connection_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(own) = own.as_deref().and_then(institution) else {
        return Ok(Vec::new());
    };
    let mut st = conn.prepare(
        "SELECT id, connector FROM bank_connections
          WHERE id <> ?1 AND deleted_ms IS NULL AND last_sync_unix IS NULL ORDER BY id",
    )?;
    let others: Vec<(i64, String)> = st
        .query_map([connection_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(others
        .into_iter()
        .filter(|(_, key)| institution(key).as_deref() == Some(own.as_str()))
        .map(|(id, _)| id)
        .collect())
}

/// The institution behind a connector key, for logins that reach the same
/// bank by different ways: Enable Banking keys by their bank name, PayPal's
/// own API as "paypal". `None` for keys without such a twin.
fn institution(key: &str) -> Option<String> {
    if let Some((_, name)) = ConnectorKind::enable_banking_target(key) {
        return Some(name.trim().to_lowercase());
    }
    if key == ConnectorKind::ScalableCapital.as_str() {
        return Some("scalable capital".to_string());
    }
    (key == ConnectorKind::PayPal.as_str()).then(|| "paypal".to_string())
}

/// Whether a stored card number hides digits (`5232 •••• •••• 1234`).
fn masked(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii_digit() && !matches!(c, ' ' | '-'))
}

/// A complete card number: 12 digits or more, nothing masked out.
fn full_card_number(s: &str) -> bool {
    !masked(s) && digits(s).len() >= 12
}

/// Whether two card (account) numbers name the same card: two complete ones
/// by all digits, a masked or shortened one (`5232 •••• •••• 1234`, `1234`) by
/// the last four – only if all four are shown (not `5232 12•• •••• ••••` or
/// `5232 •••• •••• ••34`).
fn same_card_number(a: &str, b: &str) -> bool {
    if full_card_number(a) && full_card_number(b) {
        return digits(a) == digits(b);
    }
    // the shown digits at the end, reversed: separators skipped, a mask stops
    let last_four = |s: &str| {
        let tail: String = s
            .chars()
            .rev()
            .filter(|c| !matches!(c, ' ' | '-'))
            .take_while(char::is_ascii_digit)
            .take(4)
            .collect();
        (tail.len() == 4).then_some(tail)
    };
    last_four(a).is_some_and(|x| last_four(b) == Some(x))
}

/// The only depot „Abrufweg umstellen“ marked, switched on or off (#3285),
/// whose number names the fetched one ([`depot_names`]). Without a number
/// match none: a new depot must not land in a closed one (#1461). A
/// switched-off depot taken over stays archived.
fn marked_depot_by_number(
    conn: &Connection,
    connection_id: i64,
    currency: &str,
    account_number: &str,
) -> CoreResult<Option<i64>> {
    let mut st = conn.prepare(
        "SELECT id, IFNULL(account_number, '') FROM accounts
          WHERE connection_id = ?1 AND kind = 'brokerage' AND external_ref LIKE ?3 || '%'
            AND deleted_ms IS NULL
            AND (replace(IFNULL(iban, ''), ' ', '') = '' OR iban_ms > 0)
            AND (?2 = '' OR upper(IFNULL(currency, '')) IN ('', ?2))",
    )?;
    let rows: Vec<(i64, String)> = st
        .query_map(
            params![
                connection_id,
                currency,
                crate::vault::connections::SWITCH_MARK
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<Result<_, _>>()?;
    let mut hits = rows
        .iter()
        .filter(|(_, number)| depot_names(number, account_number));
    Ok(match (hits.next(), hits.next()) {
        (Some((id, _)), None) => Some(*id),
        _ => None,
    })
}

/// Whether a stored depot number names a fetched one, also with comdirect's
/// sub-account `00` on one side (REST `1234567`, FinTS `123456700`).
fn depot_names(stored: &str, fetched: &str) -> bool {
    same_depot_number(stored, fetched)
        || same_depot_number(&format!("{stored}00"), fetched)
        || same_depot_number(stored, &format!("{fetched}00"))
}

/// Whether two depot numbers name the same depot: by their digits without
/// leading zeros (`0012345678` = `12345678`); a number without digits names none.
fn same_depot_number(a: &str, b: &str) -> bool {
    let key = |s: &str| digits(s).trim_start_matches('0').to_string();
    let a = key(a);
    !a.is_empty() && a == key(b)
}

/// Which candidate a card number names (`card_by_number`).
#[derive(Debug, PartialEq, Eq)]
enum CardMatch<T> {
    None,
    One(T),
    /// several fit: never guessed
    Tie,
}

/// The candidate whose card number names the same card: a match between two
/// complete numbers first, a masked one by its last four second. Used by the
/// preview and the first sync, so both decide alike.
fn card_by_number<'a, T: Copy>(
    candidates: impl Iterator<Item = (T, &'a str)>,
    number: &str,
) -> CardMatch<T> {
    let (mut exact, mut any) = (Vec::new(), Vec::new());
    for (item, candidate) in candidates.filter(|(_, c)| same_card_number(c, number)) {
        if full_card_number(candidate) && full_card_number(number) {
            exact.push(item);
        }
        any.push(item);
    }
    match (exact.as_slice(), any.as_slice()) {
        ([one], _) | ([], [one]) => CardMatch::One(*one),
        (_, []) => CardMatch::None,
        _ => CardMatch::Tie,
    }
}

/// The only item, `None` for none or several.
fn unique<T>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let first = it.next()?;
    it.next().is_none().then_some(first)
}

/// Moves each category named in `edits` to its new path (#2260). Its rule,
/// colour, role and bookings stay with it: they hang on its row, not its path.
fn apply_category_edits(src: &mut Source, edits: &[MoneyMoneyDbCategoryEdit]) -> CoreResult<()> {
    let cats = &mut src.categories;
    for edit in edits {
        let path: Vec<String> = edit.path.iter().map(|p| p.trim().to_string()).collect();
        let item = cats.by_id.get(&edit.source_id).map(|&i| &mut cats.items[i]);
        match item {
            Some(item) if !path.is_empty() && path.iter().all(|p| !p.is_empty()) => {
                item.path = path;
            }
            _ => {
                return Err(CoreError::invalid(tr(
                    "Eine geänderte Kategorie hat einen leeren Namen oder fehlt in der Datenbank. Es wurde nichts importiert.",
                )));
            }
        }
    }
    Ok(())
}

/// Every category of the database with what its bookings look like (#2260).
fn category_items(src: &Source) -> Vec<MoneyMoneyDbCategory> {
    #[derive(Default)]
    struct Seen<'a> {
        count: u32,
        first: Option<i64>,
        last: Option<i64>,
        accounts: HashMap<i64, u32>,
        counterparties: HashMap<&'a str, u32>,
    }
    let mut seen: HashMap<i64, Seen> = HashMap::new();
    for t in &src.txs {
        let Some(k) = t.category_key else { continue };
        let s = seen.entry(k).or_default();
        s.count += 1;
        if let Some(ts) = t.ts {
            s.first = Some(s.first.map_or(ts, |f| f.min(ts)));
            s.last = Some(s.last.map_or(ts, |l| l.max(ts)));
        }
        *s.accounts.entry(t.account_key).or_default() += 1;
        let name = t.name.trim();
        if !name.is_empty() {
            *s.counterparties.entry(name).or_default() += 1;
        }
    }
    // most first, then by key for a stable order
    fn ranked<K: Ord + Copy>(counts: &HashMap<K, u32>) -> Vec<(K, u32)> {
        let mut v: Vec<(K, u32)> = counts.iter().map(|(k, n)| (*k, *n)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }
    src.categories
        .items
        .iter()
        .map(|c| {
            let s = seen.remove(&c.id).unwrap_or_default();
            MoneyMoneyDbCategory {
                source_id: c.id,
                path: c.path.clone(),
                booking_count: s.count,
                first_date: s.first.and_then(unix_to_date),
                last_date: s.last.and_then(unix_to_date),
                has_rule: c.rule.is_some(),
                accounts: ranked(&s.accounts)
                    .into_iter()
                    .map(|(mm_id, booking_count)| MoneyMoneyDbCategoryAccount {
                        mm_id,
                        booking_count,
                    })
                    .collect(),
                counterparties: ranked(&s.counterparties)
                    .into_iter()
                    .take(3)
                    .map(|(name, _)| crate::text::clean_bank_text(name))
                    .collect(),
            }
        })
        .collect()
}

/// MoneyMoney's tree replaces the starter categories only in a vault without
/// bookings whose categories and rules are still the untouched starter seed
/// (#1992): nothing can be assigned to them yet and nothing of the user's is
/// lost. Any own or edited category or rule keeps the tree.
/// An explicit GiroCrab role choice on a live category (including a reset to
/// inherit) keeps the tree too.
fn replaces_starter_categories(conn: &Connection, src: &Source) -> CoreResult<bool> {
    if src.categories.items.is_empty() {
        return Ok(false);
    }
    // A deleted booking (or a split of one) with a category counts too: the
    // wipe would clear it, and the import may revive its account (#1992).
    let bookings: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM transactions WHERE deleted_ms IS NULL OR category_id IS NOT NULL)
              + EXISTS(SELECT 1 FROM transaction_splits WHERE category_id IS NOT NULL)",
        [],
        |r| r.get(0),
    )?;
    if bookings != 0 || !crate::demo::is_untouched_starter(conn)? {
        return Ok(false);
    }
    Ok(!Vault::explicit_roles(conn)?
        .values()
        .any(|&(_, stamp)| stamp > 0))
}

/// Category paths that name no single category (#1992, #2229): a source
/// category shares its path with another category or a category group, or,
/// when the vault keeps its tree, the path matches several live categories
/// there. Names are compared ignoring case, as in the import. The transfer
/// category of uncategorised own-account bookings is `ambiguous_transfer_path`.
fn ambiguous_category_paths(
    conn: &Connection,
    src: &Source,
    keeps_tree: bool,
) -> CoreResult<Vec<String>> {
    let key = |path: &[String]| path.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>();
    let categories = &src.categories;
    let mut count: HashMap<Vec<String>, u32> = HashMap::new();
    for path in categories.paths().chain(&categories.group_paths) {
        *count.entry(key(path)).or_default() += 1;
    }
    // The ancestry limit can leave an imported group prefix that has no
    // full path of its own in group_paths.
    for path in categories.paths() {
        let path_key = key(path);
        for depth in 1..path_key.len() {
            if let Some(matches) = count.get_mut(&path_key[..depth]) {
                *matches = (*matches).max(2);
            }
        }
    }
    let (mut out, mut reported) = (Vec::new(), HashSet::new());
    for path in categories.paths() {
        let path_key = key(path);
        if count.get(&path_key).is_some_and(|&n| n > 1) {
            if reported.insert(path_key) {
                out.push(path.join(" › "));
            }
            continue;
        }
        if !keeps_tree {
            continue;
        }
        let mut parent: Option<i64> = None;
        for (i, part) in path.iter().enumerate() {
            // the lookup of `find_or_create_category`
            let ids = categories_named(conn, parent, part)?;
            match ids.as_slice() {
                [id] => parent = Some(*id),
                [] => break,
                _ => {
                    if reported.insert(key(&path[..=i])) {
                        out.push(path[..=i].join(" › "));
                    }
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// [`TRANSFERS`] when several live categories of the vault share its name. It
/// counts only for accounts with bookings for it (#2133), and only when the
/// database has no category of that name (its tree is checked then) and the
/// vault keeps its tree.
fn ambiguous_transfer_path(
    conn: &Connection,
    src: &Source,
    keeps_tree: bool,
) -> CoreResult<Option<String>> {
    let in_tree = src.categories.paths().any(|p| match p.as_slice() {
        [name] => name.to_lowercase() == TRANSFERS.to_lowercase(),
        _ => false,
    });
    if in_tree || !keeps_tree {
        return Ok(None);
    }
    Ok((categories_named(conn, None, TRANSFERS)?.len() > 1).then(|| TRANSFERS.to_string()))
}

/// Every way to connect a MoneyMoney bank login, best first (FinTS, own
/// API, Enable Banking – see `connector_for_inner`).
fn connection_options(
    src: &Source,
    b: &SrcBank,
    catalog: &[Psd2Bank],
) -> Vec<MoneyMoneyDbConnectionOption> {
    let mut out: Vec<MoneyMoneyDbConnectionOption> = src
        .connector_key(b)
        .map(|(kind, key)| MoneyMoneyDbConnectionOption::direct(kind, key))
        .into_iter()
        .collect();
    // comdirect: FinTS as an alternative to its own API (which stays the
    // default). Only with a real bank code, FinTS needs the one of the IBAN.
    let code = digits(&b.bankcode);
    if out.iter().any(|o| o.connector == ConnectorKind::Comdirect)
        && crate::connectors::fints_directory::COMDIRECT_BLZ.contains(&code.as_str())
    {
        out.push(MoneyMoneyDbConnectionOption::direct(
            ConnectorKind::FinTsGeneric,
            ConnectorKind::fints_key(&code),
        ));
    }
    // a card login is not the bank's current-account login the name finds in
    // the catalogue; a German bank code (8 digits) never means a bank of
    // another country with a similar name (#2256)
    let german = code.len() == 8;
    let candidates: Vec<Psd2Bank> = catalog
        .iter()
        .filter(|bank| !german || bank.country == "DE")
        .cloned()
        .collect();
    // Enable Banking has no German easybank: only its own login (#2256)
    let easybank = out.iter().any(|o| o.connector == ConnectorKind::Easybank);
    if !b.card_only()
        && !easybank
        && let Some(bank) = match_psd2_bank(&b.name, &candidates)
    {
        out.push(MoneyMoneyDbConnectionOption::enable_banking(bank));
    }
    out
}

fn preview(
    conn: &Connection,
    src: &Source,
    database_path: String,
    mut files: Option<StatementFiles>,
) -> CoreResult<MoneyMoneyDbPreview> {
    let mut accounts = Vec::new();
    let (mut total, mut pending, mut notes, mut parts) = (0u32, 0u32, 0u32, 0u32);
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;
    let (mut existing_accounts, ambiguous) = find_existing_accounts(conn, src)?;
    let replaces = replaces_starter_categories(conn, src)?;
    let transfers = ambiguous_transfer_path(conn, src, !replaces)?;
    for a in &src.accounts {
        let r = src.rows_for(a);
        let bank = src.bank(a.bank_key);
        let bank_name = bank.map(|b| b.name.clone()).unwrap_or_default();
        let existing = existing_accounts.remove(&a.id);
        let f = r.rows.iter().map(|x| x.booking_date.clone()).min();
        let l = r.rows.iter().map(|x| x.booking_date.clone()).max();
        let n = r
            .rows
            .iter()
            .flat_map(|x| std::iter::once(&x.note).chain(x.splits.iter().map(|s| &s.note)))
            .filter(|n| !n.trim().is_empty())
            .count() as u32;
        total += r.rows.len() as u32;
        pending += r.pending;
        notes += n;
        parts += r.split_parts;
        first = match (first, f.clone()) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        last = last.max(l.clone());
        let ambiguous_category_paths = match &transfers {
            Some(t) if r.uses_transfer_category() => vec![t.clone()],
            _ => Vec::new(),
        };
        let (changed_booking_count, new_booking_count) = match &existing {
            Some((id, _)) => super::moneymoney_import::preview_db_changes(conn, *id, &r.rows)?,
            None => (0, r.rows.len() as u32),
        };
        accounts.push(MoneyMoneyDbAccount {
            mm_id: a.id,
            name: src.account_name(a),
            iban: a.iban.clone(),
            account_number: a.account.clone(),
            currency: a.currency.clone(),
            bank_code: bank
                .map(|b| b.bankcode.clone())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| a.bankcode.clone()),
            suggested_kind: suggest_kind(a, bank),
            bank_name,
            owner: a.owner.clone(),
            group_name: src
                .group_chain(a.group_key)
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(" › "),
            mm_bank_id: a.bank_key,
            is_portfolio: a.portfolio,
            existing_account_id: existing.as_ref().map(|e| e.0),
            existing_account_name: existing.map(|e| e.1),
            target_needs_choice: ambiguous.contains(&a.id),
            booking_count: r.rows.len() as u32,
            changed_booking_count,
            new_booking_count,
            pending_count: r.pending,
            holding_count: src.holdings.get(&a.id).map_or(0, |h| h.len() as u32),
            value_history_count: src.value_history.get(&a.id).map_or(0, |h| h.len() as u32),
            statement_count: src.docs.iter().filter(|d| d.account_key == a.id).count() as u32,
            notes_count: n,
            first_date: f,
            last_date: l,
            computed_balance_cents: r.balance_cents,
            balance_source: r.balance_source,
            closed: a.closed,
            reused_account_id: reused_account(conn, a)?,
            ambiguous_category_paths,
        });
    }
    let mut banks = Vec::new();
    let catalog = psd2_catalog();
    for b in &src.banks {
        let connector = src.connector(b);
        banks.push(MoneyMoneyDbBank {
            mm_id: b.id,
            bank_code: b.bankcode.clone(),
            name: b.name.clone(),
            login_name: b.username.clone(),
            customer_id: b.customer.clone(),
            connector,
            existing_connection_id: match connector {
                Some(k) => {
                    let key = src
                        .connector_key(b)
                        .map(|(_, key)| key)
                        .unwrap_or_else(|| k.as_str().to_string());
                    find_connection(conn, k, &key, &b.username)?
                }
                None => None,
            },
            account_count: src
                .accounts
                .iter()
                .filter(|a| a.bank_key == Some(b.id))
                .count() as u32,
            connection_options: connection_options(src, b, &catalog),
        });
    }
    let known: HashSet<i64> = src.accounts.iter().map(|a| a.id).collect();
    let listed: Vec<&SrcDoc> = src
        .docs
        .iter()
        .filter(|d| known.contains(&d.account_key))
        .collect();
    let (mut found, mut bytes) = (0u32, 0u64);
    let mut missing: Vec<String> = Vec::new();
    let mut missing_keys: HashSet<String> = HashSet::new();
    for d in &listed {
        match files.as_mut().and_then(|f| f.find(d)) {
            Some(f) => {
                found += 1;
                bytes += std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            }
            None => {
                if let Some(name) = component(&d.filename)
                    && missing_keys.insert(name_key(name))
                {
                    missing.push(name.to_string());
                }
            }
        }
    }
    Ok(MoneyMoneyDbPreview {
        database_path,
        statement_count: listed.len() as u32,
        statements_dir: files
            .and_then(|f| f.root)
            .map(|r| r.to_string_lossy().into_owned()),
        statements_found: found,
        statements_bytes: bytes,
        missing_statement_filenames: missing,
        accounts,
        banks,
        category_paths: src.categories.paths().map(|p| p.join(" › ")).collect(),
        total_bookings: total,
        pending_bookings: pending,
        notes_count: notes,
        split_parts: parts,
        date_range_start: first,
        date_range_end: last,
        replaces_starter_categories: replaces,
        ambiguous_category_paths: ambiguous_category_paths(conn, src, !replaces)?,
        categories: category_items(src),
        category_group_paths: src.categories.group_paths.clone(),
        transfer_template_count: templates::usable_count(&src.templates),
        // the rule of `import_account`; soft-deleted ones too, the import revives them
        owned_account_ids: conn
            .prepare("SELECT id FROM accounts WHERE external_ref LIKE 'moneymoney-db:%'")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?,
        connected_account_ids: conn
            .prepare(
                "SELECT id FROM accounts
                  WHERE external_ref LIKE 'moneymoney-db:%' AND connection_id IS NOT NULL",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?,
    })
}

/// Copies one listed statement / bank document into the archive of
/// `account_id`. Idempotent per MoneyMoney account and file content.
fn import_document(
    conn: &Connection,
    mm_account: i64,
    account_id: i64,
    d: &SrcDoc,
    files: Option<&mut StatementFiles>,
    res: &mut MoneyMoneyDbImportResult,
) -> CoreResult<()> {
    let key = |digest: &str| format!("moneymoney:{mm_account}:{digest}");
    let exists = |digest: &str| -> CoreResult<bool> {
        Ok(
            conn.query_row(crate::documents::DOCUMENT_EXISTS_SQL, [key(digest)], |r| {
                r.get(0)
            })?,
        )
    };
    // already there: don't read the file again
    if !d.digest.is_empty() && exists(&d.digest)? {
        res.documents_existing += 1;
        return Ok(());
    }
    let Some(path) = files.and_then(|f| f.find(d)) else {
        res.documents_missing += 1;
        return Ok(());
    };
    if std::fs::metadata(&path).map_or(true, |m| m.len() > MAX_PDF_BYTES) {
        res.documents_too_large += 1;
        return Ok(());
    }
    let Ok(bytes) = std::fs::read(&path) else {
        res.documents_missing += 1;
        return Ok(());
    };
    let digest = sha256_hex(&bytes);
    if !bytes.starts_with(b"%PDF") || (!d.digest.is_empty() && d.digest != digest) {
        res.documents_mismatched += 1;
        return Ok(());
    }
    let date = d.created_ts.and_then(unix_to_date).unwrap_or_default();
    let file = d.filename.trim().replace(['/', '\\'], "-");
    let added = crate::documents::insert_doc(
        conn,
        None,
        Some(account_id),
        &crate::documents::title_from_file(&file),
        doc_type_for(&file),
        "application/pdf",
        &file,
        &bytes,
        &key(&digest),
        &date,
    )?;
    if added.is_some() {
        res.documents_imported += 1;
    } else {
        res.documents_existing += 1;
    }
    Ok(())
}

/// MoneyMoney also accepts `or` / `and` / `not` in lowercase; GiroCrab's search
/// reads only the uppercase operators (a lowercase one is an ordinary word there).
/// Turns each standalone operator word into uppercase so the imported rule keeps
/// its meaning. Quoted phrases, `/regex/` and `field:` values stay as they are.
fn uppercase_operators(expr: &str) -> String {
    let chars: Vec<char> = expr.chars().collect();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    // Copies a `"phrase"` or `/regex/` starting at `i` (a `\/` does not end a regex).
    let copy_delimited = |i: &mut usize, out: &mut String| {
        let end = chars[*i];
        out.push(end);
        *i += 1;
        while *i < chars.len() {
            let c = chars[*i];
            out.push(c);
            *i += 1;
            if c == '\\' && end == '/' && chars.get(*i) == Some(&'/') {
                out.push(chars[*i]);
                *i += 1;
            } else if c == end {
                break;
            }
        }
    };
    let is_break = |c: char| c.is_whitespace() || matches!(c, '(' | ')');
    while i < chars.len() {
        let c = chars[i];
        if is_break(c) {
            out.push(c);
            i += 1;
        } else if c == '"' || c == '/' {
            copy_delimited(&mut i, &mut out);
        } else {
            let start = i;
            while i < chars.len() && !is_break(chars[i]) && chars[i] != ':' {
                i += 1;
            }
            let head: String = chars[start..i].iter().collect();
            if i < chars.len() && chars[i] == ':' && crate::search_expr::is_field_name(&head) {
                out.push_str(&head);
                out.push(':');
                i += 1;
                if matches!(chars.get(i), Some('"' | '/')) {
                    copy_delimited(&mut i, &mut out);
                } else {
                    while i < chars.len() && !is_break(chars[i]) {
                        out.push(chars[i]);
                        i += 1;
                    }
                }
                continue;
            }
            // not a field: the colon belongs to the word
            while i < chars.len() && !is_break(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            match word.as_str() {
                "and" | "or" | "not" => out.push_str(&word.to_uppercase()),
                _ => out.push_str(&word),
            }
        }
    }
    out
}

/// Priority of the first imported category rule: after GiroCrab's own rules
/// (default 100), in MoneyMoney's category order.
const IMPORTED_RULE_PRIORITY: i32 = 1000;

/// One search-expression rule per MoneyMoney category rule. Rules GiroCrab
/// can't apply as they are (unknown fields, an account restriction, invalid
/// syntax) are kept but switched off. A rule already present for the same
/// category and expression is skipped, so a re-import adds nothing.
fn import_category_rules(
    conn: &Connection,
    src: &Source,
    cat_cache: &mut HashMap<String, i64>,
    res: &mut MoneyMoneyDbImportResult,
) -> CoreResult<()> {
    let rules = src.categories.items.iter().filter_map(|c| {
        let (expr, restricted) = c.rule.as_ref()?;
        Some((&c.path, expr, restricted))
    });
    for (i, (path, expr, restricted)) in rules.enumerate() {
        let category_id =
            find_or_create_category(conn, path, cat_cache, &mut res.categories_created)?;
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM rules WHERE category_id = ?1 AND pattern = ?2 AND deleted_ms IS NULL)",
            params![category_id, expr],
            |r| r.get(0),
        )?;
        if exists {
            continue;
        }
        let usable = crate::search_expr::SearchExpr::parse_supported(expr).is_ok();
        let enabled = usable && !restricted;
        let leaf = path.last().cloned().unwrap_or_default();
        // GiroCrab can't map the restriction to accounts yet: say so in the
        // name, so nobody switches the rule on for all accounts unawares.
        let name = if *restricted {
            trf("{0} (nur für bestimmte Konten)", &[&leaf])
        } else {
            leaf
        };
        conn.execute(
            "INSERT INTO rules(name, category_id, field, match_kind, pattern, priority, enabled, updated_ms)
             VALUES (?1, ?2, 'any', 'expression', ?3, ?4, ?5, ?6)",
            params![
                name,
                category_id,
                expr,
                IMPORTED_RULE_PRIORITY + i as i32,
                enabled,
                now_ms()
            ],
        )?;
        res.rules_created += 1;
        if !enabled {
            res.rules_disabled += 1;
        }
    }
    crate::sync_merge::fill_missing_uuids(conn)?;
    Ok(())
}

/// Reads an imported account back from the vault and compares it with
/// MoneyMoney: every booking matched by its fingerprint (as a multiset, like
/// the import itself), and the balance. `held`: the split bookings whose parts the
/// import kept out (`Stats::held`) – they are no bookings of their own here, and the
/// bookings they took (`Stats::held_ids`) stay theirs.
fn check_account(
    conn: &Connection,
    a: &SrcAccount,
    name: &str,
    account_id: i64,
    r: &AccountRows,
    held: &[Arc<MmRow>],
    held_ids: &[i64],
    balance_from_bank: bool,
) -> CoreResult<MoneyMoneyDbAccountCheck> {
    // every MoneyMoney row matched once (multiset): exact fingerprint, plus a
    // bank booking without counterparty the import took as the same booking
    use super::moneymoney_import::{
        held_back, load_existing, match_bank_without_counterparty, match_bare_without_purpose,
        match_by_fingerprint, match_folded_name, match_row_without_counterparty,
        match_same_purpose, source_matches,
    };
    let existing = load_existing(conn, account_id)?;
    let rows = &*held_back(&r.rows, held);
    let (rows, _) = with_known_parts(rows, || KnownKeys::from_existing(&existing, rows));
    // the bookings the whole of a held split booking took are not another row's: a row
    // with a unique candidate behind one would otherwise have two
    let mut held_here: Vec<_> = existing.iter().map(|e| held_ids.contains(&e.id)).collect();
    let sources = source_matches(conn, account_id, &rows, &existing, &mut held_here)?;
    let remaining: Vec<_> = rows
        .iter()
        .zip(&sources)
        .filter_map(|(row, source)| source.is_none().then_some(row))
        .collect();
    let (mut matched, mut used) = match_by_fingerprint(&remaining, &existing, held_here);
    match_folded_name(&remaining, &existing, &mut matched, &mut used);
    match_bank_without_counterparty(&remaining, &existing, &mut matched, &mut used);
    match_row_without_counterparty(&remaining, &existing, &mut matched, &mut used);
    match_same_purpose(&remaining, &existing, &mut matched, &mut used);
    match_bare_without_purpose(&remaining, &existing, &mut matched, &mut used);
    let matched = matched
        .into_iter()
        .flatten()
        .chain(sources.into_iter().flatten().map(|(i, _)| i));
    let live_total = existing.iter().filter(|e| !e.deleted).count() as u32;
    let (mut found, mut deleted) = (0u32, 0u32);
    for j in matched {
        if existing[j].deleted {
            deleted += 1;
        } else {
            found += 1;
        }
    }
    let mm_bookings = rows.len() as u32;
    let girocrab_balance_cents: i64 = conn.query_row(
        "SELECT balance_cents FROM accounts WHERE id = ?1",
        [account_id],
        |row| row.get(0),
    )?;
    let complete = found + deleted == mm_bookings;
    let balance_ok = balance_from_bank || girocrab_balance_cents == r.balance_cents;
    Ok(MoneyMoneyDbAccountCheck {
        mm_id: a.id,
        account_id,
        name: name.to_string(),
        currency: a.currency.clone(),
        mm_bookings,
        found_bookings: found,
        deleted_bookings: deleted,
        other_bookings: live_total.saturating_sub(found),
        mm_balance_cents: r.balance_cents,
        mm_balance_shown: r.balance_shown,
        girocrab_balance_cents,
        balance_from_bank,
        ok: complete && balance_ok,
    })
}

/// The import in the transaction `conn`. Returns what it brought over and, for the
/// Abrufprotokoll, the indexes in its `booking_issues` of the split bookings whose
/// parts stayed out ([`ImportCtx::held`]).
fn import(
    conn: &Connection,
    src: &Source,
    options: &MoneyMoneyDbImportOptions,
    files: Option<StatementFiles>,
    observer: Option<&dyn MoneyMoneyImportObserver>,
) -> CoreResult<(MoneyMoneyDbImportResult, Vec<usize>)> {
    // categories created from here on may start as income (#931)
    let last_category = Vault::last_category_id(conn)?;
    // what there is to do, for the progress bar
    let mut plan = Vec::new();
    for choice in options.accounts.iter().filter(|c| c.import) {
        let a = src
            .accounts
            .iter()
            .find(|a| a.id == choice.mm_id)
            .ok_or_else(|| CoreError::NotFound {
                what: format!("Konto {}", choice.mm_id),
            })?;
        plan.push((choice, a, src.rows_for(a)));
    }
    // one account takes one currency (#1993): two chosen into the same one without a
    // currency would each pass `target_account` and mix there; refused before any write
    let mut currency_of: HashMap<i64, String> = HashMap::new();
    for (choice, a, _) in &plan {
        let Some(id) = choice.target_account_id else {
            continue;
        };
        let cur = a.currency.trim().to_uppercase();
        let first = currency_of.entry(id).or_insert_with(|| cur.clone());
        if *first != cur {
            return Err(CoreError::InvalidInput {
                message: trf(
                    "Konten der Datenbank in {0} und {1} können nicht in dasselbe Konto übernommen werden – es wurde nichts übernommen.",
                    &[&*first, &cur],
                ),
            });
        }
    }
    let mut report = Reporter {
        observer,
        state: MoneyMoneyDbImportProgress {
            account_count: plan.len() as u32,
            bookings_total: plan.iter().map(|(_, _, r)| r.rows.len() as u32).sum(),
            documents_total: if options.import_statements {
                plan.iter()
                    .map(|(_, a, _)| {
                        src.docs.iter().filter(|d| d.account_key == a.id).count() as u32
                    })
                    .sum()
            } else {
                0
            },
            ..Default::default()
        },
    };
    report.emit()?;
    let mut cx = ImportCtx {
        conn,
        src,
        options,
        report,
        files,
        cat_cache: HashMap::new(),
        res: MoneyMoneyDbImportResult::default(),
        held: Vec::new(),
        to_link: Vec::new(),
        created_groups: Vec::new(),
    };
    if options.import_categories {
        cx.import_categories(plan.iter().any(|(_, _, r)| r.uses_transfer_category()))?;
    }
    for (choice, a, r) in plan {
        cx.report.state.account_index += 1;
        cx.report.state.account_name = src.account_name(a);
        cx.report.emit()?;
        cx.import_account(choice, a, &r)?;
    }
    cx.order_created_groups()?;

    cx.report.state.account_index += 1;
    cx.report.state.account_name.clear();
    cx.report.emit()?;
    if let (true, Some(files)) = (options.import_statements, cx.files.as_mut()) {
        cx.res.documents_unlisted = files.unlisted();
    }

    cx.connect_banks()?;
    if options.import_transfer_templates {
        let (created, existing, skipped) = templates::import_templates(conn, &src.templates)?;
        cx.res.transfer_templates_created = created;
        cx.res.transfer_templates_existing = existing;
        cx.res.transfer_templates_skipped = skipped;
    }
    Vault::apply_rules_inner(conn, true)?;
    // a category of the database next to an existing split (#1662)
    crate::planning::enforce_split_rules(conn)?;
    Vault::seed_income_roles(conn, Some(last_category))?;
    Ok((cx.res, cx.held))
}

struct ImportCtx<'a> {
    conn: &'a Connection,
    src: &'a Source,
    options: &'a MoneyMoneyDbImportOptions,
    report: Reporter<'a>,
    files: Option<StatementFiles>,
    cat_cache: HashMap<String, i64>,
    res: MoneyMoneyDbImportResult,
    /// Indexes in `res.booking_issues` of the split bookings that are in the account
    /// already, so their parts stayed out: the Abrufprotokoll does not say of them
    /// that the parts came as bookings of their own.
    held: Vec<usize>,
    /// (account id, MoneyMoney bank rowid, closed there, may move it to that login) of
    /// the importer's own accounts, linked to the bank's login once the connections exist
    to_link: Vec<(i64, i64, bool, bool)>,
    /// (MoneyMoney group rowid, uuid) of the groups this import creates
    created_groups: Vec<(i64, String)>,
}

impl ImportCtx<'_> {
    /// `uses_transfers`: a chosen account has bookings for [`TRANSFERS`].
    fn import_categories(&mut self, uses_transfers: bool) -> CoreResult<()> {
        let conn = self.conn;
        let replaces = replaces_starter_categories(conn, self.src)?;
        let mut ambiguous = ambiguous_category_paths(conn, self.src, !replaces)?;
        if uses_transfers {
            ambiguous.extend(ambiguous_transfer_path(conn, self.src, !replaces)?);
        }
        if !ambiguous.is_empty() {
            // before the first write; the import is one transaction anyway
            return Err(CoreError::invalid(trf(
                "Nicht eindeutige Kategorien: {0}. Dort haben mehrere Kategorien denselben Namen, auch bei anderer Groß- und Kleinschreibung. Benennen Sie sie in GiroCrab oder in dem Programm, das die Datenbank erstellt hat, eindeutig um, oder übernehmen Sie die Kategorien nicht. Es wurde nichts importiert.",
                &[&ambiguous.join(", ")],
            )));
        }
        if replaces {
            // soft: rules and assignments go with them
            let roots: Vec<i64> = conn
                .prepare(
                    "SELECT id FROM categories WHERE parent_id IS NULL AND deleted_ms IS NULL",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for id in roots {
                crate::sync_merge::soft_delete_categories(conn, id)?;
            }
        }
        // the whole tree, also categories without bookings
        for path in self.src.categories.paths() {
            find_or_create_category(
                conn,
                path,
                &mut self.cat_cache,
                &mut self.res.categories_created,
            )?;
        }
        apply_category_colors(conn, self.src, &self.cat_cache)?;
        apply_category_roles(conn, self.src, &self.cat_cache)?;
        import_category_rules(conn, self.src, &mut self.cat_cache, &mut self.res)
    }

    fn import_account(
        &mut self,
        choice: &MoneyMoneyDbAccountChoice,
        a: &SrcAccount,
        r: &AccountRows,
    ) -> CoreResult<()> {
        let (conn, src, options) = (self.conn, self.src, self.options);
        let (account_id, currency) = self.target_account(choice, a)?;
        // Accounts owned by the importer (not synced with a bank) follow MoneyMoney:
        // chosen kind and MoneyMoney's balance. Bank-synced accounts keep theirs.
        // One already under a login keeps it when another MoneyMoney account's bookings
        // go into it (a fetch of the wrong login could take it over); only its own
        // MoneyMoney account moves it to the way chosen now.
        let (owned, linkable): (bool, bool) = conn.query_row(
            "SELECT external_ref LIKE 'moneymoney-db:%', connection_id IS NULL OR external_ref = ?2
               FROM accounts WHERE id = ?1",
            params![account_id, own_ref(conn, a)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut st = Stats {
            total: r.rows.len() as u32,
            account_id,
            ..Default::default()
        };
        merge_rows(
            conn,
            &r.rows,
            &currency,
            options.import_categories,
            options.import_notes,
            &mut self.cat_cache,
            &mut st,
        )?;
        self.report.state.bookings_done += r.rows.len() as u32;
        self.report.emit()?;
        if owned {
            self.follow_moneymoney(account_id, choice.kind, a, r)?;
        }
        if let Some(rows) = src.value_history.get(&a.id) {
            self.res.value_history_imported += observations::record_import(conn, account_id, rows)?;
            crate::depot_values::rebuild(conn, account_id, None)?;
        }
        if options.import_groups {
            self.place_in_groups(account_id, a)?;
        }
        self.res.bookings_new += st.new;
        self.res.bookings_duplicates += st.duplicates;
        self.res.bookings_enriched += st.enriched;
        self.res.notes_imported += st.notes;
        self.res.categories_created += st.categories_created;
        self.res.pending_skipped += r.pending;
        let account = src.account_name(a);
        // The parts of the bookings in `st.held` stayed out, so the Abrufprotokoll
        // does not say of their issues that they came as bookings of their own
        // (`held`, by index). One issue per booking, so that of a twin keeps its reason.
        let mut held = Vec::new();
        for w in &st.held {
            if let Some(i) =
                (0..r.issues.len()).find(|&i| !held.contains(&i) && r.issues[i].is_about(w))
            {
                held.push(i);
            }
        }
        let at = self.res.booking_issues.len();
        let mm_account_key = a.id.to_string();
        self.res
            .booking_issues
            .extend(
                r.issues
                    .iter()
                    .cloned()
                    .chain(st.issues)
                    .map(|i| MoneyMoneyDbBookingIssue {
                        mm_account_key: mm_account_key.clone(),
                        account: account.clone(),
                        ..i
                    }),
            );
        self.held.extend(held.iter().map(|i| at + i));
        if options.import_statements {
            for d in src.docs.iter().filter(|d| d.account_key == a.id) {
                import_document(
                    conn,
                    a.id,
                    account_id,
                    d,
                    self.files.as_mut(),
                    &mut self.res,
                )?;
                self.report.state.documents_done += 1;
                self.report.emit()?;
            }
        }
        self.res.account_checks.push(check_account(
            conn,
            a,
            &src.account_name(a),
            account_id,
            r,
            &st.held,
            &st.held_ids,
            !owned,
        )?);
        if let (true, Some(bank)) = (owned, a.bank_key) {
            self.to_link.push((account_id, bank, a.closed, linkable));
        }
        Ok(())
    }

    /// The account the source account goes into: the chosen one or a new one.
    /// Returns (account id, currency).
    fn target_account(
        &mut self,
        choice: &MoneyMoneyDbAccountChoice,
        a: &SrcAccount,
    ) -> CoreResult<(i64, String)> {
        let (conn, src) = (self.conn, self.src);
        let ext = own_ref(conn, a)?;
        let kind = choice.kind;
        if choice.target_account_id.is_none() && reused_account(conn, a)?.is_some() {
            return Err(CoreError::invalid(tr(
                "Dieses Konto wurde bereits importiert. Wählen Sie das vorhandene Konto als Ziel.",
            )));
        }
        if let Some(id) = choice.target_account_id {
            let cur: String = conn
                .query_row(
                    "SELECT currency FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| CoreError::NotFound {
                    what: format!("account {id}"),
                })?;
            // never bookings and balance into an account in another currency (a wallet
            // sharing the IBAN, #1993), also when an API caller chose it; before anything
            // is written, and the import's transaction drops what earlier accounts wrote
            let (from, to) = (a.currency.trim().to_uppercase(), cur.trim().to_uppercase());
            if !to.is_empty() && to != from {
                return Err(CoreError::InvalidInput {
                    message: trf(
                        "Ein Konto der Datenbank in {0} kann nicht in ein Konto in {1} übernommen werden – es wurde nichts übernommen.",
                        &[&from, &to],
                    ),
                });
            }
            // Repair the archive state from #998 only from the source account (its
            // reference, or the same IBAN and currency once a fetch took it over and
            // the reference is gone, for a card without IBAN its number, #1691), not
            // from another one merged into it. MoneyMoney may keep several accounts
            // with one IBAN (a closed and an open one, #94): then the IBAN names no
            // source and the state stays as it is.
            let iban_source = if src.accounts.iter().filter(|x| x.iban == a.iban).count() == 1 {
                a.iban.as_str()
            } else {
                ""
            };
            let (own, wrongly_archived, marked): (bool, bool, bool) = conn.query_row(
                "SELECT external_ref = ?2
                        OR (?3 <> '' AND external_ref NOT LIKE 'moneymoney-db:%'
                            AND upper(replace(IFNULL(iban, ''), ' ', '')) = ?3
                            AND upper(IFNULL(currency, '')) IN ('', ?5)),
                        archived_unix IS NOT NULL AND archived_unix * 1000 < archived_ms - ?4,
                        archive_unknown != 0
                   FROM accounts WHERE id = ?1",
                params![
                    id,
                    ext,
                    iban_source,
                    crate::schema::ARCHIVE_STAMP_GAP_MS,
                    a.currency.trim().to_uppercase()
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let chosen = self
                .options
                .bank_choices
                .iter()
                .filter(|_| self.options.create_connections)
                .find(|c| Some(c.mm_bank_id) == a.bank_key)
                .and_then(|c| c.connection.as_ref());
            let own = own || card_taken_over_from(conn, src, chosen, a, id)?;
            let unknown = own && marked;
            if a.closed && unknown {
                // closed in its own MoneyMoney account: archived, stamped just after the
                // repair like the repair itself, so a choice made since on any device still
                // wins and two devices that settle it alike agree
                conn.execute(
                    "UPDATE accounts SET archived_unix = (archived_ms + 1) / 1000,
                                         archived_ms = archived_ms + 1, archive_unknown = 0
                      WHERE id = ?1",
                    [id],
                )?;
            } else if a.closed && own && wrongly_archived {
                // closed in its own MoneyMoney account and still archived by the import of
                // v0.8.5 (step 38 could not tell, or a repair from another device has not
                // arrived yet): recorded as that repair and this import would leave it, so
                // the repair does not bring it back
                conn.execute(
                    "UPDATE accounts SET archived_unix = (archived_ms + 2) / 1000,
                                         archived_ms = archived_ms + 2, archive_unknown = 0
                      WHERE id = ?1",
                    [id],
                )?;
            } else if own && wrongly_archived && !a.closed && a.closed_known {
                // still archived by the import of v0.8.5 and taken over by a fetch
                // without imported bookings, so step 38 could not tell: its own
                // MoneyMoney account says it is in use (stamped like step 38)
                conn.execute(
                    "UPDATE accounts SET archived_unix = NULL, archived_ms = archived_ms + 1, archive_unknown = 0
                      WHERE id = ?1",
                    [id],
                )?;
            } else if unknown && a.closed_known {
                // in use according to its own MoneyMoney account: known from now on. The stamp
                // stays, so a choice made since on another device still wins; with equal stamps
                // the merge takes the known state
                conn.execute(
                    "UPDATE accounts SET archive_unknown = 0 WHERE id = ?1",
                    [id],
                )?;
            }
            self.res.accounts_merged += 1;
            return Ok((id, cur));
        }
        let old: Option<(i64, i64)> = conn.query_row(
            "SELECT id, deleted_ms FROM accounts
             WHERE external_ref = ?1 AND deleted_ms IS NOT NULL ORDER BY deleted_ms DESC, id LIMIT 1",
            [&ext], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let mut created = now_ms();
        if let Some((id, deleted)) = old {
            crate::sync_merge::retire_deleted_account(conn, id)?;
            created = created.max(deleted + 1);
        }
        let (group, sym, order) = group_for(kind);
        let gid = Vault::ensure_group(conn, group, sym, order)?;
        let bank_name = src
            .bank(a.bank_key)
            .map(|b| b.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Datenimport".into());
        conn.execute(
            "INSERT INTO accounts(connection_id, group_id, external_ref, name, bank_name, owner, iban, account_number,
                                  currency, kind, balance_cents, balance_date, sf_symbol, sort_order, created_ms, include_in_total)
             VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, '', ?10,
                     (SELECT IFNULL(MAX(sort_order),0)+1 FROM accounts), ?11, ?12)",
            params![
                gid,
                ext,
                src.account_name(a),
                bank_name,
                a.owner,
                a.iban,
                a.account,
                a.currency,
                kind.as_str(),
                kind.sf_symbol(),
                created,
                // order accounts (Bestellkonten) start outside the totals (#337)
                kind != AccountKind::Order
            ],
        )?;
        self.res.accounts_created += 1;
        let id = conn.last_insert_rowid();
        // Closed in MoneyMoney: archived here. Only a new account: a re-import
        // leaves the archive state the user set (#890).
        if a.closed {
            archive_closed(conn, id)?;
        }
        Ok((id, a.currency.clone()))
    }

    /// An account the importer owns takes MoneyMoney's kind, balance, opening
    /// balance and positions.
    fn follow_moneymoney(
        &mut self,
        account_id: i64,
        kind: AccountKind,
        a: &SrcAccount,
        r: &AccountRows,
    ) -> CoreResult<()> {
        let conn = self.conn;
        // a kind the user picked (kind_ms > 0) stays, with its section (#2164):
        // only an import that sets the kind needs the section of MoneyMoney's
        let picked: bool = conn.query_row(
            "SELECT kind_ms > 0 FROM accounts WHERE id = ?1",
            [account_id],
            |r| r.get(0),
        )?;
        let gid = if picked {
            None
        } else {
            let (group, sym, order) = group_for(kind);
            Some(Vault::ensure_group(conn, group, sym, order)?)
        };
        conn.execute(
            "UPDATE accounts SET kind = CASE WHEN kind_ms > 0 THEN kind ELSE ?1 END,
                    sf_symbol = CASE WHEN symbol_ms > 0 OR kind_ms > 0 THEN sf_symbol ELSE ?2 END,
                    group_id = IFNULL(?3, group_id),
                    include_in_total = CASE WHEN kind_ms = 0 AND ?1 = 'order' AND kind <> 'order' AND total_ms = 0 THEN 0 ELSE include_in_total END,
                    total_ms = CASE WHEN kind_ms = 0 AND ?1 = 'order' AND kind <> 'order' AND total_ms = 0 AND include_in_total <> 0 THEN MAX(?7, total_ms + 1) ELSE total_ms END,
                    balance_cents = ?4, balance_date = ?5 WHERE id = ?6",
            params![
                kind.as_str(),
                kind.sf_symbol(),
                gid,
                r.balance_cents,
                r.balance_date,
                account_id,
                now_ms(),
            ],
        )?;
        // the follow-up steps go by the kind the account now has
        let kind = AccountKind::from_str(&conn.query_row(
            "SELECT kind FROM accounts WHERE id = ?1",
            [account_id],
            |r| r.get::<_, String>(0),
        )?);
        if kind == AccountKind::Loan {
            Vault::derive_initial_balance(conn, account_id)?;
        }
        // #212: MoneyMoney's opening balance becomes the account's. MoneyMoney
        // has no cut-off date: the Startsaldo applies before the first
        // booking. A balance-history row is dated, though (its value is the
        // balance at that point, a date that may lie after every booking),
        // so the undated amount is calibrated to the balance MoneyMoney
        // shows or the one computed above: after an import the balance is
        // MoneyMoney's, as the account check expects.
        if r.opening && !matches!(kind, AccountKind::Brokerage | AccountKind::Loan) {
            crate::opening_balance::store(conn, account_id, Some(0), "")?;
            crate::opening_balance::calibrate_in(conn, account_id, r.balance_cents)?;
        }
        // Positions are a snapshot: always replace, so a depot whose positions
        // were all sold in MoneyMoney ends up empty here too.
        conn.execute("DELETE FROM holdings WHERE account_id = ?1", [account_id])?;
        if let Some(list) = self.src.holdings.get(&a.id) {
            for source in list {
                let h = &source.holding;
                conn.execute(
                    "INSERT INTO holdings(account_id, isin, wkn, name, quantity, current_price_cents, purchase_price_cents, value_cents)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![account_id, h.isin, h.wkn, h.name, h.quantity, h.current_price_cents, h.purchase_price_cents, h.value_cents],
                )?;
                conn.execute(
                    "INSERT INTO holding_classifications(holding_id,asset_class,instrument) VALUES (?1,?2,?3)",
                    params![conn.last_insert_rowid(),source.classification.asset_class.map(AssetClass::as_str),source.classification.instrument.map(InstrumentKind::as_str)],
                )?;
            }
            self.res.holdings_imported += list.len() as u32;
        }
        Ok(())
    }

    /// Puts an account the user never placed (an explicit "Ohne Gruppe" is
    /// kept, too) into the MoneyMoney groups it is in, created as needed.
    /// Each group is looked up by name inside the one above it, so subgroups
    /// of the same name in different groups stay apart (#2627).
    fn place_in_groups(&mut self, account_id: i64, a: &SrcAccount) -> CoreResult<()> {
        let conn = self.conn;
        let a_groups = self.src.group_chain(a.group_key);
        if a_groups.is_empty() {
            return Ok(());
        }
        let ungrouped: bool = conn.query_row(
            "SELECT user_group_uuid IS NULL AND placement_ms = 0 FROM accounts WHERE id = ?1",
            [account_id],
            |r| r.get(0),
        )?;
        if !ungrouped {
            return Ok(());
        }
        let now = now_ms();
        // the MoneyMoney groups from the top level down to the account's own
        let mut parent: Option<String> = None;
        for (key, name) in &a_groups {
            let (uuid, created) =
                crate::user_groups::find_or_create(conn, name, "folder", parent.as_deref())?;
            if created {
                self.res.groups_created += 1;
                self.created_groups.push((*key, uuid.clone()));
            }
            parent = Some(uuid);
        }
        crate::user_groups::assign(conn, account_id, parent.as_deref(), now)
    }

    /// The new groups take MoneyMoney's order among themselves: they share
    /// out the list positions they got (existing groups keep theirs).
    fn order_created_groups(&mut self) -> CoreResult<()> {
        if self.created_groups.len() < 2 {
            return Ok(());
        }
        let conn = self.conn;
        let rank = self.src.group_ranks();
        let mut slots: Vec<i64> = Vec::with_capacity(self.created_groups.len());
        for (_, uuid) in &self.created_groups {
            slots.push(conn.query_row(
                "SELECT sort_order FROM user_groups WHERE uuid = ?1",
                [uuid],
                |r| r.get(0),
            )?);
        }
        slots.sort_unstable();
        self.created_groups
            .sort_by_key(|(key, _)| rank.get(key).copied().unwrap_or(usize::MAX));
        let now = now_ms();
        for ((_, uuid), slot) in self.created_groups.iter().zip(slots) {
            conn.execute(
                "UPDATE user_groups SET sort_order = ?2, order_ms = ?3, updated_ms = max(updated_ms, ?3)
                 WHERE uuid = ?1 AND sort_order != ?2",
                params![uuid, slot, now],
            )?;
        }
        Ok(())
    }

    /// Finds or creates the bank logins the user chose, then links the
    /// imported accounts and lists the Enable Banking connections.
    fn connect_banks(&mut self) -> CoreResult<()> {
        // an account several sources went into links the login of the first one that may
        // move it, or another login would get a connection that stays empty; the other
        // sources of that login all count, moving it or not (one of them open: the login
        // is not all closed)
        let mut login_of = HashMap::new();
        for (account, bank, _, moves) in &self.to_link {
            if *moves {
                login_of.entry(*account).or_insert(*bank);
            }
        }
        self.to_link
            .retain(|(account, bank, _, _)| login_of.get(account) == Some(bank));
        let (conn, src, options) = (self.conn, self.src, self.options);
        // MoneyMoney bank rowid -> connection id
        let mut bank_connection: HashMap<i64, i64> = HashMap::new();
        // Enable Banking connections set up here: (connection id, bank name, created)
        let mut psd2 = Vec::new();
        // Only logins this import links an account to, or they would stay empty;
        // `true`: all of those accounts are closed in MoneyMoney (#1437)
        let mut logins: HashMap<i64, bool> = HashMap::new();
        for (_, bank, closed, _) in &self.to_link {
            *logins.entry(*bank).or_insert(true) &= *closed;
        }
        for b in src.banks.iter().filter(|b| logins.contains_key(&b.id)) {
            let default = src
                .connector_key(b)
                .map(|(kind, key)| MoneyMoneyDbConnectionOption::direct(kind, key));
            if default.is_none() {
                // counted unless the user connects it through Enable Banking below
                self.res.banks_skipped_unsupported += 1;
                self.res.banks_skipped_names.push(b.name.clone());
            }
            if !options.create_connections {
                continue;
            }
            let chosen = match options.bank_choices.iter().find(|c| c.mm_bank_id == b.id) {
                Some(c) => c.connection.clone(),
                // every account closed: nothing left to fetch (#1437)
                None if logins[&b.id] => None,
                None => default,
            };
            let Some(chosen) = chosen else { continue };
            if chosen.via == MoneyMoneyDbConnectionVia::EnableBanking {
                let Some(bank) = chosen.psd2_bank.as_ref() else {
                    continue;
                };
                if let Some((id, created)) = psd2_connection(conn, b, &bank.aspsp, &bank.country)? {
                    self.count_connection(created);
                    if src.connector_key(b).is_none() {
                        self.res.banks_skipped_unsupported -= 1;
                        self.res.banks_skipped_names.pop();
                    }
                    bank_connection.insert(b.id, id);
                    psd2.push((id, b.name.clone(), created));
                }
                continue;
            }
            let id = self.direct_connection(b, chosen.connector, &chosen.key)?;
            bank_connection.insert(b.id, id);
        }
        self.link_accounts(&bank_connection)?;
        self.list_psd2_connections(psd2)
    }

    fn count_connection(&mut self, created: bool) {
        if created {
            self.res.connections_created += 1;
        } else {
            self.res.connections_existing += 1;
        }
    }

    /// The login of a bank with its own connector: an existing one, else a new one.
    fn direct_connection(
        &mut self,
        b: &SrcBank,
        kind: ConnectorKind,
        key: &str,
    ) -> CoreResult<i64> {
        let conn = self.conn;
        // FinTS login (#1377): take over the FinTS endpoint URL MoneyMoney
        // stores in `banks.server` so the connection's settings show it
        // immediately – without this the user would have to copy it from the
        // bank's DK list by hand. comdirect per FinTS has no entry in the
        // generated directory, so its fixed address is used as a fallback
        // when MoneyMoney did not store a URL (e.g. PSD2 import).
        // `ON CONFLICT DO NOTHING` protects a URL the user already adjusted.
        if let Some(blz) = ConnectorKind::fints_blz(key) {
            let server = b.server.trim();
            let url: Option<&str> = if crate::connectors::fints_presets::is_valid_fints_url(server)
            {
                Some(server)
            } else if crate::connectors::fints_directory::COMDIRECT_BLZ.contains(&blz) {
                Some(crate::connectors::fints_directory::COMDIRECT_FINTS_URL)
            } else {
                None
            };
            if let Some(url) = url {
                conn.execute(
                    "INSERT INTO settings(key, value, is_secret) VALUES (?1, ?2, 0)
                     ON CONFLICT(key) DO NOTHING",
                    params![format!("fints.url.{blz}"), url],
                )?;
            }
        }
        if let Some(id) = find_connection(conn, kind, key, &b.username)? {
            self.count_connection(false);
            return Ok(id);
        }
        let blz = ConnectorKind::fints_blz(key);
        // a card login, next to a current-account login MoneyMoney may name the
        // same ("Deutsche Bank"): named after the card's directory entry
        let name = blz
            .filter(|_| b.card_only())
            .and_then(crate::connectors::fints_directory::lookup)
            .map_or_else(|| b.name.clone(), |info| info.name);
        let (id, created) =
            Vault::add_bank_connection_keyed(conn, kind, key, blz, name, b.username.clone())?;
        self.count_connection(created);
        Ok(id)
    }

    /// Shows imported accounts under their bank login right away; the first
    /// sync then takes them over (adopt_account) instead of adding new ones.
    fn link_accounts(&self, bank_connection: &HashMap<i64, i64>) -> CoreResult<()> {
        for (account_id, bank, _, moves) in &self.to_link {
            if let (true, Some(cid)) = (*moves, bank_connection.get(bank)) {
                // an account still under the import's reference was never taken over by a
                // fetch: it follows the way chosen now (a re-import may switch it), so a
                // connection set up here never stays empty
                self.conn.execute(
                    "UPDATE accounts SET connection_id = ?1
                      WHERE id = ?2 AND (connection_id IS NULL OR external_ref LIKE 'moneymoney-db:%')",
                    params![cid, account_id],
                )?;
            }
        }
        Ok(())
    }

    /// Lists the Enable Banking connections with their accounts, for the
    /// prompt to authorise them.
    fn list_psd2_connections(&mut self, psd2: Vec<(i64, String, bool)>) -> CoreResult<()> {
        if psd2.is_empty() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT name, iban, account_number FROM accounts
             WHERE connection_id = ?1 AND deleted_ms IS NULL ORDER BY sort_order, id",
        )?;
        for (connection_id, bank_name, created) in psd2 {
            let accounts = st
                .query_map([connection_id], |r| {
                    Ok(MoneyMoneyDbPsd2Account {
                        name: r.get(0)?,
                        iban: r.get(1)?,
                        account_number: r.get(2)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            self.res.psd2_connections.push(MoneyMoneyDbPsd2Connection {
                connection_id,
                bank_name,
                created,
                accounts,
            });
        }
        Ok(())
    }
}

/// Connector key of the Enable Banking login for an ASPSP.
fn psd2_key(aspsp: &str, country: &str) -> String {
    ConnectorKind::enable_banking_key(&country.trim().to_uppercase(), aspsp.trim())
}

/// The Enable Banking login for a connector key, if there is one (the first).
fn psd2_login(conn: &Connection, key: &str) -> CoreResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM bank_connections WHERE connector = ?1 AND deleted_ms IS NULL ORDER BY id LIMIT 1",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

/// Enable Banking connection for a MoneyMoney bank without own connector:
/// the existing one for that ASPSP, else a new one. `None` when the banking
/// lock blocks the bank or the choice is invalid (the bank is skipped).
fn psd2_connection(
    conn: &Connection,
    b: &SrcBank,
    aspsp: &str,
    country: &str,
) -> CoreResult<Option<(i64, bool)>> {
    let aspsp = aspsp.trim();
    let key = psd2_key(aspsp, country);
    if aspsp.is_empty() || ConnectorKind::enable_banking_target(&key).is_none() {
        return Ok(None);
    }
    if crate::banking_gate::check_connector(&key).is_err() {
        return Ok(None);
    }
    if let Some(id) = psd2_login(conn, &key)? {
        return Ok(Some((id, false)));
    }
    let display = if b.name.trim().is_empty() {
        aspsp.to_string()
    } else {
        b.name.clone()
    };
    let (id, created) = Vault::add_bank_connection_keyed(
        conn,
        ConnectorKind::EnableBanking,
        &key,
        None,
        display,
        aspsp.to_string(),
    )?;
    Ok(Some((id, created)))
}

#[uniffi::export]
impl Vault {
    /// Dry run of a MoneyMoney import: reads the database read-only and
    /// lists accounts, bank logins, categories and documents. Nothing is
    /// stored
    ///
    /// `path` is MoneyMoney's data folder (the database and its `Statements`
    /// folder are found in it) or a single database file, e.g. a backup.
    /// `statements_dir`: folder with the statement PDFs, if they are not in
    /// the MoneyMoney folder.
    pub fn preview_moneymoney_database(
        &self,
        path: String,
        password: String,
        statements_dir: Option<String>,
    ) -> Result<MoneyMoneyDbPreview, CoreError> {
        self.preview_moneymoney_database_with_files(
            path,
            password,
            statements_dir,
            Vec::new(),
            true,
        )
    }

    /// `preview_moneymoney_database` that also takes the PDFs from
    /// `extra_statement_files` (see `MoneyMoneyDbImportOptions`, #2260).
    /// `scan_checksums` = false leaves out the search by checksum in the
    /// statements folder (it reads every PDF there): a quick first look,
    /// files not at their place count as missing then.
    pub fn preview_moneymoney_database_with_files(
        &self,
        path: String,
        password: String,
        statements_dir: Option<String>,
        extra_statement_files: Vec<String>,
        scan_checksums: bool,
    ) -> Result<MoneyMoneyDbPreview, CoreError> {
        self.preview_moneymoney_database_with_progress(
            path,
            password,
            statements_dir,
            extra_statement_files,
            scan_checksums,
            None,
        )
    }

    /// `preview_moneymoney_database_with_files` that tells `observer` how many
    /// PDFs the checksum search has read (`documents_done` of `documents_total`).
    pub fn preview_moneymoney_database_with_progress(
        &self,
        path: String,
        password: String,
        statements_dir: Option<String>,
        extra_statement_files: Vec<String>,
        scan_checksums: bool,
        observer: Option<Arc<dyn MoneyMoneyImportObserver>>,
    ) -> Result<MoneyMoneyDbPreview, CoreError> {
        let password = SecretString::new(password);
        let (db_path, found) = locate(&path)?;
        let src = read_source(&db_path, &password)?;
        drop(password);
        let mut files = statement_files(
            statements_dir,
            found,
            &extra_statement_files,
            scan_checksums,
        );
        if let Some(f) = files.as_mut() {
            f.observer = observer;
        }
        let db = self.db()?;
        preview(&db, &src, db_path, files)
    }

    /// Imports from MoneyMoney in one go (accounts, bookings, categories,
    /// notes, optionally bank logins and statement PDFs).
    /// Idempotent. `path` as for `preview_moneymoney_database`.
    pub fn import_moneymoney_database(
        &self,
        path: String,
        password: String,
        options: MoneyMoneyDbImportOptions,
    ) -> Result<MoneyMoneyDbImportResult, CoreError> {
        self.import_moneymoney(path, password, options, None)
    }

    /// `import_moneymoney_database` that reports its progress to `observer`
    /// and can be cancelled by it. A cancelled import stores nothing (the
    /// whole import is one transaction) and returns an error.
    pub fn import_moneymoney_database_with_progress(
        &self,
        path: String,
        password: String,
        options: MoneyMoneyDbImportOptions,
        observer: Arc<dyn MoneyMoneyImportObserver>,
    ) -> Result<MoneyMoneyDbImportResult, CoreError> {
        self.import_moneymoney(path, password, options, Some(observer.as_ref()))
    }
}

/// Bookings of the import's issues the Abrufprotokoll names; the rest are counted.
const LOGGED_ISSUES: usize = 10;
/// Characters the named issues take at most, so the count after them survives the
/// log's cut at 2000 (`sync_log::scrub`).
const LOGGED_CHARS: usize = 1500;
/// Characters of an account or booking name in the log.
const LOGGED_NAME: usize = 40;

/// `issues` for the Abrufprotokoll, each with what finds it in the booking list:
/// account, date, amount, name (counterparty or purpose) and reason. Account and name
/// stand in «…», which a bug report masks from the note's lead-in on (the wording of
/// both lead-ins: `ISSUE_NOTE_LEAD` in `report_sanitizer`): neither need be
/// among the vault's known names (a purpose, a booking never imported, an account
/// merged into one named otherwise). Of the issues in `held` (by index) the parts
/// stayed out because the booking is in the account already. `None` without issues.
fn issues_note(issues: &[MoneyMoneyDbBookingIssue], held: &[usize]) -> Option<String> {
    if issues.is_empty() {
        return None;
    }
    // in «…», on one line (a purpose may have several), at most LOGGED_NAME characters,
    // without guillemets or quotes of its own: one would end the mask early, the log's
    // `scrub` may take a quoted stretch together with the opening «
    let marked = |s: &str| {
        let s = s.replace(['«', '»', '"', '\''], "");
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        match s.char_indices().nth(LOGGED_NAME) {
            Some((at, _)) => format!("«{}…»", &s[..at]),
            None if s.is_empty() => s,
            None => format!("«{s}»"),
        }
    };
    let mut listed = Vec::new();
    let mut chars = 0;
    for (n, i) in issues.iter().enumerate().take(LOGGED_ISSUES) {
        let date = if i.booking_date.is_empty() {
            tr("ohne Datum").to_string()
        } else {
            i.booking_date.clone()
        };
        let name = Some(marked(&i.name))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| tr("Ohne Namen").to_string());
        let place = [
            Some(marked(&i.account)).filter(|a| !a.is_empty()),
            Some(date),
            i.amount_cents.map(|c| format_cents(c, i.currency.clone())),
            Some(name),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
        // not "imported separately" when the parts stayed out
        let reason = if held.contains(&n) {
            tr("Splitbuchung schon übernommen, Teile nicht zusätzlich importiert")
        } else {
            i.kind.reason()
        };
        let entry = format!("{place}: {reason}");
        chars += entry.chars().count() + 2;
        if !listed.is_empty() && chars > LOGGED_CHARS {
            break;
        }
        listed.push(entry);
    }
    let rest = issues.len() - listed.len();
    let listed = listed.join("; ");
    let mut note = if issues.len() == 1 {
        trf(
            "Eine Buchung weicht von den importierten Daten ab: {0}",
            &[&listed],
        )
    } else {
        trf(
            "{0} Buchungen weichen von den importierten Daten ab: {1}",
            &[&issues.len(), &listed],
        )
    };
    if rest > 0 {
        note.push(' ');
        note.push_str(&trf("(und {0} weitere)", &[&rest]));
    }
    Some(note)
}

impl MoneyMoneyDbIssueKind {
    /// Why the booking came over otherwise, as the import summary says it.
    fn reason(self) -> &'static str {
        match self {
            Self::MissingDateOrAmount => tr("Ohne Datum oder Betrag, nicht übernommen"),
            Self::SplitSumDiffers => tr("Teile ergeben nicht den Betrag, einzeln übernommen"),
            Self::SplitCurrencyDiffers => tr("Ein Teil in anderer Währung, einzeln übernommen"),
            Self::SplitWithoutBooking => tr("Splitbuchung nicht gebucht, Teile einzeln übernommen"),
            Self::OldPartsAmbiguous => tr("Frühere Teilbuchungen nicht eindeutig, bleiben einzeln"),
            Self::OldPartsChanged => {
                tr("Frühere Teilbuchung gelöscht oder aufgeteilt, Teile bleiben einzeln")
            }
            Self::OldPartsLinked => {
                tr("Frühere Teilbuchung mit Beleg oder Darlehen, Teile bleiben einzeln")
            }
            Self::BookingChanged => {
                tr("Buchung der Bank gelöscht oder aufgeteilt, Teile bleiben einzeln")
            }
            Self::OldPartsTaken => {
                tr("Frühere Teilbuchung gehört zu einer anderen Buchung, Teile bleiben einzeln")
            }
            Self::OldPartsIncomplete => tr("Frühere Teilbuchungen nur zum Teil da, bitte prüfen"),
        }
    }
}

impl Vault {
    /// Runs the import and notes it in the Abrufprotokoll, success or not (the entry is
    /// written after the import's transaction, so a failed import keeps it).
    fn import_moneymoney(
        &self,
        path: String,
        password: String,
        options: MoneyMoneyDbImportOptions,
        observer: Option<&dyn MoneyMoneyImportObserver>,
    ) -> CoreResult<MoneyMoneyDbImportResult> {
        let res = self.run_import_moneymoney(path, password, options, observer);
        let (outcome, message, imported) = match &res {
            Ok((r, held)) => {
                let done = trf(
                    "Datenimport: {0} neue Buchungen, {1} Konten neu, {2} zusammengeführt",
                    &[&r.bookings_new, &r.accounts_created, &r.accounts_merged],
                );
                // the bookings the summary lists, so they stay findable after it closes
                match issues_note(&r.booking_issues, held) {
                    Some(note) => (
                        SyncLogOutcome::Partial,
                        format!("{done}. {note}"),
                        r.bookings_new,
                    ),
                    None => (SyncLogOutcome::Ok, done, r.bookings_new),
                }
            }
            Err(e) if e.to_string() == cancelled().to_string() => {
                (SyncLogOutcome::Cancelled, e.to_string(), 0)
            }
            Err(e) => (SyncLogOutcome::Error, e.to_string(), 0),
        };
        // best effort: the log must not turn a finished import into an error
        let _ = self.log_import(tr("Datenimport"), outcome, &message, imported);
        res.map(|(r, _)| r)
    }

    fn run_import_moneymoney(
        &self,
        path: String,
        password: String,
        options: MoneyMoneyDbImportOptions,
        observer: Option<&dyn MoneyMoneyImportObserver>,
    ) -> CoreResult<(MoneyMoneyDbImportResult, Vec<usize>)> {
        let password = SecretString::new(password);
        let (db_path, found) = locate(&path)?;
        // "reading the database" until the accounts start
        if let Some(o) = observer
            && !o.progress(MoneyMoneyDbImportProgress::default())
        {
            return Err(cancelled());
        }
        let mut src = read_source(&db_path, &password)?;
        drop(password);
        if options.import_categories {
            apply_category_edits(&mut src, &options.category_edits)?;
        }
        let files = statement_files(
            options.statements_dir.clone(),
            found,
            &options.extra_statement_files,
            true,
        );
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        // dropped without commit on error or cancel: nothing is stored
        let res = import(&tx, &src, &options, files, observer)?;
        tx.commit()?;
        // The import is one big transaction (bookings plus statement PDFs), so
        // the WAL now holds all of it. Fold it into the main file and truncate
        // it; best effort, the data is committed either way.
        let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(res)
    }
}

/// Where to take PDFs from: the explicit folder, else the one found, plus
/// the `extra` files. `None` = neither a folder nor a file.
fn statement_files(
    explicit: Option<String>,
    found: Option<PathBuf>,
    extra: &[String],
    scan_checksums: bool,
) -> Option<StatementFiles> {
    let root = explicit
        .filter(|d| !d.trim().is_empty())
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .or(found);
    let files = StatementFiles::new(root, extra, scan_checksums);
    (files.root.is_some() || !files.extra.is_empty()).then_some(files)
}

#[cfg(test)]
pub(crate) mod tests;

// Own file: it builds against the tests before #2260 too (`docs/fix-proof.md`).
#[cfg(test)]
mod statement_tests;

// Needs `name_key` / `StatementFiles`: apart from `statement_tests.rs`, which must build at base.
#[cfg(test)]
mod lookup_tests;

// Outside `tests.rs`: this test needs the per-account field, the ones there run
// against the code before it too (`docs/fix-proof.md`).
#[cfg(test)]
mod account_paths_tests {
    use super::tests::{PW, card_transfer, fake_db_with, vault_with_transfer_twins};

    /// The preview names twins of the transfer category at the accounts whose
    /// booked bookings go there, so the dialog weighs only the chosen ones (#2133).
    #[test]
    fn preview_names_transfer_twins_at_their_account() {
        let v = vault_with_transfer_twins();
        let paths = |booked: u8| {
            let p = v
                .preview_moneymoney_database(
                    fake_db_with(false, &card_transfer(booked)),
                    PW.into(),
                    None,
                )
                .unwrap();
            assert!(p.ambiguous_category_paths.is_empty());
            p.accounts
                .into_iter()
                .filter(|a| !a.ambiguous_category_paths.is_empty())
                .map(|a| (a.mm_id, a.ambiguous_category_paths))
                .collect::<Vec<_>>()
        };
        // still pending: the import skips it
        assert_eq!(paths(0), []);
        assert_eq!(paths(1), [(2, vec!["Umbuchungen".to_string()])]);
    }
}
