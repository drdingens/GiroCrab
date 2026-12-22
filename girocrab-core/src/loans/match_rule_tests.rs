use super::*;
use crate::loans::tests::{balance, seed, setup, temp_vault};
use crate::models::AccountKind;

fn offline(v: &Vault) -> i64 {
    v.create_offline_loan("Hausdarlehen".into(), "EUR".into(), 200_000_00, 150_000_00)
        .unwrap()
}

fn row(v: &Vault, id: i64) -> Option<(String, i64)> {
    stored(&v.db().unwrap(), id).unwrap()
}

fn set_stamp(v: &Vault, id: i64, ms: i64) {
    v.db()
        .unwrap()
        .execute(
            "UPDATE loan_match_rules SET updated_ms = ?2 WHERE account_id = ?1",
            params![id, ms],
        )
        .unwrap();
}

#[test]
fn an_offline_loan_stores_reads_and_clears_its_expression() {
    let (v, _d) = temp_vault();
    let id = offline(&v);
    assert_eq!(v.loan_match_expr(id).unwrap(), "");
    v.set_loan_match_expr(id, String::new()).unwrap();
    assert_eq!(row(&v, id), None);
    assert!(v.set_loan_match_expr(id, "(Autobank".into()).is_err());
    v.set_loan_match_expr(id, " Autobank ".into()).unwrap();
    assert_eq!(v.loan_match_expr(id).unwrap(), "Autobank");
    assert!(!is_manual_loan(&v.db().unwrap(), id).unwrap());
    let s1 = row(&v, id).unwrap().1;
    v.set_loan_match_expr(id, "Autobank".into()).unwrap();
    assert_eq!(row(&v, id).unwrap().1, s1);
    // clearing keeps a row with a newer stamp, so it travels
    v.set_loan_match_expr(id, String::new()).unwrap();
    let (expr, s2) = row(&v, id).unwrap();
    assert_eq!((expr.as_str(), s2 > s1), ("", true));
}

#[test]
fn a_manual_loan_keeps_its_expression_in_the_setup() {
    let (v, _d) = temp_vault();
    let id = v
        .create_manual_loan(setup("2026-08-01", 8_400_00, None, "Autobank"))
        .unwrap();
    assert_eq!(v.loan_match_expr(id).unwrap(), "Autobank");
    assert!(matches!(
        v.set_loan_match_expr(id, "Hausbank".into()),
        Err(CoreError::InvalidInput { .. })
    ));
    assert_eq!(row(&v, id), None);
    let cash = v
        .create_offline_account("Kasse".into(), AccountKind::Cash, "EUR".into(), 0)
        .unwrap();
    for r in [
        v.set_loan_match_expr(cash, "Autobank".into()),
        v.loan_match_expr(cash).map(|_| ()),
    ] {
        assert!(matches!(r, Err(CoreError::NotFound { .. })));
    }
}

fn merge(into: &Vault, from: &crate::test_support::TempDir) {
    let p = from.join("loans.db").to_string_lossy().to_string();
    into.merge_other_vault(p, vec![7u8; 32]).unwrap();
}

