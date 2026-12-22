use std::sync::Arc;

use crate::connectors::TransferJob;
use crate::vault::Vault;

fn vault(tag: &str) -> Arc<Vault> {
    Vault::open(
        crate::test_support::thread_temp_path(tag)
            .to_string_lossy()
            .into(),
        vec![7u8; 32],
    )
    .unwrap()
}

fn account(v: &Vault, name: &str) -> i64 {
    let db = v.db().unwrap();
    db.execute(
        "INSERT INTO account_groups(name, sf_symbol, sort_order) VALUES ('G', 'tray', 1)
         ON CONFLICT DO NOTHING",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO accounts(group_id, external_ref, name, kind)
         VALUES ((SELECT min(id) FROM account_groups), ?1, ?1, 'checking')",
        [name],
    )
    .unwrap();
    db.last_insert_rowid()
}

fn job(e2e: &str, date: Option<&str>, cents: i64) -> TransferJob {
    TransferJob {
        source_iban: "DE02120300000000202051".into(),
        source_owner: "Max".into(),
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        recipient_bic: None,
        amount_cents: cents,
        purpose: "Miete".into(),
        instant: false,
        execution_date: date.map(str::to_string),
        end_to_end_id: e2e.into(),
    }
}

#[test]
fn scheduled_transfer_is_listed_as_outgoing() {
    let v = vault("planned-list");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    let rows = v.list_planned_payments(None, None, vec![]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].amount_cents, -85_000);
    assert_eq!(rows[0].date, "2999-01-15");
    assert_eq!(rows[0].account_name, "Giro");
    let t = v.planned_payment_totals(None, None, vec![]).unwrap();
    assert_eq!(
        (t.count, t.outgoing_cents, t.incoming_cents),
        (1, -85_000, 0)
    );
}

#[test]
fn same_order_is_stored_once_and_without_date_not_at_all() {
    let v = vault("planned-dup");
    let a = account(&v, "Giro");
    let j = job("E1", Some("2999-01-15"), 100);
    v.record_planned_transfer(a, &j).unwrap();
    v.record_planned_transfer(a, &j).unwrap();
    v.record_planned_transfer(a, &job("E2", None, 100)).unwrap();
    assert_eq!(
        v.list_planned_payments(None, None, vec![]).unwrap().len(),
        1
    );
}

#[test]
fn past_orders_range_and_account_filter() {
    let v = vault("planned-filter");
    let a = account(&v, "Giro");
    let b = account(&v, "Tagesgeld");
    v.record_planned_transfer(a, &job("OLD", Some("2000-01-01"), 1))
        .unwrap();
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 10))
        .unwrap();
    v.record_planned_transfer(b, &job("E2", Some("2999-03-01"), 20))
        .unwrap();
    // executed in the past: gone from the default view
    assert_eq!(
        v.list_planned_payments(None, None, vec![]).unwrap().len(),
        2
    );
    let r = v
        .list_planned_payments(None, Some("2999-02-01".into()), vec![])
        .unwrap();
    assert_eq!(r.len(), 1);
    let r = v.list_planned_payments(None, None, vec![b]).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].account_id, b);
    assert!(
        v.list_planned_payments(Some("kaputt".into()), None, vec![])
            .is_err()
    );
}

#[test]
fn planned_payments_are_counted_without_past_ones() {
    let v = vault("planned-count");
    let a = account(&v, "Giro");
    assert_eq!(v.count_planned_payments().unwrap(), 0);
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 100))
        .unwrap();
    v.record_planned_transfer(a, &job("E2", Some("2999-02-15"), 200))
        .unwrap();
    v.record_planned_transfer(a, &job("E3", Some("2000-01-01"), 300))
        .unwrap();
    assert_eq!(v.count_planned_payments().unwrap(), 2);
}

/// Ids of every booking in the vault, as if one fetch had inserted them all.
fn all_booked(v: &Vault) -> std::collections::HashSet<i64> {
    let db = v.db().unwrap();
    let mut q = db.prepare("SELECT id FROM transactions").unwrap();
    q.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// `drop_booked` for a fetch that inserted every booking. The ids are read first: `v.db()`
/// holds the vault lock, so `all_booked` must not run while its guard is alive.
fn settle(v: &Vault, account: i64) {
    let fetched = all_booked(v);
    super::drop_booked(&v.db().unwrap(), account, &fetched, &Default::default()).unwrap();
}

fn book(v: &Vault, acc: i64, ext: &str, date: &str, cents: i64, iban: &str) {
    v.db()
        .unwrap()
        .execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty_iban)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![acc, ext, date, cents, iban],
        )
        .unwrap();
}

