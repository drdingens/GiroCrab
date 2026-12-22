//! Planned payments (#240): everything that is already ordered at the bank
//! but not booked yet. Today that are scheduled transfers (HKCSE); standing
//! orders, direct-debit collections and batch transfers add their own sources
//! to [`Vault::list_planned_payments`]. Only real orders appear here, never
//! guesses from the booking history (`recurring.rs`).

use rusqlite::{Connection, params};

use crate::connectors::TransferJob;
use crate::dates::today_iso as today;
use crate::error::{CoreError, CoreResult};
use crate::schema::{has_column, has_table};
use crate::vault::Vault;

/// Step 17: scheduled transfers sent to the bank. `end_to_end_id` is the merge
/// key. Rows stay until the execution date has passed or a fetched booking
/// settles them ([`drop_booked`], #1881; marked in `settled_ms` since step 43, #1900). Idempotent like the steps before.
pub(crate) fn planned_transfers(conn: &Connection) -> CoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS planned_transfers (
            id              INTEGER PRIMARY KEY,
            account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            end_to_end_id   TEXT    NOT NULL UNIQUE,
            execution_date  TEXT    NOT NULL,          -- YYYY-MM-DD
            recipient_name  TEXT    NOT NULL DEFAULT '',
            recipient_iban  TEXT    NOT NULL DEFAULT '',
            amount_cents    INTEGER NOT NULL,          -- positive = outgoing
            purpose         TEXT    NOT NULL DEFAULT '',
            created_ms      INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS planned_transfers_date
            ON planned_transfers(execution_date);",
    )?;
    Ok(())
}

/// Step 21 (#143): `kind` tells scheduled transfers (`transfer`, outgoing)
/// from submitted direct debit collections (`debit`, incoming); amounts stay
/// positive. Idempotent.
pub(crate) fn planned_kind(conn: &Connection) -> CoreResult<()> {
    if !has_column(conn, "main", "planned_transfers", "kind")? {
        conn.execute_batch(
            "ALTER TABLE planned_transfers ADD COLUMN kind TEXT NOT NULL DEFAULT 'transfer';",
        )?;
    }
    Ok(())
}

/// Step 43 (#1900): `settled_ms` marks a scheduled order the bank's booking has
/// settled (NULL = still open), so a vault merge cannot bring it back. The date
/// index already covers it for the `settled_ms IS NULL` filter that lists and
/// counts get in part 2; no query reads it yet. Idempotent.
pub(crate) fn planned_settled(conn: &Connection) -> CoreResult<()> {
    if !has_column(conn, "main", "planned_transfers", "settled_ms")? {
        conn.execute_batch("ALTER TABLE planned_transfers ADD COLUMN settled_ms INTEGER;")?;
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS planned_transfers_date;
         CREATE INDEX IF NOT EXISTS planned_transfers_date_settled
            ON planned_transfers(execution_date, settled_ms);",
    )?;
    Ok(())
}

