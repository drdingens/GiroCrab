use std::sync::Arc;

use rusqlite::params;

use super::*;
use crate::error::CoreError;
use crate::models::{AccountKind, BookingFilter, BookingScope, ConnectorKind, SepaTransferRequest};
use crate::vault::Vault;

#[test]
fn dkb_offers_fints_and_one_psd2_access_with_or_without_live_catalog() {
    use super::bank_directory::{BankAccessMode, Psd2Bank, search_banks};

    let live_dkb = Psd2Bank {
        name: "DKB".into(),
        country: "DE".into(),
        aspsp: "DKB".into(),
        connector: None,
        live: true,
        tested: String::new(),
    };
    for live_catalog in [vec![], vec![live_dkb]] {
        let banks = search_banks("DKB".into(), live_catalog, 10);
        let fints = banks
            .iter()
            .find(|bank| bank.mode == BankAccessMode::FinTs && bank.blz == "12030000")
            .expect("existing DKB FinTS access");
        let psd2: Vec<_> = banks
            .iter()
            .filter(|bank| bank.mode == BankAccessMode::Psd2)
            .collect();
        assert_eq!(psd2.len(), 1);
        let bank = psd2[0];
        assert_eq!(bank.name, fints.name);
        assert_eq!(bank.id, "psd2:DE:DKB");
        assert_eq!(bank.aspsp, "DKB");
        assert_eq!(bank.country, "DE");
        assert_eq!(bank.connector, None);
        assert!(bank.tested.is_empty());
    }
    // The assistant searches again using the selected FinTS entry's full name.
    let banks = search_banks("DKB (Deutsche Kreditbank)".into(), vec![], 10);
    assert!(banks.iter().any(|bank| bank.id == "psd2:DE:DKB"));
}

#[test]
fn errors_after_submit_leave_outcome_unknown() {
    use super::{CoreError, error_leaves_outcome_unknown as unknown};
    assert!(unknown(&CoreError::Network {
        message: "x".into()
    }));
    assert!(unknown(&CoreError::Protocol {
        message: "x".into()
    }));
    assert!(!unknown(&CoreError::Authentication {
        message: "x".into()
    }));
    assert!(!unknown(&CoreError::InvalidInput {
        message: "x".into()
    }));
}

#[test]
fn store_fetch_matches_depot_holdings_without_iban() {
    let p_dir = crate::test_support::TempDir::new("girocrab-depot");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
        .unwrap();
    let mk = |r: &str| RemoteHolding {
        classification: Default::default(),
        direct_crypto: false,

        account_ref: r.into(),
        holding: crate::models::Holding {
            isin: "DE0001234567".into(),
            name: "X".into(),
            quantity: 2.0,
            value_cents: 100,
            ..Default::default()
        },
    };
    let fetch = |hold_ref: &str| FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "0012345678".into(),
            name: "Depot".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: "0012345678".into(),
            currency: "EUR".into(),
            kind: AccountKind::Brokerage,
            balance_cents: 5000,
            balance_date: "2026-11-10".into(),
        }],
        holdings: vec![mk(hold_ref)],
        ..Default::default()
    };
    // differently formatted ref (no leading zeros) and an unknown ref (single-depot fallback)
    for r in ["12345678", "unknown"] {
        store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(r)).unwrap();
        let acc = v.list_accounts().unwrap().pop().unwrap();
        assert_eq!(v.list_holdings(acc.id).unwrap().len(), 1, "ref {r}");
    }
}

#[test]
fn store_fetch_keeps_stored_purchase_price_when_fetch_has_none() {
    let p_dir = crate::test_support::TempDir::new("girocrab-depot-purchase");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
        .unwrap();
    let fetch = |isin: &str, price: i64, purchase: i64| FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "0012345678".into(),
            name: "Depot".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: "0012345678".into(),
            currency: "EUR".into(),
            kind: AccountKind::Brokerage,
            balance_cents: 5000,
            balance_date: "2026-11-10".into(),
        }],
        holdings: vec![RemoteHolding {
            classification: Default::default(),
            direct_crypto: false,
            account_ref: "0012345678".into(),
            holding: crate::models::Holding {
                isin: isin.into(),
                name: "X".into(),
                quantity: 2.0,
                current_price_cents: price,
                purchase_price_cents: purchase,
                value_cents: price * 2,
                ..Default::default()
            },
        }],
        ..Default::default()
    };
    // synthetic data: stored purchase price (as after an import), then a fetch without one
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0001234567", 100, 80),
    )
    .unwrap();
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0001234567", 120, 0),
    )
    .unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.current_price_cents, 120, "price is updated");
    assert_eq!(h.purchase_price_cents, 80, "purchase price is kept");
    // a purchase price the fetch brings wins
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0001234567", 130, 90),
    )
    .unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 90);
    // another position does not inherit it
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0007654321", 50, 0),
    )
    .unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 0);
}

#[test]
fn store_fetch_matches_stored_purchase_price_by_wkn_when_isin_is_missing() {
    let p_dir = crate::test_support::TempDir::new("girocrab-depot-purchase-wkn");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
        .unwrap();
    let fetch = |isin: &str, wkn: &str, price: i64, purchase: i64| FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "0012345678".into(),
            name: "Depot".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: "0012345678".into(),
            currency: "EUR".into(),
            kind: AccountKind::Brokerage,
            balance_cents: 5000,
            balance_date: "2026-11-10".into(),
        }],
        holdings: vec![RemoteHolding {
            classification: Default::default(),
            direct_crypto: false,
            account_ref: "0012345678".into(),
            holding: crate::models::Holding {
                isin: isin.into(),
                wkn: wkn.into(),
                name: "X".into(),
                quantity: 2.0,
                current_price_cents: price,
                purchase_price_cents: purchase,
                value_cents: price * 2,
                ..Default::default()
            },
        }],
        ..Default::default()
    };
    // synthetic data: stored without ISIN (as after an import), fetch brings the ISIN
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("", "A0TEST", 100, 80),
    )
    .unwrap();
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0001234567", "A0TEST", 120, 0),
    )
    .unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.isin, "DE0001234567");
    assert_eq!(h.purchase_price_cents, 80, "kept via WKN");
    // two different non-empty ISINs never match via the WKN
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch("DE0007654321", "A0TEST", 50, 0),
    )
    .unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 0);
}

#[test]
fn store_fetch_keeps_no_purchase_price_when_stored_rows_disagree_or_currency_changes() {
    let p_dir = crate::test_support::TempDir::new("girocrab-depot-purchase-ambiguous");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
        .unwrap();
    // every row: same ISIN, (currency, purchase price) as given
    let fetch = |rows: &[(&str, i64)]| FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "0012345678".into(),
            name: "Depot".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: "0012345678".into(),
            currency: "EUR".into(),
            kind: AccountKind::Brokerage,
            balance_cents: 5000,
            balance_date: "2026-11-10".into(),
        }],
        holdings: rows
            .iter()
            .map(|&(currency, purchase)| RemoteHolding {
                classification: Default::default(),
                direct_crypto: false,
                account_ref: "0012345678".into(),
                holding: crate::models::Holding {
                    isin: "DE0001234567".into(),
                    name: "X".into(),
                    quantity: 1.0,
                    current_price_cents: 100,
                    purchase_price_cents: purchase,
                    value_cents: 100,
                    currency: currency.into(),
                    ..Default::default()
                },
            })
            .collect(),
        ..Default::default()
    };
    // synthetic data: two stored rows of one ISIN with different purchase prices
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch(&[("EUR", 80), ("EUR", 95)]),
    )
    .unwrap();
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch(&[("EUR", 0), ("EUR", 0)]),
    )
    .unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    let held = v.list_holdings(acc.id).unwrap();
    assert_eq!(held.len(), 2);
    assert!(
        held.iter().all(|h| h.purchase_price_cents == 0),
        "ambiguous: nothing is kept"
    );
    // a stored row with a price next to one without is ambiguous too
    store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch(&[("EUR", 80), ("EUR", 0)]),
    )
    .unwrap();
    store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(&[("EUR", 0)])).unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 0);
    // a stored USD purchase price is not carried over to an EUR position
    store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(&[("USD", 80)])).unwrap();
    store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(&[("EUR", 0)])).unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 0, "currency changed");
    assert_eq!(h.native_purchase_price_cents, None);
    // the same currency keeps it
    store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(&[("EUR", 80)])).unwrap();
    store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(&[("EUR", 0)])).unwrap();
    let h = v.list_holdings(acc.id).unwrap().pop().unwrap();
    assert_eq!(h.purchase_price_cents, 80);
}

#[test]
fn refreshes_only_unedited_transfer_status_purposes() {
    let dir = crate::test_support::TempDir::new("girocrab-tr-transfer-purpose");
    let vault = Vault::open(dir.join("v.db").to_string_lossy().into_owned(), vec![7; 32]).unwrap();
    let kind = ConnectorKind::TradeRepublic;
    let connection = vault
        .add_bank_connection(kind, String::new(), "synthetic-login".into())
        .unwrap();
    let fetch = |purposes: [&str; 4]| FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "tr:cash".into(),
            name: "Testkonto".into(),
            kind: AccountKind::Checking,
            currency: "EUR".into(),
            balance_date: "2026-12-05".into(),
            iban: String::new(),
            owner: String::new(),
            account_number: String::new(),
            balance_cents: 0,
        }],
        transactions: purposes
            .into_iter()
            .enumerate()
            .map(|(index, purpose)| RemoteTransaction {
                account_ref: "tr:cash".into(),
                external_id: format!("synthetic-transfer-{index}"),
                booking_date: "2026-12-05".into(),
                value_date: "2026-12-05".into(),
                amount_cents: -4000 - index as i64,
                currency: "EUR".into(),
                counterparty: "Test Gegenpartei".into(),
                purpose: purpose.into(),
                booking_text: "Gesendet".into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    store_fetch(
        &vault,
        kind,
        connection,
        fetch(["Gesendet", "Gesendet", "Vorhandener Zweck", "Gesendet"]),
    )
    .unwrap();
    vault
        .db()
        .unwrap()
        .execute(
            "UPDATE transactions SET text_ms = 1, note = 'Eigene Notiz'
         WHERE external_id = 'synthetic-transfer-1'",
            [],
        )
        .unwrap();
    let rows = || {
        let db = vault.db().unwrap();
        let mut query = db
            .prepare(
                "SELECT id, purpose, note FROM transactions
             WHERE deleted_ms IS NULL ORDER BY external_id",
            )
            .unwrap();
        query
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before = rows();
    for _ in 0..2 {
        let summary = store_fetch(
            &vault,
            kind,
            connection,
            fetch([
                "Rechnung Test 2588",
                "Banktext",
                "Anderer Banktext",
                "Gesendet",
            ]),
        )
        .unwrap();
        assert_eq!(summary.transactions_imported, 0);
    }
    let mut expected = before;
    expected[0].1 = "Rechnung Test 2588".into();
    assert_eq!(rows(), expected);
}

#[test]
fn history_bookings_arrive_checked_and_stored_documents_get_linked() {
    let p_dir = crate::test_support::TempDir::new("girocrab-history-docs");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(
            ConnectorKind::TradeRepublic,
            String::new(),
            "+491701234567".into(),
        )
        .unwrap();
    let account = RemoteAccount {
        external_ref: "tr:cash".into(),
        name: "Verrechnungskonto".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 1000,
        balance_date: "2026-11-10".into(),
    };
    let doc = |bytes: &[u8], booking: Option<&str>| crate::documents::RemoteDocument {
        delivered: String::new(),
        account_ref: "tr:cash".into(),
        booking_external_id: booking.map(str::to_string),
        title: "Abrechnung – Beispiel".into(),
        doc_type: "abrechnung".into(),
        mime_type: "application/pdf".into(),
        file_name: "a.pdf".into(),
        bytes: bytes.to_vec(),
        source_url: "https://example.invalid/doc/1".into(),
        date: "2024-05-02".into(),
    };
    // first the PDF alone (its booking is older than the sync window of that time)
    let first = FetchResult {
        accounts: vec![account.clone()],
        documents: vec![doc(b"%PDF-1.4 test", None)],
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::TradeRepublic, conn, first).unwrap();
    assert_eq!(s.documents_imported, 1);
    let docs = v.list_all_documents(Default::default()).unwrap();
    assert!(docs.iter().all(|d| d.booking_id.is_none()));

    // later the history pass brings the booking (as checked) and the link-only document
    let booking = RemoteTransaction {
        account_ref: "tr:cash".into(),
        external_id: "item-1".into(),
        booking_date: "2024-05-02".into(),
        value_date: "2024-05-02".into(),
        amount_cents: -7500,
        currency: "EUR".into(),
        counterparty: "Beispiel".into(),
        checked: true,
        ..Default::default()
    };
    let second = || FetchResult {
        accounts: vec![account.clone()],
        transactions: vec![booking.clone()],
        documents: vec![doc(&[], Some("item-1"))],
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::TradeRepublic, conn, second()).unwrap();
    assert_eq!(
        s.documents_imported, 0,
        "a link-only document is no new document"
    );
    assert_eq!(
        v.list_accounts().unwrap().pop().unwrap().new_count,
        0,
        "history is not new"
    );
    let docs = v.list_all_documents(Default::default()).unwrap();
    assert_eq!(docs.len(), 1);
    let doc_id = docs[0].id;
    assert!(
        docs[0].booking_id.is_some(),
        "the stored document is linked now"
    );
    v.link_document(doc_id, None).unwrap();
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, second()).unwrap();
    assert_eq!(
        v.list_all_documents(Default::default()).unwrap()[0].booking_id,
        None,
        "replaying an already stored booking does not restore a manual unlink"
    );
}

/// The document pass can reach a known receipt only in a later sync than its booking (#1660).
#[test]
fn a_known_receipt_reached_later_links_to_its_booking_unless_unlinked() {
    let p_dir = crate::test_support::TempDir::new("girocrab-history-docs-later");
    let v = Vault::open(
        p_dir.join("v.db").to_string_lossy().into_owned(),
        vec![3u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    let mut base = fetch_with_document();
    let account = base.accounts.remove(0);
    let doc = |bytes: &[u8], booking: Option<&str>, url: &str| crate::documents::RemoteDocument {
        booking_external_id: booking.map(str::to_string),
        bytes: bytes.to_vec(),
        source_url: url.into(),
        ..base.documents[0].clone()
    };
    let booking = |id: &str| RemoteTransaction {
        account_ref: "tr:cash".into(),
        external_id: id.into(),
        booking_date: "2024-05-02".into(),
        value_date: "2024-05-02".into(),
        amount_cents: -7500,
        currency: "EUR".into(),
        counterparty: "Beispiel".into(),
        checked: true,
        ..Default::default()
    };
    let store = |transactions: Vec<RemoteTransaction>, documents| {
        let fetched = FetchResult {
            accounts: vec![account.clone()],
            transactions,
            documents,
            ..Default::default()
        };
        store_fetch(&v, ConnectorKind::TradeRepublic, conn, fetched).unwrap();
    };
    // both receipts stored without a booking, then both bookings arrive while the pass is full
    store(
        vec![],
        vec![
            doc(b"%PDF-1.4 a", None, "tr:doc:a"),
            doc(b"%PDF-1.4 b", None, "tr:doc:b"),
            doc(b"%PDF-1.4 c", None, "tr:doc:c"),
        ],
    );
    store(
        vec![booking("item-a"), booking("item-b"), booking("item-c")],
        vec![],
    );
    let docs = v.list_all_documents(Default::default()).unwrap();
    let id_of = |url: &str| docs.iter().find(|d| d.source_url == url).unwrap().id;
    let (a, b) = (id_of("tr:doc:a"), id_of("tr:doc:b"));
    let booking_a = v
        .list_all_documents(Default::default())
        .unwrap()
        .iter()
        .find(|d| d.id == a)
        .and_then(|d| d.booking_id);
    assert_eq!(booking_a, None, "no link without the receipt in the fetch");
    // the user unlinks receipt b from a booking it was put to by hand
    let other = v.list_accounts().unwrap()[0].id;
    let any_booking: i64 = v
        .db()
        .unwrap()
        .query_row(
            "SELECT id FROM transactions WHERE account_id = ?1 ORDER BY id LIMIT 1",
            [other],
            |r| r.get(0),
        )
        .unwrap();
    v.link_document(b, Some(any_booking)).unwrap();
    v.link_document(b, None).unwrap();
    // a later pass reaches the known receipts (link-only, no bytes); c is no longer remembered
    // as known and comes downloaded again
    store(
        vec![],
        vec![
            doc(&[], Some("item-a"), "tr:doc:a"),
            doc(&[], Some("item-b"), "tr:doc:b"),
            doc(b"%PDF-1.4 c", Some("item-c"), "tr:doc:c"),
        ],
    );
    let docs = v.list_all_documents(Default::default()).unwrap();
    let linked = |id: i64| docs.iter().find(|d| d.id == id).unwrap().booking_id;
    assert!(
        linked(a).is_some(),
        "the booking of an earlier sync gets its receipt"
    );
    assert_eq!(linked(b), None, "a manual unlink stays");
    let c = id_of("tr:doc:c");
    assert!(
        linked(c).is_some(),
        "a receipt downloaded again gets its link"
    );
    assert_eq!(docs.len(), 3, "the copy is not stored twice");
}

#[test]
fn unread_depot_keeps_its_positions_and_value() {
    // A sync that could not read the depot (Trade Republic: portfolio request failed)
    // still lists the account, with a placeholder balance of 0.
    let p_dir = crate::test_support::TempDir::new("girocrab-depot-unread");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    let depot = |balance_cents: i64| RemoteAccount {
        external_ref: "tr:depot".into(),
        name: "Depot".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Brokerage,
        balance_cents,
        balance_date: "2026-11-10".into(),
    };
    let holding = RemoteHolding {
        account_ref: "tr:depot".into(),
        holding: crate::models::Holding {
            isin: "DE0001234567".into(),
            name: "X".into(),
            quantity: 2.0,
            value_cents: 5000,
            ..Default::default()
        },
        ..Default::default()
    };
    let read = FetchResult {
        accounts: vec![depot(5000)],
        holdings: vec![holding],
        holdings_fetched: vec!["tr:depot".into()],
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, read).unwrap();

    let unread = FetchResult {
        accounts: vec![depot(0)],
        balances_unknown: vec!["tr:depot".into()],
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, unread).unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    assert_eq!(acc.balance_cents, 5000);
    assert_eq!(v.list_holdings(acc.id).unwrap().len(), 1);

    // read and empty: everything was sold
    let sold = FetchResult {
        accounts: vec![depot(0)],
        holdings_fetched: vec!["tr:depot".into()],
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, sold).unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    assert_eq!(acc.balance_cents, 0);
    assert!(v.list_holdings(acc.id).unwrap().is_empty());
}

#[test]
fn fetch_warnings_name_accounts_by_their_stored_name() {
    // #1083: a FinTS failure names the account by its IBAN; the summary uses
    // the name the account carries here (renamed by the user), never the IBAN.
    let p_dir = crate::test_support::TempDir::new("girocrab-fetch-warnings");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(
            ConnectorKind::FinTsGeneric,
            "fints:50010517".into(),
            "login".into(),
        )
        .unwrap();
    let iban = "DE02120300000000202051";
    let account = |balance_cents: i64| RemoteAccount {
        external_ref: iban.into(),
        name: "Verrechnungskonto".into(),
        owner: String::new(),
        iban: iban.into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents,
        balance_date: "2026-11-10".into(),
    };
    let first = FetchResult {
        accounts: vec![account(250_00)],
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::FinTsGeneric, conn, first).unwrap();
    assert!(s.warnings.is_empty());
    assert!(s.hints.is_empty());
    let id = v.list_accounts().unwrap().pop().unwrap().id;
    v.rename_account(id, "Cash".into()).unwrap();

    let failed = FetchResult {
        accounts: vec![account(0)],
        balances_unknown: vec![iban.into()],
        warnings: vec![
            format!("{iban}: Umsätze (HKCAZ/camt.052) – TAN verlangt"),
            "Kontenliste (HKSPA) – abgelehnt".into(),
        ],
        hints: vec!["Zeitraum auf 90 Tage stellen".into()],
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::FinTsGeneric, conn, failed).unwrap();
    assert_eq!(s.hints, vec!["Zeitraum auf 90 Tage stellen".to_string()]);
    assert_eq!(
        s.warnings,
        vec![
            "Cash: Umsätze (HKCAZ/camt.052) – TAN verlangt".to_string(),
            "Kontenliste (HKSPA) – abgelehnt".to_string(),
        ]
    );
    // the balance that was not read stays
    assert_eq!(
        v.list_accounts().unwrap().pop().unwrap().balance_cents,
        250_00
    );
}

#[test]
fn fetch_hints_name_accounts_by_their_stored_name_without_any_warning() {
    // #1743: "Depotbestand (HKWPD) – von der Bank nicht angeboten" is a hint, not a warning.
    // With no warning in the fetch, the IBAN must still become the stored name.
    let p_dir = crate::test_support::TempDir::new("girocrab-fetch-hints");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(
            ConnectorKind::FinTsGeneric,
            "fints:50010517".into(),
            "login".into(),
        )
        .unwrap();
    let iban = "DE02120300000000202051";
    let depot = RemoteAccount {
        external_ref: iban.into(),
        name: "Direkt-Depot".into(),
        owner: String::new(),
        iban: iban.into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Brokerage,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let first = FetchResult {
        accounts: vec![depot.clone()],
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, first).unwrap();
    let id = v.list_accounts().unwrap().pop().unwrap().id;
    v.rename_account(id, "Mein Depot".into()).unwrap();

    let hinted = FetchResult {
        accounts: vec![depot],
        balances_unknown: vec![iban.into()],
        hints: vec![format!(
            "{iban}: Depotbestand (HKWPD) – von der Bank nicht angeboten"
        )],
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::FinTsGeneric, conn, hinted).unwrap();
    assert!(s.warnings.is_empty(), "{:?}", s.warnings);
    assert_eq!(
        s.hints,
        vec!["Mein Depot: Depotbestand (HKWPD) – von der Bank nicht angeboten".to_string()]
    );
}

#[test]
fn depot_value_points_follow_what_a_fetch_confirms() {
    // total without positions, unknown balance, unconfirmed 0, confirmed 0
    let p_dir = crate::test_support::TempDir::new("girocrab-depot-points");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    let depot = |balance_cents: i64, date: &str| RemoteAccount {
        external_ref: "tr:depot".into(),
        name: "Depot".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Brokerage,
        balance_cents,
        balance_date: date.into(),
    };
    let points = |v: &Vault| -> Vec<(String, i64)> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT value_date, value_cents FROM depot_values ORDER BY value_date")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let fetch = |accounts, unknown: bool, fetched: bool| FetchResult {
        accounts,
        balances_unknown: if unknown {
            vec!["tr:depot".into()]
        } else {
            vec![]
        },
        holdings_fetched: if fetched {
            vec!["tr:depot".into()]
        } else {
            vec![]
        },
        ..Default::default()
    };

    // 1. a total without positions (an overview import) is a value
    let f = fetch(vec![depot(7_000_00, "2026-11-01")], false, false);
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, f).unwrap();
    assert_eq!(points(&v), vec![("2026-11-01".to_string(), 7_000_00)]);

    // 2. a balance that was not read leaves no point
    let f = fetch(vec![depot(0, "2026-11-02")], true, false);
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, f).unwrap();
    assert_eq!(points(&v).len(), 1);

    // 3. a 0 without a confirmed inventory may only mean "not reported": no point
    let f = fetch(vec![depot(0, "2026-11-03")], false, false);
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, f).unwrap();
    assert_eq!(points(&v).len(), 1);

    // 4. an inventory that was read and is empty: the 0 is confirmed
    let f = fetch(vec![depot(0, "2026-11-04")], false, true);
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, f).unwrap();
    assert_eq!(
        points(&v),
        vec![
            ("2026-11-01".to_string(), 7_000_00),
            ("2026-11-04".to_string(), 0)
        ]
    );
}