/// A booking to the orders' payee that carries an end-to-end id.
fn book_e2e(v: &Vault, acc: i64, ext: &str, cents: i64, e2e: &str) {
    v.db()
        .unwrap()
        .execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty_iban, end_to_end_id)
             VALUES (?1, ?2, '2999-01-10', ?3, 'DE89370400440532013000', ?4)",
            rusqlite::params![acc, ext, cents, e2e],
        )
        .unwrap();
}

#[test]
fn another_payment_to_the_same_payee_does_not_settle_the_order() {
    let v = vault("planned-other-e2e");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 300))
        .unwrap();
    // same amount and IBAN, but another end-to-end id: another payment
    book_e2e(&v, a, "x1", -300, "OTHER-REF");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    // SEPA's placeholder is no id: the IBAN match decides
    book_e2e(&v, a, "x2", -300, "NOTPROVIDED");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 0);
}

#[test]
fn end_to_end_id_picks_the_order_among_equal_ones() {
    let v = vault("planned-e2e-pick");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 400))
        .unwrap();
    v.record_planned_transfer(a, &job("E2", Some("2999-02-15"), 400))
        .unwrap();
    // the later order is booked first: its id wins over the earlier execution date
    book_e2e(&v, a, "x1", -400, "E2");
    settle(&v, a);
    let left: String = v
        .db()
        .unwrap()
        .query_row("SELECT end_to_end_id FROM planned_transfers", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(left, "E1");
}

#[test]
fn batch_sum_order_is_settled_by_a_booking_with_a_payment_id() {
    let v = vault("planned-batch-sum");
    let a = account(&v, "Giro");
    Vault::insert_planned_debit(
        &v.db().unwrap(),
        a,
        "D1-SUM",
        "2999-01-15",
        "Lastschrift-Einzug",
        "",
        500,
        "",
    )
    .unwrap();
    // the sum booking carries one collection's id, never the local sum id
    book_e2e(&v, a, "x1", 500, "D2");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 0);
}

#[test]
fn booked_order_leaves_the_list_once_per_booking() {
    let v = vault("planned-booked");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    v.record_planned_transfer(a, &job("E2", Some("2999-02-15"), 85_000))
        .unwrap();
    // no booking yet, and an unrelated one (other amount, other IBAN): both stay
    book(&v, a, "x1", "2999-01-10", -1, "DE89370400440532013000");
    book(&v, a, "x2", "2999-01-10", -85_000, "DE02120300000000202051");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 2);
    // one booking settles one order only
    book(
        &v,
        a,
        "x3",
        "2999-01-10",
        -85_000,
        "DE89 3704 0044 0532 0130 00",
    );
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn booking_before_the_order_does_not_settle_it() {
    let v = vault("planned-old-booking");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 500))
        .unwrap();
    book(&v, a, "old", "2000-01-01", -500, "DE89370400440532013000");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn one_booking_does_not_settle_a_second_order_in_a_later_fetch() {
    let v = vault("planned-later-fetch");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 700))
        .unwrap();
    v.record_planned_transfer(a, &job("E2", Some("2999-02-15"), 700))
        .unwrap();
    book(&v, a, "x1", "2999-01-10", -700, "DE89370400440532013000");
    let fetched = all_booked(&v);
    super::drop_booked(&v.db().unwrap(), a, &fetched, &Default::default()).unwrap();
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    // the next fetch inserts no new booking
    super::drop_booked(
        &v.db().unwrap(),
        a,
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn pending_rows_are_no_bookings() {
    let v = vault("planned-pending");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 900))
        .unwrap();
    book(
        &v,
        a,
        "pending-E9",
        "2999-01-10",
        -900,
        "DE89370400440532013000",
    );
    book(&v, a, "advanzia-hold-1", "2999-01-10", -900, "");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn booking_of_the_day_before_the_order_does_not_settle_it() {
    let v = vault("planned-day-before");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 300))
        .unwrap();
    let yesterday = (crate::dates::today() - jiff::Span::new().days(1)).to_string();
    book(&v, a, "y", &yesterday, -300, "DE89370400440532013000");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    book(
        &v,
        a,
        "t",
        &crate::dates::today_iso(),
        -300,
        "DE89370400440532013000",
    );
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 0);
}