/// Step 74: what the bank reports for a scheduled transfer (HKCSB): its order id and whether it
/// may be changed or deleted. Rows recorded by this app at submission start without them and
/// get them from the next fetch ([`reconcile_scheduled`]). Idempotent.
pub(crate) fn planned_bank_order(conn: &Connection) -> CoreResult<()> {
    for (column, definition) in [
        ("bank_order_id", "TEXT NOT NULL DEFAULT ''"),
        ("can_change", "INTEGER NOT NULL DEFAULT 0"),
        ("can_delete", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !has_column(conn, "main", "planned_transfers", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE planned_transfers ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

/// What kind of order a planned payment comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PlannedKind {
    /// Scheduled transfer (Terminüberweisung, HKCSE).
    ScheduledTransfer,
    /// Standing order (Dauerauftrag, #239), read from the bank.
    StandingOrder,
    /// Direct debit collection handed to the bank (#143), incoming.
    DirectDebit,
}

/// One future payment with an order at the bank.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlannedPayment {
    /// Stable across reloads, e.g. `transfer-12`.
    pub id: String,
    pub kind: PlannedKind,
    pub account_id: i64,
    pub account_name: String,
    /// Execution date `YYYY-MM-DD`.
    pub date: String,
    pub counterparty: String,
    pub counterparty_iban: String,
    /// Negative = outgoing, like bookings.
    pub amount_cents: i64,
    pub purpose: String,
    /// Standing orders: `M` (months) or `W` (weeks), else "".
    pub rhythm_unit: String,
    /// Standing orders: every n-th month/week, else 0.
    pub rhythm_interval: u32,
}

/// Sums of the planned payments in a period (SQL aggregate, no row loading).
#[derive(Debug, Clone, Default, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PlannedTotals {
    pub count: u32,
    /// Sum of the outgoing payments (negative or 0).
    pub outgoing_cents: i64,
    /// Sum of the incoming payments (positive or 0).
    pub incoming_cents: i64,
}

/// Rows whose date is long past never show again (the list starts at today);
/// dropped on every insert so the table cannot grow without bound.
fn prune_old(db: &Connection) -> CoreResult<()> {
    db.execute(
        "DELETE FROM planned_transfers WHERE execution_date < date('now', '-400 days')",
        [],
    )?;
    Ok(())
}

impl Vault {
    /// Remembers a scheduled transfer the bank accepted.
    pub(crate) fn record_planned_transfer(
        &self,
        account_id: i64,
        job: &TransferJob,
    ) -> CoreResult<()> {
        let Some(date) = job.execution_date.as_deref() else {
            return Ok(());
        };
        let db = self.db()?;
        prune_old(&db)?;
        db.execute(
            "INSERT OR IGNORE INTO planned_transfers(account_id, end_to_end_id, execution_date,
                    recipient_name, recipient_iban, amount_cents, purpose, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                account_id,
                job.end_to_end_id,
                date,
                job.recipient_name,
                job.recipient_iban,
                job.amount_cents,
                job.purpose,
                crate::dates::now_ms()
            ],
        )?;
        Ok(())
    }
}

impl Vault {
    /// Remembers a collection the bank accepted (incoming on `date`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_planned_debit(
        db: &Connection,
        account_id: i64,
        end_to_end_id: &str,
        date: &str,
        debtor_name: &str,
        debtor_iban: &str,
        amount_cents: i64,
        purpose: &str,
    ) -> CoreResult<()> {
        prune_old(db)?;
        db.execute(
            "INSERT OR IGNORE INTO planned_transfers(account_id, end_to_end_id, execution_date,
                    recipient_name, recipient_iban, amount_cents, purpose, created_ms, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'debit')",
            params![
                account_id,
                end_to_end_id,
                date,
                debtor_name,
                debtor_iban,
                amount_cents,
                purpose,
                crate::dates::now_ms()
            ],
        )?;
        Ok(())
    }
}

/// Matches the scheduled transfers the bank reported for `account_id` (a complete HKCSB fetch)
/// with the stored ones, so that orders placed elsewhere (another device, the bank's own app)
/// show up here too and later changes there are followed:
/// 1. a stored row with the same bank order id, else
/// 2. one with the same EndToEndId (the bank echoes the one this app sent), else
/// 3. an order of this app the bank has not numbered yet: same date, IBAN and amount.
///
/// Anything unmatched is inserted. A row the bank numbered earlier but does not list any more
/// was deleted or executed: it is marked settled (like a booked one, so a vault merge cannot
/// bring it back). Rows without a bank order id are never removed here; the booking match does that.
/// Returns the stored rows of the orders in the list: the bank confirmed them as open.
pub(crate) fn reconcile_scheduled(
    conn: &Connection,
    account_id: i64,
    orders: &[&crate::connectors::RemoteScheduledTransfer],
) -> CoreResult<Vec<i64>> {
    match_scheduled(conn, account_id, orders, true)
}

