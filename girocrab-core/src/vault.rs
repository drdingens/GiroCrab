//! The encrypted ledger ("vault"): one SQLCipher database file.
//!
//! Schema (clean-room design, see `SCHEMA` below):
//!   bank_connections  1─n accounts 1─n transactions n─1 categories (tree)
//!   rules             n─1 categories, optional n─1 accounts
//!   settings          key/value, secrets flagged, all inside the encrypted file
//!   account_groups    sidebar grouping by account kind (Giro, Credit cards, ...)
//!   user_groups       user-defined sidebar groups ("Privat", "Geschäft", ...), synced by uuid
//!
//! This file only opens, keys, migrates and snapshots the vault. Feature SQL lives
//! in one `impl Vault` per feature module (`vault/*.rs`, `loans.rs`, `connectors/…`),
//! see `docs/ARCHITECTURE.md` › "Vault modules".

use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use zeroize::Zeroizing;

use crate::error::{CoreError, CoreResult};

pub(crate) mod accounts;
mod backup;
pub(crate) mod balances;
pub(crate) mod bookings;
pub(crate) mod cache;
mod categories;
pub(crate) mod connections;
mod duplicates;
pub(crate) mod enable_banking_apps;
mod holdings;
mod merge;
pub(crate) mod paypal_logins;
mod print;
mod rah10;
mod rules;
mod settings;
mod transfer_pairs;

pub(crate) use bookings::{LIVE_BOOKINGS_SQL, PENDING_SQL, enrich, sql_int_list};
pub use connections::ConnectionStatus;
pub use enable_banking_apps::{ConnectionEnableBankingApp, EnableBankingLoginApp};
pub use merge::MergeStats;
pub use settings::KNOWN_SETTINGS;