/// Open planned rows of `acc` of every kind (`count_planned_payments` need not list
/// collections).
fn planned_rows(v: &Vault, acc: i64) -> i64 {
    v.db()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM planned_transfers WHERE account_id = ?1 AND settled_ms IS NULL",
            [acc],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn collection_is_settled_only_by_an_incoming_booking() {
    let v = vault("planned-debit");
    let a = account(&v, "Giro");
    Vault::insert_planned_debit(
        &v.db().unwrap(),
        a,
        "D1",
        "2999-01-15",
        "Debtor",
        "DE89 3704 0044 0532 0130 00",
        500,
        "Beitrag",
    )
    .unwrap();
    // an outgoing booking of the same amount and IBAN is no collection
    book(&v, a, "out", "2999-01-10", -500, "DE89370400440532013000");
    settle(&v, a);
    assert_eq!(planned_rows(&v, a), 1);
    book(&v, a, "in", "2999-01-10", 500, "DE89370400440532013000");
    settle(&v, a);
    assert_eq!(planned_rows(&v, a), 0);
}

#[test]
fn exact_iban_booking_is_reserved_before_empty_iban_fallback() {
    let v = vault("planned-exact-first");
    let a = account(&v, "Giro");
    let mut other = job("E2", Some("2999-02-15"), 400);
    other.recipient_iban = "DE02120300000000202051".into();
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 400))
        .unwrap();
    v.record_planned_transfer(a, &other).unwrap();
    // the booking without an IBAN comes first, then the one of the first order
    book(&v, a, "n", "2999-01-10", -400, "");
    book(&v, a, "e", "2999-01-10", -400, "DE89370400440532013000");
    settle(&v, a);
    assert_eq!(v.count_planned_payments().unwrap(), 0);
}

#[test]
fn an_order_whose_date_has_passed_does_not_take_the_booking() {
    let v = vault("planned-past-order");
    let a = account(&v, "Giro");
    // Yesterday, not long ago: `prune_old` would delete an older row on the next insert.
    let yesterday = (crate::dates::today() - jiff::Span::new().days(1)).to_string();
    v.record_planned_transfer(a, &job("OLD", Some(&yesterday), 600))
        .unwrap();
    v.record_planned_transfer(a, &job("NEW", Some("2999-01-15"), 600))
        .unwrap();
    book(&v, a, "x", "2999-01-10", -600, "DE89370400440532013000");
    settle(&v, a);
    // the booking settles the listed order; the executed one stays untouched
    let db = v.db().unwrap();
    let left: Vec<String> = db
        .prepare("SELECT end_to_end_id FROM planned_transfers WHERE settled_ms IS NULL")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(left, ["OLD"]);
}

