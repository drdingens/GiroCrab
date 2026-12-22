//! MoneyMoney twins: a fetch takes over an imported MoneyMoney account by
//! giving it the bank's `external_ref` (`adopt_account`). A device that did
//! not fetch still holds that account under its `moneymoney-db:` key, so the
//! merge used to add it as a second account with every MoneyMoney booking
//! again. The merge now lets such an account take over the bank's key, and
//! twins already in a vault are folded into the bank account.
//!
//! Two accounts are twins when one is a MoneyMoney account and the other a
//! bank account of the same bank login, their IBANs match (or, without IBAN,
//! kind and account number), and most of the MoneyMoney
//! account's bookings are in the bank account (same external id or import
//! fingerprint). Issue #94: MoneyMoney keeps closed accounts with the same
//! IBAN; `mm-` ids are content hashes, so a closed account shares the few
//! bookings MoneyMoney fetched again for its successor, but not most of its
//! own. Accounts without any booking (depots) are twins when name (ignoring
//! spaces and punctuation) and account number match too; a depot may also sit
//! on another login of the same connector. A MoneyMoney account linked to no login (the
//! login was added after the import, e.g. Enable Banking) can be the twin of
//! a bank account of any login, but only by IBAN and currency; a depot without
//! IBAN only when exactly one bank depot has its number, name and bank (#400:
//! other unlinked accounts without IBAN stay apart).

use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

use crate::error::CoreResult;

const MM_PREFIX: &str = "moneymoney-db:";

/// What decides whether two accounts can be the same one.
struct Ident {
    id: i64,
    iban: String,
    currency: String,
    kind: String,
    number: String,
    name: String,
}

/// The IBAN is the bank's: one the user typed in (#2607) does not count, so the
/// accounts match as they did before it was typed.
const IDENT_COLUMNS: &str = "id,
    CASE WHEN iban_ms > 0 THEN '' ELSE upper(replace(IFNULL(iban, ''), ' ', '')) END,
    upper(IFNULL(currency, '')), kind, IFNULL(account_number, ''), name";

fn ident(r: &rusqlite::Row) -> rusqlite::Result<Ident> {
    Ok(Ident {
        id: r.get(0)?,
        iban: r.get(1)?,
        currency: r.get(2)?,
        kind: r.get(3)?,
        number: r.get(4)?,
        name: r.get(5)?,
    })
}

fn same_account(a: &Ident, b: &Ident) -> bool {
    if a.iban.is_empty() != b.iban.is_empty() {
        return false;
    }
    if a.iban.is_empty() {
        return a.kind == b.kind && !a.number.is_empty() && a.number == b.number;
    }
    a.iban == b.iban && (a.currency.is_empty() || b.currency.is_empty() || a.currency == b.currency)
}

/// Names compared without case, spaces and punctuation ("FFB-Fondsdepot").
fn same_name(a: &str, b: &str) -> bool {
    let plain = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    plain(a) == plain(b)
}

/// Bank names sharing a distinctive word ("FIL Fondsbank GmbH", "FFB (FIL
/// Fondsbank)"); legal forms and "bank" alone do not count.
fn same_bank(a: &str, b: &str) -> bool {
    const GENERIC: [&str; 10] = [
        "gmbh", "ag", "se", "kg", "eg", "co", "bank", "und", "the", "of",
    ];
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|w| w.len() >= 3 && !GENERIC.contains(&w.as_str()))
            .collect()
    };
    let theirs = words(b);
    words(a).iter().any(|w| theirs.contains(w))
}