#[test]
fn archived_psd2_account_is_not_reported_as_revoked() {
    // #65 (archive) + #66 (revoked marking): an account the user archived
    // is skipped by store_fetch, so it must not look "missing" from a
    // complete PSD2 sync.
    let p_dir = crate::test_support::TempDir::new("girocrab-arch-eb");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "C24".into())
        .unwrap();
    let acc = |r: &str, name: &str| RemoteAccount {
        external_ref: r.into(),
        name: name.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 100,
        balance_date: "2026-11-11".into(),
    };
    let both = || vec![acc("G", "C24 Smartkonto"), acc("P", "C24 Pocket")];
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: both(),
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    let pocket = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "C24 Pocket")
        .unwrap();
    v.set_account_archived(pocket.id, true).unwrap();
    // the bank still delivers both
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: both(),
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty(), "{:?}", s.revoked_accounts);
    // the bank no longer delivers the archived one: still no notice
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("G", "C24 Smartkonto")],
            accounts_complete: true,
            revoked_refs: vec!["P".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty(), "{:?}", s.revoked_accounts);
    let st = v.connection_status(conn).unwrap();
    assert_eq!(st.revoked_account_count, 0);
    std::fs::remove_file(p).ok();
}

#[test]
fn store_fetch_skips_archived_accounts() {
    let p_dir = crate::test_support::TempDir::new("girocrab-arch");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
        .unwrap();
    let acc = |r: &str, name: &str, balance: i64| RemoteAccount {
        external_ref: r.into(),
        name: name.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: r.into(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: balance,
        balance_date: "2026-11-10".into(),
    };
    let tx = |r: &str, id: &str| RemoteTransaction {
        account_ref: r.into(),
        external_id: id.into(),
        booking_date: "2026-11-09".into(),
        value_date: "2026-11-09".into(),
        amount_cents: -500,
        currency: "EUR".into(),
        counterparty: "Laden".into(),
        counterparty_iban: String::new(),
        purpose: String::new(),
        booking_text: String::new(),
        ..Default::default()
    };
    let fetch = |balance: i64, ids: &[&str]| FetchResult {
        accounts: vec![
            acc("alt", "Altes Konto", balance),
            acc("neu", "Neues Konto", balance),
        ],
        transactions: ids
            .iter()
            .flat_map(|id| [tx("alt", id), tx("neu", id)])
            .collect(),
        ..Default::default()
    };
    let s = store_fetch(&v, ConnectorKind::Comdirect, conn, fetch(1000, &["t1"])).unwrap();
    assert_eq!(
        (s.transactions_imported, s.transactions_skipped_archived),
        (2, 0)
    );
    let old = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "Altes Konto")
        .unwrap();
    v.set_account_archived(old.id, true).unwrap();
    assert!(!v.list_bank_connections().unwrap()[0].all_accounts_archived);

    // t1 is known, t2 is new: only the active account takes it
    let s = store_fetch(
        &v,
        ConnectorKind::Comdirect,
        conn,
        fetch(2000, &["t1", "t2"]),
    )
    .unwrap();
    assert_eq!(
        (
            s.accounts_updated,
            s.transactions_imported,
            s.transactions_skipped_archived
        ),
        (1, 1, 1)
    );
    let accs = v.list_accounts().unwrap();
    assert_eq!(accs.len(), 2, "no second account for the archived one");
    let by = |n: &str| accs.iter().find(|a| a.name == n).unwrap();
    assert_eq!(
        (
            by("Altes Konto").balance_cents,
            by("Altes Konto").transaction_count
        ),
        (1000, 1)
    );
    assert_eq!(
        (
            by("Neues Konto").balance_cents,
            by("Neues Konto").transaction_count
        ),
        (2000, 2)
    );

    v.set_account_archived(by("Neues Konto").id, true).unwrap();
    assert!(v.list_bank_connections().unwrap()[0].all_accounts_archived);
    let _ = std::fs::remove_file(p);
}

#[test]
fn card_settlement_day_does_not_depend_on_insertion_order() {
    let row = |day: &str, cents, text: &str| (day.to_string(), cents, text.to_string());
    let mut rows = [
        row("2026-10-28", -60_00, "Shop"),
        row("2026-11-01", 60_00, "KARTENABRECHNUNG"),
        row("2026-11-01", -12_00, "Cafe"),
        row("2026-11-02", -8_00, "Bus"),
    ];
    for _ in 0..2 {
        assert_eq!(open_card_balance(&rows[..3]), Some(-12_00));
        assert_eq!(open_card_balance(&rows), Some(-20_00));
        rows.swap(1, 2);
    }

    // A credit may also cover the entire day's spending.
    let mut paid = [
        row("2026-11-01", -50_00, "Shop"),
        row("2026-11-01", 50_00, "KARTENABRECHNUNG"),
    ];
    assert_eq!(open_card_balance(&paid), Some(0));
    paid.reverse();
    assert_eq!(open_card_balance(&paid), Some(0));
}

#[test]
fn card_settlement_day_keeps_refunds_and_closes_partial_history() {
    let row = |day: &str, cents, text: &str| (day.to_string(), cents, text.to_string());
    // The fetch starts mid-cycle. The missing 20 euros are not a credit.
    let mut rows = [
        row("2026-10-28", -40_00, "Shop"),
        row("2026-11-01", 60_00, "KARTENABRECHNUNG"),
        row("2026-11-01", -12_00, "Cafe"),
        row("2026-11-01", 3_00, "Retoure"),
        row("2026-12-01", 5_00, "KARTENABRECHNUNG"),
        row("2026-12-01", -4_00, "Bus"),
        row("2026-12-01", 8_00, "AUSGLEICH"),
    ];
    assert_eq!(open_card_balance(&rows[..2]), Some(0));
    assert_eq!(open_card_balance(&rows[..4]), Some(-9_00));
    // Both settlement credits together cover the previous balance and the new purchase.
    assert_eq!(open_card_balance(&rows), Some(0));
    rows[1..4].reverse();
    rows[4..].rotate_left(1);
    assert_eq!(open_card_balance(&rows[..4]), Some(-9_00));
    assert_eq!(open_card_balance(&rows), Some(0));
}

#[test]
fn card_settlement_day_keeps_pending_amounts_outside_the_bill() {
    let dir = crate::test_support::TempDir::new("card-settlement");
    let v = Vault::open(dir.join("v.db").to_string_lossy().into(), vec![3; 32]).unwrap();
    let db = v.db().unwrap();
    db.execute("INSERT INTO account_groups(name) VALUES ('Cards')", [])
        .unwrap();
    let group = db.last_insert_rowid();
    for reverse in [false, true] {
        db.execute(
            "INSERT INTO accounts(group_id, name, kind) VALUES (?1, 'Visa', 'credit_card')",
            [group],
        )
        .unwrap();
        let id = db.last_insert_rowid();
        let add = |key: &str, date: &str, cents: i64, currency: &str, text: &str| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, currency, purpose)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, key, date, cents, currency, text],
            )
            .unwrap();
        };
        let balance = |date: &str| card_open_balance_until(&db, id, Some(date)).unwrap();
        let day = "2026-11-01";
        add("pending-fx", day, -90_00, "USD", "Shop");
        add("pending-future", "2026-11-03", -8_00, "EUR", "Bus");
        assert_eq!(balance(day), None);
        add("pending-hold", day, -5_00, "EUR", "Hotel");
        assert_eq!(balance(day), Some(-5_00));
        add("old", "2026-10-28", -40_00, "EUR", "Shop");
        let mut posted = [("buy", -20_00, "Cafe"), ("pay", 60_00, "KARTENABRECHNUNG")];
        if reverse {
            posted.reverse();
        }
        for (key, cents, text) in posted {
            add(key, day, cents, "EUR", text);
        }
        assert_eq!(balance(day), Some(-5_00));
        // Counting the hold towards the bill would now make the day look fully paid.
        add("refund", day, 5_00, "EUR", "Retoure");
        assert_eq!(balance(day), Some(-20_00));
        // A later bill settles the booked 15 euros, not the older hold. A pending
        // credit counts towards the balance but cannot itself settle a purchase.
        add("next", "2026-11-02", 15_00, "EUR", "AUSGLEICH");
        assert_eq!(balance("2026-11-02"), Some(-5_00));
        add("advanzia-hold-1", "2026-11-03", 2_00, "EUR", "AUSGLEICH");
        assert_eq!(card_open_balance(&db, id).unwrap(), Some(-11_00));
    }
}

#[test]
fn card_settlement_day_groups_timestamped_rows_through_the_cutoff() {
    let (v, _path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let today = crate::dates::today();
    let day = |ago| crate::dates::iso(today - crate::dates::days(ago));
    let db = v.db().unwrap();
    db.execute(
        "INSERT INTO accounts(connection_id, group_id, external_ref, name, kind,
                              balance_date, balance_cents, card_balance_derived, balance_derived)
         VALUES (?1, (SELECT min(id) FROM account_groups), 'card', 'Visa', 'credit_card',
                 ?2, -1700, 1, 0)",
        params![conn, day(0)],
    )
    .unwrap();
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, purpose)
         VALUES (?1, 'old', ?2, -6000, 'Shop'),
                (?1, 'buy', ?3 || 'T09:00:00', -1200, 'Cafe'),
                (?1, 'pay', ?3 || 'T18:00:00', 6000, 'KARTENABRECHNUNG'),
                (?1, 'pending-hotel', ?3 || 'T21:00:00', -500, 'Hotel'),
                (?1, 'future', ?4, -800, 'Bus')",
        params![id, day(1), day(0), day(-1)],
    )
    .unwrap();
    assert_eq!(
        card_open_balance_until(&db, id, Some(&day(0))).unwrap(),
        Some(-17_00)
    );
    assert_eq!(card_open_balance(&db, id).unwrap(), Some(-25_00));
    drop(db);

    // Today's amount already includes the timed rows. Only tomorrow's purchase is newer.
    let page = v
        .list_transactions(BookingFilter {
            account_ids: vec![id],
            with_balances: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.running_balances[0].balance_cents, -25_00);
    let history = v.balance_history(vec![id], 2).unwrap();
    assert_eq!(history[0].balance_cents, -60_00);
    assert_eq!(history[1].balance_cents, -17_00);
    let yesterday = v.wealth_snapshot_on(day(1), vec![id]).unwrap();
    assert_eq!(yesterday.accounts[0].balance_cents, -60_00);
}