#[test]
fn settled_step_adds_null_column_and_is_idempotent() {
    let v = vault("planned-settled-step");
    let acc = account(&v, "A");
    let db = v.db().unwrap();
    db.execute(
        "INSERT INTO planned_transfers(account_id, end_to_end_id, execution_date, amount_cents)
         VALUES (?1, 'E2E', '2030-01-01', 100)",
        [acc],
    )
    .unwrap();
    assert!(super::has_column(&db, "main", "planned_transfers", "settled_ms").unwrap());
    let settled: Option<i64> = db
        .query_row("SELECT settled_ms FROM planned_transfers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(settled, None);
    super::planned_settled(&db).unwrap();
    super::planned_settled(&db).unwrap();
    let idx: Vec<String> = db
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='planned_transfers'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(idx.contains(&"planned_transfers_date_settled".to_string()));
    assert!(!idx.contains(&"planned_transfers_date".to_string()));
}

/// The upgrade path of an existing vault: a table from before step 43 with the
/// old date index and a stored order keeps the order (open, `settled_ms` NULL),
/// and a replay of the step keeps a settlement set in between.
#[test]
fn settled_step_upgrades_old_table_and_keeps_rows() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE planned_transfers(
            id INTEGER PRIMARY KEY,
            account_id INTEGER NOT NULL,
            end_to_end_id TEXT NOT NULL,
            execution_date TEXT NOT NULL,
            amount_cents INTEGER NOT NULL);
         CREATE INDEX planned_transfers_date ON planned_transfers(execution_date);
         INSERT INTO planned_transfers(account_id, end_to_end_id, execution_date, amount_cents)
            VALUES (1, 'E2E', '2030-01-01', 100);",
    )
    .unwrap();
    assert!(!super::has_column(&db, "main", "planned_transfers", "settled_ms").unwrap());

    fn row(db: &rusqlite::Connection) -> (i64, String, String, i64, Option<i64>) {
        db.query_row(
            "SELECT account_id, end_to_end_id, execution_date, amount_cents, settled_ms
             FROM planned_transfers",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    }
    fn indexes(db: &rusqlite::Connection) -> Vec<String> {
        db.prepare(
            "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='planned_transfers'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    super::planned_settled(&db).unwrap();
    assert!(super::has_column(&db, "main", "planned_transfers", "settled_ms").unwrap());
    assert_eq!(row(&db), (1, "E2E".into(), "2030-01-01".into(), 100, None));
    let idx = indexes(&db);
    assert!(idx.contains(&"planned_transfers_date_settled".to_string()));
    assert!(!idx.contains(&"planned_transfers_date".to_string()));

    db.execute(
        "UPDATE planned_transfers SET settled_ms = 1700000000000",
        [],
    )
    .unwrap();
    super::planned_settled(&db).unwrap();
    assert_eq!(
        row(&db),
        (
            1,
            "E2E".into(),
            "2030-01-01".into(),
            100,
            Some(1_700_000_000_000)
        )
    );
    assert_eq!(indexes(&db), idx);
}

fn settled_count(v: &Vault) -> i64 {
    v.db()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM planned_transfers WHERE settled_ms IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// Two vaults with the same account and the same scheduled order `E1`.
fn merge_pair(tag: &str) -> (Arc<Vault>, Arc<Vault>) {
    let a = vault(&format!("{tag}-a"));
    let b = vault(&format!("{tag}-b"));
    for v in [&a, &b] {
        let acc = account(v, "Giro");
        v.record_planned_transfer(acc, &job("E1", Some("2999-01-15"), 900))
            .unwrap();
    }
    (a, b)
}

fn settle_all(v: &Vault) {
    v.db()
        .unwrap()
        .execute("UPDATE planned_transfers SET settled_ms = 1000", [])
        .unwrap();
}

#[test]
fn booking_marks_the_order_settled_and_hides_it() {
    let v = vault("planned-settle-marks");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 900))
        .unwrap();
    book(&v, a, "x1", "2999-01-10", -900, "DE89370400440532013000");
    settle(&v, a);
    let rows: i64 = v
        .db()
        .unwrap()
        .query_row("SELECT count(*) FROM planned_transfers", [], |r| r.get(0))
        .unwrap();
    assert_eq!((rows, settled_count(&v)), (1, 1));
    assert_eq!(v.count_planned_payments().unwrap(), 0);
    assert!(
        v.list_planned_payments(None, None, vec![])
            .unwrap()
            .is_empty()
    );
    let totals = v.planned_payment_totals(None, None, vec![]).unwrap();
    assert_eq!((totals.count, totals.outgoing_cents), (0, 0));
}

#[test]
fn settled_order_is_not_matched_again() {
    let v = vault("planned-settled-once");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 700))
        .unwrap();
    book(&v, a, "x1", "2999-01-10", -700, "DE89370400440532013000");
    settle(&v, a);
    let first: i64 = v
        .db()
        .unwrap()
        .query_row("SELECT settled_ms FROM planned_transfers", [], |r| r.get(0))
        .unwrap();
    // a second equal booking stays free for the next order and does not re-settle the first
    book(&v, a, "x2", "2999-01-11", -700, "DE89370400440532013000");
    v.record_planned_transfer(a, &job("E2", Some("2999-02-15"), 700))
        .unwrap();
    settle(&v, a);
    let again: i64 = v
        .db()
        .unwrap()
        .query_row(
            "SELECT settled_ms FROM planned_transfers WHERE end_to_end_id = 'E1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(settled_count(&v), 2);
}

#[test]
fn merge_keeps_a_locally_settled_order_hidden() {
    let (a, b) = merge_pair("planned-merge-local");
    settle_all(&a);
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(settled_count(&a), 1);
    assert_eq!(a.count_planned_payments().unwrap(), 0);
}

#[test]
fn merge_settles_a_locally_open_order_the_other_settled() {
    let (a, b) = merge_pair("planned-merge-other");
    settle_all(&b);
    b.checkpoint().unwrap();
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(settled_count(&a), 1);
    assert_eq!(a.count_planned_payments().unwrap(), 0);
}

#[test]
fn merge_from_an_other_without_settled_column_keeps_rows_open() {
    let v = vault("planned-merge-legacy");
    let acc = account(&v, "Giro");
    v.record_planned_transfer(acc, &job("E1", Some("2999-01-15"), 900))
        .unwrap();
    let db = v.db().unwrap();
    db.execute_batch(
        "ATTACH ':memory:' AS other;
         CREATE TABLE other.planned_transfers (
            id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL,
            end_to_end_id TEXT NOT NULL UNIQUE, execution_date TEXT NOT NULL,
            recipient_name TEXT NOT NULL DEFAULT '', recipient_iban TEXT NOT NULL DEFAULT '',
            amount_cents INTEGER NOT NULL, purpose TEXT NOT NULL DEFAULT '',
            created_ms INTEGER NOT NULL DEFAULT 0);
         INSERT INTO other.planned_transfers(account_id, end_to_end_id, execution_date, amount_cents)
            VALUES (1, 'E1', '2999-01-15', 900), (1, 'E9', '2999-03-01', 50);",
    )
    .unwrap();
    let map = std::collections::HashMap::from([(1i64, acc)]);
    super::merge_attached(&db, &map).unwrap();
    drop(db);
    assert_eq!(settled_count(&v), 0);
    assert_eq!(v.count_planned_payments().unwrap(), 2);
}

// --- scheduled transfers the bank reports (HKCSB) ---

fn remote(
    order_id: &str,
    e2e: &str,
    date: &str,
    cents: i64,
) -> crate::connectors::RemoteScheduledTransfer {
    crate::connectors::RemoteScheduledTransfer {
        account_ref: "x".into(),
        order_id: order_id.into(),
        end_to_end_id: e2e.into(),
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        amount_cents: cents,
        purpose: "Miete".into(),
        execution_date: date.into(),
        can_change: true,
        can_delete: true,
    }
}

fn reconcile(v: &Vault, acc: i64, orders: &[crate::connectors::RemoteScheduledTransfer]) {
    let refs: Vec<_> = orders.iter().collect();
    super::reconcile_scheduled(&v.db().unwrap(), acc, &refs).unwrap();
}

/// Open rows as (bank order id, can_change, can_delete).
fn rights(v: &Vault) -> Vec<(String, bool, bool)> {
    let db = v.db().unwrap();
    let mut q = db
        .prepare(
            "SELECT bank_order_id, can_change, can_delete FROM planned_transfers
             WHERE settled_ms IS NULL ORDER BY id",
        )
        .unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn bank_ids(v: &Vault, acc: i64) -> Vec<String> {
    let db = v.db().unwrap();
    let mut q = db
        .prepare(
            "SELECT bank_order_id FROM planned_transfers
             WHERE account_id = ?1 AND settled_ms IS NULL ORDER BY id",
        )
        .unwrap();
    q.query_map([acc], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn an_order_placed_elsewhere_shows_up() {
    let v = vault("planned-remote-new");
    let a = account(&v, "Giro");
    reconcile(&v, a, &[remote("B1", "", "2999-01-15", 85_000)]);
    let rows = v.list_planned_payments(None, None, vec![]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].amount_cents, rows[0].date.as_str()),
        (-85_000, "2999-01-15")
    );
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    assert_eq!(bank_ids(&v, a), ["B1"]);
}

#[test]
fn an_order_of_this_app_is_numbered_not_duplicated() {
    let v = vault("planned-remote-adopt");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    // the bank's pain.001 carries no usable EndToEndId: date, IBAN and amount decide
    reconcile(&v, a, &[remote("B1", "", "2999-01-15", 85_000)]);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    assert_eq!(bank_ids(&v, a), ["B1"]);
    // and the same again changes nothing
    reconcile(&v, a, &[remote("B1", "", "2999-01-15", 85_000)]);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn the_end_to_end_id_matches_even_when_the_order_was_changed_elsewhere() {
    let v = vault("planned-remote-e2e");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    reconcile(&v, a, &[remote("B1", "E1", "2999-02-01", 90_000)]);
    let rows = v.list_planned_payments(None, None, vec![]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].amount_cents, rows[0].date.as_str()),
        (-90_000, "2999-02-01")
    );
}

#[test]
fn a_change_at_the_bank_is_followed_by_the_order_id() {
    let v = vault("planned-remote-change");
    let a = account(&v, "Giro");
    reconcile(&v, a, &[remote("B1", "", "2999-01-15", 85_000)]);
    reconcile(&v, a, &[remote("B1", "", "2999-03-01", 70_000)]);
    let rows = v.list_planned_payments(None, None, vec![]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].amount_cents, rows[0].date.as_str()),
        (-70_000, "2999-03-01")
    );
}