/// Like [`reconcile_scheduled`] for a list the bank did not deliver completely (#3660): the orders
/// read are added or updated, none is settled for missing from it.
pub(crate) fn update_scheduled(
    conn: &Connection,
    account_id: i64,
    orders: &[&crate::connectors::RemoteScheduledTransfer],
) -> CoreResult<Vec<i64>> {
    match_scheduled(conn, account_id, orders, false)
}

fn match_scheduled(
    conn: &Connection,
    account_id: i64,
    orders: &[&crate::connectors::RemoteScheduledTransfer],
    complete: bool,
) -> CoreResult<Vec<i64>> {
    prune_old(conn)?;
    let mut claimed: Vec<i64> = Vec::new();
    for o in orders {
        let by_id = |sql: &str, key: &str| -> CoreResult<Option<i64>> {
            if key.is_empty() {
                return Ok(None);
            }
            let mut q = conn.prepare(sql)?;
            let ids = q
                .query_map(params![account_id, key], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ids.into_iter().find(|id| !claimed.contains(id)))
        };
        let mut row = by_id(
            "SELECT id FROM planned_transfers
             WHERE account_id = ?1 AND kind = 'transfer' AND bank_order_id = ?2 ORDER BY id",
            &o.order_id,
        )?;
        if row.is_none() {
            row = by_id(
                "SELECT id FROM planned_transfers
                 WHERE account_id = ?1 AND kind = 'transfer' AND end_to_end_id = ?2 ORDER BY id",
                &o.end_to_end_id,
            )?;
        }
        if row.is_none() {
            let mut q = conn.prepare(
                "SELECT id FROM planned_transfers
                 WHERE account_id = ?1 AND kind = 'transfer' AND bank_order_id = ''
                   AND settled_ms IS NULL AND execution_date = ?2 AND recipient_iban = ?3
                   AND amount_cents = ?4 ORDER BY id",
            )?;
            let ids = q
                .query_map(
                    params![
                        account_id,
                        o.execution_date,
                        o.recipient_iban,
                        o.amount_cents
                    ],
                    |r| r.get::<_, i64>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            row = ids.into_iter().find(|id| !claimed.contains(id));
        }
        match row {
            Some(id) => {
                // a row the booking match settled stays settled
                conn.execute(
                    "UPDATE planned_transfers SET bank_order_id = ?2, execution_date = ?3,
                            recipient_name = ?4, recipient_iban = ?5, amount_cents = ?6,
                            purpose = ?7, can_change = ?8, can_delete = ?9
                     WHERE id = ?1 AND settled_ms IS NULL",
                    params![
                        id,
                        o.order_id,
                        o.execution_date,
                        o.recipient_name,
                        o.recipient_iban,
                        o.amount_cents,
                        o.purpose,
                        o.can_change,
                        o.can_delete
                    ],
                )?;
                claimed.push(id);
            }
            None => {
                let e2e = if !o.end_to_end_id.is_empty() {
                    o.end_to_end_id.clone()
                } else if !o.order_id.is_empty() {
                    format!("bank-{}", o.order_id)
                } else {
                    format!(
                        "bank-{}-{}-{}",
                        o.execution_date, o.recipient_iban, o.amount_cents
                    )
                };
                let added = conn.execute(
                    "INSERT OR IGNORE INTO planned_transfers(account_id, end_to_end_id,
                            execution_date, recipient_name, recipient_iban, amount_cents, purpose,
                            created_ms, kind, bank_order_id, can_change, can_delete)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'transfer', ?9, ?10, ?11)",
                    params![
                        account_id,
                        e2e,
                        o.execution_date,
                        o.recipient_name,
                        o.recipient_iban,
                        o.amount_cents,
                        o.purpose,
                        crate::dates::now_ms(),
                        o.order_id,
                        o.can_change,
                        o.can_delete
                    ],
                )?;
                if added > 0 {
                    claimed.push(conn.last_insert_rowid());
                }
            }
        }
    }
    if !complete {
        return Ok(claimed);
    }
    let mut q = conn.prepare(
        "SELECT id FROM planned_transfers
         WHERE account_id = ?1 AND kind = 'transfer' AND settled_ms IS NULL AND bank_order_id <> ''",
    )?;
    let numbered = q
        .query_map([account_id], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in numbered.into_iter().filter(|id| !claimed.contains(id)) {
        conn.execute(
            "UPDATE planned_transfers SET settled_ms = ?2 WHERE id = ?1",
            params![id, crate::dates::now_ms()],
        )?;
    }
    Ok(claimed)
}