#[test]
fn card_settlement_day_history_counts_a_hold_only_from_its_booking_day() {
    let (v, _path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let today = crate::dates::today();
    let day = |ago| crate::dates::iso(today - crate::dates::days(ago));
    let id = {
        let db = v.db().unwrap();
        // The bank sent no balance. The open amount stored by the sync includes the hold.
        db.execute(
            "INSERT INTO accounts(connection_id, group_id, external_ref, name, kind,
                                  balance_date, balance_cents, card_balance_derived, balance_derived)
             VALUES (?1, (SELECT min(id) FROM account_groups), 'card', 'Visa', 'credit_card',
                     ?2, -500, 1, 0)",
            params![conn, day(0)],
        )
        .unwrap();
        let id = db.last_insert_rowid();
        for (ago, key, cents, purpose) in [
            (3, "purchase", -60_00, "Shop"),
            (2, "pending-hold", -5_00, "Hotel"),
            (1, "settlement", 60_00, "KARTENABRECHNUNG"),
            (-1, "advanzia-hold-future", -2_00, "Bus"),
        ] {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, purpose)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, key, day(ago), cents, purpose],
            )
            .unwrap();
        }
        assert_eq!(
            card_open_balance_until(&db, id, Some(&day(0))).unwrap(),
            Some(-5_00)
        );
        id
    };
    let history = v.balance_history(vec![id], 4).unwrap();
    let page = v
        .list_transactions(BookingFilter {
            account_ids: vec![id],
            with_balances: true,
            ..Default::default()
        })
        .unwrap();
    // The list extends to tomorrow's hold. Walking it back must agree with today's balance.
    let listed = |date: &str| {
        page.day_balances
            .iter()
            .find(|p| p.date == date)
            .unwrap()
            .balance_cents
    };
    assert_eq!(listed(&day(-1)), -7_00);
    for (ago, expected) in [(3, -60_00), (2, -65_00), (1, -5_00), (0, -5_00)] {
        let date = day(ago);
        let point = history.iter().find(|p| p.date == date).unwrap();
        assert_eq!(point.balance_cents, expected, "history on {date}");
        let snap = v.wealth_snapshot_on(date.clone(), vec![id]).unwrap();
        assert_eq!(
            snap.accounts[0].balance_cents, expected,
            "snapshot on {date}"
        );
        if ago > 0 {
            assert_eq!(listed(&date), expected, "transaction list on {date}");
        }
    }
}

#[test]
fn card_settlement_day_can_close_a_cycle_with_large_intermediate_sums() {
    let rows = [
        ("2026-10-28".into(), -i64::MAX, "Shop".into()),
        ("2026-10-29".into(), -10, "Cafe".into()),
        ("2026-11-01".into(), i64::MAX, "KARTENABRECHNUNG".into()),
        ("2026-11-01".into(), 10, "AUSGLEICH".into()),
        ("2026-11-02".into(), -700, "Bus".into()),
    ];
    assert_eq!(open_card_balance(&rows[..2]), Some(i64::MIN));
    assert_eq!(open_card_balance(&rows), Some(-700));
}

#[test]
fn card_open_balance_since_settlement() {
    let r = |d: &str, a: i64, t: &str| (d.to_string(), a, t.to_string());
    let rows = vec![
        r("2026-09-20", -5000, "Shop"),
        r("2026-10-05", 5000, "LASTSCHRIFT Kartenabrechnung"),
        r("2026-10-10", -1200, "Cafe"),
        r("2026-11-02", -3400, "Hotel"),
    ];
    assert_eq!(open_card_balance(&rows), Some(-4600));
    let no_settle = vec![
        r("2026-10-30", -100, "x"),
        r("2026-11-01", -200, "y"),
        r("2026-11-03", -300, "z"),
    ];
    assert_eq!(open_card_balance(&no_settle), Some(-600));
    let with_refund = vec![
        r("2026-10-20", -170224, "Shops"),
        r("2026-11-02", 33853, "Refund Merchant"),
        r("2026-11-05", -1000, "Cafe"),
    ];
    assert_eq!(open_card_balance(&with_refund), Some(-137371));
    // Amex: the statement paid by direct debit, nothing charged since
    let paid = vec![
        r("2026-10-20", -12345, "Shop"),
        r(
            "2026-11-12",
            12345,
            "Zahlung/Überweisung Erhalten Besten Dank",
        ),
    ];
    assert_eq!(open_card_balance(&paid), Some(0));
    // comdirect until 2025 (#3112)
    let summed = vec![
        r("2025-01-10", -2500, "Shop"),
        r("2025-01-20", 2500, "SUMME MONATSABRECHNUNG VISA"),
        r("2025-01-22", -700, "Cafe"),
    ];
    assert_eq!(open_card_balance(&summed), Some(-700));
    assert_eq!(open_card_balance(&[]), None);
}

#[test]
fn consors_card_settlement_ends_a_partially_fetched_cycle() {
    // The fetch starts mid-cycle: the credit covers more than the visible purchases (#3270).
    let row = |day: &str, cents, text: &str| (day.to_string(), cents, text.to_string());
    let settlement = "Monatliche Abrechnung Hauptkreditkarte Ueberweisungsgutschrift";
    let rows = [
        row("2026-10-28", -40_00, "Shop"),
        row("2026-11-01", 60_00, settlement),
        row("2026-11-02", -12_00, "Cafe"),
        row("2026-11-03", 5_00, "Retoure Ueberweisungsgutschrift"),
    ];
    assert_eq!(open_card_balance(&rows[..2]), Some(0));
    assert_eq!(open_card_balance(&rows), Some(-7_00));
    assert!(!is_card_settlement(-60_00, settlement));
    assert!(!is_card_settlement(5_00, "Monatliche Abrechnung Telefon"));
}

fn demo_vault() -> (Arc<Vault>, std::path::PathBuf) {
    let path_dir = crate::test_support::TempDir::new("girocrab-sync");
    let path = path_dir.join("v.db");
    let v = Vault::open(path.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    v.seed_demo_data().unwrap();
    (v, path)
}

#[test]
fn card_holds_are_replaced_on_each_sync() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::Bunq, String::new(), "me@example.com".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "bunq:1".into(),
        name: "bunq".into(),
        owner: String::new(),
        iban: "NL00BUNQ0000000000".into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let hold = |id: &str, cents: i64| RemoteTransaction {
        account_ref: "bunq:1".into(),
        external_id: format!("pending-hold-bunq-{id}"),
        booking_date: "2026-11-09".into(),
        value_date: "2026-11-09".into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "Hotel".into(),
        counterparty_iban: String::new(),
        purpose: String::new(),
        booking_text: "Kartenzahlung (vorgemerkt)".into(),
        ..Default::default()
    };
    let fetch = |txs: Vec<RemoteTransaction>| FetchResult {
        accounts: vec![acc.clone()],
        transactions: txs,
        hold_prefix: Some("pending-hold-bunq-".into()),
        ..Default::default()
    };
    let holds = || -> Vec<String> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT external_id FROM transactions WHERE external_id LIKE 'pending-hold-%' AND deleted_ms IS NULL ORDER BY 1")
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    store_fetch(
        &v,
        ConnectorKind::Bunq,
        conn,
        fetch(vec![hold("1", -50_00), hold("2", -7_10)]),
    )
    .unwrap();
    assert_eq!(holds(), vec!["pending-hold-bunq-1", "pending-hold-bunq-2"]);
    // Hold 1 cleared (booked elsewhere), hold 2 still open.
    store_fetch(&v, ConnectorKind::Bunq, conn, fetch(vec![hold("2", -7_10)])).unwrap();
    assert_eq!(holds(), vec!["pending-hold-bunq-2"]);
    // The hold list of the account could not be read completely: hold 2 stays.
    let mut partial = fetch(Vec::new());
    partial.holds_incomplete = vec!["bunq:1".into()];
    store_fetch(&v, ConnectorKind::Bunq, conn, partial).unwrap();
    assert_eq!(holds(), vec!["pending-hold-bunq-2"]);
    // The next complete list removes it.
    store_fetch(&v, ConnectorKind::Bunq, conn, fetch(Vec::new())).unwrap();
    assert!(holds().is_empty());
    std::fs::remove_file(path).ok();
}

/// Two cards of one login can list holds with the same id (content ids carry no
/// account): a hold one card still lists keeps no stale hold of the other card.
#[test]
fn card_holds_with_the_same_id_are_cleared_per_account() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::Bunq, String::new(), "me@example.com".into())
        .unwrap();
    let card = |r: &str| RemoteAccount {
        external_ref: r.into(),
        name: r.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: r.into(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let hold = |r: &str| RemoteTransaction {
        account_ref: r.into(),
        external_id: "pending-hold-bunq-same".into(),
        booking_date: "2026-11-09".into(),
        value_date: "2026-11-09".into(),
        amount_cents: -9_90,
        currency: "EUR".into(),
        counterparty: "Testcafe".into(),
        ..Default::default()
    };
    let fetch = |txs: Vec<RemoteTransaction>| FetchResult {
        accounts: vec![card("card:a"), card("card:b")],
        transactions: txs,
        hold_prefix: Some("pending-hold-bunq-".into()),
        ..Default::default()
    };
    let holds = || -> i64 {
        v.db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM transactions WHERE external_id LIKE 'pending-hold-%' AND deleted_ms IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    store_fetch(
        &v,
        ConnectorKind::Bunq,
        conn,
        fetch(vec![hold("card:a"), hold("card:b")]),
    )
    .unwrap();
    assert_eq!(holds(), 2);
    // card b's hold cleared, card a's still open
    store_fetch(&v, ConnectorKind::Bunq, conn, fetch(vec![hold("card:a")])).unwrap();
    assert_eq!(holds(), 1);
    std::fs::remove_file(path).ok();
}

/// A FinTS fetch whose hold list is incomplete (camt failed or was cut at its page
/// limit, #1043) leaves the stored holds alone, also older ones; optimistic transfer
/// bookings still go after 14 days.
#[test]
fn incomplete_fints_hold_list_keeps_old_holds() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:1".into(),
        name: "Giro".into(),
        owner: String::new(),
        iban: "DE02120300000000202051".into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let pending = |id: &str| RemoteTransaction {
        account_ref: "f:1".into(),
        external_id: id.into(),
        booking_date: "2026-10-01".into(),
        value_date: "2026-10-01".into(),
        amount_cents: -12_00,
        currency: "EUR".into(),
        counterparty: "Hotel".into(),
        ..Default::default()
    };
    let hold = format!("{}1", crate::connectors::fints::camt::HOLD_PREFIX);
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        FetchResult {
            accounts: vec![acc.clone()],
            transactions: vec![pending(&hold), pending("pending-transfer-1")],
            hold_prefix: Some(crate::connectors::fints::camt::HOLD_PREFIX.into()),
            ..Default::default()
        },
    )
    .unwrap();
    v.db()
        .unwrap()
        .execute(
            "UPDATE transactions SET imported_unix = strftime('%s','now') - 30*86400
              WHERE external_id LIKE 'pending-%'",
            [],
        )
        .unwrap();
    // no `hold_prefix`: the list of open holds is not complete
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        FetchResult {
            accounts: vec![acc],
            ..Default::default()
        },
    )
    .unwrap();
    let open: Vec<String> = {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT external_id FROM transactions WHERE external_id LIKE 'pending-%' AND deleted_ms IS NULL")
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(open, vec![hold]);
    std::fs::remove_file(path).ok();
}

/// #2113: equal holds of two cards in one login share a content-based id; a complete
/// fetch drops a card's hold when only the other card still lists it.
#[test]
fn card_holds_are_matched_per_account() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let prefix = crate::connectors::fints::camt::HOLD_PREFIX;
    let acc = |r: &str| RemoteAccount {
        external_ref: r.into(),
        name: r.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    // invented data
    let hold = |r: &str| RemoteTransaction {
        account_ref: r.into(),
        external_id: format!("{prefix}c1"),
        booking_date: "2026-11-05".into(),
        value_date: "2026-11-05".into(),
        amount_cents: -7_00,
        currency: "EUR".into(),
        counterparty: "KAFFEEBAR".into(),
        purpose: "Vorgemerkt 1 MUSTERSTADT DEU".into(),
        booking_text: "Vorgemerkt".into(),
        ..Default::default()
    };
    let fetch = |txs: Vec<RemoteTransaction>| FetchResult {
        accounts: vec![acc("f:a"), acc("f:b")],
        transactions: txs,
        hold_prefix: Some(prefix.into()),
        ..Default::default()
    };
    let holds = || -> Vec<String> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare(
                "SELECT a.external_ref FROM transactions t JOIN accounts a ON a.id = t.account_id
                 WHERE t.deleted_ms IS NULL AND t.external_id LIKE 'pending-hold-fints-%'
                 ORDER BY a.external_ref",
            )
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![hold("f:a"), hold("f:b")]),
    )
    .unwrap();
    assert_eq!(holds(), vec!["f:a", "f:b"]);
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![hold("f:b")]),
    )
    .unwrap();
    assert_eq!(holds(), vec!["f:b"]);
    // #2155: f:b's list is not complete this time (its card fetch failed): only
    // f:b keeps its hold, f:a's hold the bank no longer lists still goes
    let other = RemoteTransaction {
        external_id: format!("{prefix}c2"),
        ..hold("f:a")
    };
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![other, hold("f:b")]),
    )
    .unwrap();
    assert_eq!(holds(), vec!["f:a", "f:b"]);
    let partial = FetchResult {
        holds_incomplete: vec!["f:b".into()],
        ..fetch(Vec::new())
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, partial).unwrap();
    assert_eq!(holds(), vec!["f:b"]);
    std::fs::remove_file(path).ok();
}

fn card_balance_after_legacy_hold_cleanup(reported: bool) -> i64 {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:card".into(),
        name: "Kreditkarte".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: "2026-11-29".into(),
    };
    // invented data
    let card = |date: &str, purpose: &str, cents: i64| RemoteTransaction {
        account_ref: "f:card".into(),
        booking_date: date.into(),
        value_date: date.into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "KAFFEEBAR".into(),
        purpose: purpose.into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };
    let legacy = card("2026-11-05", "Vorgemerkt 1 MUSTERSTADT DEU", -4_50);
    let recent = card("2026-11-20", "Kreditkartenumsatz 2 MUSTERSTADT, DEU", -7_00);
    let prefix = Some(crate::connectors::fints::camt::HOLD_PREFIX.to_string());
    // An older version stored the hold as a booking.
    let first = FetchResult {
        accounts: vec![acc.clone()],
        transactions: vec![legacy],
        hold_prefix: prefix.clone(),
        balances_reported: if reported {
            vec!["f:card".into()]
        } else {
            vec![]
        },
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, first).unwrap();
    let stored = || -> (i64, i64) {
        v.db().unwrap().query_row(
            "SELECT a.balance_cents, (SELECT count(*) FROM transactions t
                  WHERE t.account_id = a.id AND t.deleted_ms IS NULL AND t.purpose LIKE 'Vorgemerkt%')
               FROM accounts a WHERE a.external_ref = 'f:card'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap()
    };
    assert_eq!(stored(), (if reported { 0 } else { -4_50 }, 1));
    // Now without a balance: the old hold is gone in the same sync.
    let second = FetchResult {
        accounts: vec![acc],
        transactions: vec![recent],
        hold_prefix: prefix,
        holds_since: std::collections::HashMap::from([(
            "f:card".to_string(),
            "2026-11-01".to_string(),
        )]),
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, second).unwrap();
    let (balance, holds) = stored();
    assert_eq!(holds, 0);
    std::fs::remove_file(path).ok();
    balance
}

/// #2155: the derived balance follows the hold removed in this sync.
#[test]
fn a_derived_card_balance_drops_the_removed_legacy_holds() {
    assert_eq!(card_balance_after_legacy_hold_cleanup(false), -7_00);
}

/// #3419: the purchase predates the bank's zero, even though it arrived later.
#[test]
fn a_reported_card_zero_survives_legacy_hold_cleanup() {
    assert_eq!(card_balance_after_legacy_hold_cleanup(true), 0);
}

/// #2626: the amount the bank reports as available is stored per account with the fetch's
/// balance. A fetch without it clears the old figure, which would no longer match the balance.
#[test]
fn the_available_amount_of_the_bank_follows_each_fetch() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let account = |external_ref: &str| RemoteAccount {
        external_ref: external_ref.into(),
        name: format!("Karte {}", external_ref.to_uppercase()),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: -123_45,
        balance_date: "2026-11-29".into(),
    };
    let fetch = |available: Vec<(String, i64)>| FetchResult {
        accounts: vec![account("f:a"), account("f:b")],
        balances_reported: vec!["f:a".into(), "f:b".into()],
        available_credits: available,
        ..Default::default()
    };
    // read back through the account listing, the way the apps see it
    let list = |v: &Vault| {
        let accounts = v.list_accounts().unwrap();
        ["Karte F:A", "Karte F:B"].map(|name| {
            accounts
                .iter()
                .find(|a| a.name == name)
                .unwrap()
                .available_credit_cents
        })
    };
    // only the first card is given a figure; 0 and negative values are real ones
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![("f:a".into(), 2_371_55)]),
    )
    .unwrap();
    assert_eq!(list(&v), [Some(2_371_55), None]);
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![("f:a".into(), 0), ("f:b".into(), -10_50)]),
    )
    .unwrap();
    assert_eq!(list(&v), [Some(0), Some(-10_50)]);
    // not delivered this time: both figures go
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![])).unwrap();
    assert_eq!(list(&v), [None, None]);
    std::fs::remove_file(path).ok();
}