#[test]
fn an_order_the_bank_no_longer_lists_is_settled() {
    let v = vault("planned-remote-gone");
    let a = account(&v, "Giro");
    reconcile(
        &v,
        a,
        &[
            remote("B1", "", "2999-01-15", 85_000),
            remote("B2", "", "2999-01-20", 1_000),
        ],
    );
    reconcile(&v, a, &[remote("B2", "", "2999-01-20", 1_000)]);
    assert_eq!(bank_ids(&v, a), ["B2"]);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    // an empty complete list removes the numbered rest
    reconcile(&v, a, &[]);
    assert_eq!(v.count_planned_payments().unwrap(), 0);
}

#[test]
fn an_order_without_a_bank_number_is_not_removed_by_a_fetch() {
    let v = vault("planned-remote-unnumbered");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    reconcile(&v, a, &[]);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

#[test]
fn equal_orders_are_numbered_one_each_and_other_accounts_stay_untouched() {
    let v = vault("planned-remote-equal");
    let a = account(&v, "Giro");
    let b = account(&v, "Zweit");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 500))
        .unwrap();
    v.record_planned_transfer(a, &job("E2", Some("2999-01-15"), 500))
        .unwrap();
    v.record_planned_transfer(b, &job("E3", Some("2999-01-15"), 500))
        .unwrap();
    reconcile(
        &v,
        a,
        &[
            remote("B1", "", "2999-01-15", 500),
            remote("B2", "", "2999-01-15", 500),
        ],
    );
    assert_eq!(bank_ids(&v, a), ["B1", "B2"]);
    assert_eq!(bank_ids(&v, b), [""]);
    assert_eq!(v.count_planned_payments().unwrap(), 3);
}