/// Securities positions of depot accounts (replaced on every sync).
pub(crate) const HOLDINGS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS holdings (
    id                   INTEGER PRIMARY KEY,
    account_id           INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    isin                 TEXT    NOT NULL DEFAULT '',
    wkn                  TEXT    NOT NULL DEFAULT '',
    name                 TEXT    NOT NULL DEFAULT '',
    quantity             REAL    NOT NULL DEFAULT 0,
    current_price_cents  INTEGER NOT NULL DEFAULT 0,
    purchase_price_cents INTEGER NOT NULL DEFAULT 0,
    value_cents          INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS holdings_account ON holdings(account_id);
";

/// Indexes for the queries every reload runs (idempotent, also for existing
/// vaults; measured on a vault with ~19 000 bookings):
/// - `tx_date_id`: the booking list is ordered by date, then id – with the
///   old `tx_date` (date only) SQLite sorted every result again. Schema step 30
///   rebuilds it to cover the date-range counts.
/// - The sidebar counters ("ohne Kategorie", "neu") per account use
///   `tx_account_category` / `tx_account_checked`; they also cover
///   `deleted_ms` and are defined in `sync_merge::COVERING_INDEXES`.
/// - `tx_salary_marked`: the user-marked salary bookings, looked up on every
///   booking list, without scanning all bookings.
pub(crate) const PERF_INDEXES: &str = "
DROP INDEX IF EXISTS tx_date;
CREATE INDEX IF NOT EXISTS tx_date_id ON transactions(booking_date DESC, id DESC);
CREATE INDEX IF NOT EXISTS tx_salary_marked ON transactions(counterparty_iban) WHERE salary_flag = 1;
";

pub(crate) use crate::schema::SCHEMA_VERSION;

/// Base schema before #206 (`version == 0` branch of the probe-based setup):
/// no sync, group or salary columns. Tests build old vaults from it; new vaults
/// get `schema::BASELINE`.
#[cfg(test)]
pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS bank_connections (
    id              INTEGER PRIMARY KEY,
    connector       TEXT    NOT NULL,              -- ConnectorKind::as_str()
    display_name    TEXT    NOT NULL,
    login_name      TEXT    NOT NULL DEFAULT '',
    bank_code       TEXT    NOT NULL DEFAULT '',
    sf_symbol       TEXT    NOT NULL DEFAULT 'building.columns',
    state_json      TEXT    NOT NULL DEFAULT '{}',  -- connector state (FinTS system id, BPD, PSD2 session ...)
    last_sync_unix  INTEGER,
    created_unix    INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

CREATE TABLE IF NOT EXISTS account_groups (
    id          INTEGER PRIMARY KEY,
    name        TEXT    NOT NULL UNIQUE,
    sf_symbol   TEXT    NOT NULL DEFAULT 'folder',
    sort_order  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS accounts (
    id              INTEGER PRIMARY KEY,
    connection_id   INTEGER REFERENCES bank_connections(id) ON DELETE SET NULL,
    group_id        INTEGER NOT NULL REFERENCES account_groups(id),
    external_ref    TEXT    NOT NULL DEFAULT '',   -- IBAN / bank account id / PSD2 uid
    name            TEXT    NOT NULL,
    bank_name       TEXT    NOT NULL DEFAULT '',
    owner           TEXT    NOT NULL DEFAULT '',
    iban            TEXT    NOT NULL DEFAULT '',
    account_number  TEXT    NOT NULL DEFAULT '',
    currency        TEXT    NOT NULL DEFAULT 'EUR',
    kind            TEXT    NOT NULL DEFAULT 'checking',
    balance_cents   INTEGER NOT NULL DEFAULT 0,    -- i64 cents
    balance_date    TEXT    NOT NULL DEFAULT '',
    sf_symbol       TEXT    NOT NULL DEFAULT 'building.columns',
    sort_order      INTEGER NOT NULL DEFAULT 0,
    initial_balance_cents INTEGER,                 -- original amount of a Darlehen (i64 cents)
    access_revoked  INTEGER NOT NULL DEFAULT 0,    -- bank / PSD2 consent no longer grants access
    UNIQUE (connection_id, external_ref)
);

CREATE TABLE IF NOT EXISTS categories (
    id            INTEGER PRIMARY KEY,
    parent_id     INTEGER REFERENCES categories(id) ON DELETE CASCADE,
    name          TEXT    NOT NULL,
    sf_symbol     TEXT    NOT NULL DEFAULT 'tag',
    color_hex     TEXT    NOT NULL DEFAULT '#8E8E93',
    budget_cents  INTEGER,                         -- optional monthly budget, i64 cents
    sort_order    INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS categories_unique_name ON categories(IFNULL(parent_id, 0), name);

CREATE TABLE IF NOT EXISTS rules (
    id                INTEGER PRIMARY KEY,
    name              TEXT    NOT NULL,
    category_id       INTEGER NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    field             TEXT    NOT NULL DEFAULT 'any',
    match_kind        TEXT    NOT NULL DEFAULT 'keyword',   -- keyword | regex | expression
    pattern           TEXT    NOT NULL,
    case_sensitive    INTEGER NOT NULL DEFAULT 0,
    min_amount_cents  INTEGER,
    max_amount_cents  INTEGER,
    account_id        INTEGER REFERENCES accounts(id) ON DELETE CASCADE,
    priority          INTEGER NOT NULL DEFAULT 100,
    enabled           INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS transactions (
    id                 INTEGER PRIMARY KEY,
    account_id         INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    external_id        TEXT    NOT NULL,           -- de-duplication key from the bank
    booking_date       TEXT    NOT NULL,           -- YYYY-MM-DD
    value_date         TEXT    NOT NULL DEFAULT '',
    amount_cents       INTEGER NOT NULL,           -- i64 cents, negative = debit
    currency           TEXT    NOT NULL DEFAULT 'EUR',
    counterparty       TEXT    NOT NULL DEFAULT '',
    counterparty_iban  TEXT    NOT NULL DEFAULT '',
    purpose            TEXT    NOT NULL DEFAULT '',
    booking_text       TEXT    NOT NULL DEFAULT '',
    category_id        INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    category_source    TEXT    NOT NULL DEFAULT 'none',   -- none | rule | manual
    rule_id            INTEGER REFERENCES rules(id) ON DELETE SET NULL,
    checked            INTEGER NOT NULL DEFAULT 0,
    imported_unix      INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    note               TEXT    NOT NULL DEFAULT '',        -- user note (MoneyMoney import / detail view)
    import_fp          TEXT    NOT NULL DEFAULT '',        -- MoneyMoney de-duplication fingerprint
    purpose_code       TEXT    NOT NULL DEFAULT '',        -- SEPA purpose code (SALA, PENS, …)
    gvc                TEXT    NOT NULL DEFAULT '',        -- German Geschäftsvorfallcode (153, …)
    salary_flag        INTEGER,                            -- NULL = auto, 1 = salary, 0 = not salary (user)
    UNIQUE (account_id, external_id)
);
CREATE INDEX IF NOT EXISTS tx_account_date ON transactions(account_id, booking_date DESC);
CREATE INDEX IF NOT EXISTS tx_category ON transactions(category_id);
CREATE INDEX IF NOT EXISTS tx_import_fp ON transactions(account_id, import_fp) WHERE import_fp != '';

CREATE TABLE IF NOT EXISTS merchant_logo_cache (
    domain        TEXT PRIMARY KEY,
    image_bytes   BLOB,                            -- PNG/ICO; NULL/empty = nothing found (negative cache)
    updated_at    INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    source        TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    is_secret  INTEGER NOT NULL DEFAULT 0
);
"#;

#[derive(uniffi::Object)]
pub struct Vault {
    conn: Mutex<Connection>,
    pub(crate) pending_account_fetches: Mutex<
        std::collections::HashMap<
            i64,
            (crate::models::ConnectorKind, crate::connectors::FetchResult),
        >,
    >,
    /// EquatePlus PDF import: the stored slots a download of the current run has already matched
    /// (`connection id, group` → source keys), so identical entries claim different slots. Reset
    /// when a run lists its pending documents.
    pub(crate) equateplus_doc_claims:
        Mutex<std::collections::HashMap<(i64, String), std::collections::HashSet<String>>>,
    path: String,
    /// Finisher and booking classes for the list (see `bookings::ListCache`).
    pub(crate) list_cache: bookings::ListCache,
    /// The master key, kept for sync snapshots and peer merges so the app
    /// doesn't ask the keychain again. Wiped on drop.
    key: Mutex<Zeroizing<Vec<u8>>>,
    /// Booking history behind category suggestions, kept until the data changes (#664).
    pub(crate) suggestions: cache::ChangeCache<crate::suggestions::History>,
    /// Known recipients of the transfer form, kept until the data changes (#978).
    pub(crate) recipients: cache::ChangeCache<crate::recipients::Recipients>,
    pub(crate) refunds: cache::ChangeCache<crate::refunds::Resolved>,
    /// What the statistics leave out for linked refunds (`refunds::offsets`, opt-in).
    pub(crate) refund_offsets: crate::refunds::OffsetSlot,
    /// Merchant recognition with the user's changes (#1373), kept while its tables stay
    /// the same (`Vault::merchant_rules`); holds the merchant cache of this vault.
    pub(crate) merchant_rules: Mutex<Arc<crate::merchants::MerchantRules>>,
    /// Bumped when the data is replaced without moving the change count (`cache::DataStamp`).
    data_generation: AtomicU64,
    _open: OpenVault,
    /// Advisory lock on `<path>.lock` (flock on Unix, LockFileEx on Windows),
    /// declared after `conn` so SQLite closes before the lock is released.
    _lock: Option<VaultLock>,
}

/// Lock files currently held by open `Vault` instances in this process, so a
/// same-process conflict (e.g. a background task finishing after lock) is
/// distinguished from another GiroCrab instance.
static HELD_LOCKS: Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> = Mutex::new(None);

struct VaultLock {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
}

impl Drop for VaultLock {
    fn drop(&mut self) {
        // Remove the lock file while still holding the lock (#2670): a process
        // waiting on the old file sees afterwards that the path no longer names it
        // (`acquire_lock`) and starts over. Windows keeps the file, see `lock_path`.
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.path);
        // Close the OS lock descriptor before clearing the in-process marker.
        self.file.take();
        if let Some(set) = HELD_LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            set.remove(&self.path);
        }
    }
}

/// Removes the lock files of vaults still open when the process exits (#2670): the
/// apps quit without dropping their `Vault` (macOS keeps the model in a static). The
/// process holds the locks until it is gone, so this is the same order as
/// `VaultLock::drop`, only without closing SQLite first.
#[cfg(unix)]
extern "C" fn remove_held_lock_files() {
    remove_held_lock_files_where(|_| true);
}

#[cfg(unix)]
pub(crate) fn remove_held_lock_files_where(select: impl Fn(&std::path::Path) -> bool) {
    // `try_lock`: another thread may hold the mutex at exit; never block the quit.
    if let Ok(held) = HELD_LOCKS.try_lock() {
        for path in held.iter().flatten().filter(|p| select(p)) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Vaults opened in this process, for `quiesce_vaults_at_exit`.
#[cfg(unix)]
static LIVE_VAULTS: Mutex<Vec<std::sync::Weak<Vault>>> = Mutex::new(Vec::new());

/// At exit SQLCipher frees its memory (`sqlcipher_extra_shutdown`, an exit handler of its own); a
/// call still running on another thread (a background count while the app quits or a test process
/// ends) then decrypts a page with freed state and crashes. Registered after SQLCipher's handler,
/// this one runs before it: it waits for the running call of every open vault, at most a moment,
/// and keeps the connection so no new call starts.
#[cfg(unix)]
extern "C" fn quiesce_vaults_at_exit() {
    quiesce_vaults_where(|_| true, Duration::from_secs(2));
}

#[cfg(unix)]
fn quiesce_vaults_where(select: impl Fn(&Vault) -> bool, wait: Duration) {
    use std::sync::TryLockError;
    let deadline = Instant::now() + wait;
    // another thread may hold the list (a vault being opened): retry until the deadline, never block the quit
    let live = loop {
        match LIVE_VAULTS.try_lock() {
            Ok(live) => break live,
            // the list only holds weak references: a panic while it was held leaves nothing half-done
            Err(TryLockError::Poisoned(live)) => break live.into_inner(),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return,
        }
    };
    for vault in live.iter().filter_map(std::sync::Weak::upgrade) {
        if !select(&vault) {
            continue;
        }
        loop {
            match vault.conn.try_lock() {
                Ok(conn) => std::mem::forget(conn),
                Err(TryLockError::Poisoned(conn)) => std::mem::forget(conn.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(TryLockError::WouldBlock) => {}
            }
            break;
        }
        // never dropped: its connection stays taken until the process is gone
        std::mem::forget(vault);
    }
}

/// Vaults alive in this process (the app's own plus peer copies a merge opens).
static OPEN_VAULTS: AtomicUsize = AtomicUsize::new(0);

/// Counts a vault as open; the last one to drop clears the process-wide
/// merchant cache, which holds booking texts in plain text (#267).
struct OpenVault;

impl OpenVault {
    fn new() -> Self {
        OPEN_VAULTS.fetch_add(1, Ordering::SeqCst);
        OpenVault
    }
}

impl Drop for OpenVault {
    fn drop(&mut self) {
        if OPEN_VAULTS.fetch_sub(1, Ordering::SeqCst) == 1 {
            crate::merchants::clear_resolve_cache();
        }
    }
}

/// Lock wait or hold time above which debug builds report the `db()` call site.
/// Every FFI call serialises on the vault mutex, so a long holder stalls the
/// main thread even when it runs off-main (#266).
const SLOW_LOCK: Duration = Duration::from_millis(50);

/// The locked connection. Debug builds log the `db()` call site when the lock
/// was waited for or held longer than `SLOW_LOCK`.
pub(crate) struct DbGuard<'a> {
    conn: MutexGuard<'a, Connection>,
    /// `total_changes()` when the lock was taken: what the holder wrote counts for its thread.
    changes_at_start: u64,
    #[cfg(debug_assertions)]
    since: Instant,
    #[cfg(debug_assertions)]
    caller: &'static Location<'static>,
}

impl Deref for DbGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl DerefMut for DbGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

thread_local! {
    static THREAD_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Rows changed through any vault while the current thread held its lock. A front end
/// compares it before and after its own calls on the GUI thread to notice that they wrote,
/// without waiting for the vault lock and without counting writes of other threads (a sync
/// running in the background) or switching vaults (#2710).
pub fn thread_write_count() -> u64 {
    THREAD_WRITES.with(|w| w.get())
}

impl Drop for DbGuard<'_> {
    fn drop(&mut self) {
        let wrote = self
            .conn
            .total_changes()
            .saturating_sub(self.changes_at_start);
        if wrote > 0 {
            THREAD_WRITES.with(|w| w.set(w.get() + wrote));
        }
        #[cfg(debug_assertions)]
        let held = self.since.elapsed();
        #[cfg(debug_assertions)]
        if held > SLOW_LOCK {
            eprintln!(
                "vault: lock held {} ms by {}",
                held.as_millis(),
                self.caller
            );
        }
    }
}

impl Vault {
    #[track_caller]
    pub(crate) fn db(&self) -> CoreResult<DbGuard<'_>> {
        let caller = Location::caller();
        let asked = Instant::now();
        let conn = match self.conn.lock() {
            Ok(conn) => conn,
            Err(poisoned) => self.recover_poisoned(poisoned.into_inner())?,
        };
        let waited = asked.elapsed();
        if cfg!(debug_assertions) && waited > SLOW_LOCK {
            eprintln!(
                "vault: waited {} ms for the lock at {caller}",
                waited.as_millis()
            );
        }
        Ok(DbGuard {
            changes_at_start: conn.total_changes(),
            conn,
            #[cfg(debug_assertions)]
            since: Instant::now(),
            #[cfg(debug_assertions)]
            caller,
        })
    }

    /// A panic while a `DbGuard` was held poisons the mutex, which would fail
    /// every later call until restart. The connection itself is still usable,
    /// but the panicking call may have left a transaction open or a database
    /// attached (merge, snapshot): undo both, then lift the poison. If that
    /// fails the mutex stays poisoned, so the next call tries again.
    #[cold]
    fn recover_poisoned<'a>(
        &'a self,
        conn: MutexGuard<'a, Connection>,
    ) -> CoreResult<MutexGuard<'a, Connection>> {
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")?;
        }
        let attached: Vec<String> = conn
            .prepare("SELECT name FROM pragma_database_list WHERE name NOT IN ('main', 'temp')")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for name in attached {
            conn.execute("DETACH DATABASE ?1", [name])?;
        }
        self.conn.clear_poison();
        eprintln!("vault: recovered the connection after a panic");
        Ok(conn)
    }

    /// The key is only ever replaced as a whole, so a panic while it was
    /// locked can't leave it half-written: ignore the poison.
    fn kept_key(&self) -> MutexGuard<'_, Zeroizing<Vec<u8>>> {
        self.key.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn apply_key(conn: &Connection, key: &[u8]) -> CoreResult<()> {
        if key.len() < 16 {
            return Err(CoreError::InvalidInput {
                message: "master key must be at least 16 bytes".into(),
            });
        }
        // Raw key syntax: x'..hex..' -> no PBKDF2 on every open, key comes from Keychain.
        let pragma = Zeroizing::new(format!("PRAGMA key = \"x'{}'\";", hex::encode(key)));
        conn.execute_batch(&pragma)?;
        // Best effort: lock + wipe SQLCipher's in-memory key/page buffers.
        // Not in unit tests: the mlock/munlock on every allocation makes the
        // parallel test threads queue in the kernel (whole suite ~15x slower).
        let _ = conn.query_row("PRAGMA cipher_log_level = NONE;", [], |_| Ok(()));
        if !cfg!(test) {
            let _ = conn.query_row("PRAGMA cipher_memory_security = ON;", [], |_| Ok(()));
        }
        Ok(())
    }

    /// True if the file starts with the plaintext SQLite header.
    fn is_plaintext_sqlite(path: &str) -> bool {
        use std::io::Read;
        let mut buf = [0u8; 16];
        std::fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut buf))
            .map(|_| &buf == b"SQLite format 3\0")
            .unwrap_or(false)
    }

    /// Best-effort repairs after opening (or restoring) a vault.
    fn repair(conn: &Connection) {
        // triggers/views the app never creates (e.g. restored by older versions
        // from a crafted backup) could rewrite device settings on later writes
        let _ = backup::drop_triggers_and_views(conn, "main");
        // stored secrets of logins whose deletion an older version merged in
        // from another device
        let _ = Self::purge_deleted_connection_secrets(conn);
        // categories/rules without a sync key (rows written outside the app's own
        // paths); used to happen as part of the per-open schema probes
        let _ = crate::sync_merge::fill_missing_uuids(conn);
        // merge duplicate bank logins left by older versions (keeps bookings)
        let _ = connections::deduplicate(conn);
        // fold MoneyMoney accounts a merge added next to the bank account
        // that took them over (keeps bookings)
        let _ = crate::sync_merge::twins::fold_twins(conn);
        // card holds an older „Abrufweg umstellen“ turned into bookings (#1134)
        let _ = connections::drop_switched_holds(conn);
        // split bookings that older versions left with a category or a loan link (#1662)
        // in one transaction: the loan balances follow the links it changes, or nothing changes
        let _ =
            conn.unchecked_transaction()
                .and_then(|tx| match crate::planning::enforce_split_rules(&tx) {
                    Ok(()) => tx.commit(),
                    Err(_) => Ok(()),
                });
        // repair "MÃ¼ller" -> "Müller" stored by older versions
        let _ = crate::text::repair_stored_text(conn);
        // one-time purge of favicons that don't belong to a known brand
        let _ = crate::insights::purge_untrusted_logos(conn);
        // offline accounts of an import named a software as their bank (#1467)
        let _ = crate::importers::moneymoney_import::clear_old_import_bank_name(conn);
        // remove stored loan links whose booking currency disagrees with the loan account (#2335)
        let _ = crate::loans::unlink_mismatched_currency_links(conn);
    }

    fn purge_deleted_connection_secrets(conn: &Connection) -> CoreResult<()> {
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM bank_connections WHERE deleted_ms IS NOT NULL")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            Self::purge_connection_secrets(conn, id)?;
        }
        Ok(())
    }

    fn migrate(conn: &mut Connection) -> CoreResult<()> {
        // Fails with NotADatabase if the key is wrong.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })?;
        // A vault from a newer build stays untouched (not even the pragmas below).
        crate::schema::check_not_too_new(conn)?;
        // Connection settings first: neither pragma takes effect inside a transaction.
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        // Drop untrusted triggers/views before schema steps or marker writes can fire them.
        let _ = backup::drop_triggers_and_views(conn, "main");
        // All pending steps in one transaction (SQLite DDL is transactional): an
        // aborted run leaves the old schema and `user_version`, never half of it.
        crate::schema::migrate(conn)?;
        // GroupBanking: loan expressions of an earlier build move to `loan_match_rules`.
        crate::loans::rate_match::fold_legacy(conn)
    }

    /// Writes a consistent copy of this vault to `dest_path` (replacing it),
    /// encrypted with `key` (`x'…'` raw key or a password). Runs under the
    /// connection lock, so concurrent writes never end up half in the copy.
    fn export_to(&self, dest_path: &str, key: &str) -> Result<(), CoreError> {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = format!("{dest_path}{suffix}");
            if std::path::Path::new(&p).exists() {
                std::fs::remove_file(&p).map_err(|e| CoreError::Database {
                    message: format!("{p}: {e}"),
                })?;
            }
        }
        // Owner-only from the first byte: SQLite opens the empty file we created and
        // keeps its mode, instead of creating it with the process umask.
        crate::fsutil::create_private(std::path::Path::new(dest_path)).map_err(|e| {
            CoreError::Database {
                message: format!("{dest_path}: {e}"),
            }
        })?;
        let conn = self.db()?;
        conn.execute("ATTACH DATABASE ?1 AS snap KEY ?2", params![dest_path, key])?;
        let res = conn
            .query_row("SELECT sqlcipher_export('snap')", [], |_| Ok(()))
            .and_then(|_| {
                conn.execute_batch(&format!("PRAGMA snap.user_version = {SCHEMA_VERSION}"))
            });
        let _ = conn.execute_batch("DETACH DATABASE snap");
        res?;
        Ok(())
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Constant-time check against the open vault's master key (e.g. verifying a pasted key
    /// when the keyring entry vanished while this vault is already open).
    pub fn matches_key(&self, candidate: &[u8]) -> bool {
        let current = self.kept_key();
        if current.len() != candidate.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in current.iter().zip(candidate.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// Decodes percent-encoded bytes (`%XX`) in a SQLite `file:` URI path.
    fn percent_decode(input: &str) -> String {
        let hex = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        };
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
            {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Extracts the filesystem database path from `path`, returning `None` for
    /// genuine in-memory SQLite targets (`""`, `":memory:"`, or `file:…` with a
    /// `mode=memory` query parameter).
    fn resolve_db_path(path: &str) -> Option<std::path::PathBuf> {
        if path.is_empty() || path == ":memory:" {
            return None;
        }
        if let Some(rest) = path.strip_prefix("file:") {
            let (uri_path, query) = match rest.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (rest, None),
            };
            if let Some(q) = query
                && q.split('&').any(|pair| pair == "mode=memory")
            {
                return None;
            }
            let stripped = uri_path
                .strip_prefix("//localhost/")
                .map(|p| format!("/{p}"))
                .or_else(|| uri_path.strip_prefix("///").map(|p| format!("/{p}")))
                .unwrap_or_else(|| uri_path.to_string());
            let decoded = Self::percent_decode(&stripped);
            if decoded.is_empty() || decoded == ":memory:" {
                return None;
            }
            return Some(std::path::PathBuf::from(decoded));
        }
        Some(std::path::PathBuf::from(path))
    }

    /// `<canonical-path>.lock` next to the resolved vault file (resolving symlinks
    /// on the file, or its parent directory for a new vault). On Unix it is removed on
    /// close while still locked, and `acquire_lock` checks after locking that the path
    /// still names the locked file (#2670). Windows leaves it on disk: a file there can
    /// be removed while open without that check being possible with std alone. After a
    /// crash it stays too; the kernel releases the lock and the next open reuses it.
    /// A build from before #2670 does not check the file after locking: if it opens the
    /// file just before this build removes it on close, both can end up holding a lock.
    /// That needs two versions starting and quitting on one vault within microseconds;
    /// accepted for the removal the issue asks for.
    fn lock_path(db_path: &std::path::Path) -> std::path::PathBuf {
        let resolved = std::fs::canonicalize(db_path).unwrap_or_else(|_| {
            let parent = db_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let canon_parent =
                std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            match db_path.file_name() {
                Some(name) => canon_parent.join(name),
                None => db_path.to_path_buf(),
            }
        });
        let mut name = resolved.into_os_string();
        name.push(".lock");
        std::path::PathBuf::from(name)
    }

    /// Acquires a non-blocking exclusive advisory lock on `<canonical-path>.lock`
    /// so two GiroCrab instances on the same machine cannot open the same vault
    /// file simultaneously.
    fn acquire_lock(path: &str) -> CoreResult<Option<VaultLock>> {
        let Some(db_path) = Self::resolve_db_path(path) else {
            return Ok(None);
        };
        let lp = Self::lock_path(&db_path);
        // A closing instance removes the file it locked (Unix): if that happened
        // between our open and our lock, we hold a lock on a removed file. Retry.
        for _ in 0..8 {
            if let Some(lock) = Self::try_lock_file(&lp)? {
                return Ok(Some(lock));
            }
        }
        Err(CoreError::Database {
            message: format!("{}: lock file keeps changing", lp.display()),
        })
    }

    /// One attempt of `acquire_lock`: `Ok(None)` when the locked file was removed
    /// (or replaced) by the instance that held it before.
    fn try_lock_file(lp: &std::path::Path) -> CoreResult<Option<VaultLock>> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(lp).map_err(|e| CoreError::Database {
            message: format!("{}: {e}", lp.display()),
        })?;
        match file.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let held = file.metadata().map_err(|e| CoreError::Database {
                        message: format!("{}: {e}", lp.display()),
                    })?;
                    let same = std::fs::metadata(lp)
                        .is_ok_and(|now| now.dev() == held.dev() && now.ino() == held.ino());
                    if !same {
                        return Ok(None);
                    }
                }
                #[cfg(unix)]
                {
                    static AT_EXIT: std::sync::Once = std::sync::Once::new();
                    AT_EXIT.call_once(|| crate::sys::at_exit(remove_held_lock_files));
                }
                HELD_LOCKS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_or_insert_with(std::collections::HashSet::new)
                    .insert(lp.to_path_buf());
                Ok(Some(VaultLock {
                    path: lp.to_path_buf(),
                    file: Some(file),
                }))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let same_process = HELD_LOCKS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|set| set.contains(lp));
                let message = if same_process {
                    crate::i18n::tr(
                        "Der Tresor wird gerade noch von einem laufenden Hintergrundvorgang verwendet. Bitte kurz warten und erneut versuchen.",
                    )
                } else {
                    crate::i18n::tr(
                        "Dieser Tresor ist bereits in einer anderen GiroCrab-Instanz geöffnet.",
                    )
                };
                Err(CoreError::Database {
                    message: message.to_string(),
                })
            }
            Err(std::fs::TryLockError::Error(e)) => Err(CoreError::Database {
                message: format!("{}: {e}", lp.display()),
            }),
        }
    }
}