#[test]
fn the_newer_expression_wins_a_merge_and_clearing_travels() {
    let (a, pa) = temp_vault();
    let ida = offline(&a);
    a.set_loan_match_expr(ida, "Autobank".into()).unwrap();
    set_stamp(&a, ida, 100);
    let (b, pb) = temp_vault();
    merge(&b, &pa);
    let idb: i64 = b
        .db()
        .unwrap()
        .query_row(
            "SELECT id FROM accounts WHERE name = 'Hausdarlehen' AND deleted_ms IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(row(&b, idb), Some(("Autobank".into(), 100)));

    b.set_loan_match_expr(idb, String::new()).unwrap();
    set_stamp(&b, idb, 200);
    merge(&a, &pb);
    assert_eq!(row(&a, ida), Some((String::new(), 200)));
    // an older row does not bring the expression back
    merge(&b, &pa);
    assert_eq!(row(&b, idb), Some((String::new(), 200)));

    // equal stamps keep each side's own row
    a.set_loan_match_expr(ida, "Hausbank".into()).unwrap();
    set_stamp(&a, ida, 200);
    merge(&b, &pa);
    assert_eq!(row(&b, idb), Some((String::new(), 200)));
}

fn links(v: &Vault) -> Vec<(i64, i64, bool)> {
    let mut l: Vec<_> = v
        .list_loan_links()
        .unwrap()
        .into_iter()
        .map(|l| (l.transaction_id, l.loan_account_id, l.by_rule))
        .collect();
    l.sort();
    l
}

#[test]
fn the_expression_links_payments_and_leaves_the_balance() {
    let (v, _d) = temp_vault();
    let (_, rates, _) = seed(&v);
    let id = offline(&v);
    let before = balance(&v, id);
    v.set_loan_match_expr(id, "Kreditvertrag".into()).unwrap();
    let want: Vec<_> = rates.iter().map(|r| (*r, id, true)).collect();
    assert_eq!(links(&v), want);
    assert_eq!(balance(&v, id), before);

    // unlinked by hand, a payment stays out
    v.set_booking_loan(rates[0], None).unwrap();
    v.set_loan_match_expr(id, "Autobank".into()).unwrap();
    assert_eq!(links(&v), want[1..]);
    // a cleared expression takes its links away
    v.set_loan_match_expr(id, String::new()).unwrap();
    assert!(links(&v).is_empty());
}

#[test]
fn a_payment_several_loans_match_stays_open() {
    let (v, _d) = temp_vault();
    let (_, rates, _) = seed(&v);
    let manual = v
        .create_manual_loan(setup("2026-07-01", 8_400_00, None, "Kreditvertrag"))
        .unwrap();
    let id = offline(&v);
    // the manual loan took them first: a new expression leaves its links
    v.set_loan_match_expr(id, "Autobank".into()).unwrap();
    assert!(links(&v).iter().all(|l| l.1 == manual));

    // re-derived, they match both and stay open, also for the manual loan
    v.update_manual_loan(manual, setup("2026-07-01", 8_400_00, None, "Kreditvertrag"))
        .unwrap();
    assert!(links(&v).is_empty());
    assert_eq!(balance(&v, manual).0, -8_400_00);
    // the editor's preview counts them as saving does: not at all (Codex 21.12.2026)
    let preview = v
        .preview_manual_loan(
            Some(manual),
            setup("2026-07-01", 8_400_00, None, "Kreditvertrag"),
            10,
        )
        .unwrap();
    assert_eq!(preview.status.payment_count, 0);
    // the user decides by hand
    v.set_booking_loan(rates[0], Some(id)).unwrap();
    assert_eq!(links(&v), vec![(rates[0], id, false)]);
}

/// Codex review 21.12.2026: removing a split from a booking an offline or bank loan's
/// expression matches relinks it without asking for the manual loan setup it has not.
#[test]
fn removing_a_split_relinks_to_an_offline_loan_without_an_error() {
    let (v, _d) = temp_vault();
    let (_, rates, _) = seed(&v);
    let id = offline(&v);
    let part = |amount_cents| crate::models::TransactionSplitInput {
        uuid: None,
        category_id: None,
        amount_cents,
        note: String::new(),
    };
    v.set_transaction_splits(rates[0], vec![part(-200_00), part(-100_00)])
        .unwrap();
    v.set_loan_match_expr(id, "Kreditvertrag".into()).unwrap();
    v.replace_split_with_category(rates[0], None).unwrap();
    assert!(links(&v).contains(&(rates[0], id, true)));
}

/// Codex review 21.12.2026: an expression cleared on the other device takes its links away here.
#[test]
fn a_cleared_expression_from_the_other_device_unlinks_here() {
    let (a, pa) = temp_vault();
    let (_, rates, _) = seed(&a);
    let ida = offline(&a);
    a.set_loan_match_expr(ida, "Kreditvertrag".into()).unwrap();
    set_stamp(&a, ida, 100);
    assert_eq!(links(&a).len(), rates.len());
    let (b, pb) = temp_vault();
    merge(&b, &pa);
    let idb: i64 = b
        .db()
        .unwrap()
        .query_row("SELECT account_id FROM loan_match_rules", [], |r| r.get(0))
        .unwrap();
    b.set_loan_match_expr(idb, String::new()).unwrap();
    set_stamp(&b, idb, 200);
    merge(&a, &pb);
    assert_eq!(row(&a, ida), Some((String::new(), 200)));
    assert!(links(&a).is_empty(), "{:?}", links(&a));
}

/// Codex review of 22.12.2026: the bank loan's rule must not claim the rates before the manual
/// loan of the other vault, whose rule matches them too, has arrived.
#[test]
fn a_merge_leaves_payments_two_loans_match_open() {
    let (a, pa) = temp_vault();
    seed(&a);
    a.create_manual_loan(setup("2026-07-01", 8_400_00, None, "Kreditvertrag"))
        .unwrap();
    let ida = offline(&a);
    a.set_loan_match_expr(ida, "Autobank".into()).unwrap();
    a.db()
        .unwrap()
        .execute("DELETE FROM loan_links", [])
        .unwrap();
    crate::loans::apply_loan_rules(&a.db().unwrap()).unwrap();
    assert!(links(&a).is_empty());
    let (b, _pb) = temp_vault();
    merge(&b, &pa);
    assert!(links(&b).is_empty(), "{:?}", links(&b));
}

/// The preview leaves out what saving leaves out: a payment taken off the bank loan by hand is
/// free for the manual one.
#[test]
fn the_preview_minds_an_exclusion_from_the_other_loan() {
    let (v, _d) = temp_vault();
    seed(&v);
    let id = offline(&v);
    v.set_loan_match_expr(id, "Autobank".into()).unwrap();
    v.db()
        .unwrap()
        .execute(
            "UPDATE loan_links SET source = 'excluded' WHERE loan_account_id = ?1",
            [id],
        )
        .unwrap();
    let s = setup("2026-07-01", 8_400_00, None, "Kreditvertrag");
    let preview = v.preview_manual_loan(None, s.clone(), 10).unwrap();
    let manual = v.create_manual_loan(s).unwrap();
    let linked = links(&v).iter().filter(|l| l.1 == manual).count();
    assert_eq!(preview.match_count as usize, linked);
    assert_eq!(linked, 3);
}