/// How well the bank account `bank` (in schema `bank_schema`) holds the
/// MoneyMoney account `mm` (in `mm_schema`): the number of its bookings found
/// there, if that is most of them. Two accounts without any booking and with
/// the same name ([`same_name`]) score 0.
fn twin_score(
    conn: &Connection,
    mm_schema: &str,
    mm: &Ident,
    bank_schema: &str,
    bank: &Ident,
) -> CoreResult<Option<i64>> {
    // includes soft-deleted rows: tombstones still tell which bookings the
    // MoneyMoney account had; a booking a fetch took over keeps its fingerprint.
    // `b.import_fp != ''` lets SQLite use the partial index `tx_import_fp`.
    let (total, found): (i64, i64) = conn.query_row(
        &format!(
            "SELECT count(*), IFNULL(sum(
                    EXISTS (SELECT 1 FROM {bank_schema}.transactions b
                             WHERE b.account_id = ?2 AND b.external_id = m.external_id)
                 OR (m.import_fp != '' AND EXISTS (SELECT 1 FROM {bank_schema}.transactions b
                             WHERE b.account_id = ?2 AND b.import_fp = m.import_fp
                               AND b.import_fp != ''))), 0)
               FROM {mm_schema}.transactions m WHERE m.account_id = ?1"
        ),
        params![mm.id, bank.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if total > 0 {
        return Ok((found * 2 > total).then_some(found));
    }
    // includes soft-deleted rows
    let bank_empty: bool = conn.query_row(
        &format!(
            "SELECT NOT EXISTS (SELECT 1 FROM {bank_schema}.transactions WHERE account_id = ?1)"
        ),
        [bank.id],
        |r| r.get(0),
    )?;
    Ok((bank_empty && same_name(&mm.name, &bank.name)).then_some(0))
}

/// The candidate with the best score, if any qualifies.
fn best<'a>(
    candidates: impl Iterator<Item = &'a Ident>,
    score: impl Fn(&Ident) -> CoreResult<Option<i64>>,
) -> CoreResult<Option<i64>> {
    let mut best: Option<(i64, i64)> = None;
    for c in candidates {
        if let Some(s) = score(c)?
            && best.is_none_or(|(top, _)| s > top)
        {
            best = Some((s, c.id));
        }
    }
    Ok(best.map(|(_, id)| id))
}