fn check_date(label: &str, d: &str) -> CoreResult<()> {
    jiff::civil::Date::strptime("%Y-%m-%d", d)
        .map(|_| ())
        .map_err(|_| CoreError::invalid(format!("{label}: {d}")))
}

#[uniffi::export]
impl Vault {
    /// Planned payments with execution date in `[from, to]` (`YYYY-MM-DD`,
    /// `None` = from today / open end), oldest first. `account_ids` empty = all.
    pub fn list_planned_payments(
        &self,
        from: Option<String>,
        to: Option<String>,
        account_ids: Vec<i64>,
    ) -> Result<Vec<PlannedPayment>, CoreError> {
        let from = from.unwrap_or_else(today);
        check_date("from", &from)?;
        if let Some(t) = &to {
            check_date("to", t)?;
        }
        let db = self.db()?;
        let mut q = db.prepare(
            "SELECT p.id, p.account_id, a.name, p.execution_date, p.recipient_name,
                    p.recipient_iban, p.amount_cents, p.purpose, p.kind
             FROM planned_transfers p JOIN accounts a ON a.id = p.account_id
             WHERE a.deleted_ms IS NULL AND p.settled_ms IS NULL AND p.execution_date >= ?1
               AND (?2 IS NULL OR p.execution_date <= ?2)
             ORDER BY p.execution_date, p.id",
        )?;
        let rows = q.query_map(params![from, to], |r| {
            let debit = r.get::<_, String>(8)? == "debit";
            Ok(PlannedPayment {
                id: format!("transfer-{}", r.get::<_, i64>(0)?),
                kind: if debit {
                    PlannedKind::DirectDebit
                } else {
                    PlannedKind::ScheduledTransfer
                },
                account_id: r.get(1)?,
                account_name: r.get(2)?,
                date: r.get(3)?,
                counterparty: r.get(4)?,
                counterparty_iban: r.get(5)?,
                amount_cents: if debit {
                    r.get::<_, i64>(6)?
                } else {
                    -r.get::<_, i64>(6)?
                },
                purpose: r.get(7)?,
                rhythm_unit: String::new(),
                rhythm_interval: 0,
            })
        })?;
        let mut out = Vec::new();
        for p in rows {
            let p = p?;
            if account_ids.is_empty() || account_ids.contains(&p.account_id) {
                out.push(p);
            }
        }
        // Standing orders: the executions in the same period.
        let parse = |s: &str| jiff::civil::Date::strptime("%Y-%m-%d", s).ok();
        if let Some(f) = parse(&from) {
            let t = to.as_deref().and_then(parse);
            out.extend(crate::standing_orders::planned_executions(
                &db,
                f,
                t,
                &account_ids,
            )?);
        }
        out.sort_by(|a, b| (&a.date, &a.id).cmp(&(&b.date, &b.id)));
        Ok(out)
    }