#[uniffi::export]
impl Vault {
    /// Opens (or creates) the encrypted vault at `path` with the raw 32-byte
    /// master key. The key bytes are wiped from memory after use.
    #[uniffi::constructor]
    pub fn open(path: String, key: Vec<u8>) -> Result<Arc<Self>, CoreError> {
        let key = Zeroizing::new(key);
        let lock = Self::acquire_lock(&path)?;
        // Default (SQLCipher 4 settings) first; if the key check fails, retry with
        // explicit compatibility modes for vaults written by older SQLCipher builds.
        // SQLCipher wants cipher_compatibility after the key, so it is set second.
        let mut tried: Vec<&str> = Vec::new();
        let mut opened: Option<Connection> = None;
        let mut first_err: Option<CoreError> = None;
        for compat in [None, Some(4u8), Some(3u8)] {
            let mut conn = Connection::open(&path)?;
            Self::apply_key(&conn, &key)?;
            if let Some(c) = compat {
                let _ = conn.query_row(&format!("PRAGMA cipher_compatibility = {c};"), [], |_| {
                    Ok(())
                });
            }
            let mark_backup = Self::pre_fints_reg_backup(&conn, &path, &key);
            match Self::migrate(&mut conn) {
                Ok(()) => {
                    if mark_backup {
                        let _ =
                            Self::set_setting_inner(&conn, backup::PRE_FINTS_REG_BACKUP_KEY, "1");
                    }
                    if compat.is_some() {
                        tried.push("ok");
                        eprintln!("vault: opened with cipher_compatibility={compat:?}");
                    }
                    opened = Some(conn);
                    break;
                }
                Err(e) if matches!(e, CoreError::WrongKey) => {
                    tried.push(match compat {
                        None => "default",
                        Some(4) => "compat4",
                        _ => "compat3",
                    });
                    first_err.get_or_insert(e);
                }
                // Any other error is real (not a key/format mismatch): report as is.
                Err(e) => return Err(e),
            }
        }
        let Some(conn) = opened else {
            if Self::is_plaintext_sqlite(&path) {
                return Err(CoreError::InvalidInput {
                    message: "Die Tresordatei ist unverschlüsselt (Klartext-SQLite) und passt nicht zum Schlüssel. Sie wurde nicht verändert.".into(),
                });
            }
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let wal = std::fs::metadata(format!("{path}-wal"))
                .map(|m| m.len())
                .unwrap_or(0);
            let name = std::path::Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            crate::depot_debug::log(&format!(
                "vault open failed: HMAC check on page 1 failed for all modes tried: {} (file={name} size={size} wal_size={wal} key_len={})",
                tried.join(", "),
                key.len()
            ));
            return Err(first_err.unwrap_or(CoreError::WrongKey));
        };
        // Keep the list index hot between scans. Negative cache_size is in KiB,
        // allocated on demand, per live vault (also on mobile).
        conn.pragma_update(Some("main"), "cache_size", -16_384)?;
        Self::repair(&conn);
        // Fetch and import loops cycle through about a dozen cached statements
        // per booking; an LRU smaller than the cycle would evict every one.
        conn.set_prepared_statement_cache_capacity(64);
        let refund_offsets = crate::refunds::OffsetSlot::default();
        refund_offsets.register(&conn)?;
        let vault = Arc::new(Vault {
            conn: Mutex::new(conn),
            pending_account_fetches: Mutex::new(std::collections::HashMap::new()),
            equateplus_doc_claims: Mutex::new(std::collections::HashMap::new()),
            path,
            list_cache: bookings::ListCache::default(),
            key: Mutex::new(key),
            suggestions: Default::default(),
            recipients: Default::default(),
            refunds: Default::default(),
            refund_offsets,
            merchant_rules: Mutex::new(crate::merchants::MerchantRules::builtin().clone()),
            data_generation: AtomicU64::new(0),
            _open: OpenVault::new(),
            _lock: lock,
        });
        #[cfg(unix)]
        {
            // after the first connection: SQLCipher has registered its exit handler by now
            static AT_EXIT: std::sync::Once = std::sync::Once::new();
            AT_EXIT.call_once(|| crate::sys::at_exit(quiesce_vaults_at_exit));
            let mut live = LIVE_VAULTS.lock().unwrap_or_else(PoisonError::into_inner);
            live.retain(|v| v.strong_count() > 0);
            live.push(Arc::downgrade(&vault));
        }
        Ok(vault)
    }

