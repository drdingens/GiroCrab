//! Scheduled transfers the bank lists as open stay open when a booking of the same fetch only
//! looks like them (#3660).

use super::*;
use crate::vault::Vault;

fn giro() -> RemoteAccount {
    RemoteAccount {
        external_ref: "x".into(),
        name: "Giro".into(),
        kind: AccountKind::Checking,
        currency: "EUR".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        balance_cents: 0,
        balance_date: "2026-12-01".into(),
    }
}

fn order(order_id: &str, end_to_end_id: &str) -> RemoteScheduledTransfer {
    RemoteScheduledTransfer {
        account_ref: "x".into(),
        order_id: order_id.into(),
        end_to_end_id: end_to_end_id.into(),
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        amount_cents: 50_000,
        purpose: "Miete".into(),
        execution_date: "2999-01-15".into(),
        can_change: true,
        can_delete: true,
    }
}

/// 500 € to the payee of [`order`]. Dated far ahead: it must not lie before the day the order
/// was stored.
fn payment(external_id: &str, end_to_end_id: &str) -> RemoteTransaction {
    RemoteTransaction {
        account_ref: "x".into(),
        external_id: external_id.into(),
        booking_date: "2999-01-02".into(),
        value_date: "2999-01-02".into(),
        amount_cents: -50_000,
        currency: "EUR".into(),
        counterparty: "Vermieter".into(),
        counterparty_iban: "DE89370400440532013000".into(),
        end_to_end_id: end_to_end_id.into(),
        ..Default::default()
    }
}

fn fetched(
    orders: Vec<RemoteScheduledTransfer>,
    transactions: Vec<RemoteTransaction>,
) -> FetchResult {
    FetchResult {
        accounts: vec![giro()],
        scheduled_transfers: orders,
        scheduled_transfers_fetched: vec!["x".into()],
        transactions,
        ..Default::default()
    }
}

/// Open orders after a fetch that lists `order` and brings `transaction`.
fn open_after(order: RemoteScheduledTransfer, transaction: RemoteTransaction) -> u32 {
    let dir = crate::test_support::TempDir::new("girocrab-scheduled-confirmed");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().into_owned(),
        vec![7u8; 32],
    )
    .unwrap();
    let kind = ConnectorKind::FinTsGeneric;
    let conn = v
        .add_bank_connection(kind, String::new(), "login".into())
        .unwrap();
    store_fetch(&v, kind, conn, fetched(vec![order.clone()], vec![])).unwrap();
    assert_eq!(v.count_planned_payments().unwrap(), 1);
    store_fetch(&v, kind, conn, fetched(vec![order], vec![transaction])).unwrap();
    v.count_planned_payments().unwrap()
}

#[test]
fn another_payment_to_the_same_payee_leaves_a_confirmed_order_open() {
    assert_eq!(open_after(order("4711", ""), payment("t1", "")), 1);
    // without an order id, too
    assert_eq!(open_after(order("", ""), payment("t1", "")), 1);
}

#[test]
fn the_order_s_own_reference_still_settles_it() {
    assert_eq!(open_after(order("4711", "E1"), payment("t1", "E1")), 0);
}