/// #2155: an old hold stored as a booking is looked for from the first day the card
/// request covered, not only from the earliest booking the bank reported.
#[test]
fn legacy_card_holds_are_looked_for_from_the_requested_start() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:card".into(),
        name: "Kreditkarte".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: "2026-11-29".into(),
    };
    // invented data
    let card = |date: &str, purpose: &str, cents: i64| RemoteTransaction {
        account_ref: "f:card".into(),
        booking_date: date.into(),
        value_date: date.into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "KAFFEEBAR".into(),
        purpose: purpose.into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };
    let legacy = card("2026-11-05", "Vorgemerkt 1 MUSTERSTADT DEU", -4_50);
    let recent = card("2026-11-20", "Kreditkartenumsatz 2 MUSTERSTADT, DEU", -7_00);
    let fetch = |txs: Vec<RemoteTransaction>, since: Option<&str>| FetchResult {
        accounts: vec![acc.clone()],
        transactions: txs,
        hold_prefix: Some(crate::connectors::fints::camt::HOLD_PREFIX.into()),
        holds_since: since
            .map(|s| std::collections::HashMap::from([("f:card".to_string(), s.to_string())]))
            .unwrap_or_default(),
        ..Default::default()
    };
    let legacy_rows = || -> i64 {
        v.db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM transactions WHERE deleted_ms IS NULL AND purpose LIKE 'Vorgemerkt%'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    // an older version stored the hold as a booking
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![legacy], None),
    )
    .unwrap();
    assert_eq!(legacy_rows(), 1);
    // the next fetch reports nothing before 20.11.: without the requested start the row stays
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![recent.clone()], None),
    )
    .unwrap();
    assert_eq!(legacy_rows(), 1);
    // the request covered 01.11. onwards: the bank no longer lists the row, so it goes
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![recent], Some("2026-11-01")),
    )
    .unwrap();
    assert_eq!(legacy_rows(), 0);
    std::fs::remove_file(path).ok();
}

/// #2113: card holds ("Vorgemerkt …") that older versions stored as bookings go once
/// a complete FinTS fetch lists the holds itself; open holds stay only while listed.
#[test]
fn fints_card_holds_replace_legacy_vorgemerkt_bookings() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:card".into(),
        name: "Kreditkarte".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    // invented data
    let card =
        |purpose: &str, booking_text: &str, external_id: &str, cents: i64| RemoteTransaction {
            account_ref: "f:card".into(),
            external_id: external_id.into(),
            booking_date: "2026-11-05".into(),
            value_date: "2026-11-05".into(),
            amount_cents: cents,
            currency: "EUR".into(),
            counterparty: "KAFFEEBAR".into(),
            purpose: purpose.into(),
            booking_text: booking_text.into(),
            ..Default::default()
        };
    let legacy = card("Vorgemerkt 1 MUSTERSTADT DEU", "Kartenumsatz", "", -4_50);
    // without a merchant the marker line became the counterparty
    let legacy_unnamed = RemoteTransaction {
        counterparty: "Vorgemerkt 3 MUSTERSTADT DEU".into(),
        ..card("", "Kartenumsatz", "", -2_50)
    };
    // booked payments the stored columns can't tell from old holds: the bank
    // still reports them, so they stay
    let merchant = RemoteTransaction {
        counterparty: "Vorgemerkt SHOP".into(),
        ..card(
            "Kreditkartenumsatz 4 MUSTERSTADT, DEU",
            "Kartenumsatz",
            "",
            -2_00,
        )
    };
    let second_line = RemoteTransaction {
        counterparty: "Kreditkartenumsatz 5 MUSTERSTADT, DEU".into(),
        ..card("Vorgemerkt am 04.11.", "Kartenumsatz", "", -3_00)
    };
    // older than the fetch reaches: left alone
    let old = RemoteTransaction {
        counterparty: "Vorgemerkt ALT".into(),
        booking_date: "2026-10-01".into(),
        value_date: "2026-10-01".into(),
        ..card(
            "Kreditkartenumsatz 7 ALTSTADT, DEU",
            "Kartenumsatz",
            "",
            -1_00,
        )
    };
    let booked = card(
        "Kreditkartenumsatz 1 MUSTERSTADT, DEU",
        "Kartenumsatz",
        "",
        -4_50,
    );
    let hold = card(
        "Vorgemerkt 2 MUSTERSTADT DEU",
        "Vorgemerkt",
        &format!("{}c1", crate::connectors::fints::camt::HOLD_PREFIX),
        -7_00,
    );
    let fetch = |txs: Vec<RemoteTransaction>, complete: bool| FetchResult {
        accounts: vec![acc.clone()],
        transactions: txs,
        hold_prefix: complete.then(|| crate::connectors::fints::camt::HOLD_PREFIX.into()),
        ..Default::default()
    };
    let purposes = || -> Vec<String> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare(
                "SELECT purpose FROM transactions WHERE deleted_ms IS NULL
                   AND account_id IN (SELECT id FROM accounts WHERE external_ref = 'f:card')
                 ORDER BY purpose",
            )
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    // an older version stored the hold as a booking
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(
            vec![
                legacy.clone(),
                legacy_unnamed,
                merchant.clone(),
                second_line.clone(),
                old,
            ],
            false,
        ),
    )
    .unwrap();
    // an incomplete fetch leaves it alone
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![booked.clone()], false),
    )
    .unwrap();
    assert_eq!(purposes().len(), 6);
    // a complete fetch: the old holds go, the bookings and the listed hold stay
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(
            vec![booked.clone(), merchant.clone(), second_line.clone(), hold],
            true,
        ),
    )
    .unwrap();
    assert_eq!(
        purposes(),
        vec![
            "Kreditkartenumsatz 1 MUSTERSTADT, DEU",
            "Kreditkartenumsatz 4 MUSTERSTADT, DEU",
            "Kreditkartenumsatz 7 ALTSTADT, DEU",
            "Vorgemerkt 2 MUSTERSTADT DEU",
            "Vorgemerkt am 04.11."
        ]
    );
    // the hold is no longer listed: gone
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![booked, merchant, second_line], true),
    )
    .unwrap();
    assert_eq!(
        purposes(),
        vec![
            "Kreditkartenumsatz 1 MUSTERSTADT, DEU",
            "Kreditkartenumsatz 4 MUSTERSTADT, DEU",
            "Kreditkartenumsatz 7 ALTSTADT, DEU",
            "Vorgemerkt am 04.11."
        ]
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn pending_batch_booking_is_replaced_by_the_banks_booking_whatever_its_iban() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:1".into(),
        name: "Giro".into(),
        owner: String::new(),
        iban: "DE02120300000000202051".into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let fetch = |txs: Vec<RemoteTransaction>| FetchResult {
        accounts: vec![acc.clone()],
        transactions: txs,
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![])).unwrap();
    let account_id: i64 = v
        .db()
        .unwrap()
        .query_row(
            "SELECT id FROM accounts WHERE external_ref = 'f:1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let summary = |e2e: &str, cents: i64| TransferJob {
        source_iban: acc.iban.clone(),
        source_owner: "A".into(),
        recipient_name: "Sammelüberweisung (3 Zahlungen)".into(),
        recipient_iban: String::new(),
        recipient_bic: None,
        amount_cents: cents,
        purpose: String::new(),
        instant: false,
        execution_date: None,
        end_to_end_id: e2e.into(),
    };
    v.record_pending_transfer(
        account_id,
        &summary("A", 3_550),
        "Sammelüberweisung (vorgemerkt)",
    )
    .unwrap();
    v.record_pending_transfer(
        account_id,
        &summary("B", 9_900),
        "Sammelüberweisung (vorgemerkt)",
    )
    .unwrap();
    let pending = || -> i64 {
        v.db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM transactions WHERE account_id = ?1 AND external_id LIKE 'pending-%' AND deleted_ms IS NULL",
                [account_id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(pending(), 2);
    // A single payment of the same size is no batch booking: both stay pending.
    let today = crate::dates::today().to_string();
    let other = RemoteTransaction {
        account_ref: "f:1".into(),
        external_id: "bank-0".into(),
        booking_date: today.clone(),
        value_date: today,
        amount_cents: -3_550,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        counterparty_iban: "DE89370400440532013000".into(),
        booking_text: "Kartenzahlung".into(),
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![other])).unwrap();
    assert_eq!(pending(), 2);
    // The bank books 35,50 € and names the own IBAN as counterparty.
    let booked = RemoteTransaction {
        account_ref: "f:1".into(),
        external_id: "bank-1".into(),
        booking_date: crate::dates::today().to_string(),
        value_date: crate::dates::today().to_string(),
        amount_cents: -3_550,
        currency: "EUR".into(),
        counterparty: "A".into(),
        counterparty_iban: acc.iban.clone(),
        booking_text: "SAMMELÜBERWEISUNG".into(),
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![booked])).unwrap();
    // Only the matching one is gone; the other batch is still pending.
    assert_eq!(pending(), 1);
    std::fs::remove_file(path).ok();
}

/// #3056: a FinTS account with one optimistic transfer booking per `send`, and fetches
/// that report holds.
struct HoldCase {
    v: Arc<Vault>,
    path: std::path::PathBuf,
    conn: i64,
    account_id: i64,
    acc: RemoteAccount,
}

const HOLD_RECIPIENT: &str = "DE89370400440532013000";

impl HoldCase {
    fn new() -> Self {
        let (v, path) = demo_vault();
        let conn = v
            .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
            .unwrap();
        let acc = RemoteAccount {
            external_ref: "f:1".into(),
            name: "Giro".into(),
            owner: String::new(),
            iban: "DE02120300000000202051".into(),
            account_number: String::new(),
            currency: "EUR".into(),
            kind: AccountKind::Checking,
            balance_cents: 0,
            balance_date: "2026-11-10".into(),
        };
        let mut case = HoldCase {
            v,
            path,
            conn,
            account_id: 0,
            acc,
        };
        case.fetch(vec![]);
        case.account_id = case
            .v
            .db()
            .unwrap()
            .query_row(
                "SELECT id FROM accounts WHERE external_ref = 'f:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        case
    }

    fn send(&self, e2e: &str, booking_text: &str) {
        let job = TransferJob {
            source_iban: self.acc.iban.clone(),
            source_owner: "A".into(),
            recipient_name: "B".into(),
            recipient_iban: HOLD_RECIPIENT.into(),
            recipient_bic: None,
            amount_cents: 100,
            purpose: "Test".into(),
            instant: false,
            execution_date: None,
            end_to_end_id: e2e.into(),
        };
        self.v
            .record_pending_transfer(self.account_id, &job, booking_text)
            .unwrap();
    }

    /// A hold as FinTS reports it (`pending-hold-fints-<n>`).
    fn hold(n: u32, cents: i64, iban: &str, e2e: &str) -> RemoteTransaction {
        let today = crate::dates::today().to_string();
        RemoteTransaction {
            account_ref: "f:1".into(),
            external_id: format!("{}{n}", crate::connectors::fints::camt::HOLD_PREFIX),
            booking_date: today.clone(),
            value_date: today,
            amount_cents: -cents,
            currency: "EUR".into(),
            counterparty: "B".into(),
            counterparty_iban: iban.into(),
            purpose: "Test".into(),
            end_to_end_id: e2e.into(),
            ..Default::default()
        }
    }

    fn fetch(&self, txs: Vec<RemoteTransaction>) {
        let data = FetchResult {
            accounts: vec![self.acc.clone()],
            transactions: txs,
            hold_prefix: Some(crate::connectors::fints::camt::HOLD_PREFIX.into()),
            ..Default::default()
        };
        store_fetch(&self.v, ConnectorKind::FinTsGeneric, self.conn, data).unwrap();
    }

    /// The optimistic bookings still shown (holds left out).
    fn sent(&self) -> Vec<String> {
        let db = self.v.db().unwrap();
        let mut q = db
            .prepare(
                "SELECT external_id FROM transactions
                  WHERE account_id = ?1 AND deleted_ms IS NULL
                    AND external_id LIKE 'pending-%' AND external_id NOT LIKE 'pending-hold-%'
                  ORDER BY external_id",
            )
            .unwrap();
        q.query_map([self.account_id], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

impl Drop for HoldCase {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// #3056: the bank reports a sent transfer as a hold before it books it. That hold
/// replaces the optimistic booking, so the list does not show the transfer twice.
#[test]
fn a_banks_hold_replaces_the_optimistic_transfer_booking() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "")]);
    assert!(c.sent().is_empty());
}

#[test]
fn a_hold_for_another_recipient_or_amount_keeps_the_optimistic_booking() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.fetch(vec![
        HoldCase::hold(1, 100, "DE44500105175407324931", ""),
        HoldCase::hold(2, 200, HOLD_RECIPIENT, ""),
        HoldCase::hold(3, 100, "", ""),
    ]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// A hold replaces one optimistic booking, only in the fetch that first reports it:
/// a later transfer of the same amount to the same recipient stays until the bank
/// reports that one too.
#[test]
fn a_hold_does_not_take_a_later_transfer_of_the_same_amount() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "")]);
    assert!(c.sent().is_empty());
    c.send("E2E2", "Überweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "")]);
    assert_eq!(c.sent(), vec!["pending-E2E2".to_string()]);
    c.fetch(vec![
        HoldCase::hold(1, 100, HOLD_RECIPIENT, ""),
        HoldCase::hold(2, 100, HOLD_RECIPIENT, ""),
    ]);
    assert!(c.sent().is_empty());
}

/// The fallback without an end-to-end id compares amounts in the same currency only.
#[test]
fn a_hold_in_another_currency_keeps_the_optimistic_booking() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    let mut hold = HoldCase::hold(1, 100, HOLD_RECIPIENT, "");
    hold.currency = "USD".into();
    c.fetch(vec![hold]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// Two equal transfers and one hold so far: one of them is still shown.
#[test]
fn one_hold_replaces_one_of_two_equal_transfers() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.send("E2E2", "Überweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "")]);
    assert_eq!(c.sent().len(), 1);
}

/// An order with an unclear outcome keeps its marker until the bank books it: a hold
/// of another order must not make it look as if it had not gone through.
#[test]
fn a_hold_leaves_an_order_of_unclear_status_alone() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (Status unklar)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "")]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// A hold that carries the end-to-end id of an order matches that order.
#[test]
fn a_hold_with_an_end_to_end_id_matches_only_its_own_order() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.send("E2E2", "Überweisung (vorgemerkt)");
    // the id of the second order, without a recipient IBAN
    c.fetch(vec![HoldCase::hold(1, 100, "", "E2E2")]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// A hold with an end-to-end id that is none of ours belongs to another payment
/// (online banking, a standing order): it leaves the app's order alone.
#[test]
fn a_hold_with_a_foreign_end_to_end_id_keeps_the_order() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "BANKREF7")]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// A hold carrying the end-to-end id of an order of unclear status proves that the
/// bank received it: it replaces that marker, and no other order to the recipient.
#[test]
fn the_hold_of_an_unclear_order_settles_that_order_only() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (Status unklar)");
    c.send("E2E2", "Überweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "E2E1")]);
    assert_eq!(c.sent(), vec!["pending-E2E2".to_string()]);
}

/// A hold that names an order goes first: a hold without an id in the same fetch
/// must not take that order away from it.
#[test]
fn a_hold_naming_an_order_goes_before_one_without_an_id() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    c.send("E2E2", "Überweisung (vorgemerkt)");
    c.fetch(vec![
        HoldCase::hold(1, 100, HOLD_RECIPIENT, ""),
        HoldCase::hold(2, 100, HOLD_RECIPIENT, "E2E1"),
    ]);
    assert!(c.sent().is_empty());
}

/// A batch keeps its optimistic booking until the bank books it, also when a hold
/// carries its end-to-end id.
#[test]
fn a_hold_leaves_a_batch_alone() {
    let c = HoldCase::new();
    c.send("E2E1", "Sammelüberweisung (vorgemerkt)");
    c.fetch(vec![HoldCase::hold(1, 100, HOLD_RECIPIENT, "E2E1")]);
    assert_eq!(c.sent(), vec!["pending-E2E1".to_string()]);
}

/// The bank may date the hold before the day the order was placed (previous
/// business day): it still replaces the order.
#[test]
fn a_hold_dated_before_the_order_still_replaces_it() {
    let c = HoldCase::new();
    c.send("E2E1", "Überweisung (vorgemerkt)");
    let mut hold = HoldCase::hold(1, 100, HOLD_RECIPIENT, "");
    hold.booking_date = crate::dates::today()
        .checked_sub(jiff::ToSpan::days(1))
        .unwrap()
        .to_string();
    hold.value_date = hold.booking_date.clone();
    c.fetch(vec![hold]);
    assert!(c.sent().is_empty());
}

#[test]
fn standing_orders_are_replaced_only_for_completely_fetched_accounts() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::FinTsGeneric, String::new(), "u".into())
        .unwrap();
    let acc = RemoteAccount {
        external_ref: "f:1".into(),
        name: "Giro".into(),
        owner: String::new(),
        iban: "DE02120300000000202051".into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-10".into(),
    };
    let order = RemoteStandingOrder {
        account_ref: "f:1".into(),
        order_id: "O1".into(),
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        amount_cents: 85_000,
        purpose: "Miete".into(),
        first_date: "2026-01-01".into(),
        last_date: None,
        time_unit: "M".into(),
        interval: 1,
        exec_day: 1,
        ..Default::default()
    };
    let count = || -> i64 {
        v.db()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM standing_orders WHERE key = 'O1'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let fetch = |orders: Vec<RemoteStandingOrder>, complete: bool| FetchResult {
        accounts: vec![acc.clone()],
        standing_orders: orders,
        standing_orders_fetched: if complete { vec!["f:1".into()] } else { vec![] },
        ..Default::default()
    };
    store_fetch(
        &v,
        ConnectorKind::FinTsGeneric,
        conn,
        fetch(vec![order], true),
    )
    .unwrap();
    assert_eq!(count(), 1);
    // A sync without the standing-order request (bank lacks it, or it failed) keeps them.
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![], false)).unwrap();
    assert_eq!(count(), 1);
    // A complete answer without orders means: the user deleted them at the bank.
    store_fetch(&v, ConnectorKind::FinTsGeneric, conn, fetch(vec![], true)).unwrap();
    assert_eq!(count(), 0);
    std::fs::remove_file(path).ok();
}