    /// Changes the master key (SQLCipher `PRAGMA rekey`).
    pub fn rekey(&self, new_key: Vec<u8>) -> Result<(), CoreError> {
        let key = Zeroizing::new(new_key);
        if key.len() < 16 {
            return Err(CoreError::InvalidInput {
                message: "master key must be at least 16 bytes".into(),
            });
        }
        let pragma = Zeroizing::new(format!("PRAGMA rekey = \"x'{}'\";", hex::encode(&*key)));
        self.db()?.execute_batch(&pragma)?;
        *self.kept_key() = key;
        Ok(())
    }

    /// Writes a consistent, encrypted copy of this vault to `dest_path`
    /// (replacing it), for the sync folder. Runs under the connection lock,
    /// so concurrent writes never end up half in the copy.
    pub fn write_snapshot(&self, dest_path: String) -> Result<(), CoreError> {
        let raw_key = Zeroizing::new(format!("x'{}'", hex::encode(&**self.kept_key())));
        self.export_to(&dest_path, &raw_key)
    }

    /// Number of rows changed through this vault since it was opened; the
    /// app compares it to notice local changes worth syncing.
    pub fn change_count(&self) -> u64 {
        self.db().map(|c| c.total_changes()).unwrap_or(0)
    }
    /// Flushes the WAL into the main vault file (`wal_checkpoint(TRUNCATE)`),
    /// so copying the file (e.g. to iCloud) never misses committed frames.
    pub fn checkpoint(&self) -> Result<(), CoreError> {
        let conn = self.db()?;
        // Result row: (busy, WAL frames, frames checkpointed). busy = 1 means a
        // reader blocked the checkpoint: the WAL is not flushed, so do not
        // report success to a caller about to copy the main file.
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(CoreError::Database {
                message: "wal_checkpoint: database busy, WAL not flushed".into(),
            });
        }
        Ok(())
    }

    pub fn file_path(&self) -> String {
        self.path.clone()
    }

    pub fn is_empty(&self) -> Result<bool, CoreError> {
        let db = self.db()?;
        let n: i64 = db.query_row(
            "SELECT (SELECT count(*) FROM accounts WHERE deleted_ms IS NULL)
                  + (SELECT count(*) FROM categories WHERE deleted_ms IS NULL)",
            [],
            |r| r.get(0),
        )?;
        Ok(n == 0)
    }
}