    /// Number of scheduled transfers and direct debits from today on, over all accounts
    /// (sidebar badge): one `COUNT(*)`, no rows are loaded.
    pub fn count_planned_payments(&self) -> Result<u32, CoreError> {
        let db = self.db()?;
        let n: i64 = db.query_row(
            "SELECT count(*) FROM planned_transfers p JOIN accounts a ON a.id = p.account_id
             WHERE a.deleted_ms IS NULL AND p.settled_ms IS NULL AND p.execution_date >= ?1",
            [today()],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Count and sums of what [`Self::list_planned_payments`] would return, as one SQL
    /// aggregate (no rows are loaded or built).
    pub fn planned_payment_totals(
        &self,
        from: Option<String>,
        to: Option<String>,
        account_ids: Vec<i64>,
    ) -> Result<PlannedTotals, CoreError> {
        let from = from.unwrap_or_else(today);
        check_date("from", &from)?;
        if let Some(t) = &to {
            check_date("to", t)?;
        }
        // Integer ids only: safe to inline.
        let filter = if account_ids.is_empty() {
            String::new()
        } else {
            let ids: Vec<String> = account_ids.iter().map(i64::to_string).collect();
            format!(" AND p.account_id IN ({})", ids.join(","))
        };
        let sql = format!(
            "SELECT count(*),
                    coalesce(sum(CASE WHEN p.kind = 'debit' THEN 0 ELSE p.amount_cents END), 0),
                    coalesce(sum(CASE WHEN p.kind = 'debit' THEN p.amount_cents ELSE 0 END), 0)
             FROM planned_transfers p JOIN accounts a ON a.id = p.account_id
             WHERE a.deleted_ms IS NULL AND p.settled_ms IS NULL AND p.execution_date >= ?1
               AND (?2 IS NULL OR p.execution_date <= ?2){filter}"
        );
        let db = self.db()?;
        let (count, out, inc): (i64, i64, i64) = db.query_row(&sql, params![from, to], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        // Scheduled transfers are stored as positive amounts and listed as outgoing;
        // scheduled direct debits are incoming.
        let mut t = PlannedTotals {
            count: u32::try_from(count).unwrap_or(u32::MAX),
            outgoing_cents: out.saturating_neg(),
            incoming_cents: inc,
        };
        // Standing orders only exist as computed executions (few orders, no row load of
        // the transfers needed).
        let parse = |s: &str| jiff::civil::Date::strptime("%Y-%m-%d", s).ok();
        if let Some(f) = parse(&from) {
            let end = to.as_deref().and_then(parse);
            for p in crate::standing_orders::planned_executions(&db, f, end, &account_ids)? {
                t.count += 1;
                if p.amount_cents < 0 {
                    t.outgoing_cents = t.outgoing_cents.saturating_add(p.amount_cents);
                } else {
                    t.incoming_cents = t.incoming_cents.saturating_add(p.amount_cents);
                }
            }
        }
        Ok(t)
    }
}

/// Marks the planned payments of `account_id` the bank has booked by now as settled (#1881,
/// #1900; `settled_ms`, the row stays so a vault merge cannot bring the order back): the
/// same amount, booked on or after the day the order was placed. Only orders with an
/// execution date from today on are matched; among those the earliest execution date goes
/// first, so an order already past its date cannot take the booking of a listed one.
/// Three passes: a booking carrying the order's end-to-end id first, then one with the exact
/// IBAN, then one without an IBAN on either side. A booking with another end-to-end id than
/// an order with a recipient IBAN is another payment (same amount to the same payee) and never
/// settles it (batch sum rows have no IBAN and carry a local id the bank never sees); an id
/// missing on either side (or SEPA's `NOTPROVIDED`) leaves the IBAN match to decide.
/// A booking settles one order only: only the bookings this fetch inserted or adopted
/// (`fetched`, their ids) count, so a later fetch cannot use the same booking for a second
/// order. Pending/held rows are no bookings. Orders the bank executes early or on another
/// day (weekend, holiday) would otherwise stay until their date has passed.
/// An order the bank just listed as open (`confirmed`, #3660) is settled by its end-to-end id
/// only: another payment of the same amount to the same payee must not take it.
pub(crate) fn drop_booked(
    db: &Connection,
    account_id: i64,
    fetched: &std::collections::HashSet<i64>,
    confirmed: &std::collections::HashSet<i64>,
) -> CoreResult<()> {
    struct Order {
        id: i64,
        iban: String,
        signed: i64,
        since: String,
        e2e: String,
    }
    if fetched.is_empty() {
        return Ok(());
    }
    let mut q = db.prepare(
        "SELECT id, recipient_iban, amount_cents, kind,
                date(created_ms / 1000, 'unixepoch', 'localtime'),
                COALESCE(end_to_end_id, '')
         FROM planned_transfers
         WHERE account_id = ?1 AND settled_ms IS NULL AND execution_date >= ?2
         ORDER BY execution_date, id",
    )?;
    let orders: Vec<Order> = q
        .query_map(params![account_id, today()], |r| {
            let cents: i64 = r.get(2)?;
            let kind: String = r.get(3)?;
            Ok(Order {
                id: r.get(0)?,
                iban: r.get(1)?,
                signed: if kind == "debit" { cents } else { -cents },
                since: r.get(4)?,
                e2e: r.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    if orders.is_empty() {
        return Ok(());
    }
    let now_ms = crate::dates::now_ms();
    let norm = |s: &str| s.split_whitespace().collect::<String>().to_uppercase();
    // SEPA's placeholder for "no end-to-end id" counts as none
    let ref_id = |s: &str| {
        let s = s.trim();
        if s.eq_ignore_ascii_case("NOTPROVIDED") {
            String::new()
        } else {
            s.to_string()
        }
    };
    let mut used: std::collections::HashSet<i64> = Default::default();
    let mut find = db.prepare(
        "SELECT id, COALESCE(counterparty_iban, ''), COALESCE(end_to_end_id, '') FROM transactions
         WHERE account_id = ?1 AND deleted_ms IS NULL AND amount_cents = ?2
           AND booking_date >= ?3
           AND external_id NOT LIKE 'pending-%' AND external_id NOT LIKE 'advanzia-hold-%'
         ORDER BY booking_date, id",
    )?;
    // Pass 0: same end-to-end id; pass 1: exact IBAN, so an order without a better booking
    // cannot take the booking of another order; pass 2: no IBAN on either side.
    let mut open = orders;
    for pass in 0..3 {
        let mut left = Vec::new();
        for order in open {
            let cands: Vec<(i64, String, String)> = find
                .query_map(params![account_id, order.signed, order.since], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<Result<_, _>>()?;
            let mine = ref_id(&order.e2e);
            let hit = cands.iter().find(|(tid, tiban, te2e)| {
                if used.contains(tid) || !fetched.contains(tid) {
                    return false;
                }
                let theirs = ref_id(te2e);
                if !mine.is_empty() && !theirs.is_empty() && !order.iban.is_empty() {
                    // both carry an id and the order names a payee: the id alone decides
                    return pass == 0 && mine == theirs;
                }
                if confirmed.contains(&order.id) {
                    return false;
                }
                match pass {
                    0 => false,
                    1 => !order.iban.is_empty() && norm(&order.iban) == norm(tiban),
                    _ => {
                        order.iban.is_empty()
                            || tiban.is_empty()
                            || norm(&order.iban) == norm(tiban)
                    }
                }
            });
            if let Some((tid, _, _)) = hit {
                used.insert(*tid);
                db.execute(
                    "UPDATE planned_transfers SET settled_ms = ?2 WHERE id = ?1",
                    params![order.id, now_ms],
                )?;
            } else {
                left.push(order);
            }
        }
        open = left;
    }
    Ok(())
}

/// A row of the other vault's `planned_transfers`.
struct OtherOrder {
    account_id: i64,
    end_to_end_id: String,
    execution_date: String,
    recipient_name: String,
    recipient_iban: String,
    amount_cents: i64,
    purpose: String,
    created_ms: i64,
    kind: String,
    settled_ms: Option<i64>,
    bank_order_id: String,
    can_change: bool,
    can_delete: bool,
}

/// Vault merge: adds the other vault's scheduled transfers we do not have yet; account ids are
/// mapped. A row is the same order when it has the same `end_to_end_id` or, for an order the
/// bank numbered, the same account and `bank_order_id` (two devices fetched it, one of them
/// under the id the bank echoes, the other under `bank-<id>`).
/// Settled wins (#1900): an order either side has settled (booked, deleted, or no longer
/// listed by the bank) stays settled, so it does not come back from the other vault.
/// The bank's order id and what it allows (step 74) are taken over only where this vault has no
/// order id yet: a row never loses its number, and an unnumbered one gets it.
pub(crate) fn merge_attached(
    conn: &Connection,
    acc_map: &std::collections::HashMap<i64, i64>,
) -> CoreResult<()> {
    if !has_table(conn, "other", "planned_transfers")? {
        return Ok(());
    }
    // a column of the other vault, or the stand-in when it was written by an older schema
    let col = |name: &'static str, fallback: &'static str| -> CoreResult<&'static str> {
        Ok(if has_column(conn, "other", "planned_transfers", name)? {
            name
        } else {
            fallback
        })
    };
    let (kind_col, settled_col) = (col("kind", "'transfer'")?, col("settled_ms", "NULL")?);
    let (order_col, change_col, delete_col) = (
        col("bank_order_id", "''")?,
        col("can_change", "0")?,
        col("can_delete", "0")?,
    );
    let rows: Vec<OtherOrder> = {
        let mut q = conn.prepare(&format!(
            "SELECT account_id, end_to_end_id, execution_date, recipient_name, recipient_iban,
                    amount_cents, purpose, created_ms, {kind_col}, {settled_col},
                    {order_col}, {change_col}, {delete_col}
             FROM other.planned_transfers"
        ))?;
        let it = q.query_map([], |r| {
            Ok(OtherOrder {
                account_id: r.get(0)?,
                end_to_end_id: r.get(1)?,
                execution_date: r.get(2)?,
                recipient_name: r.get(3)?,
                recipient_iban: r.get(4)?,
                amount_cents: r.get(5)?,
                purpose: r.get(6)?,
                created_ms: r.get(7)?,
                kind: r.get(8)?,
                settled_ms: r.get(9)?,
                bank_order_id: r.get(10)?,
                can_change: r.get(11)?,
                can_delete: r.get(12)?,
            })
        })?;
        it.collect::<Result<_, _>>()?
    };
    for o in rows {
        let Some(&mine) = acc_map.get(&o.account_id) else {
            continue;
        };
        let mut local: Option<i64> = conn
            .query_row(
                "SELECT id FROM planned_transfers WHERE end_to_end_id = ?1",
                [&o.end_to_end_id],
                |r| r.get(0),
            )
            .ok();
        if local.is_none() && !o.bank_order_id.is_empty() {
            local = conn
                .query_row(
                    "SELECT id FROM planned_transfers
                     WHERE account_id = ?1 AND kind = 'transfer' AND bank_order_id = ?2
                     ORDER BY id",
                    params![mine, o.bank_order_id],
                    |r| r.get(0),
                )
                .ok();
        }
        match local {
            Some(id) => {
                // SQLite evaluates every SET expression against the row as it was
                conn.execute(
                    "UPDATE planned_transfers SET
                        settled_ms = coalesce(settled_ms, ?2),
                        can_change = CASE WHEN bank_order_id = '' AND ?3 <> '' THEN ?4
                                          ELSE can_change END,
                        can_delete = CASE WHEN bank_order_id = '' AND ?3 <> '' THEN ?5
                                          ELSE can_delete END,
                        bank_order_id = CASE WHEN bank_order_id = '' THEN ?3
                                             ELSE bank_order_id END
                     WHERE id = ?1",
                    params![
                        id,
                        o.settled_ms,
                        o.bank_order_id,
                        o.can_change,
                        o.can_delete
                    ],
                )?;
            }
            None => {
                conn.execute(
                    "INSERT INTO planned_transfers(account_id, end_to_end_id, execution_date,
                            recipient_name, recipient_iban, amount_cents, purpose, created_ms,
                            kind, settled_ms, bank_order_id, can_change, can_delete)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                    params![
                        mine,
                        o.end_to_end_id,
                        o.execution_date,
                        o.recipient_name,
                        o.recipient_iban,
                        o.amount_cents,
                        o.purpose,
                        o.created_ms,
                        o.kind,
                        o.settled_ms,
                        o.bank_order_id,
                        o.can_change,
                        o.can_delete
                    ],
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