#[test]
fn revoked_accounts_are_marked_and_new_ones_named() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "C24".into())
        .unwrap();
    let acc = |r: &str, name: &str| RemoteAccount {
        external_ref: r.into(),
        name: name.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 100_00,
        balance_date: "2026-11-11".into(),
    };
    let revoked = || -> Vec<(String, bool)> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT external_ref, access_revoked FROM accounts WHERE connection_id = ?1 ORDER BY external_ref")
            .unwrap();
        q.query_map([conn], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    // first sync: nothing is "new"
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![
                acc("A", "Girokonto"),
                acc("B", "Pocket"),
                acc("C", "Gemeinschaftskonto"),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.new_accounts.is_empty() && s.revoked_accounts.is_empty());
    // reconnect with only A: B and C marked, named once, bookings kept
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("A", "Girokonto")],
            revoked_refs: vec!["B".into(), "C".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(s.revoked_accounts, vec!["Pocket", "Gemeinschaftskonto"]);
    assert_eq!(
        revoked(),
        vec![("A".into(), false), ("B".into(), true), ("C".into(), true)]
    );
    let st = v.connection_status(conn).unwrap();
    assert_eq!((st.account_count, st.revoked_account_count), (3, 2));
    // repeated report: no second notice
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("A", "Girokonto")],
            revoked_refs: vec!["B".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty());
    // later consent includes B again plus a new account D
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![
                acc("A", "Girokonto"),
                acc("B", "Pocket"),
                acc("D", "GLS Giro"),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(s.new_accounts, vec!["GLS Giro"]);
    assert_eq!(
        revoked(),
        vec![
            ("A".into(), false),
            ("B".into(), false),
            ("C".into(), true),
            ("D".into(), false)
        ]
    );
    let accs = v.list_accounts().unwrap();
    assert!(
        accs.iter()
            .any(|a| a.name == "Gemeinschaftskonto" && a.access_revoked)
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn automatic_names_and_bank_name_are_updated_user_names_kept() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "C24".into())
        .unwrap();
    let acc = |r: &str, name: &str, owner: &str| RemoteAccount {
        external_ref: r.into(),
        name: name.into(),
        owner: owner.into(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-11".into(),
    };
    // as stored by the earlier build: holder as name, generic bank name
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("G", "Jay Licina", ""), acc("S", "Jay Licina", "")],
            ..Default::default()
        },
    )
    .unwrap();
    let db_rename = |r: &str, n: &str| {
        v.db()
            .unwrap()
            .execute(
                "UPDATE accounts SET name = ?1 WHERE external_ref = ?2",
                params![n, r],
            )
            .unwrap();
    };
    db_rename("S", "Mein Sparkonto"); // the user renamed this one
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![
                acc("G", "C24 Smartkonto", "Jay Licina"),
                acc("S", "C24 PocketZINS Smart", "Jay Licina"),
            ],
            bank_name: Some("C24".into()),
            name_updates: vec![
                ("G".into(), "Jay Licina".into(), "C24 Smartkonto".into()),
                (
                    "S".into(),
                    "Jay Licina".into(),
                    "C24 PocketZINS Smart".into(),
                ),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let rows: Vec<(String, String, String, String)> = {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT external_ref, name, bank_name, owner FROM accounts WHERE connection_id = ?1 ORDER BY external_ref")
            .unwrap();
        q.query_map([conn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(
        rows,
        vec![
            (
                "G".into(),
                "C24 Smartkonto".into(),
                "C24".into(),
                "Jay Licina".into()
            ),
            (
                "S".into(),
                "Mein Sparkonto".into(),
                "C24".into(),
                "Jay Licina".into()
            ),
        ]
    );
    std::fs::remove_file(path).ok();
}

/// #2164: a kind the user picked stays when a later retrieval reports another
/// one (like a picked symbol); an unedited kind still follows the bank.
#[test]
fn a_kind_the_user_picked_is_not_overwritten_by_a_fetch() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    let fetch = |ext: &str, kind| {
        store_fetch(
            &v,
            ConnectorKind::EnableBanking,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: ext.into(),
                    name: ext.into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind,
                    balance_cents: 0,
                    balance_date: "2026-11-11".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let kind_of = |ext: &str| -> (i64, String) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT id, kind FROM accounts WHERE external_ref = ?1",
                [ext],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    fetch("P", AccountKind::Checking);
    fetch("U", AccountKind::Checking);
    v.set_account_kind(kind_of("P").0, AccountKind::Cash)
        .unwrap();
    fetch("P", AccountKind::Savings);
    fetch("U", AccountKind::Savings);
    assert_eq!(kind_of("P").1, "cash");
    assert_eq!(kind_of("U").1, "savings");
    std::fs::remove_file(path).ok();
}

/// #2164 (PR review): a card balance the bank does not report is kept by the
/// kind the account keeps: a credit card the user picked keeps its known
/// balance although the bank calls it a savings account; an unedited account
/// the bank calls a savings account takes the reported 0 as before.
#[test]
fn a_picked_credit_card_keeps_its_balance_when_the_bank_reports_none() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    let fetch = |ext: &str, balance: i64, reported: bool| {
        store_fetch(
            &v,
            ConnectorKind::EnableBanking,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: ext.into(),
                    name: ext.into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind: AccountKind::Savings,
                    balance_cents: balance,
                    balance_date: "2026-11-11".into(),
                }],
                balances_reported: if reported { vec![ext.into()] } else { vec![] },
                ..Default::default()
            },
        )
        .unwrap();
    };
    let account = |ext: &str| -> (i64, i64) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT id, balance_cents FROM accounts WHERE external_ref = ?1",
                [ext],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    fetch("K", -90_000, true);
    fetch("U", -90_000, true);
    v.set_account_kind(account("K").0, AccountKind::CreditCard)
        .unwrap();
    fetch("K", 0, false);
    fetch("U", 0, false);
    assert_eq!(account("K").1, -90_000);
    assert_eq!(account("U").1, 0);
    std::fs::remove_file(path).ok();
}