/// Merge: the other device's bank account `other_id` (not a MoneyMoney key,
/// no local row with its key) is the local MoneyMoney account a fetch over
/// there took over. That local account takes over the bank's key, as the
/// fetch did, and is returned.
pub(crate) fn adopt_on_merge(
    conn: &Connection,
    connection_id: i64,
    other_id: i64,
) -> CoreResult<Option<i64>> {
    let (bank, ext): (Ident, String) = conn.query_row(
        &format!("SELECT {IDENT_COLUMNS}, external_ref FROM other.accounts WHERE id = ?1"),
        [other_id],
        |r| Ok((ident(r)?, r.get(6)?)),
    )?;
    if ext.starts_with(MM_PREFIX) {
        return Ok(None);
    }
    let candidates: Vec<Ident> = conn
        .prepare(&format!(
            "SELECT {IDENT_COLUMNS}, connection_id FROM main.accounts
              WHERE (connection_id = ?1 OR connection_id IS NULL)
                AND external_ref LIKE 'moneymoney-db:%' AND deleted_ms IS NULL
              ORDER BY id"
        ))?
        .query_map([connection_id], |r| {
            Ok((ident(r)?, r.get::<_, Option<i64>>(6)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(mm, login)| login.is_some() || !mm.iban.is_empty())
        .map(|(mm, _)| mm)
        .collect();
    let found = best(
        candidates.iter().filter(|mm| same_account(mm, &bank)),
        |mm| twin_score(conn, "main", mm, "other", &bank),
    )?;
    if let Some(id) = found {
        // linked to the login too, as `adopt_account` does
        conn.execute(
            "UPDATE accounts SET connection_id = ?3, external_ref = ?2 WHERE id = ?1",
            params![id, ext, connection_id],
        )?;
    }
    Ok(found)
}

/// The live bank account the MoneyMoney account `mm` (on login
/// `connection_id`, or none) is a twin of. A depot, identified by its number,
/// may be on another login of the same connector.
fn bank_twin(conn: &Connection, mm: &Ident, connection_id: Option<i64>) -> CoreResult<Option<i64>> {
    // A twin without IBAN folded unlinked or from another login was matched
    // as a depot; folded, it follows its bank depot's kind (#2164), so it
    // still counts as one here. A live account has to be a depot.
    let depot = mm.kind == "brokerage" || mm.iban.is_empty() && is_folded(conn, mm.id)?;
    // unlinked: any login, by IBAN; a depot by number, name and bank, if unambiguous
    let unlinked_depot = connection_id.is_none() && mm.iban.is_empty();
    if unlinked_depot && (!depot || mm.number.is_empty()) {
        return Ok(None);
    }
    let banks: Vec<Ident> = conn
        .prepare(&format!(
            "SELECT {IDENT_COLUMNS} FROM main.accounts
              WHERE connection_id IS NOT NULL
                AND (?1 IS NULL OR connection_id = ?1
                     OR (?2 AND connection_id IN (
                            SELECT b.id FROM main.bank_connections b
                              JOIN main.bank_connections m ON m.connector = b.connector
                             WHERE m.id = ?1 AND b.deleted_ms IS NULL)))
                AND external_ref NOT LIKE 'moneymoney-db:%' AND deleted_ms IS NULL
              ORDER BY id"
        ))?
        .query_map(params![connection_id, depot], ident)?
        .collect::<Result<_, _>>()?;
    if let Some(id) = switched_depot_twin(conn, mm, &banks)? {
        return Ok(Some(id));
    }
    if unlinked_depot {
        let bank_name = |id: i64| -> CoreResult<String> {
            Ok(conn.query_row(
                "SELECT IFNULL(bank_name, '') FROM main.accounts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?)
        };
        let mm_bank = bank_name(mm.id)?;
        let mut found = Vec::new();
        for bank in banks.iter().filter(|b| same_account(mm, b)) {
            if !same_bank(&mm_bank, &bank_name(bank.id)?) {
                continue;
            }
            if twin_score(conn, "main", mm, "main", bank)?.is_some() {
                found.push(bank.id);
            }
        }
        return Ok(match found.as_slice() {
            [only] => Some(*only),
            _ => None,
        });
    }
    best(banks.iter().filter(|b| same_account(mm, b)), |bank| {
        twin_score(conn, "main", mm, "main", bank)
    })
}

/// A depot „Abrufweg umstellen“ marked that the other way did not take over
/// (another reference, no IBAN): the only bank depot without IBAN whose
/// number is the marked one's or that plus the sub-account `00` (comdirect:
/// REST `1234567`, FinTS `123456700`) and that `twin_score` accepts: most
/// bookings shared or, for an empty depot, the same name. The name is not
/// required otherwise; the two ways may name the depot differently.
///
/// A depot folded already follows its bank depot's kind
/// (`Vault::apply_account_kind`, #2164): for such a twin the kinds are
/// compared, not required to be a depot's. A live account still has to be a
/// depot (the switch marks every account of the login).
fn switched_depot_twin(conn: &Connection, mm: &Ident, banks: &[Ident]) -> CoreResult<Option<i64>> {
    if !mm.iban.is_empty() || mm.number.is_empty() {
        return Ok(None);
    }
    let (marked, folded): (bool, bool) = conn.query_row(
        "SELECT IFNULL(external_ref LIKE ?2 || '%', 0), deleted_ms IS NOT NULL
           FROM main.accounts WHERE id = ?1",
        params![mm.id, crate::vault::connections::SWITCH_MARK],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !marked || (mm.kind != "brokerage" && !folded) {
        return Ok(None);
    }
    let mut found = Vec::new();
    for bank in banks.iter().filter(|b| {
        b.kind == mm.kind
            && b.iban.is_empty()
            && (b.number == mm.number || b.number == format!("{}00", mm.number))
    }) {
        if twin_score(conn, "main", mm, "main", bank)?.is_some() {
            found.push(bank.id);
        }
    }
    Ok(match found.as_slice() {
        [only] => Some(*only),
        _ => None,
    })
}

/// Whether account `id` is a deleted row (a folded twin, when it is one).
fn is_folded(conn: &Connection, id: i64) -> CoreResult<bool> {
    Ok(conn.query_row(
        "SELECT deleted_ms IS NOT NULL FROM main.accounts WHERE id = ?1",
        [id],
        |r| r.get(0),
    )?)
}

/// The MoneyMoney twins folded into the live account `bank` (deleted rows).
pub(crate) fn folded_twins_of(conn: &Connection, bank: i64) -> CoreResult<Vec<i64>> {
    let ids: Vec<i64> = conn
        .prepare(
            "SELECT id FROM main.accounts
              WHERE deleted_ms IS NOT NULL AND external_ref LIKE 'moneymoney-db:%'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut twins = Vec::new();
    for id in ids {
        if folded_into(conn, id)? == Some(bank) {
            twins.push(id);
        }
    }
    Ok(twins)
}

/// Import: the account a MoneyMoney key found is a folded twin (deleted,
/// its bank account live). The import then goes to the bank account
/// instead of reviving the twin.
pub(crate) fn folded_into(conn: &Connection, id: i64) -> CoreResult<Option<i64>> {
    let row: Option<(Ident, Option<i64>)> = conn
        .query_row(
            // includes soft-deleted rows
            &format!(
                "SELECT {IDENT_COLUMNS}, connection_id FROM main.accounts
                  WHERE id = ?1 AND deleted_ms IS NOT NULL
                    AND external_ref LIKE 'moneymoney-db:%'"
            ),
            [id],
            |r| Ok((ident(r)?, r.get(6)?)),
        )
        .optional()?;
    match row {
        Some((mm, connection_id)) => bank_twin(conn, &mm, connection_id),
        None => Ok(None),
    }
}

/// [`folded_into`] with the answers kept in `seen`: a merge asks once per account.
pub(crate) fn folded_account(
    conn: &Connection,
    account: i64,
    seen: &mut HashMap<i64, Option<i64>>,
) -> CoreResult<Option<i64>> {
    if let Some(bank) = seen.get(&account) {
        return Ok(*bank);
    }
    let bank = folded_into(conn, account)?;
    seen.insert(account, bank);
    Ok(bank)
}

/// The columns a fingerprint is computed from.
const TEXT: &str =
    "import_fp, booking_date, amount_cents, counterparty_iban, counterparty, purpose";

/// The bookings of account ?1 that could be the partner of one with the
/// fingerprint ?3, date ?4 and amount ?5, without a key match in account ?2.
/// A union rather than an OR, so each half is answered by an index of its own.
pub(crate) fn unpaired_sql() -> String {
    format!(
        // includes soft-deleted rows
        "SELECT t.id, t.external_id, {TEXT} FROM transactions t
          WHERE t.id IN (SELECT id FROM transactions
                          WHERE account_id = ?1 AND import_fp = ?3 AND import_fp != ''
                         UNION ALL
                         SELECT id FROM transactions
                          WHERE amount_cents = ?5 AND booking_date = ?4 AND account_id = ?1)
            AND NOT EXISTS (SELECT 1 FROM transactions x
                             WHERE x.account_id = ?2 AND x.external_id = t.external_id)"
    )
}

/// The booking that stands for `booking` once its account is a folded twin
/// (deleted, its bank account live): the copy the fold on this device paired
/// it with (`folded_bookings`), else the bank account's copy with the same
/// external id, else its partner by fingerprint, but only if that is
/// unambiguous: the one booking of its kind (hold or posted, #1134) without
/// a key match on either side. Which of several identical bookings the fold
/// chose cannot be worked out afterwards, so it is never guessed.
/// `None`: `booking` stands for itself (no folded twin, or no copy known). A
/// linked receipt (#590) then stays with the bank account without a booking,
/// where it can be linked again.
pub(crate) fn folded_booking(
    conn: &Connection,
    booking: i64,
    seen: &mut HashMap<i64, Option<i64>>,
) -> CoreResult<Option<i64>> {
    type Text = (String, String, i64, String, String, String);
    let text = |r: &rusqlite::Row, at: usize| -> rusqlite::Result<Text> {
        Ok((
            r.get(at)?,
            r.get(at + 1)?,
            r.get(at + 2)?,
            r.get(at + 3)?,
            r.get(at + 4)?,
            r.get(at + 5)?,
        ))
    };
    let fingerprint = |(fp, date, cents, iban, name, purpose): &Text| {
        super::bookings::match_fingerprint(fp.clone(), date, *cents, iban, name, purpose)
    };
    let row: Option<(i64, String, Text)> = conn
        .query_row(
            // includes soft-deleted rows: the twin's bookings went with it
            &format!("SELECT account_id, external_id, {TEXT} FROM transactions WHERE id = ?1"),
            [booking],
            |r| Ok((r.get(0)?, r.get(1)?, text(r, 2)?)),
        )
        .optional()?;
    let Some((account, ext, own)) = row else {
        return Ok(None);
    };
    // What the fold recorded comes first, whether or not the twin still
    // looks like one: bookings that reached it later count in `twin_score`.
    // It holds while the twin is deleted and the copy's account lives.
    let paired: Option<i64> = conn
        .query_row(
            // includes soft-deleted rows: a deleted copy keeps the reference
            "SELECT t.id FROM folded_bookings f
               JOIN transactions t ON t.id = f.copy_id
               JOIN accounts copy ON copy.id = t.account_id AND copy.deleted_ms IS NULL
               JOIN accounts twin ON twin.id = ?2 AND twin.deleted_ms IS NOT NULL
              WHERE f.booking_id = ?1",
            [booking, account],
            |r| r.get(0),
        )
        .optional()?;
    if paired.is_some() {
        return Ok(paired);
    }
    let Some(bank) = folded_account(conn, account, seen)? else {
        return Ok(None);
    };
    let by_key: Option<i64> = conn
        .query_row(
            // includes soft-deleted rows: a deleted copy keeps the reference
            "SELECT id FROM transactions WHERE account_id = ?1 AND external_id = ?2",
            params![bank, ext],
            |r| r.get(0),
        )
        .optional()?;
    if by_key.is_some() {
        return Ok(by_key);
    }
    let wanted = fingerprint(&own);
    let hold = super::bookings::is_hold_id(&ext);
    // bookings of `of` with this fingerprint (and of the same kind, hold or
    // posted) that `other` does not hold under the same external id
    let unpaired = |of: i64, other: i64| -> CoreResult<Vec<i64>> {
        Ok(conn
            .prepare_cached(&unpaired_sql())?
            .query_map(params![of, other, wanted, own.1, own.2], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, text(r, 2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(_, e, t)| fingerprint(t) == wanted && super::bookings::is_hold_id(e) == hold)
            .map(|(id, _, _)| id)
            .collect())
    };
    match (&unpaired(account, bank)?[..], &unpaired(bank, account)?[..]) {
        ([only], [copy]) if *only == booking => Ok(Some(*copy)),
        _ => Ok(None),
    }
}

/// Folds every live MoneyMoney twin into its bank account: its bookings
/// merge into the bank account the way a device merge does (matched by
/// external id, else import fingerprint; newest edit per field wins), rules,
/// documents and loan links move over, and the twin is soft-deleted, so the other
/// devices drop it on merge. Runs outside a transaction (it attaches a
/// scratch database); each twin is folded all or nothing. Returns the count.
pub(crate) fn fold_twins(conn: &Connection) -> CoreResult<u32> {
    let twins: Vec<(Ident, Option<i64>)> = conn
        .prepare(&format!(
            "SELECT {IDENT_COLUMNS}, connection_id FROM main.accounts
              WHERE external_ref LIKE 'moneymoney-db:%' AND deleted_ms IS NULL
              ORDER BY id"
        ))?
        .query_map([], |r| Ok((ident(r)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    let mut pairs = Vec::new();
    for (mm, connection_id) in &twins {
        if let Some(bank) = bank_twin(conn, mm, *connection_id)? {
            pairs.push((mm.id, bank));
        }
    }
    if pairs.is_empty() {
        return Ok(0);
    }
    conn.execute_batch("ATTACH DATABASE ':memory:' AS other KEY ''")?;
    let res = pairs
        .iter()
        .try_for_each(|&(twin, bank)| fold(conn, twin, bank));
    let detached = conn.execute_batch("DETACH DATABASE other");
    // a fold merges the twin's category and parts like a device merge (#1662); also after a
    // failed fold (the ones before it are committed), in one transaction with the loan balances
    let swept = (|| -> CoreResult<()> {
        let tx = conn.unchecked_transaction()?;
        crate::planning::enforce_split_rules(&tx)?;
        tx.commit()?;
        Ok(())
    })();
    res?;
    detached?;
    swept?;
    Ok(pairs.len() as u32)
}

fn fold(conn: &Connection, twin: i64, bank: i64) -> CoreResult<()> {
    conn.execute_batch("SAVEPOINT fold_twin")?;
    match fold_inner(conn, twin, bank) {
        Ok(()) => Ok(conn.execute_batch("RELEASE fold_twin")?),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO fold_twin; RELEASE fold_twin");
            Err(e)
        }
    }
}

fn fold_inner(conn: &Connection, twin: i64, bank: i64) -> CoreResult<()> {
    // the twin as "the other device": its account row, bookings and splits
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS other.accounts;
         DROP TABLE IF EXISTS other.transactions;
         DROP TABLE IF EXISTS other.transaction_splits;
         DROP TABLE IF EXISTS other.tags;
         DROP TABLE IF EXISTS other.transaction_tags;
         DROP TABLE IF EXISTS other.refund_links;
         CREATE TABLE other.accounts AS SELECT * FROM main.accounts WHERE id = {twin};
         CREATE TABLE other.transactions AS SELECT * FROM main.transactions WHERE account_id = {twin};
         CREATE TABLE other.transaction_splits AS SELECT * FROM main.transaction_splits
             WHERE transaction_id IN (SELECT id FROM other.transactions);
         CREATE TABLE other.tags AS SELECT * FROM main.tags;
         CREATE TABLE other.transaction_tags AS SELECT * FROM main.transaction_tags
             WHERE transaction_id IN (SELECT id FROM other.transactions);
         CREATE TABLE other.refund_links AS SELECT * FROM main.refund_links
             WHERE refund_id IN (SELECT id FROM other.transactions) OR original_id IN (SELECT id FROM other.transactions)
                OR moved_from_refund_id IN (SELECT id FROM other.transactions) OR moved_from_original_id IN (SELECT id FROM other.transactions);"
    ))?;
    // Transfer the twin's UUIDs through `other` without violating global uniqueness.
    conn.execute(
        "DELETE FROM main.transaction_splits WHERE transaction_id IN (SELECT id FROM other.transactions)",
        [],
    )?;
    // A twin that came back is folded again: what an earlier fold into this
    // bank account paired stays paired (#590). For this merge such a booking
    // takes the key of its recorded copy, in the scratch copy only: it
    // matches that copy by key, its edits like its receipts, and only the
    // others pair by fingerprint, with the copies that are left. Never
    // across hold and posted booking (#1134) or for a mirrored loan
    // payment, and each copy once.
    {
        let recorded: Vec<(i64, String, String)> = conn
            .prepare(
                "SELECT o.id, o.external_id, c.external_id
                   FROM other.transactions o
                   JOIN main.folded_bookings f ON f.booking_id = o.id
                   JOIN main.transactions c ON c.id = f.copy_id AND c.account_id = ?1
                  WHERE c.external_id != o.external_id
                  ORDER BY o.id",
            )?
            .query_map([bank], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut taken: HashSet<String> = if recorded.is_empty() {
            HashSet::new()
        } else {
            conn.prepare("SELECT external_id FROM other.transactions")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        let is_payment = crate::offline::loan_payments::is_payment_key;
        for (id, own, copy) in recorded {
            if super::bookings::is_hold_id(&own) != super::bookings::is_hold_id(&copy)
                || is_payment(&own)
                || is_payment(&copy)
                || !taken.insert(copy.clone())
            {
                continue;
            }
            conn.execute(
                "UPDATE other.transactions SET external_id = ?2 WHERE id = ?1",
                params![id, copy],
            )?;
        }
    }
    // same vault: categories and rules map onto themselves
    let identity = |table: &str| -> CoreResult<HashMap<i64, i64>> {
        Ok(conn
            .prepare(&format!(
                "SELECT id FROM main.{table} WHERE deleted_ms IS NULL"
            ))?
            .query_map([], |r| r.get(0))?
            .map(|id| id.map(|id: i64| (id, id)))
            .collect::<Result<_, _>>()?)
    };
    let cat_map = identity("categories")?;
    let rule_map = identity("rules")?;
    let acc_map = HashMap::from([(twin, bank)]);
    let mut stats = crate::vault::MergeStats::default();
    let moved = super::merge_bookings(conn, &acc_map, &cat_map, &rule_map, &mut stats)?;
    let mut booking_map:HashMap<i64,i64>=conn.prepare("SELECT id,id FROM main.transactions WHERE id NOT IN (SELECT id FROM other.transactions)")?
        .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<Result<_,_>>()?;
    crate::offline::loan_payments::remap_folded(conn, &moved)?;
    // which copy each booking became: a linked receipt that arrives later
    // follows it (`folded_booking`), however the bookings look by then. A
    // twin that came back and is folded again pairs as recorded (above);
    // where that was not possible, what the earlier fold recorded still
    // stays, or receipts of one booking would end up on two copies.
    {
        let mut remember = conn.prepare(
            "INSERT INTO main.folded_bookings(booking_id, copy_id) VALUES (?1, ?2)
             ON CONFLICT(booking_id) DO UPDATE SET copy_id = excluded.copy_id
              WHERE NOT EXISTS (SELECT 1 FROM main.transactions c
                                 WHERE c.id = folded_bookings.copy_id AND c.account_id = ?3)",
        )?;
        for (old, copy) in &moved {
            remember.execute([*old, *copy, bank])?;
        }
    }
    booking_map.extend(moved);
    conn.execute("DELETE FROM main.refund_links WHERE refund_id IN (SELECT id FROM other.transactions) OR original_id IN (SELECT id FROM other.transactions)
        OR moved_from_refund_id IN (SELECT id FROM other.transactions) OR moved_from_original_id IN (SELECT id FROM other.transactions)",[])?;
    crate::refunds::merge_folded(conn, &booking_map)?;
    // stamped: a device still holding the rule on the twin's key loses
    conn.execute(
        "UPDATE rules SET account_id = ?2, updated_ms = max(updated_ms + 1, ?3) WHERE account_id = ?1",
        params![twin, bank, crate::dates::now_ms()],
    )?;
    conn.execute(
        "UPDATE OR IGNORE rule_accounts SET account_id = ?2 WHERE account_id = ?1",
        params![twin, bank],
    )?;
    conn.execute("DELETE FROM rule_accounts WHERE account_id = ?1", [twin])?;
    // documents and manual loan links follow each booking to the bank
    // account's copy (same external id, else import fingerprint)
    let counterpart = "(SELECT b.id FROM transactions b, transactions m
                         WHERE m.id = {col} AND b.account_id = ?2
                           AND (b.external_id = m.external_id
                                OR (m.import_fp != '' AND b.import_fp = m.import_fp))
                         ORDER BY b.external_id = m.external_id DESC, b.deleted_ms IS NOT NULL, b.id
                         LIMIT 1)";
    conn.execute(
        &format!(
            "UPDATE booking_documents SET booking_id = IFNULL({}, booking_id)
              WHERE booking_id IN (SELECT id FROM transactions WHERE account_id = ?1)",
            counterpart.replace("{col}", "booking_documents.booking_id")
        ),
        params![twin, bank],
    )?;
    conn.execute(
        "UPDATE booking_documents SET account_id = ?2 WHERE account_id = ?1",
        params![twin, bank],
    )?;
    // linked receipts (#590) follow the pairing recorded above (that of the
    // merge, or of an earlier fold). Stamped: a device still holding the
    // reference on the twin's booking loses and takes over this booking
    // through its own booking map, instead of pairing identical bookings
    // anew. Nobody made this move, so an edit of the user that has not
    // arrived yet still wins (`document_links`, module docs).
    let mark = crate::document_links::new_move_mark();
    let linked: Vec<i64> = conn
        .prepare(
            "SELECT DISTINCT booking_id FROM document_links
              WHERE booking_id IN (SELECT id FROM transactions WHERE account_id = ?1)",
        )?
        .query_map([twin], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for old in linked {
        let recorded: Option<i64> = conn
            .query_row(
                "SELECT copy_id FROM main.folded_bookings WHERE booking_id = ?1",
                [old],
                |r| r.get(0),
            )
            .optional()?;
        let copy = recorded.or_else(|| booking_map.get(&old).copied());
        // with its account in the same move: one mark per receipt
        if let Some(copy) = copy.filter(|copy| *copy != old) {
            conn.execute(
                crate::document_links::MOVE_TO_COPY_SQL,
                params![old, copy, mark],
            )?;
        }
    }
    // those without a booking, or whose booking found no copy
    conn.execute(
        crate::document_links::MOVE_ACCOUNT_SQL,
        params![twin, bank, mark],
    )?;
    // Loan links follow the exact recorded booking mapping (`folded_bookings` / `booking_map`)
    // just like `document_links`, so twin bookings sharing an import fingerprint hand over
    // their part links to their own paired bank booking (#2345); part-level links only move
    // when the destination still holds that split part.
    let loan_txs: Vec<i64> = conn
        .prepare(
            "SELECT DISTINCT transaction_id FROM loan_links
              WHERE transaction_id IN (SELECT id FROM transactions WHERE account_id = ?1)",
        )?
        .query_map([twin], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for old in loan_txs {
        let recorded: Option<i64> = conn
            .query_row(
                "SELECT copy_id FROM main.folded_bookings WHERE booking_id = ?1",
                [old],
                |r| r.get(0),
            )
            .optional()?;
        let copy = recorded.or_else(|| booking_map.get(&old).copied());
        if let Some(copy) = copy.filter(|copy| *copy != old) {
            conn.execute(
                "UPDATE OR IGNORE loan_links SET transaction_id = ?2
                  WHERE transaction_id = ?1
                    AND (part_uuid = ''
                         OR EXISTS (SELECT 1 FROM transaction_splits sp
                                     WHERE sp.transaction_id = ?2
                                       AND sp.uuid = loan_links.part_uuid))",
                params![old, copy],
            )?;
        }
    }
    // payments linked to a bank or offline loan follow the account (#3376); a manual
    // loan's links stay with its own setup
    conn.execute(
        "UPDATE loan_links SET loan_account_id = ?2
          WHERE loan_account_id = ?1
            AND NOT EXISTS (SELECT 1 FROM loan_terms WHERE account_id = ?1)",
        params![twin, bank],
    )?;
    // so do securities transactions paid from one of its bookings (#1463 review)
    conn.execute(
        &format!(
            "UPDATE security_transactions SET cash_transaction_id = IFNULL({}, cash_transaction_id)
              WHERE cash_transaction_id IN (SELECT id FROM transactions WHERE account_id = ?1)",
            counterpart.replace("{col}", "security_transactions.cash_transaction_id")
        ),
        params![twin, bank],
    )?;
    // asked before the history moves: the twin's may hold fetches too
    move_depot_data(conn, twin, bank)?;
    // the imported depot history belongs to the bank's account from now on (#578)
    crate::depot_values::move_account(conn, twin, bank)?;
    // so does the user's note (newer edit wins, like a merge, #980)
    crate::user_groups::pass_note_on(conn, twin, bank)?;
    // and the sidebar's bank label (#1467), the same way
    crate::user_groups::pass_bank_label_on(conn, twin, bank)?;
    // and its archive state with the #998 mark, by the merge's rule (#1691)
    crate::user_groups::pass_archive_on(conn, twin, bank)?;
    // and the terms of a loan, the same way (#2247)
    crate::loans::conditions::pass_on(conn, twin, bank)?;
    crate::loans::match_rule::pass_on(conn, twin, bank)?;
    crate::loans::rate_match::pass_on(conn, twin, bank)?;
    super::soft_delete_account(conn, twin)?;
    // unmoved loan links on the deleted twin's bookings may affect manual loan balances (#2345)
    crate::loans::refresh_all(conn)?;
    // and its kind, owner and original loan amount, the same way (#2164);
    // after the twin is gone, so a new kind revalues the bank account alone
    super::accounts::pass_kind_owner_amount_on(conn, twin, bank)?;
    // a bank account that is a loan account pays no loan: links its bookings took over go,
    // else neither setter could remove them (#3376)
    let dropped = conn.execute(
        "DELETE FROM loan_links
          WHERE source != 'excluded'
            AND transaction_id IN (SELECT t.id FROM transactions t JOIN accounts a ON a.id = t.account_id
                                    WHERE a.id = ?1 AND a.kind = 'loan')",
        [bank],
    )?;
    if dropped > 0 {
        crate::loans::refresh_all(conn)?;
    }
    Ok(())
}

/// A depot's positions and securities transactions go with it to the bank
/// account, like `connections::deduplicate` moves them: positions only while
/// the bank account has none and never fetched an inventory of its own (a
/// confirmed fetch: one that brought only the balance doesn't count),
/// else they are outdated and dropped (an empty inventory is one too: all
/// sold); securities transactions once per external id.
fn move_depot_data(conn: &Connection, twin: i64, bank: i64) -> CoreResult<()> {
    let bank_has_inventory: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM holdings WHERE account_id = ?1)
             OR EXISTS (SELECT 1 FROM depot_observations
                         WHERE account_id = ?1 AND source = ?2 AND confirmed != 0)",
        params![bank, crate::depot_values::observations::SOURCE_FETCH],
        |r| r.get(0),
    )?;
    if bank_has_inventory {
        conn.execute("DELETE FROM holdings WHERE account_id = ?1", [twin])?;
    } else {
        conn.execute(
            "UPDATE holdings SET account_id = ?2 WHERE account_id = ?1",
            params![twin, bank],
        )?;
    }
    conn.execute(
        "UPDATE OR IGNORE security_transactions SET account_id = ?2 WHERE account_id = ?1",
        params![twin, bank],
    )?;
    Ok(())
}