#[cfg(test)]
mod upgrade_tests {
    use super::*;
    use crate::models::BookingFilter;

    /// A vault written before #35/#37/#57 (no bank codes, salary flag,
    /// recurring table or mirror column) opens, migrates and keeps its data.
    #[test]
    fn pre_feature_vault_is_migrated_in_place() {
        let dir = std::env::temp_dir().join(format!("gc-upgrade-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.db").to_string_lossy().to_string();
        {
            let v = Vault::open(path.clone(), vec![2u8; 32]).unwrap();
            let c = v.db().unwrap();
            c.execute("INSERT INTO account_groups(name) VALUES ('G')", [])
                .unwrap();
            c.execute(
                "INSERT INTO accounts(group_id, external_ref, name) VALUES ((SELECT id FROM account_groups), 'A', 'Giro')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES ((SELECT id FROM accounts), 'x', date('now','-3 days'), 250000, 'ACME', 'Gehalt')",
                [],
            )
            .unwrap();
            c.execute_batch(
                "DROP INDEX tx_salary_marked; -- (an old vault has neither the index nor its column)
                 ALTER TABLE transactions DROP COLUMN purpose_code;
                 ALTER TABLE transactions DROP COLUMN gvc;
                 ALTER TABLE transactions DROP COLUMN salary_flag;
                 ALTER TABLE booking_documents DROP COLUMN exported_at;
                 DROP TABLE recurring_series; DROP TABLE sync_log;
                 PRAGMA user_version = 8; -- written by a probe-based build (before #206)",
            )
            .unwrap();
        }
        let v = Vault::open(path, vec![2u8; 32]).unwrap();
        let cols: Vec<String> = {
            let c = v.db().unwrap();
            let mut st = c
                .prepare("SELECT name FROM pragma_table_info('transactions')")
                .unwrap();

            st.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        for col in ["purpose_code", "gvc", "salary_flag"] {
            assert!(cols.iter().any(|c| c == col), "{col} missing");
        }
        let page = v.list_transactions(BookingFilter::default()).unwrap();
        assert_eq!(page.transactions.len(), 1);
        assert!(page.transactions[0].is_salary);
        assert!(v.salary_cycle(vec![]).unwrap().is_some());
        assert!(v.list_recurring(vec![]).unwrap().is_empty());
        v.set_booking_salary_flag(page.transactions[0].id, Some(false))
            .unwrap();
        v.reset_document_mirror().unwrap();
        drop(v);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;
    use crate::test_support::query_plan;

    /// The queries every reload runs use their indexes (shapes as in
    /// `list_transactions`, `list_accounts` and `marked_salary_ibans`).
    #[test]
    fn reload_queries_use_their_indexes() {
        let path_dir = crate::test_support::TempDir::new("gc-index");
        let path = path_dir.join("v.db");
        let v = Vault::open(path.to_string_lossy().into(), vec![4u8; 32]).unwrap();
        let db = v.db().unwrap();
        // booking list: in index order, no sorting afterwards
        let p = query_plan(
            &db,
            "SELECT t.id, t.booking_date, t.account_id, t.amount_cents, t.currency
             FROM transactions t JOIN accounts a ON a.id = t.account_id
             LEFT JOIN categories cat ON cat.id = t.category_id AND cat.deleted_ms IS NULL
             WHERE t.deleted_ms IS NULL AND a.deleted_ms IS NULL
             ORDER BY t.booking_date DESC, t.id DESC",
            [],
        );
        assert!(
            p.contains("COVERING INDEX tx_date_id") && !p.contains("TEMP B-TREE"),
            "{p}"
        );
        // sidebar counters: from the index, without reading the bookings
        for (cond, index) in [
            ("1", "COVERING INDEX tx_account_checked (account_id=?)"),
            (
                "t.category_id IS NULL",
                "COVERING INDEX tx_account_category",
            ),
            ("t.checked = 0", "COVERING INDEX tx_account_checked"),
        ] {
            let p = query_plan(
                &db,
                &format!(
                    "SELECT count(*) FROM transactions t
                     WHERE t.account_id = 1 AND {cond} AND t.deleted_ms IS NULL"
                ),
                [],
            );
            assert!(p.contains(index), "{p}");
        }
        // `count_transactions` over a period: from `tx_date_id` alone, but for one
        // account still by account first, not through every account's bookings
        let period = "SELECT count(*) FROM transactions t JOIN accounts a ON a.id = t.account_id
             LEFT JOIN categories cat ON cat.id = t.category_id AND cat.deleted_ms IS NULL
             WHERE t.deleted_ms IS NULL AND a.deleted_ms IS NULL
               AND t.booking_date >= ?1 AND t.booking_date <= ?2";
        let p = query_plan(&db, period, ["2026-01-01", "2026-12-31"]);
        assert!(p.contains("COVERING INDEX tx_date_id"), "{p}");
        let p = query_plan(
            &db,
            &format!("{period} AND t.account_id IN (?3)"),
            params!["2026-01-01", "2026-12-31", 1],
        );
        assert!(p.contains("tx_account_date (account_id=?"), "{p}");
        let p = query_plan(
            &db,
            "SELECT DISTINCT counterparty_iban FROM transactions
             WHERE salary_flag = 1 AND counterparty_iban != '' AND amount_cents > 0",
            [],
        );
        assert!(p.contains("tx_salary_marked"), "{p}");
        // the superseded index is gone, also in vaults that had it
        let old: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'tx_date'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, 0);
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod poison_tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    /// A panic inside an open transaction with a database attached neither
    /// locks the vault for good nor leaves the transaction or the attachment
    /// behind.
    #[test]
    fn panic_under_the_lock_rolls_back_and_recovers() {
        let dir = crate::test_support::TempDir::new("gc-poison");
        let v = Vault::open(dir.join("v.db").to_string_lossy().into(), vec![5u8; 32]).unwrap();
        let res = catch_unwind(AssertUnwindSafe(|| {
            let db = v.db().unwrap();
            db.execute_batch(
                "ATTACH DATABASE ':memory:' AS other KEY '';
                 BEGIN; INSERT INTO account_groups(name) VALUES ('G');",
            )
            .unwrap();
            panic!("panic inside a transaction");
        }));
        assert!(res.is_err());
        assert!(v.conn.is_poisoned());

        let db = v.db().unwrap();
        assert!(db.is_autocommit());
        let groups: i64 = db
            .query_row("SELECT count(*) FROM account_groups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(groups, 0);
        db.execute_batch("ATTACH DATABASE ':memory:' AS other KEY ''")
            .unwrap();
        drop(db);
        assert!(!v.conn.is_poisoned());
    }

    #[test]
    fn panic_under_the_key_lock_keeps_the_key() {
        let dir = crate::test_support::TempDir::new("gc-poison-key");
        let v = Vault::open(dir.join("v.db").to_string_lossy().into(), vec![6u8; 32]).unwrap();
        let res = catch_unwind(AssertUnwindSafe(|| {
            let _key = v.kept_key();
            panic!("panic while holding the key");
        }));
        assert!(res.is_err());
        assert_eq!(**v.kept_key(), [6u8; 32]);
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    /// CodeRabbit (#1852): a commit through a second handle on the same file makes every
    /// cache of the first one stale.
    #[test]
    fn data_stamp_moves_on_commits_of_another_connection() {
        let dir = crate::test_support::TempDir::new("gc-stamp");
        let path: String = dir.join("v.db").to_string_lossy().into();
        let key = vec![5u8; 32];
        let a = Vault::open(path.clone(), key.clone()).unwrap();
        let b = Connection::open(&path).unwrap();
        Vault::apply_key(&b, &key).unwrap();
        let stamp = |v: &Vault| {
            let db = v.db().unwrap();
            v.data_stamp(&db)
        };
        let before = stamp(&a);
        assert_eq!(before, stamp(&a));
        b.execute("INSERT INTO account_groups(name) VALUES ('G')", [])
            .unwrap();
        assert_ne!(before, stamp(&a));
    }

    /// #2710: the Linux app compares `thread_write_count` around its own calls on the GUI
    /// thread. It moves with a write on this thread, not with a read, and never with a write
    /// another thread makes (a sync in the background) on the same vault.
    #[test]
    fn thread_write_count_counts_this_threads_writes_only() {
        let dir = crate::test_support::TempDir::new("gc-thread-writes");
        let v = Vault::open(dir.join("v.db").to_string_lossy().into(), vec![5u8; 32]).unwrap();
        let before = thread_write_count();
        let other = Arc::clone(&v);
        std::thread::spawn(move || {
            other
                .db()
                .unwrap()
                .execute("INSERT INTO account_groups(name) VALUES ('B')", [])
                .unwrap();
        })
        .join()
        .unwrap();
        v.list_accounts().unwrap();
        assert_eq!(
            thread_write_count(),
            before,
            "a read and another thread's write"
        );
        v.db()
            .unwrap()
            .execute("INSERT INTO account_groups(name) VALUES ('A')", [])
            .unwrap();
        assert_eq!(thread_write_count(), before + 1);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use crate::i18n::{Lang, with_language};

    #[test]
    fn second_open_is_refused_while_vault_is_open_and_allowed_after_drop() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock");
        let path: String = dir.join("own.girocrab").to_string_lossy().into();
        let key = vec![7u8; 32];

        let first = Vault::open(path.clone(), key.clone()).unwrap();
        let err = match Vault::open(path.clone(), key.clone()) {
            Ok(_) => panic!("second open must fail while locked"),
            Err(e) => e,
        };
        assert!(
            matches!(err, CoreError::Database { ref message } if message.contains("Hintergrundvorgang")),
            "unexpected same-process error: {err:?}"
        );

        let err_en = with_language(Lang::En, || Vault::open(path.clone(), key.clone()).err());
        assert!(
            matches!(err_en, Some(CoreError::Database { ref message }) if message.contains("background task")),
            "unexpected English same-process error: {err_en:?}"
        );

        drop(first);
        assert!(Vault::open(path, key).is_ok());
    }

    /// At exit the handler waits for a call still running on another thread (SQLCipher frees its
    /// memory right after) and lets no new one start.
    #[cfg(unix)]
    #[test]
    fn the_exit_handler_waits_for_a_running_call_and_lets_none_start() {
        let dir = crate::test_support::TempDir::new("gc-vault-exit");
        let path: String = dir.join("own.girocrab").to_string_lossy().into();
        let vault = Vault::open(path.clone(), vec![7u8; 32]).unwrap();
        use std::sync::mpsc::{RecvTimeoutError, channel};
        let (started, running) = channel();
        let (release, released) = channel::<()>();
        // a call on another thread holds the connection until the test lets it go
        let busy = {
            let vault = vault.clone();
            std::thread::spawn(move || {
                let db = vault.db().unwrap();
                started.send(()).unwrap();
                released.recv().unwrap();
                db.query_row("SELECT count(*) FROM accounts", [], |r| r.get::<_, i64>(0))
                    .unwrap()
            })
        };
        running.recv().unwrap();
        let (finished, done) = channel();
        let handler = {
            let path = path.clone();
            std::thread::spawn(move || {
                quiesce_vaults_where(|v| v.path == path, Duration::from_secs(30));
                finished.send(()).unwrap();
            })
        };
        assert_eq!(
            done.recv_timeout(Duration::from_millis(200)),
            Err(RecvTimeoutError::Timeout),
            "the handler waits while the call holds the connection"
        );
        release.send(()).unwrap();
        assert_eq!(busy.join().unwrap(), 0, "the running call finishes");
        done.recv_timeout(Duration::from_secs(10))
            .expect("the handler returns once the call is done");
        handler.join().unwrap();
        assert!(
            vault.conn.try_lock().is_err(),
            "no call starts after the handler"
        );
    }

    /// #2670: the lock file exists only while the vault is open (Unix; Windows keeps it).
    #[cfg(unix)]
    #[test]
    fn lock_file_is_removed_on_close_and_recreated_on_open() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-rm");
        let path: String = dir.join("own.girocrab").to_string_lossy().into();
        let lock_file = dir.join("own.girocrab.lock");
        let key = vec![7u8; 32];

        let first = Vault::open(path.clone(), key.clone()).unwrap();
        assert!(lock_file.exists(), "lock file must exist while open");
        drop(first);
        assert!(!lock_file.exists(), "lock file must be gone after close");

        let second = Vault::open(path.clone(), key.clone()).unwrap();
        assert!(lock_file.exists());
        assert!(
            Vault::open(path, key).is_err(),
            "the recreated lock file must still refuse a second open"
        );
        drop(second);
        assert!(!lock_file.exists());
    }

    #[test]
    fn external_lock_reports_another_instance() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-ext");
        let db_path = dir.join("own.girocrab");
        let lock_file_path = dir.join("own.girocrab.lock");
        let external = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_file_path)
            .unwrap();
        external.try_lock().unwrap();

        let path: String = db_path.to_string_lossy().into();
        let err = Vault::open(path.clone(), vec![7u8; 32]).err();
        assert!(
            matches!(err, Some(CoreError::Database { ref message }) if message.contains("anderen GiroCrab-Instanz")),
            "unexpected external error: {err:?}"
        );

        let err_en = with_language(Lang::En, || Vault::open(path.clone(), vec![7u8; 32]).err());
        assert!(
            matches!(err_en, Some(CoreError::Database { ref message }) if message.contains("another GiroCrab instance")),
            "unexpected English external error: {err_en:?}"
        );

        drop(external);
        assert!(Vault::open(path, vec![7u8; 32]).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_alias_shares_lock_with_target() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-sym");
        let target = dir.join("own.girocrab");
        let alias = dir.join("alias.girocrab");
        let key = vec![7u8; 32];

        let first = Vault::open(target.to_string_lossy().into(), key.clone()).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert!(
            Vault::open(alias.to_string_lossy().into(), key.clone()).is_err(),
            "symlink to an open vault must be refused"
        );
        drop(first);
        assert!(Vault::open(alias.to_string_lossy().into(), key).is_ok());
    }

    #[test]
    fn sqlite_file_uri_locks_decoded_path_and_checks_exact_memory_mode() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-uri");
        let db = dir.join("own.girocrab");
        let key = vec![7u8; 32];

        // A file: URI with an unrelated query param containing "mode=memory" is still file-backed.
        let fake_mem = format!("file:{}?note=mode=memory", db.display());
        let first = Vault::open(fake_mem, key.clone()).unwrap();
        assert!(
            Vault::open(db.to_string_lossy().into(), key.clone()).is_err(),
            "plain open must conflict with decoded file: URI lock"
        );
        drop(first);

        // Genuine mode=memory URI stays exempt from sidecar locking.
        let mem = format!(
            "file:gc_mem_{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let a = Vault::open(mem.clone(), key.clone()).unwrap();
        let b = Vault::open(mem, key).unwrap();
        drop((a, b));
    }

    #[test]
    fn failed_open_releases_lock() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-fail");
        let path: String = dir.join("own.girocrab").to_string_lossy().into();
        let good = vec![7u8; 32];
        let bad = vec![9u8; 32];

        drop(Vault::open(path.clone(), good.clone()).unwrap());
        assert!(matches!(
            Vault::open(path.clone(), bad),
            Err(CoreError::WrongKey)
        ));
        assert!(Vault::open(path, good).is_ok());
    }

    #[test]
    fn distinct_vaults_do_not_block_each_other() {
        let dir = crate::test_support::TempDir::new("gc-vault-lock-two");
        let a = Vault::open(
            dir.join("a.girocrab").to_string_lossy().into(),
            vec![7u8; 32],
        );
        let b = Vault::open(
            dir.join("b.girocrab").to_string_lossy().into(),
            vec![7u8; 32],
        );
        assert!(a.is_ok());
        assert!(b.is_ok());
    }
}