/// #2164 (PR review): the original loan amount is derived by the kind the
/// account has after the fetch, not the one the bank reports: a Loan the user
/// picked gets one, an account the bank calls a loan but the user re-filed does not.
#[test]
fn the_loan_amount_follows_the_kind_the_account_keeps() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    let fetch = |ext: &str, kind| {
        store_fetch(
            &v,
            ConnectorKind::EnableBanking,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: ext.into(),
                    name: ext.into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind,
                    balance_cents: -90_000,
                    balance_date: "2026-11-11".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let account_of = |ext: &str| -> (i64, Option<i64>) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT id, initial_balance_cents FROM accounts WHERE external_ref = ?1",
                [ext],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    for (ext, picked) in [("L", AccountKind::Loan), ("G", AccountKind::Cash)] {
        fetch(ext, AccountKind::Savings);
        let id = account_of(ext).0;
        v.set_account_kind(id, picked).unwrap();
        // repayments of +5000 each: before them the balance was -100000
        for (i, d) in ["2026-09-01", "2026-10-01"].iter().enumerate() {
            v.db()
                .unwrap()
                .execute(
                    "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents)
                     VALUES (?1, ?2, ?3, 5000)",
                    rusqlite::params![id, format!("{ext}{i}"), d],
                )
                .unwrap();
        }
    }
    fetch("L", AccountKind::Savings);
    fetch("G", AccountKind::Loan);
    assert_eq!(account_of("L").1, Some(100_000));
    assert_eq!(account_of("G").1, None);
    std::fs::remove_file(path).ok();
}

/// #2164 review: an owner the user cleared stays cleared when the bank reports
/// one; an owner nobody edited is still filled in.
#[test]
fn an_owner_the_user_cleared_is_not_refilled_by_a_fetch() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    let fetch = |ext: &str, owner: &str| {
        store_fetch(
            &v,
            ConnectorKind::EnableBanking,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: ext.into(),
                    name: ext.into(),
                    owner: owner.into(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind: AccountKind::Checking,
                    balance_cents: 0,
                    balance_date: "2026-11-11".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let owner_of = |ext: &str| -> (i64, String) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT id, owner FROM accounts WHERE external_ref = ?1",
                [ext],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    fetch("C", "Max Mustermann");
    fetch("U", "");
    v.set_account_owner(owner_of("C").0, String::new()).unwrap();
    fetch("C", "Max Mustermann");
    fetch("U", "Erika Mustermann");
    assert_eq!(owner_of("C").1, "");
    assert_eq!(owner_of("U").1, "Erika Mustermann");
    std::fs::remove_file(path).ok();
}

/// #2607: the Trade Republic cash account comes without an IBAN. The one the user types
/// in stays through the next fetch (which still reports none), so the account remains a
/// target of an Umbuchung.
#[test]
fn a_typed_iban_of_the_trade_republic_cash_account_survives_the_next_fetch() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(
            ConnectorKind::TradeRepublic,
            String::new(),
            "+4917012345678".into(),
        )
        .unwrap();
    let fetch = || {
        store_fetch(
            &v,
            ConnectorKind::TradeRepublic,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: "tr:cash".into(),
                    name: "Verrechnungskonto".into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind: AccountKind::Checking,
                    balance_cents: 0,
                    balance_date: "2026-12-06".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let cash = || {
        v.list_accounts()
            .unwrap()
            .into_iter()
            .find(|a| a.connection_id == Some(conn))
            .unwrap()
    };
    fetch();
    assert_eq!(cash().iban, "");
    assert!(cash().iban_editable);
    v.set_account_iban(cash().id, "DE02 1203 0000 0000 2020 51".into())
        .unwrap();
    fetch();
    assert_eq!(cash().iban, "DE02120300000000202051");
    assert!(cash().iban_editable, "a typed IBAN can be corrected");
    std::fs::remove_file(path).ok();
}

/// #1002: a stored Festgeld stays one when a later retrieval reports the account as Savings.
#[test]
fn stored_time_deposit_is_not_turned_back_into_savings() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    let acc = |kind| RemoteAccount {
        external_ref: "F".into(),
        name: "Festgeld".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind,
        balance_cents: 0,
        balance_date: "2026-11-11".into(),
    };
    let fetch = |kind| {
        store_fetch(
            &v,
            ConnectorKind::EnableBanking,
            conn,
            FetchResult {
                accounts: vec![acc(kind)],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let kind = || -> String {
        v.db()
            .unwrap()
            .query_row(
                "SELECT kind FROM accounts WHERE external_ref = 'F'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    fetch(AccountKind::TimeDeposit);
    assert_eq!(kind(), "time_deposit");
    fetch(AccountKind::Savings);
    assert_eq!(kind(), "time_deposit");
    std::fs::remove_file(path).ok();
}

/// #1630: a Bausparvertrag stored as savings before becomes "building_savings" (kind, symbol and
/// section) with the next retrieval; set by hand, it stays one when a bank reports Savings.
#[test]
fn stored_savings_becomes_building_savings_and_stays_one() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::Bhw, String::new(), "Bausparer".into())
        .unwrap();
    let fetch = |kind| {
        store_fetch(
            &v,
            ConnectorKind::Bhw,
            conn,
            FetchResult {
                accounts: vec![RemoteAccount {
                    external_ref: "B".into(),
                    name: "Bausparvertrag".into(),
                    owner: String::new(),
                    iban: String::new(),
                    account_number: String::new(),
                    currency: "EUR".into(),
                    kind,
                    balance_cents: 1_000_00,
                    balance_date: "2026-11-11".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    };
    let stored = || -> (String, String, String) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT a.kind, a.sf_symbol, g.builtin_role FROM accounts a
                   JOIN account_groups g ON g.id = a.group_id WHERE a.external_ref = 'B'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    // stored by a build before #1630
    fetch(AccountKind::Savings);
    assert_eq!(stored().0, "savings");
    fetch(AccountKind::BuildingSavings);
    assert_eq!(
        stored(),
        (
            "building_savings".to_string(),
            AccountKind::BuildingSavings.sf_symbol().to_string(),
            "Bausparen".to_string()
        )
    );
    // a bank that still says Savings does not turn it back
    fetch(AccountKind::Savings);
    assert_eq!(stored().0, "building_savings");
    std::fs::remove_file(path).ok();
}

/// #1630, review of #1650: an unlinked account that a fetch adopts by IBAN takes a new kind
/// with its symbol and section; one set to Bausparen by hand stays Bausparen on a Savings fetch.
#[test]
fn unlinked_account_adopted_as_building_savings_gets_its_section() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::Bhw, String::new(), "Bausparer".into())
        .unwrap();
    let unlinked = |name: &str, iban: &str| -> i64 {
        let id = v
            .create_offline_account(name.into(), AccountKind::Savings, "EUR".into(), 0)
            .unwrap();
        v.db()
            .unwrap()
            .execute(
                "UPDATE accounts SET iban = ?1 WHERE id = ?2",
                rusqlite::params![iban, id],
            )
            .unwrap();
        id
    };
    let fetched = |name: &str, iban: &str, kind| RemoteAccount {
        external_ref: iban.into(),
        name: name.into(),
        owner: String::new(),
        iban: iban.into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind,
        balance_cents: 0,
        balance_date: "2026-11-11".into(),
    };
    let state = |id: i64| -> (Option<i64>, String, String, String) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT a.connection_id, a.kind, a.sf_symbol, g.builtin_role FROM accounts a
                   JOIN account_groups g ON g.id = a.group_id WHERE a.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let converted = unlinked("Vertrag A", "DE02120300000000202051");
    let by_hand = unlinked("Vertrag B", "DE12500105170648489890");
    v.set_account_kind(by_hand, AccountKind::BuildingSavings)
        .unwrap();
    store_fetch(
        &v,
        ConnectorKind::Bhw,
        conn,
        FetchResult {
            accounts: vec![
                fetched(
                    "Vertrag A",
                    "DE02120300000000202051",
                    AccountKind::BuildingSavings,
                ),
                fetched("Vertrag B", "DE12500105170648489890", AccountKind::Savings),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let bausparen = (
        Some(conn),
        "building_savings".to_string(),
        AccountKind::BuildingSavings.sf_symbol().to_string(),
        "Bausparen".to_string(),
    );
    assert_eq!(
        state(converted),
        bausparen,
        "kind, symbol and section move together"
    );
    assert_eq!(
        state(by_hand).1,
        "building_savings",
        "a Savings report keeps it"
    );
    std::fs::remove_file(path).ok();
}

/// #1002: an unlinked Festgeld that a Savings fetch adopts by IBAN is linked,
/// but keeps its kind, symbol and group.
#[test]
fn unlinked_time_deposit_adopted_by_savings_fetch_keeps_kind() {
    let (v, path) = demo_vault();
    let iban = "DE02120300000000202051";
    let id = v
        .create_offline_account("Festgeld".into(), AccountKind::TimeDeposit, "EUR".into(), 0)
        .unwrap();
    v.db()
        .unwrap()
        .execute(
            "UPDATE accounts SET iban = ?1 WHERE id = ?2",
            rusqlite::params![iban, id],
        )
        .unwrap();
    let state = || -> (Option<i64>, String, Option<String>, Option<i64>) {
        v.db()
            .unwrap()
            .query_row(
                "SELECT connection_id, kind, sf_symbol, group_id FROM accounts WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let (linked, kind, symbol, group) = state();
    assert_eq!(linked, None);
    assert_eq!(kind, "time_deposit");

    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "Bank".into())
        .unwrap();
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![RemoteAccount {
                external_ref: "FG-1".into(),
                name: "Festgeld".into(),
                owner: String::new(),
                iban: iban.into(),
                account_number: String::new(),
                currency: "EUR".into(),
                kind: AccountKind::Savings,
                balance_cents: 0,
                balance_date: "2026-11-11".into(),
            }],
            ..Default::default()
        },
    )
    .unwrap();

    let live: i64 = v
        .db()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM accounts WHERE iban = ?1 AND deleted_ms IS NULL",
            [iban],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        live, 1,
        "the stored account is adopted, no second one created"
    );
    assert_eq!(
        state(),
        (Some(conn), "time_deposit".to_string(), symbol, group)
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn complete_account_list_marks_the_missing_ones() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "C24".into())
        .unwrap();
    let acc = |r: &str, name: &str| RemoteAccount {
        external_ref: r.into(),
        name: name.into(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: "2026-11-11".into(),
    };
    let three = || {
        vec![
            acc("DE23", "Girokonto"),
            acc("hs", "PocketZINS"),
            acc("DE48", "Gemeinschaftskonto"),
        ]
    };
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: three(),
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    // a partial sync (e.g. bank's daily limit) marks nothing
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("DE23", "Girokonto")],
            accounts_complete: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty());
    // an empty "complete" list is never trusted
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty());
    // the real case: new consent with only the main account
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("DE23", "Girokonto")],
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut names = s.revoked_accounts.clone();
    names.sort();
    assert_eq!(names, vec!["Gemeinschaftskonto", "PocketZINS"]);
    assert_eq!(v.connection_status(conn).unwrap().revoked_account_count, 2);
    // next sync: no repeated notice
    let s = store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc("DE23", "Girokonto")],
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.revoked_accounts.is_empty());
    // all three granted again: marks cleared
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: three(),
            accounts_complete: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(v.connection_status(conn).unwrap().revoked_account_count, 0);
    std::fs::remove_file(path).ok();
}

#[test]
fn renamed_refs_keep_the_account() {
    let (v, path) = demo_vault();
    let conn = v
        .add_bank_connection(ConnectorKind::EnableBanking, String::new(), "C24".into())
        .unwrap();
    let acc = |r: &str| RemoteAccount {
        external_ref: r.into(),
        name: "Girokonto".into(),
        owner: String::new(),
        iban: "DE00100000000000000001".into(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 100_00,
        balance_date: "2026-11-10".into(),
    };
    let count = || -> i64 {
        v.db()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM accounts WHERE connection_id = ?1",
                [conn],
                |r| r.get(0),
            )
            .unwrap()
    };
    let uid = "3fa85f64-5717-4562-b3fc-2c963f66afa6";
    let stable = "DE00100000000000000001";
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc(uid)],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(count(), 1);
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc(stable)],
            renamed_refs: vec![(uid.into(), stable.into())],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(count(), 1, "rename must not create a second account");
    // applying the same rename again is harmless
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![acc(stable)],
            renamed_refs: vec![(uid.into(), stable.into())],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(count(), 1);
    // a later sync recognises it as savings and learns its BBAN
    let mut savings = acc(stable);
    savings.kind = AccountKind::Savings;
    savings.account_number = "500240240000000099".into();
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![savings],
            ..Default::default()
        },
    )
    .unwrap();
    let (kind, number): (String, String) = v
        .db()
        .unwrap()
        .query_row(
            "SELECT kind, IFNULL(account_number, '') FROM accounts WHERE connection_id = ?1",
            [conn],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (kind.as_str(), number.as_str()),
        ("savings", "500240240000000099")
    );
    assert_eq!(count(), 1);
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn magic_demo_login_syncs_without_network_or_product_id() {
    let dir = std::env::temp_dir().join(format!("gc-magic-demo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v.girocrab");
    let v = Vault::open(path.to_str().unwrap().into(), vec![9u8; 32]).unwrap();
    // Real (non-demo) flag, no FinTS product ID set: only the login "Demo" makes it work.
    let id = v
        .add_fints_connection(
            "99999999".into(),
            "https://demo.invalid/fints".into(),
            "Demo-Bank".into(),
            " Demo ".into(),
            String::new(),
        )
        .unwrap();
    let s = v.clone().begin_sync(id, "12345".into(), false).unwrap();
    assert!(matches!(
        s.start().await.unwrap(),
        SyncStep::NeedsChallenge { .. }
    ));
    let _ = s.poll().await.unwrap();
    match s.poll().await.unwrap() {
        SyncStep::Finished { .. } => {}
        other => panic!("expected finish, got {other:?}"),
    }
    assert!(
        v.list_accounts()
            .unwrap()
            .iter()
            .any(|a| a.connection_id == Some(id))
    );
    // Any other login still needs the product ID.
    let other = v
        .add_fints_connection(
            "88888888".into(),
            "https://x.example/fints".into(),
            "X".into(),
            "someone".into(),
            String::new(),
        )
        .unwrap();
    // (Only without an embedded GiroCrab registration: release builds carry one.)
    if !fints::product_id::builtin_available() {
        assert!(matches!(
            v.clone().begin_sync(other, "1".into(), false),
            Err(CoreError::MissingSetting { .. })
        ));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn demo_push_tan_flow_imports_and_categorises() {
    let (v, path) = demo_vault();
    let conn = v
        .list_bank_connections()
        .unwrap()
        .into_iter()
        .find(|c| c.connector == ConnectorKind::VolksbankKasselGoettingen)
        .unwrap();
    let before = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "Musterbank Girokonto" && a.connection_id == Some(conn.id))
        .unwrap();
    let s = v.clone().begin_sync(conn.id, "pin".into(), true).unwrap();
    match s.start().await.unwrap() {
        SyncStep::NeedsChallenge { challenge } => {
            assert_eq!(challenge.kind, ChallengeKind::DecoupledPush)
        }
        other => panic!("expected push challenge, got {other:?}"),
    }
    assert!(matches!(
        s.poll().await.unwrap(),
        SyncStep::StillWaiting { .. }
    ));
    match s.poll().await.unwrap() {
        SyncStep::Finished { summary } => {
            assert_eq!(summary.transactions_imported, 1);
            assert_eq!(
                summary.transactions_categorized, 1,
                "REWE booking is categorised by a rule"
            );
        }
        other => panic!("expected finish, got {other:?}"),
    }
    let after = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.id == before.id)
        .unwrap();
    assert_eq!(after.balance_cents, before.balance_cents - 27_65);
    assert!(matches!(s.poll().await, Err(CoreError::SessionClosed)));
    let _ = std::fs::remove_file(path);
}

/// "<Konto> abrufen" (#1124): only that account of the login is stored.
#[tokio::test]
async fn account_sync_stores_only_that_account() {
    let (v, path) = demo_vault();
    let conn = v
        .list_bank_connections()
        .unwrap()
        .into_iter()
        .find(|c| c.connector == ConnectorKind::VolksbankKasselGoettingen)
        .unwrap();
    let accounts: Vec<_> = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .filter(|a| a.connection_id == Some(conn.id))
        .collect();
    assert!(accounts.len() > 1, "the demo login has several accounts");
    let giro = accounts
        .iter()
        .find(|a| a.name == "Musterbank Girokonto")
        .unwrap();
    let other = accounts.iter().find(|a| a.id != giro.id).unwrap();
    let last_sync = |v: &Arc<Vault>| {
        v.list_bank_connections()
            .unwrap()
            .into_iter()
            .find(|c| c.id == conn.id)
            .unwrap()
            .last_sync_unix
    };
    let synced_before = last_sync(&v);
    async fn run(s: &SyncSession) -> SyncSummary {
        let mut step = s.start().await.unwrap();
        loop {
            match step {
                SyncStep::Finished { summary } => return summary,
                _ => step = s.poll().await.unwrap(),
            }
        }
    }
    // The demo bank books its new entry on the giro account: syncing
    // another account of the login leaves it out.
    let s = v
        .clone()
        .begin_account_sync(other.id, "pin".into(), true)
        .unwrap();
    assert_eq!(run(&s).await.transactions_imported, 0);
    let stored = |id: i64| {
        v.list_accounts()
            .unwrap()
            .into_iter()
            .find(|a| a.id == id)
            .unwrap()
    };
    assert_eq!(stored(giro.id).balance_cents, giro.balance_cents);
    assert!(accounts.iter().all(|a| !stored(a.id).access_revoked));
    // the login counts as synced only after a full sync (automatic sync)
    assert_eq!(last_sync(&v), synced_before);
    // the fetched account notes its own time (#1716), the others keep theirs
    let now = crate::dates::now_ms() / 1000;
    let fetched = stored(other.id)
        .last_fetch_unix
        .expect("fetch time of the account");
    assert!(
        (now - 10..=now + 10).contains(&fetched),
        "{fetched} vs {now}"
    );
    for a in accounts.iter().filter(|a| a.id != other.id) {
        assert_eq!(
            stored(a.id).last_fetch_unix,
            a.last_fetch_unix,
            "{}",
            a.name
        );
    }
    let s = v
        .clone()
        .begin_account_sync(giro.id, "pin".into(), true)
        .unwrap();
    assert_eq!(run(&s).await.transactions_imported, 1);
    assert_eq!(stored(giro.id).balance_cents, giro.balance_cents - 27_65);
    // an archived account is not synced at all: everything would be dropped
    v.set_account_archived(other.id, true).unwrap();
    assert!(matches!(
        v.clone().begin_account_sync(other.id, "pin".into(), true),
        Err(CoreError::InvalidInput { .. })
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn single_account_sync_of_a_moneymoney_ref_syncs_the_whole_login() {
    use super::persist::single_account_ref;
    let none = || -> CoreResult<Vec<String>> { Ok(vec![]) };
    assert_eq!(
        single_account_ref("DE02120300000000202051".into(), none).unwrap(),
        Some("DE02120300000000202051".into())
    );
    // marked by "Abrufweg umstellen", or imported and not yet taken over (#1417)
    for r in [
        "moneymoney-db:switch:DE02120300000000202051",
        "moneymoney-db:A1B2C3",
    ] {
        assert_eq!(single_account_ref(r.into(), none).unwrap(), None, "{r}");
        let skipped = || -> CoreResult<Vec<String>> { Ok(vec![r.to_string()]) };
        assert!(matches!(
            single_account_ref(r.into(), skipped),
            Err(CoreError::InvalidInput { .. })
        ));
    }
}

#[tokio::test]
async fn account_sync_after_switching_takes_the_account_over() {
    let (v, path) = demo_vault();
    let conn = v
        .list_bank_connections()
        .unwrap()
        .into_iter()
        .find(|c| c.connector == ConnectorKind::VolksbankKasselGoettingen)
        .unwrap();
    let giro = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.connection_id == Some(conn.id) && a.name == "Musterbank Girokonto")
        .unwrap();
    let ext = |v: &Arc<Vault>| -> String {
        v.db()
            .unwrap()
            .query_row(
                "SELECT external_ref FROM accounts WHERE id = ?1",
                [giro.id],
                |r| r.get(0),
            )
            .unwrap()
    };
    let old = ext(&v);
    assert!(v.account_has_scoped_sync(giro.id, conn.id).unwrap());
    assert!(!v.account_has_scoped_sync(giro.id, conn.id + 1).unwrap());
    assert!(
        v.clone()
            .begin_strict_account_sync(giro.id, conn.id + 1, "pin".into(), true)
            .is_err()
    );
    // as "Abrufweg umstellen" leaves it: the account under the marked ref
    v.db()
        .unwrap()
        .execute(
            "UPDATE accounts SET external_ref = ?1 WHERE id = ?2",
            params![format!("moneymoney-db:switch:{old}"), giro.id],
        )
        .unwrap();
    assert!(!v.account_has_scoped_sync(giro.id, conn.id).unwrap());
    assert!(
        v.clone()
            .begin_strict_account_sync(giro.id, conn.id, "pin".into(), true)
            .is_err()
    );
    let s = v
        .clone()
        .begin_account_sync(giro.id, "pin".into(), true)
        .unwrap();
    let mut step = s.start().await.unwrap();
    let summary = loop {
        match step {
            SyncStep::Finished { summary } => break summary,
            _ => step = s.poll().await.unwrap(),
        }
    };
    // the whole login was synced: the account is taken over and gets its booking
    assert_eq!(ext(&v), old);
    assert!(v.account_has_scoped_sync(giro.id, conn.id).unwrap());
    assert!(
        v.clone()
            .begin_strict_account_sync(giro.id, conn.id, "pin".into(), true)
            .is_ok()
    );
    assert_eq!(summary.transactions_imported, 1);
    let _ = std::fs::remove_file(path);
}

#[test]
fn only_among_names_the_account_of_a_single_account_sync() {
    let refs = vec!["a".to_string(), "b".to_string()];
    let mut ctx = ConnectContext::default();
    assert_eq!(ctx.only_among(&refs), None);
    ctx.only_account = Some("b".into());
    assert_eq!(ctx.only_among(&refs), Some("b"));
    // not among the bank's accounts under its stored ref: all, cut down later
    ctx.only_account = Some("old-b".into());
    assert_eq!(ctx.only_among(&refs), None);
}

#[test]
fn keep_only_follows_a_renamed_ref_and_keeps_revocations() {
    let account = |r: &str| RemoteAccount {
        external_ref: r.into(),
        name: String::new(),
        owner: String::new(),
        iban: String::new(),
        account_number: String::new(),
        currency: "EUR".into(),
        kind: AccountKind::Checking,
        balance_cents: 0,
        balance_date: String::new(),
    };
    let mut data = FetchResult {
        accounts: vec![account("new-a"), account("b")],
        renamed_refs: vec![("a".into(), "new-a".into())],
        revoked_refs: vec!["c".into()],
        holds_incomplete: vec!["new-a".into(), "b".into()],
        accounts_complete: true,
        ..Default::default()
    };
    data.keep_only("a");
    assert_eq!(data.accounts.len(), 1);
    assert_eq!(data.accounts[0].external_ref, "new-a");
    assert_eq!(data.revoked_refs, ["c"]);
    // the one account's incomplete hold list stays incomplete
    assert_eq!(data.holds_incomplete, ["new-a"]);
    assert!(!data.accounts_complete && data.single_account);
}

#[tokio::test]
async fn demo_code_and_redirect_flows() {
    let (v, path) = demo_vault();
    let conns = v.list_bank_connections().unwrap();
    let tr = conns
        .iter()
        .find(|c| c.connector == ConnectorKind::TradeRepublic)
        .unwrap();
    let s = v.clone().begin_sync(tr.id, "1234".into(), true).unwrap();
    assert!(
        matches!(s.start().await.unwrap(), SyncStep::NeedsChallenge { challenge } if challenge.kind == ChallengeKind::Code)
    );
    assert!(
        s.submit_code("12".into()).await.is_err(),
        "bad code rejected"
    );
    let amex = conns
        .iter()
        .find(|c| c.connector == ConnectorKind::AmericanExpress)
        .unwrap();
    let s = v.clone().begin_sync(amex.id, String::new(), true).unwrap();
    assert!(
        matches!(s.start().await.unwrap(), SyncStep::NeedsChallenge { challenge } if challenge.kind == ChallengeKind::Redirect)
    );
    assert!(matches!(
        s.submit_code("https://localhost/cb?code=x".into())
            .await
            .unwrap(),
        SyncStep::Finished { .. }
    ));
    let pp_id = v
        .add_bank_connection(
            ConnectorKind::PayPal,
            String::new(),
            "demo@example.org".into(),
        )
        .unwrap();
    let pp = v
        .list_bank_connections()
        .unwrap()
        .into_iter()
        .find(|c| c.id == pp_id)
        .unwrap();
    let s = v.clone().begin_sync(pp.id, String::new(), true).unwrap();
    assert!(matches!(
        s.start().await.unwrap(),
        SyncStep::Finished { .. }
    ));
    // Real (non-demo) sync refuses to start without the user's own keys.
    assert!(matches!(
        v.clone().begin_sync(pp.id, String::new(), false),
        Err(CoreError::MissingSetting { .. })
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn amounts_above_the_sepa_limit_are_rejected_before_the_tan() {
    use crate::connectors::fints::sepa::MAX_AMOUNT_CENTS;
    use crate::models::{StandingOrderAction, StandingOrderRequest};
    let (v, path) = demo_vault();
    let acc = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "Musterbank Girokonto" && a.connection_id.is_some())
        .unwrap();
    let transfer =
        |amount: i64, instant: bool, execution_date: Option<String>| SepaTransferRequest {
            account_id: acc.id,
            recipient_name: "Müller GmbH".into(),
            recipient_iban: "DE89370400440532013000".into(),
            recipient_bic: None,
            amount_cents: amount,
            purpose: "Rechnung 42".into(),
            instant,
            execution_date,
        };
    let later = crate::dates::iso(crate::dates::today() + crate::dates::days(10));
    for (instant, date) in [(false, None), (true, None), (false, Some(later.clone()))] {
        assert!(
            v.clone()
                .begin_transfer(
                    transfer(MAX_AMOUNT_CENTS, instant, date.clone()),
                    "pin".into(),
                    true
                )
                .is_ok()
        );
        assert!(matches!(
            v.clone().begin_transfer(
                transfer(MAX_AMOUNT_CENTS + 1, instant, date),
                "pin".into(),
                true
            ),
            Err(CoreError::InvalidInput { .. })
        ));
    }
    // A valid monthly schedule (first date on the execution day), so only the
    // amount decides.
    let first_of_month = (crate::dates::today() + crate::dates::days(40)).first_of_month();
    let order = |amount: i64| StandingOrderRequest {
        account_id: acc.id,
        action: StandingOrderAction::Create,
        order_row_id: None,
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        recipient_bic: None,
        amount_cents: amount,
        purpose: "Miete".into(),
        first_date: crate::dates::iso(first_of_month),
        last_date: None,
        time_unit: "M".into(),
        interval: 1,
        exec_day: 1,
    };
    assert!(
        v.clone()
            .begin_standing_order(order(MAX_AMOUNT_CENTS), "pin".into(), true)
            .is_ok()
    );
    assert!(matches!(
        v.clone()
            .begin_standing_order(order(MAX_AMOUNT_CENTS + 1), "pin".into(), true),
        Err(CoreError::InvalidInput { .. })
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn savings_transfer_only_goes_to_an_own_active_checking_account() {
    let (v, path) = demo_vault();
    let accounts = v.list_accounts().unwrap();
    let savings = accounts
        .iter()
        .find(|a| a.name == "Tagesgeld Plus" && a.connection_id.is_some())
        .unwrap();
    assert_eq!(savings.kind, AccountKind::Savings);
    let own = accounts
        .iter()
        .find(|a| a.name == "Musterbank Girokonto" && a.connection_id.is_some())
        .unwrap();
    let send = |iban: &str| {
        v.clone().begin_transfer(
            SepaTransferRequest {
                account_id: savings.id,
                recipient_name: "Müller GmbH".into(),
                recipient_iban: iban.into(),
                recipient_bic: None,
                amount_cents: 100,
                purpose: "Test".into(),
                instant: false,
                execution_date: None,
            },
            "pin".into(),
            true,
        )
    };
    // Third party and another savings account are refused.
    assert!(matches!(
        send("DE02120300000000202051"),
        Err(CoreError::InvalidInput { .. })
    ));
    let other_savings = accounts
        .iter()
        .find(|a| a.name == "Tagesgeld Familie")
        .unwrap();
    assert!(matches!(
        send(&other_savings.iban),
        Err(CoreError::InvalidInput { .. })
    ));
    // Own checking account (spaces and case ignored) is accepted.
    let spaced = own
        .iban
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap().to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(send(&spaced).is_ok());
    // An archived target no longer counts as own.
    v.set_account_archived(own.id, true).unwrap();
    assert!(matches!(
        send(&own.iban),
        Err(CoreError::InvalidInput { .. })
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn savings_batch_transfer_only_goes_to_own_active_checking_accounts() {
    use crate::models::{BatchPaymentInput, BatchTransferRequest};
    let (v, path) = demo_vault();
    let accounts = v.list_accounts().unwrap();
    let savings = accounts
        .iter()
        .find(|a| a.name == "Tagesgeld Plus" && a.connection_id.is_some())
        .unwrap();
    let own = accounts
        .iter()
        .find(|a| a.name == "Musterbank Girokonto" && a.connection_id.is_some())
        .unwrap();
    let payment = |iban: &str| BatchPaymentInput {
        name: "Müller GmbH".into(),
        iban: iban.into(),
        bic: None,
        amount_cents: 100,
        purpose: "Test".into(),
    };
    let send = |ibans: &[&str]| {
        v.clone().begin_batch_transfer(
            BatchTransferRequest {
                account_id: savings.id,
                payments: ibans.iter().map(|i| payment(i)).collect(),
                batch_booking: true,
                execution_date: None,
            },
            "pin".into(),
            true,
        )
    };
    // A third party is refused, even when it is only one payment of the batch.
    assert!(matches!(
        send(&["DE02120300000000202051"]),
        Err(CoreError::InvalidInput { .. })
    ));
    let err = send(&[own.iban.as_str(), "DE02120300000000202051"]).err();
    assert!(matches!(err, Some(CoreError::InvalidInput { .. })));
    // The error names the rejected payment (one-based position).
    assert!(err.unwrap().to_string().contains("Zahlung 2:"));
    // Only own active checking accounts pass.
    assert!(send(&[own.iban.as_str()]).is_ok());
    let _ = std::fs::remove_file(path);
}

#[tokio::test(start_paused = true)]
async fn demo_transfer_flow_adds_pending_booking_and_suggests_recipient() {
    let (v, path) = demo_vault();
    let acc = v
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "Musterbank Girokonto" && a.connection_id.is_some())
        .unwrap();
    let req = |iban: &str, amount: i64| SepaTransferRequest {
        account_id: acc.id,
        recipient_name: "Müller GmbH".into(),
        recipient_iban: iban.into(),
        recipient_bic: None,
        amount_cents: amount,
        purpose: "Rechnung 42".into(),
        instant: true,
        execution_date: None,
    };
    assert!(
        v.clone()
            .begin_transfer(req("DE89370400440532013001", 100), "pin".into(), true)
            .is_err()
    );
    assert!(
        v.clone()
            .begin_transfer(req("DE89370400440532013000", 0), "pin".into(), true)
            .is_err()
    );
    let s = v
        .clone()
        .begin_transfer(req("DE89 3704 0044 0532 0130 00", 1250), "pin".into(), true)
        .unwrap();
    let mut step = s.start().await.unwrap();
    let mut challenges = 0;
    while matches!(
        step,
        TransferStep::NeedsChallenge { .. } | TransferStep::StillWaiting { .. }
    ) {
        challenges += 1;
        step = s.poll().await.unwrap();
    }
    assert!(challenges >= 2, "login + transfer challenge");
    let TransferStep::Finished { outcome } = &step else {
        panic!("{step:?}")
    };
    assert!(outcome.instant);
    assert!(outcome.end_to_end_id.starts_with("GC") && outcome.end_to_end_id.len() == 32);
    let page = v
        .list_transactions(BookingFilter {
            account_ids: vec![acc.id],
            category_id: None,
            include_subcategories: false,
            uncategorized_only: false,
            search: Some("Müller GmbH".into()),
            date_from: None,
            date_to: None,
            limit: 10,
            offset: 0,
            scope: BookingScope::All,
            merchant_key: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.transactions.len(), 1);
    assert_eq!(page.transactions[0].amount_cents, -1250);
    assert_eq!(
        page.transactions[0].counterparty_iban,
        "DE89370400440532013000"
    );
    let sug = v.suggest_recipients("müller".into(), 5).unwrap();
    assert_eq!(sug.len(), 1);
    assert_eq!(sug[0].iban, "DE89370400440532013000");
    assert!(matches!(s.poll().await, Err(CoreError::SessionClosed)));

    // Runs a transfer to the end, approving every challenge.
    async fn run(s: &TransferSession) -> (TransferStep, Vec<String>) {
        let mut step = s.start().await.unwrap();
        let mut titles = Vec::new();
        while let TransferStep::NeedsChallenge { challenge }
        | TransferStep::StillWaiting { challenge } = &step
        {
            titles.push(challenge.title.clone());
            step = s.poll().await.unwrap();
        }
        (step, titles)
    }
    let bookings = |name: &str| {
        v.list_transactions(BookingFilter {
            account_ids: vec![acc.id],
            category_id: None,
            include_subcategories: false,
            uncategorized_only: false,
            search: Some(name.into()),
            date_from: None,
            date_to: None,
            limit: 10,
            offset: 0,
            scope: BookingScope::All,
            merchant_key: None,
            ..Default::default()
        })
        .unwrap()
        .transactions
    };

    // Bank does not offer instant: declined, nothing sent, no booking,
    // and no automatic regular transfer.
    let mut slow = req("DE89370400440532013000", 990);
    slow.recipient_name = "Langsam AG".into();
    let s = v.clone().begin_transfer(slow, "pin".into(), true).unwrap();
    let (step, titles) = run(&s).await;
    assert!(
        matches!(step, TransferStep::InstantDeclined { .. }),
        "{step:?}"
    );
    assert!(
        !titles.iter().any(|t| t.contains("Überweisung")),
        "only the login, no transfer approval: {titles:?}"
    );
    assert!(bookings("Langsam AG").is_empty());
    assert!(matches!(s.poll().await, Err(CoreError::SessionClosed)));

    // Ambiguous reply after the approval: unknown, booking marked as
    // unclear, session over (nothing resent).
    let mut unclear = req("DE89370400440532013000", 770);
    unclear.recipient_name = "Unklar KG".into();
    let s = v
        .clone()
        .begin_transfer(unclear, "pin".into(), true)
        .unwrap();
    let (step, _) = run(&s).await;
    let TransferStep::OutcomeUnknown { end_to_end_id, .. } = &step else {
        panic!("{step:?}")
    };
    assert!(end_to_end_id.starts_with("GC"));
    let b = bookings("Unklar KG");
    assert_eq!(b.len(), 1);
    assert!(
        b[0].booking_text.contains("Status unklar"),
        "{}",
        b[0].booking_text
    );
    assert!(matches!(s.poll().await, Err(CoreError::SessionClosed)));

    // Connection lost after the approval: unknown as well, not an error.
    let mut lost = req("DE89370400440532013000", 660);
    lost.recipient_name = "Netzfehler GmbH".into();
    let s = v.clone().begin_transfer(lost, "pin".into(), true).unwrap();
    let (step, _) = run(&s).await;
    assert!(
        matches!(step, TransferStep::OutcomeUnknown { .. }),
        "{step:?}"
    );
    assert_eq!(bookings("Netzfehler GmbH").len(), 1);

    // Regular transfer: never a second order either.
    let mut regular = req("DE89370400440532013000", 550);
    regular.instant = false;
    regular.recipient_name = "Regulär OHG".into();
    let s = v
        .clone()
        .begin_transfer(regular, "pin".into(), true)
        .unwrap();
    let (step, _) = run(&s).await;
    let TransferStep::Finished { outcome } = &step else {
        panic!("{step:?}")
    };
    assert!(!outcome.instant);

    // Name check: close match needs confirmation, then the approval.
    let mut close = req("DE89370400440532013000", 500);
    close.recipient_name = "Fast Mustermann".into();
    let s = v.clone().begin_transfer(close, "pin".into(), true).unwrap();
    let mut step = s.start().await.unwrap();
    while matches!(
        step,
        TransferStep::NeedsChallenge { .. } | TransferStep::StillWaiting { .. }
    ) {
        step = s.poll().await.unwrap();
    }
    let TransferStep::NeedsPayeeConfirmation { check } = step else {
        panic!("{step:?}")
    };
    assert_eq!(check.result, PayeeMatch::CloseMatch);
    assert_eq!(check.bank_name.as_deref(), Some("Erika Mustermann"));
    let mut step = s.confirm_payee().await.unwrap();
    while matches!(
        step,
        TransferStep::NeedsChallenge { .. } | TransferStep::StillWaiting { .. }
    ) {
        step = s.poll().await.unwrap();
    }
    assert!(matches!(step, TransferStep::Finished { .. }));

    // Cancelling at the name check sends nothing.
    let mut wrong = req("DE89370400440532013000", 700);
    wrong.recipient_name = "Falsch GmbH".into();
    let s = v.clone().begin_transfer(wrong, "pin".into(), true).unwrap();
    let mut step = s.start().await.unwrap();
    while matches!(
        step,
        TransferStep::NeedsChallenge { .. } | TransferStep::StillWaiting { .. }
    ) {
        step = s.poll().await.unwrap();
    }
    assert!(matches!(
        step,
        TransferStep::NeedsPayeeConfirmation {
            check: PayeeCheck {
                result: PayeeMatch::NoMatch,
                ..
            }
        }
    ));
    s.cancel().await;
    assert!(matches!(
        s.confirm_payee().await,
        Err(CoreError::SessionClosed)
    ));
    let _ = std::fs::remove_file(path);
}

/// Order accounts (Amazon) are proof accounts: they start outside the overall
/// money totals (#337), only on creation — a re-fetch keeps the user's choice.
#[test]
fn amazon_accounts_start_outside_the_totals_only_on_creation() {
    let p_dir = crate::test_support::TempDir::new("girocrab-amz-total");
    let p = p_dir.join("v.db");
    let v = Vault::open(p.to_string_lossy().to_string(), vec![3u8; 32]).unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::AmazonOrders, String::new(), "login".into())
        .unwrap();
    let mk = || FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "orders".into(),
            name: "Amazon Bestellungen".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: String::new(),
            currency: "EUR".into(),
            kind: AccountKind::PaymentService,
            balance_cents: 0,
            balance_date: "2026-11-16".into(),
        }],
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::AmazonOrders, conn, mk()).unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    assert!(!acc.include_in_total, "new order account starts excluded");
    assert!(!acc.in_total, "effective flag follows");
    // the user switches it back on; the next fetch keeps that choice
    v.set_account_include_in_total(acc.id, true).unwrap();
    store_fetch(&v, ConnectorKind::AmazonOrders, conn, mk()).unwrap();
    let acc = v.list_accounts().unwrap().pop().unwrap();
    assert!(acc.include_in_total, "re-fetch keeps the user's choice");
    assert!(acc.in_total);
}

mod account_selection;
mod bank_name;
mod bankdata;
mod banking_gate;
mod batch_transfer;
mod body_limit;
mod content_id;
mod direct_debit;
mod document_matching;
mod easybank_listing;
mod fetch_prompt;
mod history;
mod hold_takeover;
mod import_takeover;
mod payment_method;
mod postbox;
pub(crate) mod redirects;
mod scalable_activities;
mod scalable_day_change;
mod scheduled_confirmed;
mod standing_order;
mod statements_auto;
mod sync_session_retry;
mod transfer_cancel;
mod uberspace_pages;

/// Local server answering every request with a redirect to `location(port)`;
/// returns (port, request counter).
fn redirect_server(
    location: fn(u16) -> String,
) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let _ = s.read(&mut buf);
            let resp = if n == 0 {
                format!(
                    "HTTP/1.1 307 Moved\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    location(port)
                )
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });
    (port, hits)
}

#[tokio::test]
async fn credential_clients_do_not_follow_redirects_to_another_host() {
    let (port, hits) = redirect_server(|p| format!("http://localhost:{p}/other"));
    let c = super::http_client_same_host().unwrap();
    let r = c
        .post(format!("http://127.0.0.1:{port}/login"))
        .body("user=a&pin=secret")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 307);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn credential_clients_still_follow_redirects_inside_the_host() {
    let (port, hits) = redirect_server(|p| format!("http://127.0.0.1:{p}/next"));
    let c = super::http_client_same_host().unwrap();
    let r = c
        .post(format!("http://127.0.0.1:{port}/login"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
}

fn fetch_with_document() -> FetchResult {
    FetchResult {
        accounts: vec![RemoteAccount {
            external_ref: "tr:cash".into(),
            name: "Verrechnungskonto".into(),
            owner: String::new(),
            iban: String::new(),
            account_number: String::new(),
            currency: "EUR".into(),
            kind: AccountKind::Checking,
            balance_cents: 100,
            balance_date: "2026-11-10".into(),
        }],
        documents: vec![crate::documents::RemoteDocument {
            delivered: String::new(),
            account_ref: "tr:cash".into(),
            booking_external_id: None,
            title: "Kosteninformation".into(),
            doc_type: "postbox".into(),
            mime_type: "application/pdf".into(),
            file_name: "k.pdf".into(),
            bytes: b"%PDF-1.4 x".to_vec(),
            source_url: "tr:doc:1".into(),
            date: "2026-11-01".into(),
        }],
        ..Default::default()
    }
}

#[test]
fn comdirect_keeps_an_ambiguous_postbox_document_without_an_account() {
    let dir = crate::test_support::TempDir::new("girocrab-comdirect-ambiguous-postbox");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().into_owned(),
        vec![3u8; 32],
    )
    .unwrap();
    let kind = ConnectorKind::Comdirect;
    let conn = v
        .add_bank_connection(kind, String::new(), "login".into())
        .unwrap();
    let mut fetched = fetch_with_document();
    let first = &mut fetched.accounts[0];
    first.external_ref = "giro-1".into();
    first.name = "Girokonto 1".into();
    first.iban = "DE75200411550765432100".into();
    fetched.accounts.push(RemoteAccount {
        external_ref: "giro-2".into(),
        name: "Girokonto 2".into(),
        iban: "DE61200411550876543210".into(),
        ..fetched.accounts[0].clone()
    });
    let notice = &mut fetched.documents[0];
    notice.account_ref.clear();
    notice.title = "Kundeninformation".into();
    notice.source_url = "comdirect:postbox:ambiguous".into();
    comdirect_postbox::assign_documents(
        &mut fetched.documents,
        &fetched.accounts.iter().collect::<Vec<_>>(),
    );
    assert!(fetched.documents[0].account_ref.is_empty());
    store_fetch(&v, kind, conn, fetched).unwrap();
    let account_id: Option<i64> = v
        .db()
        .unwrap()
        .query_row(
            "SELECT account_id FROM booking_documents WHERE source_url = ?1",
            ["comdirect:postbox:ambiguous"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(account_id, None);
}

#[test]
fn document_retrieval_is_on_by_default_and_per_connection() {
    let dir = crate::test_support::TempDir::new("girocrab-docs-switch");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![3u8; 32],
    )
    .unwrap();
    let a = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "a".into())
        .unwrap();
    let b = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "b".into())
        .unwrap();
    assert!(v.documents_fetch_enabled(a).unwrap());
    // only banks that deliver documents offer the switch
    assert!(v.documents_fetch_supported(a).unwrap());
    let ibkr = v
        .add_bank_connection(ConnectorKind::Ibkr, String::new(), "c".into())
        .unwrap();
    assert!(!v.documents_fetch_supported(ibkr).unwrap());
    v.set_documents_fetch(a, false).unwrap();
    assert!(!v.documents_fetch_enabled(a).unwrap());
    assert!(
        v.documents_fetch_enabled(b).unwrap(),
        "another connection is not affected"
    );
    v.set_documents_fetch(a, true).unwrap();
    assert!(v.documents_fetch_enabled(a).unwrap());
}

#[test]
fn switching_retrieval_on_again_catches_up_until_a_sync_brings_nothing_new() {
    let dir = crate::test_support::TempDir::new("girocrab-docs-catchup");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![5u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    let catchup = format!("documents.fetch.catchup.{conn}");
    let off_since = format!("documents.fetch.off_since.{conn}");
    // never switched off: nothing to catch up
    v.set_documents_fetch(conn, true).unwrap();
    assert_eq!(v.get_setting(catchup.clone()).unwrap(), None);
    // off: the day is noted; on again: it becomes the catch-up day
    v.set_documents_fetch(conn, false).unwrap();
    let day = v.get_setting(off_since.clone()).unwrap();
    assert!(day.is_some());
    v.set_documents_fetch(conn, true).unwrap();
    assert_eq!(v.get_setting(catchup.clone()).unwrap(), day);
    assert_eq!(v.get_setting(off_since.clone()).unwrap(), None);
    // switched off again (and on) while it runs: the oldest day stays
    v.set_setting(catchup.clone(), "2026-01-01".into()).unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    v.set_documents_fetch(conn, true).unwrap();
    assert_eq!(
        v.get_setting(catchup.clone()).unwrap().as_deref(),
        Some("2026-01-01")
    );
    // switched off twice in a row: the first day counts
    v.set_documents_fetch(conn, false).unwrap();
    v.set_setting(off_since.clone(), "2026-02-02".into())
        .unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    assert_eq!(
        v.get_setting(off_since.clone()).unwrap().as_deref(),
        Some("2026-02-02")
    );
    v.set_documents_fetch(conn, true).unwrap();
    assert_eq!(
        v.get_setting(catchup.clone()).unwrap().as_deref(),
        Some("2026-01-01")
    );
    v.set_setting(catchup.clone(), day.clone().unwrap())
        .unwrap();
    // a sync that stores documents keeps the catch-up going …
    store_fetch(
        &v,
        ConnectorKind::TradeRepublic,
        conn,
        fetch_with_document(),
    )
    .unwrap();
    assert_eq!(v.get_setting(catchup.clone()).unwrap(), day);
    // a sync that left documents out (failed request, limit) does not end it either
    let mut left_out = fetch_with_document();
    left_out.documents.clear();
    left_out.documents_incomplete = true;
    store_fetch(&v, ConnectorKind::TradeRepublic, conn, left_out).unwrap();
    assert_eq!(v.get_setting(catchup.clone()).unwrap(), day);
    // … and the first one with nothing new ends it
    store_fetch(
        &v,
        ConnectorKind::TradeRepublic,
        conn,
        fetch_with_document(),
    )
    .unwrap();
    assert_eq!(v.get_setting(catchup.clone()).unwrap(), None);
    // while it is off, a sync does not end a running catch-up
    v.set_documents_fetch(conn, false).unwrap();
    v.set_documents_fetch(conn, true).unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    store_fetch(
        &v,
        ConnectorKind::TradeRepublic,
        conn,
        fetch_with_document(),
    )
    .unwrap();
    assert!(v.get_setting(catchup).unwrap().is_some());
}

#[test]
fn a_deleted_connection_forgets_its_document_retrieval_settings() {
    let dir = crate::test_support::TempDir::new("girocrab-docs-forget");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![6u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    v.set_documents_fetch(conn, true).unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    let keys = [
        format!("documents.fetch.{conn}"),
        format!("documents.fetch.off_since.{conn}"),
        format!("documents.fetch.catchup.{conn}"),
    ];
    for key in &keys {
        assert!(v.get_setting(key.clone()).unwrap().is_some(), "{key}");
    }
    v.delete_bank_connection(conn).unwrap();
    for key in &keys {
        assert_eq!(v.get_setting(key.clone()).unwrap(), None, "{key}");
    }
}

#[test]
fn a_fetch_stores_no_documents_while_retrieval_is_off() {
    let dir = crate::test_support::TempDir::new("girocrab-docs-off");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![4u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::TradeRepublic, String::new(), "login".into())
        .unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    let summary = store_fetch(
        &v,
        ConnectorKind::TradeRepublic,
        conn,
        fetch_with_document(),
    )
    .unwrap();
    // the log can say why no document came
    assert!(summary.documents_off);
    assert!(
        v.list_all_documents(crate::documents::DocumentFilter::default())
            .unwrap()
            .is_empty()
    );
    // on again: the same delivery is stored
    v.set_documents_fetch(conn, true).unwrap();
    let on = store_fetch(
        &v,
        ConnectorKind::TradeRepublic,
        conn,
        fetch_with_document(),
    )
    .unwrap();
    assert!(!on.documents_off);
    assert_eq!(
        v.list_all_documents(crate::documents::DocumentFilter::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn portal_connections_list_nothing_to_download_while_retrieval_is_off() {
    let dir = crate::test_support::TempDir::new("girocrab-docs-portal");
    let v = Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![5u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(ConnectorKind::Fnz, String::new(), "login".into())
        .unwrap();
    v.set_documents_fetch(conn, false).unwrap();
    // not even a list that would be invalid is looked at
    assert!(
        v.clone()
            .pending_fnz_documents(conn, "kein json".into())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn managed_hold_prefix_survives_same_amount_payment_until_removed_from_list() {
    let _p_dir = crate::test_support::TempDir::new("girocrab-hold-1111");
    let v = Vault::open(
        _p_dir.join("v.db").to_string_lossy().to_string(),
        vec![3u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(
            ConnectorKind::PayPal,
            String::new(),
            "user@example.com".into(),
        )
        .unwrap();
    let mut f1 = FetchResult::default();
    f1.accounts.push(RemoteAccount {
        external_ref: "paypal:EUR".into(),
        name: "PayPal".into(),
        owner: "user@example.com".into(),
        iban: String::new(),
        account_number: "user@example.com".into(),
        currency: "EUR".into(),
        kind: AccountKind::PaymentService,
        balance_cents: 100_00,
        balance_date: "2026-11-18".into(),
    });
    f1.hold_prefix = Some("pending-hold-paypal-".into());
    f1.transactions.push(RemoteTransaction {
        account_ref: "paypal:EUR".into(),
        external_id: "pending-hold-paypal-H1".into(),
        booking_date: "2026-11-18".into(),
        value_date: "2026-11-18".into(),
        amount_cents: -30_00,
        currency: "EUR".into(),
        counterparty: "Hotel".into(),
        ..Default::default()
    });
    // Gleich hoher anderer Kauf am Folgetag ohne Gegen-IBAN
    f1.transactions.push(RemoteTransaction {
        account_ref: "paypal:EUR".into(),
        external_id: "TX-OTHER-30".into(),
        booking_date: "2026-11-19".into(),
        value_date: "2026-11-19".into(),
        amount_cents: -30_00,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        ..Default::default()
    });
    let saved_accounts = f1.accounts.clone();
    store_fetch(&v, ConnectorKind::PayPal, conn, f1).unwrap();

    let active_holds = || -> Vec<String> {
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT external_id FROM transactions WHERE external_id LIKE 'pending-hold-paypal-%' AND deleted_ms IS NULL")
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(active_holds(), vec!["pending-hold-paypal-H1"]);

    // Erst wenn die Reservierung nicht mehr in der offenen Liste steht, wird sie gelöscht
    let f2 = FetchResult {
        accounts: saved_accounts,
        hold_prefix: Some("pending-hold-paypal-".into()),
        ..Default::default()
    };
    store_fetch(&v, ConnectorKind::PayPal, conn, f2).unwrap();
    assert!(active_holds().is_empty());
}

#[test]
fn sync_moves_a_retired_fints_url_to_the_current_endpoint() {
    let (v, _path) = demo_vault();
    let id = v
        .add_fints_connection(
            "30060601".into(),
            "https://fints1.atruvia.de/cgi-bin/hbciservlet".into(),
            "apoBank".into(),
            "nutzer".into(),
            String::new(),
        )
        .unwrap();
    let _ = v.clone().begin_sync(id, "12345".into(), true);
    assert_eq!(
        v.get_setting("fints.url.30060601".into()).unwrap(),
        Some("https://fints.apobank.de/FinTs30PinTanHttpGate".into())
    );
}

/// #1023: the address Miles & More card logins move off assigned their customer system IDs;
/// every login of the bank code synchronises again, the rest of its state stays.
#[test]
fn moving_a_fints_address_forgets_the_system_ids_it_assigned() {
    let (v, _path) = demo_vault();
    let add = |login: &str| {
        v.add_fints_connection(
            "50070439".into(),
            "https://fints.deutsche-bank.de/".into(),
            "Miles & More".into(),
            login.into(),
            String::new(),
        )
        .unwrap()
    };
    let (a, b) = (add("karte1"), add("karte2"));
    let state = r#"{"system_id":"SYS1","sec_func":"921","tan_method_name":"BestSign",
        "tan_medium":"","versions":{},"tan_required":{}}"#;
    let stored = |id: i64| -> serde_json::Value {
        let db = v.db().unwrap();
        let text: String = db
            .query_row(
                "SELECT state_json FROM bank_connections WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    for id in [a, b] {
        v.db()
            .unwrap()
            .execute(
                "UPDATE bank_connections SET state_json = ?1 WHERE id = ?2",
                rusqlite::params![state, id],
            )
            .unwrap();
    }
    let session = v.clone().begin_sync(a, "12345".into(), true).unwrap();
    assert_eq!(
        v.get_setting("fints.url.50070439".into()).unwrap(),
        Some("https://fints.miles-and-more-kreditkarte.com/".into())
    );
    let running: serde_json::Value = session.clone_context().unwrap().state.decode().unwrap();
    for st in [running, stored(a), stored(b)] {
        assert_eq!(st["system_id"], "");
        assert_eq!(st["sec_func"], "921");
    }
}

#[test]
fn single_account_ref_refuses_switched_account_excluded_in_selection() {
    let res = crate::connectors::persist::single_account_ref(
        "moneymoney-db:switch:DE89370400440532013000".into(),
        || Ok(vec!["DE89370400440532013000".into()]),
    );
    assert!(res.is_err());
    let ok = crate::connectors::persist::single_account_ref(
        "moneymoney-db:switch:DE89370400440532013000".into(),
        || Ok(vec!["OTHER".into()]),
    )
    .unwrap();
    assert_eq!(ok, None);
}

#[test]
fn store_fetch_derives_card_balance_after_bookings_and_refreshes_derived_syncs() {
    let (v, _path) = demo_vault();
    let conn = v
        .add_bank_connection(
            ConnectorKind::EnableBanking,
            String::new(),
            "card-user".into(),
        )
        .unwrap();
    let today = crate::dates::today();
    let today_iso = crate::dates::iso(today);
    let tomorrow_iso = crate::dates::iso(today.tomorrow().unwrap());
    let card = RemoteAccount {
        external_ref: "card-derived-1".into(),
        name: "Visa Karte".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: "411111******1111".into(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: String::new(),
    };
    let tx = |id: &str, date: &str, cents: i64| RemoteTransaction {
        account_ref: "card-derived-1".into(),
        external_id: id.into(),
        booking_date: date.into(),
        value_date: date.into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        counterparty_iban: String::new(),
        purpose: "Einkauf".into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };
    let stored = || -> (i64, String) {
        let db = v.db().unwrap();
        db.query_row(
            "SELECT balance_cents, balance_date FROM accounts WHERE external_ref = 'card-derived-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };

    // Sync 1: unreported 0 balance with today's purchase (-50 €) and a future-dated purchase (-10 €).
    // The derived balance must include today's purchase, exclude tomorrow's, and be dated today.
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card.clone()],
            transactions: vec![
                tx("k1", &today_iso, -5_000),
                tx("k-future", &tomorrow_iso, -1_000),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stored(), (-5_000, today_iso.clone()));

    // Sync 2: another unreported 0 balance with a second purchase today (-20 €) and a pending hold (-30 €).
    // Because the stored balance was derived, it must update to -100 €.
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card.clone()],
            transactions: vec![
                tx("k2", &today_iso, -2_000),
                tx("pending-hold-eb-h1", &today_iso, -3_000),
            ],
            hold_prefix: Some("pending-hold-eb-".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stored(), (-10_000, today_iso.clone()));

    // Sync 3: pending hold disappears -> derived balance drops back to -70 €.
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card],
            transactions: vec![],
            hold_prefix: Some("pending-hold-eb-".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stored(), (-7_000, today_iso));
}

#[test]
fn store_fetch_keeps_bank_reported_card_balance_matching_open_sum() {
    let (v, _path) = demo_vault();
    let conn = v
        .add_bank_connection(
            ConnectorKind::EnableBanking,
            String::new(),
            "card-user".into(),
        )
        .unwrap();
    let today = crate::dates::today();
    let today_iso = crate::dates::iso(today);
    let yesterday_iso = crate::dates::iso(today.yesterday().unwrap());

    let mut card = RemoteAccount {
        external_ref: "card-bank-1".into(),
        name: "Mastercard".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: "510000******1234".into(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: -5_000,
        balance_date: yesterday_iso.clone(),
    };
    let tx = |id: &str, date: &str, cents: i64| RemoteTransaction {
        account_ref: "card-bank-1".into(),
        external_id: id.into(),
        booking_date: date.into(),
        value_date: date.into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        counterparty_iban: String::new(),
        purpose: "Einkauf".into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };
    let stored = || -> (i64, String) {
        let db = v.db().unwrap();
        db.query_row(
            "SELECT balance_cents, balance_date FROM accounts WHERE external_ref = 'card-bank-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };

    // Sync 1: bank reports -50 € as of yesterday, which happens to equal the open booking sum.
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card.clone()],
            transactions: vec![tx("b1", &yesterday_iso, -5_000)],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stored(), (-5_000, yesterday_iso.clone()));

    // Sync 2: connector delivers balance 0 (unreported) plus a new purchase today.
    // The bank-reported balance and date must NOT be overwritten by a derived open sum.
    card.balance_cents = 0;
    card.balance_date = String::new();
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card],
            transactions: vec![tx("b2", &today_iso, -2_000)],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(stored(), (-5_000, yesterday_iso));
}

#[test]
fn bank_balance_merge_clears_derived_flag_even_on_equal_balance_and_date() {
    let dir = crate::test_support::TempDir::new("card-merge-provenance");
    let local_path = dir.join("local.db");
    let peer_path = dir.join("peer.db");
    let key = vec![7u8; 32];
    let local = Vault::open(local_path.to_string_lossy().to_string(), key.clone()).unwrap();
    let peer = Vault::open(peer_path.to_string_lossy().to_string(), key.clone()).unwrap();

    let today_iso = crate::dates::iso(crate::dates::today());
    let local_conn = local
        .add_bank_connection(
            ConnectorKind::EnableBanking,
            String::new(),
            "card-user".into(),
        )
        .unwrap();
    let peer_conn = peer
        .add_bank_connection(
            ConnectorKind::EnableBanking,
            String::new(),
            "card-user".into(),
        )
        .unwrap();

    let mut card = RemoteAccount {
        external_ref: "card-merge-1".into(),
        name: "Visa".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: "411111******2222".into(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: String::new(),
    };
    let tx = |id: &str, cents: i64| RemoteTransaction {
        account_ref: "card-merge-1".into(),
        external_id: id.into(),
        booking_date: today_iso.clone(),
        value_date: today_iso.clone(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        counterparty_iban: String::new(),
        purpose: "Einkauf".into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };

    // Local device derives -50 € dated today (unreported 0 balance).
    store_fetch(
        &local,
        ConnectorKind::EnableBanking,
        local_conn,
        FetchResult {
            accounts: vec![card.clone()],
            transactions: vec![tx("m1", -5_000)],
            ..Default::default()
        },
    )
    .unwrap();

    // Peer device receives the SAME -50 € dated today as a bank-reported balance.
    card.balance_cents = -5_000;
    card.balance_date = today_iso.clone();
    store_fetch(
        &peer,
        ConnectorKind::EnableBanking,
        peer_conn,
        FetchResult {
            accounts: vec![card.clone()],
            transactions: vec![tx("m1", -5_000)],
            ..Default::default()
        },
    )
    .unwrap();

    // Merge peer into local: equal balance & date must still clear `card_balance_derived`.
    local
        .merge_other_vault(peer_path.to_string_lossy().to_string(), key)
        .unwrap();

    // Subsequent unreported-0 sync with a new -20 € booking must keep the bank-reported -50 €.
    card.balance_cents = 0;
    card.balance_date = String::new();
    store_fetch(
        &local,
        ConnectorKind::EnableBanking,
        local_conn,
        FetchResult {
            accounts: vec![card],
            transactions: vec![tx("m2", -2_000)],
            ..Default::default()
        },
    )
    .unwrap();

    let bal: i64 = local
        .db()
        .unwrap()
        .query_row(
            "SELECT balance_cents FROM accounts WHERE external_ref = 'card-merge-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bal, -5_000);
}

#[test]
fn running_balance_honors_dated_derived_zero_card_with_future_booking() {
    let (v, _path) = demo_vault();
    let conn = v
        .add_bank_connection(
            ConnectorKind::EnableBanking,
            String::new(),
            "card-user".into(),
        )
        .unwrap();
    let today = crate::dates::today();
    let today_iso = crate::dates::iso(today);
    let tomorrow_iso = crate::dates::iso(today.tomorrow().unwrap());

    let card = RemoteAccount {
        external_ref: "card-zero-dated".into(),
        name: "Visa".into(),
        owner: String::new(),
        iban: String::new(),
        account_number: "411111******3333".into(),
        currency: "EUR".into(),
        kind: AccountKind::CreditCard,
        balance_cents: 0,
        balance_date: String::new(),
    };
    let mk_tx = |id: &str, date: &str, cents: i64, purpose: &str| RemoteTransaction {
        account_ref: "card-zero-dated".into(),
        external_id: id.into(),
        booking_date: date.into(),
        value_date: date.into(),
        amount_cents: cents,
        currency: "EUR".into(),
        counterparty: "Shop".into(),
        counterparty_iban: String::new(),
        purpose: purpose.into(),
        booking_text: "Kartenumsatz".into(),
        ..Default::default()
    };

    // Today's -50 € settled by today's +50 € KARTENABRECHNUNG -> derived 0 € dated today.
    // Tomorrow's -10 € posted purchase must be counted once via `booked_after`, not twice.
    store_fetch(
        &v,
        ConnectorKind::EnableBanking,
        conn,
        FetchResult {
            accounts: vec![card],
            transactions: vec![
                mk_tx("z1", &today_iso, -5_000, "Einkauf"),
                mk_tx("z2", &today_iso, 5_000, "KARTENABRECHNUNG"),
                mk_tx("z3", &tomorrow_iso, -1_000, "Einkauf morgen"),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    let id: i64 = v
        .db()
        .unwrap()
        .query_row(
            "SELECT id FROM accounts WHERE external_ref = 'card-zero-dated'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let page = v
        .list_transactions(crate::models::BookingFilter {
            account_ids: vec![id],
            with_balances: true,
            ..Default::default()
        })
        .unwrap();
    let day_bal = |d: &str| {
        page.day_balances
            .iter()
            .find(|b| b.date == d)
            .map(|b| b.balance_cents)
    };
    assert_eq!(day_bal(&today_iso), Some(0));
    assert_eq!(day_bal(&tomorrow_iso), Some(-1_000));
}