#[test]
fn collections_are_not_touched_by_the_scheduled_transfer_fetch() {
    let v = vault("planned-remote-debit");
    let a = account(&v, "Giro");
    Vault::insert_planned_debit(
        &v.db().unwrap(),
        a,
        "D1",
        "2999-01-15",
        "Debtor",
        "DE89 3704 0044 0532 0130 00",
        500,
        "Beitrag",
    )
    .unwrap();
    reconcile(&v, a, &[]);
    assert_eq!(v.count_planned_payments().unwrap(), 1);
}

// --- vault merge with the scheduled transfers of the bank (step 74) ---

fn rows_total(v: &Vault) -> i64 {
    v.db()
        .unwrap()
        .query_row("SELECT count(*) FROM planned_transfers", [], |r| r.get(0))
        .unwrap()
}

/// Two vaults that both fetched the bank orders `B1` and `B2`; in `a` a later fetch no longer
/// lists `B1` (deleted or executed), `b` still shows it open.
fn pair_where_a_lost_b1(tag: &str) -> (Arc<Vault>, Arc<Vault>) {
    let a = vault(&format!("{tag}-a"));
    let b = vault(&format!("{tag}-b"));
    let both = [
        remote("B1", "", "2999-01-15", 85_000),
        remote("B2", "", "2999-01-20", 1_000),
    ];
    let accounts: Vec<i64> = [&a, &b]
        .into_iter()
        .map(|v| {
            let acc = account(v, "Giro");
            reconcile(v, acc, &both);
            acc
        })
        .collect();
    reconcile(&a, accounts[0], &[remote("B2", "", "2999-01-20", 1_000)]);
    b.checkpoint().unwrap();
    a.checkpoint().unwrap();
    (a, b)
}

#[test]
fn an_order_the_bank_dropped_does_not_come_back_from_the_other_vault() {
    let (a, b) = pair_where_a_lost_b1("planned-merge-dropped-a");
    let acc = account_id(&a);
    // `a` settled it (the row stays, #1900); `b` still has it open and is merged in
    assert_eq!((rows_total(&a), settled_count(&a)), (2, 1));
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(bank_ids(&a, acc), ["B2"]);
    assert_eq!((rows_total(&a), settled_count(&a)), (2, 1));
    assert_eq!(a.count_planned_payments().unwrap(), 1);
    assert_eq!(rights(&a).len(), 1);
}

#[test]
fn an_order_the_bank_dropped_is_settled_in_the_other_vault_too() {
    let (a, b) = pair_where_a_lost_b1("planned-merge-dropped-b");
    let acc = account_id(&b);
    assert_eq!(b.count_planned_payments().unwrap(), 2);
    b.merge_peer_snapshot(a.file_path()).unwrap();
    assert_eq!(bank_ids(&b, acc), ["B2"]);
    assert_eq!((rows_total(&b), settled_count(&b)), (2, 1));
    assert_eq!(b.count_planned_payments().unwrap(), 1);
}

#[test]
fn merging_twice_does_not_bring_a_dropped_order_back() {
    let (a, b) = pair_where_a_lost_b1("planned-merge-dropped-twice");
    a.merge_peer_snapshot(b.file_path()).unwrap();
    // the next fetch of `a` still does not list it; a second merge changes nothing either
    reconcile(&a, account_id(&a), &[remote("B2", "", "2999-01-20", 1_000)]);
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(a.count_planned_payments().unwrap(), 1);
    assert_eq!((rows_total(&a), settled_count(&a)), (2, 1));
}

fn account_id(v: &Vault) -> i64 {
    v.db()
        .unwrap()
        .query_row("SELECT min(id) FROM accounts", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn an_order_only_the_other_vault_has_arrives_with_its_number_and_rights() {
    let a = vault("planned-merge-new-a");
    let b = vault("planned-merge-new-b");
    let (acc_a, acc_b) = (account(&a, "Giro"), account(&b, "Giro"));
    let mut order = remote("B7", "", "2999-04-01", 12_300);
    order.can_delete = false;
    reconcile(&b, acc_b, &[order]);
    b.checkpoint().unwrap();
    a.merge_peer_snapshot(b.file_path()).unwrap();
    // without its number the order could neither be changed nor deleted, nor be settled later
    assert_eq!(bank_ids(&a, acc_a), ["B7"]);
    assert_eq!(rights(&a), [("B7".to_string(), true, false)]);
    // and a later complete fetch without it settles the merged row
    reconcile(&a, acc_a, &[]);
    assert_eq!(a.count_planned_payments().unwrap(), 0);
}

#[test]
fn an_unnumbered_order_gets_the_number_from_the_other_vault_and_never_loses_it() {
    // `a` placed E1 and has not fetched yet; `b` fetched and numbered it
    let (a, b) = merge_pair("planned-merge-number");
    let (acc_a, acc_b) = (account_id(&a), account_id(&b));
    reconcile(&b, acc_b, &[remote("B1", "", "2999-01-15", 900)]);
    b.checkpoint().unwrap();
    a.checkpoint().unwrap();
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(bank_ids(&a, acc_a), ["B1"]);
    assert_eq!(rows_total(&a), 1);
    assert!(rights(&a)[0].2);
    // the other direction: the unnumbered side must not blank the number out
    let (a2, b2) = merge_pair("planned-merge-number-back");
    let acc_b2 = account_id(&b2);
    reconcile(&b2, acc_b2, &[remote("B1", "", "2999-01-15", 900)]);
    a2.checkpoint().unwrap();
    b2.merge_peer_snapshot(a2.file_path()).unwrap();
    assert_eq!(bank_ids(&b2, acc_b2), ["B1"]);
    assert!(rights(&b2)[0].1);
}

#[test]
fn the_same_bank_order_under_two_ids_is_merged_into_one_row() {
    // `a` placed E1 and the bank numbered it; `b` fetched the same order as "bank-B1"
    let a = vault("planned-merge-twoids-a");
    let b = vault("planned-merge-twoids-b");
    let (acc_a, acc_b) = (account(&a, "Giro"), account(&b, "Giro"));
    a.record_planned_transfer(acc_a, &job("E1", Some("2999-01-15"), 900))
        .unwrap();
    reconcile(&a, acc_a, &[remote("B1", "", "2999-01-15", 900)]);
    reconcile(&b, acc_b, &[remote("B1", "", "2999-01-15", 900)]);
    b.checkpoint().unwrap();
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(
        (rows_total(&a), a.count_planned_payments().unwrap()),
        (1, 1)
    );
    // and it stays one order when it is settled on either side
    reconcile(&a, acc_a, &[]);
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(
        (rows_total(&a), a.count_planned_payments().unwrap()),
        (1, 0)
    );
}

#[test]
fn merge_from_a_vault_of_schema_71_keeps_numbers_and_leaves_rows_open() {
    let v = vault("planned-merge-v71");
    let acc = account(&v, "Giro");
    reconcile(&v, acc, &[remote("B1", "", "2999-01-15", 900)]);
    let db = v.db().unwrap();
    // `other` written before step 74: no bank_order_id, can_change, can_delete
    db.execute_batch(
        "ATTACH ':memory:' AS other;
         CREATE TABLE other.planned_transfers (
            id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL,
            end_to_end_id TEXT NOT NULL UNIQUE, execution_date TEXT NOT NULL,
            recipient_name TEXT NOT NULL DEFAULT '', recipient_iban TEXT NOT NULL DEFAULT '',
            amount_cents INTEGER NOT NULL, purpose TEXT NOT NULL DEFAULT '',
            created_ms INTEGER NOT NULL DEFAULT 0, kind TEXT NOT NULL DEFAULT 'transfer',
            settled_ms INTEGER);
         INSERT INTO other.planned_transfers(account_id, end_to_end_id, execution_date, amount_cents)
            VALUES (1, 'bank-B1', '2999-01-15', 900), (1, 'E9', '2999-03-01', 50);",
    )
    .unwrap();
    let map = std::collections::HashMap::from([(1i64, acc)]);
    super::merge_attached(&db, &map).unwrap();
    drop(db);
    assert_eq!(bank_ids(&v, acc), ["B1", ""]);
    assert_eq!(settled_count(&v), 0);
}

// --- orders placed here and not confirmed by the bank yet ---

fn open_unnumbered(v: &Vault, acc: i64) -> i64 {
    v.db()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM planned_transfers
             WHERE account_id = ?1 AND end_to_end_id = 'E1' AND bank_order_id = ''
               AND settled_ms IS NULL",
            [acc],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_local_order_the_bank_has_not_confirmed_survives_every_fetch() {
    let v = vault("planned-unconfirmed-fetch");
    let a = account(&v, "Giro");
    v.record_planned_transfer(a, &job("E1", Some("2999-01-15"), 85_000))
        .unwrap();
    // a complete list with only other orders: different amount, date and payee
    reconcile(&v, a, &[remote("B9", "", "2999-02-01", 1_000)]);
    assert_eq!(open_unnumbered(&v, a), 1);
    assert_eq!(v.count_planned_payments().unwrap(), 2);
    // an empty one, and the same again
    reconcile(&v, a, &[]);
    reconcile(&v, a, &[]);
    assert_eq!(open_unnumbered(&v, a), 1);
    // another account's list never touches it
    let other = account(&v, "Zweit");
    reconcile(&v, other, &[remote("B1", "", "2999-01-15", 85_000)]);
    assert_eq!(open_unnumbered(&v, a), 1);
    // the numbered order that is gone was settled; the unconfirmed one is still listed
    assert_eq!(
        v.list_planned_payments(None, Some("2999-01-31".into()), vec![a])
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_local_order_the_bank_has_not_confirmed_survives_a_vault_merge() {
    let (a, b) = merge_pair("planned-unconfirmed-merge");
    let acc = account_id(&a);
    // `b` fetched in the meantime and the bank does not know E1 (yet)
    reconcile(&b, account_id(&b), &[remote("B9", "", "2999-02-01", 1_000)]);
    b.checkpoint().unwrap();
    a.checkpoint().unwrap();
    a.merge_peer_snapshot(b.file_path()).unwrap();
    assert_eq!(open_unnumbered(&a, acc), 1);
    assert_eq!(a.count_planned_payments().unwrap(), 2);
    b.merge_peer_snapshot(a.file_path()).unwrap();
    assert_eq!(open_unnumbered(&b, account_id(&b)), 1);
    assert_eq!(b.count_planned_payments().unwrap(), 2);
}

#[test]
fn an_incomplete_list_updates_the_orders_read_and_settles_nothing() {
    use crate::connectors::{FetchResult, RemoteAccount, store_fetch};
    use crate::models::{AccountKind, ConnectorKind};
    // #3660: the bank delivers 4712 again but cannot be read completely; 4711 stays open
    let v = vault("planned-remote-partial");
    let kind = ConnectorKind::FinTsGeneric;
    let conn = v
        .add_bank_connection(kind, String::new(), "login".into())
        .unwrap();
    let giro = || RemoteAccount {
        external_ref: "x".into(),
        name: "Giro".into(),
        kind: AccountKind::Checking,
        currency: "EUR".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        balance_cents: 0,
        balance_date: "2026-12-01".into(),
    };
    let complete = FetchResult {
        accounts: vec![giro()],
        scheduled_transfers: vec![
            remote("4711", "", "2999-01-15", 50_000),
            remote("4712", "", "2999-02-15", 60_000),
        ],
        scheduled_transfers_fetched: vec!["x".into()],
        ..Default::default()
    };
    store_fetch(&v, kind, conn, complete).unwrap();
    let partial = FetchResult {
        accounts: vec![giro()],
        scheduled_transfers: vec![remote("4712", "", "2999-02-15", 65_000)],
        ..Default::default()
    };
    store_fetch(&v, kind, conn, partial).unwrap();
    let mut rows: Vec<(String, i64)> = v
        .list_planned_payments(None, None, vec![])
        .unwrap()
        .into_iter()
        .map(|p| (p.date, p.amount_cents))
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("2999-01-15".to_string(), -50_000),
            ("2999-02-15".to_string(), -65_000)
        ]
    );
}
