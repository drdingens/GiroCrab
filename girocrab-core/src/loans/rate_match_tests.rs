use super::*;
use crate::loans::tests::{balance, seed, setup, temp_vault};
use crate::loans::{LoanConditions, LoanExtraPayment, LoanRatePeriod};

/// A loan account delivered by a bank connection: 10 000,00 debt, loan amount 12 000,00.
fn bank_loan(v: &Vault) -> i64 {
    let db = v.db().unwrap();
    let g: i64 = db
        .query_row("SELECT id FROM account_groups LIMIT 1", [], |r| r.get(0))
        .unwrap();
    db.execute(
        "INSERT INTO accounts(group_id, external_ref, name, kind, balance_cents, balance_date, initial_balance_cents)
         VALUES (?1, 'bank-loan', 'Bankdarlehen', 'loan', -1000000, '2026-10-15', -1200000)",
        [g],
    )
    .unwrap();
    db.last_insert_rowid()
}

fn pay(date: &str, cents: i64) -> LoanPayment {
    LoanPayment {
        transaction_id: 0,
        booking_date: date.into(),
        amount_cents: cents,
        account_name: "Giro".into(),
        text: String::new(),
    }
}

#[test]
fn an_expression_links_the_rates_without_making_a_manual_loan() {
    let (v, _dir) = temp_vault();
    let (_giro, rates, _rewe) = seed(&v);
    let loan = bank_loan(&v);
    assert_eq!(v.loan_match_expr(loan).unwrap(), "");
    v.set_loan_match_expr(loan, " 4711 ".into()).unwrap();
    assert_eq!(v.loan_match_expr(loan).unwrap(), "4711");
    let links = v.list_loan_links().unwrap();
    let mut linked: Vec<i64> = links.iter().map(|l| l.transaction_id).collect();
    linked.sort();
    assert_eq!(linked, rates);
    assert!(links.iter().all(|l| l.by_rule && l.loan_account_id == loan));
    // still a bank loan: its balance stays the bank's
    assert!(!crate::loans::is_manual_loan(&v.db().unwrap(), loan).unwrap());
    assert!(v.list_manual_loans().unwrap().is_empty());
    assert_eq!(balance(&v, loan).0, -10_000_00);
    // a new rate is linked with the next rules run
    v.db()
        .unwrap()
        .execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
             VALUES (?1, 'r9', '2026-11-02', -30000, 'Autobank AG', 'Rate Kreditvertrag 4711')",
            [_giro],
        )
        .unwrap();
    crate::loans::apply_loan_rules(&v.db().unwrap()).unwrap();
    assert_eq!(v.list_loan_links().unwrap().len(), 4);
    // clearing unlinks
    v.set_loan_match_expr(loan, String::new()).unwrap();
    assert!(v.list_loan_links().unwrap().is_empty());
}

#[test]
fn a_manual_loan_and_a_bad_expression_are_refused() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let manual = v
        .create_manual_loan(setup("2026-08-01", 8_400_00, None, ""))
        .unwrap();
    assert!(v.set_loan_match_expr(manual, "4711".into()).is_err());
    let loan = bank_loan(&v);
    assert!(v.set_loan_match_expr(loan, "(4711".into()).is_err());
    let giro: i64 = v
        .db()
        .unwrap()
        .query_row("SELECT id FROM accounts WHERE kind = 'checking'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(v.set_loan_match_expr(giro, "4711".into()).is_err());
}

fn hist(
    p: Vec<LoanPayment>,
    original: Option<i64>,
    remaining: i64,
    rate: Option<i64>,
) -> LoanPaymentHistory {
    history_from(HistoryInput {
        payments: p,
        original,
        remaining,
        rate_ppm: rate,
        extras: Vec::new(),
        balance_date: String::new(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: None,
    })
}

fn pay_t(date: &str, cents: i64, text: &str) -> LoanPayment {
    LoanPayment {
        text: text.into(),
        ..pay(date, cents)
    }
}

#[test]
fn the_history_counts_missing_months_as_paid_and_late_rates_for_the_month_before() {
    // newest first, as stored: May missing, the June rate booked on 2 July, a 30th-booked rate
    let p = vec![
        pay("2026-07-31", 300_00),
        pay("2026-07-02", 300_00),
        pay("2026-04-30", 250_00),
        pay("2026-03-30", 250_00),
        pay("2026-01-30", 250_00),
    ];
    let h = hist(p, None, 0, None);
    assert_eq!(h.first_month, "2026-01");
    assert_eq!(h.last_month, "2026-07");
    assert_eq!(h.assumed_months, ["2026-02", "2026-05"]);
    assert_eq!(h.assumed_cents, 500_00);
    assert_eq!(h.paid_cents, 1_350_00);
    assert_eq!(h.computed_months, 7);
    // without a loan amount no split
    assert_eq!((h.interest_cents, h.principal_cents), (None, None));
    assert_eq!(hist(vec![], None, 0, None), LoanPaymentHistory::default());
}

#[test]
fn interest_comes_from_the_text_else_from_the_debt_and_the_rate() {
    // 12 000,00 at 6 %: 60,00 interest a month on the full debt
    let p = vec![
        pay_t(
            "2026-03-31",
            300_00,
            "Darlehensrate Tilgung: 241,20 EUR Zinsen: 58,80 EUR",
        ),
        pay("2026-02-27", 300_00),
        pay_t(
            "2026-01-30",
            300_00,
            "TILGUNG 240,00 SOLLZINS. 6,0000 60,00",
        ),
    ];
    let h = hist(p.clone(), Some(12_000_00), 11_277_60, Some(60_000));
    // January read (60,00), February computed on 11 760,00 (58,80), March read (58,80)
    assert_eq!(h.interest_cents, Some(177_60));
    assert_eq!(h.principal_cents, Some(722_40));
    assert_eq!(h.computed_months, 1);
    assert_eq!(h.extra_principal_cents, None);
    // the bank's balance is 1 000,00 lower: repaid besides the rates
    let h = hist(p.clone(), Some(12_000_00), 10_277_60, Some(60_000));
    assert_eq!(h.extra_principal_cents, Some(1_000_00));
    // a month that needs a rate without one: no split
    let h = hist(p, Some(12_000_00), 11_277_60, None);
    assert_eq!(h.interest_cents, None);
    // interest-only months: the whole rate is interest
    let h = hist(
        vec![pay("2026-02-27", 62_50), pay("2026-01-30", 62_50)],
        Some(100_000_00),
        100_000_00,
        Some(7_500),
    );
    assert_eq!(
        (h.interest_cents, h.principal_cents),
        (Some(125_00), Some(0))
    );
}

#[test]
fn the_principal_is_read_from_bank_texts() {
    assert_eq!(
        principal_in_text("Tilgung 142,30 Sollzins. 1,1500% 55,12"),
        Some(142_30)
    );
    assert_eq!(principal_in_text("TILGUNG: 1.084,17 EUR"), Some(1_084_17));
    assert_eq!(
        principal_in_text("Tilgung: 121,46 Eur Zinssatz: 2,15%"),
        Some(121_46)
    );
    assert_eq!(principal_in_text("Darlehensrate in Höhe von 165,90"), None);
    assert_eq!(principal_in_text("Tilgungsplan 2026"), None);
}

#[test]
fn the_nominal_rate_is_read_from_bank_texts() {
    assert_eq!(
        rate_in_text("Darl. Abrechnung 123 Akt. Sollzinssatz 0,8500% Zinsen"),
        Some(8_500)
    );
    assert_eq!(
        rate_in_text("TILGUNG 88,41 SOLLZINS. 2,1500 77,30"),
        Some(21_500)
    );
    assert_eq!(rate_in_text("ZINSSATZ 1,15 RATE 204,60"), Some(11_500));
    assert_eq!(rate_in_text("Zinssatz: 4%"), Some(40_000));
    assert_eq!(rate_in_text("Darlehensrate in Höhe von 165,90"), None);
    assert_eq!(
        rate_in_text("Zinssatz wie vereinbart, Vertrag 2019 fortgesetzt 12"),
        None
    );
    assert_eq!(rate_in_text("Sollzinssatz 45,00"), None);
}

#[test]
fn the_plan_of_a_bank_loan_takes_the_last_rate_and_the_rate_in_its_texts() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = bank_loan(&v);
    assert_eq!(v.loan_schedule(loan).unwrap().payment_cents, 0);
    v.db()
        .unwrap()
        .execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, purpose)
             VALUES (?1, 'l1', '2026-10-01', 25000, 'Tilgung ZINSSATZ 1,98')",
            [loan],
        )
        .unwrap();
    v.set_loan_match_expr(loan, "4711".into()).unwrap();
    let plan = v.loan_schedule(loan).unwrap();
    assert_eq!(plan.payment_cents, 300_00);
    assert!(plan.total_interest_cents > 0);
    // a stored payment wins
    v.set_loan_conditions(
        loan,
        LoanConditions {
            payment_cents: Some(500_00),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(v.loan_schedule(loan).unwrap().payment_cents, 500_00);
    let h = v.loan_rate_history(loan).unwrap();
    assert_eq!(h.payments.len(), 3);
    assert_eq!(h.paid_cents, 900_00);
    // rate from the loan's text (1,98 %): about 19,80 interest a month on 12 000,00
    assert_eq!(h.computed_months, 3);
    assert!(
        h.interest_cents
            .is_some_and(|i| (58_00..60_00).contains(&i))
    );
    assert_eq!(
        h.principal_cents.unwrap() + h.interest_cents.unwrap(),
        900_00
    );
    assert_eq!(h.payments[0].booking_date, "2026-10-01");
    assert_eq!(h.payments[0].account_name, "Giro");
}

#[test]
fn a_number_inside_a_longer_one_is_not_a_match() {
    let (v, _dir) = temp_vault();
    let (giro, _rates, _rewe) = seed(&v);
    let loan = bank_loan(&v);
    let db = v.db().unwrap();
    for (id, text) in [
        ("a", "Darlehensrate (Für Darlehen 89965778)"),
        ("b", "Darlehensrate (Für Darlehen 489965778)"),
    ] {
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, purpose)
             VALUES (?1, ?2, '2026-10-30', -20000, ?3)",
            params![giro, id, text],
        )
        .unwrap();
    }
    drop(db);
    v.set_loan_match_expr(loan, "/(?:^|[^0-9])89965778(?:[^0-9]|$)/".into())
        .unwrap();
    assert_eq!(v.loan_rate_history(loan).unwrap().payments.len(), 1);
    // a bare number does the same, as typed (spaces allowed) and stored as typed
    v.set_loan_match_expr(loan, "8996 5778".into()).unwrap();
    assert_eq!(v.loan_match_expr(loan).unwrap(), "8996 5778");
    let h = v.loan_rate_history(loan).unwrap();
    assert_eq!(h.payments.len(), 1);
    assert!(h.payments[0].text.contains("89965778)"));
    assert_eq!(effective("4711 OR Kredit"), "4711 OR Kredit");
    assert_eq!(effective("471"), "471");
}

#[test]
fn entered_extra_repayments_lower_the_debt_from_their_month() {
    // 12 000,00 at 6 %, 300,00 a month, 1 000,00 extra at the end of January
    let p = vec![
        pay("2026-03-31", 300_00),
        pay("2026-02-27", 300_00),
        pay("2026-01-30", 300_00),
    ];
    let input = |extras: Vec<LoanExtraPayment>| HistoryInput {
        payments: p.clone(),
        original: Some(12_000_00),
        remaining: 10_000_00,
        rate_ppm: Some(60_000),
        extras,
        balance_date: String::new(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: None,
    };
    let without = history_from(input(vec![]));
    let with = history_from(input(vec![LoanExtraPayment {
        date: "2026-01-31".into(),
        amount_cents: 1_000_00,
    }]));
    // January 60,00, then about 5,00 a month less interest on 1 000,00 less debt (plus 0,02 on
    // the principal that saved interest repays)
    assert_eq!(
        without.interest_cents.unwrap() - with.interest_cents.unwrap(),
        10_02
    );
    assert_eq!(with.extras_cents, 1_000_00);
    assert!(with.extra_principal_cents.unwrap_or(0) < without.extra_principal_cents.unwrap());
}

#[test]
fn extra_repayments_are_stored_checked_and_cleared() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = bank_loan(&v);
    assert!(v.loan_extra_payments(loan).unwrap().is_empty());
    let e = |d: &str, c: i64| LoanExtraPayment {
        date: d.into(),
        amount_cents: c,
    };
    v.set_loan_extra_payments(
        loan,
        vec![e("2026-04-30", 3_500_00), e("2021-04-30", 2_500_00)],
    )
    .unwrap();
    assert_eq!(
        v.loan_extra_payments(loan).unwrap(),
        [e("2021-04-30", 2_500_00), e("2026-04-30", 3_500_00)]
    );
    assert_eq!(v.loan_rate_history(loan).unwrap().extras_cents, 6_000_00);
    assert!(
        v.set_loan_extra_payments(loan, vec![e("30.04.2021", 1)])
            .is_err()
    );
    assert!(
        v.set_loan_extra_payments(loan, vec![e("2021-04-30", 0)])
            .is_err()
    );
    v.set_loan_extra_payments(loan, vec![]).unwrap();
    assert!(v.loan_extra_payments(loan).unwrap().is_empty());
}

#[test]
fn an_expression_of_an_earlier_build_moves_to_the_match_rules() {
    let (v, _dir) = temp_vault();
    let (_giro, rates, _rewe) = seed(&v);
    let loan = bank_loan(&v);
    {
        let db = v.db().unwrap();
        db.execute_batch(
            "CREATE TABLE loan_rate_match (account_id INTEGER PRIMARY KEY, match_expr TEXT NOT NULL DEFAULT '', updated_ms INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO loan_rate_match(account_id, match_expr, updated_ms) VALUES (?1, '4711', 5)",
            [loan],
        )
        .unwrap();
        super::fold_legacy(&db).unwrap();
        assert!(!crate::schema::has_table(&db, "main", "loan_rate_match").unwrap());
        crate::loans::apply_loan_rules(&db).unwrap();
    }
    assert_eq!(v.loan_match_expr(loan).unwrap(), "4711");
    let mut linked: Vec<i64> = v
        .list_loan_links()
        .unwrap()
        .iter()
        .map(|l| l.transaction_id)
        .collect();
    linked.sort();
    assert_eq!(linked, rates);
}

#[test]
fn an_interest_amount_or_a_label_without_number_is_no_rate() {
    assert_eq!(rate_in_text("Sollzinsen 12,34 EUR"), None);
    assert_eq!(rate_in_text("Ende der Sollzinsbindung 2031"), None);
    assert_eq!(
        rate_in_text("Zinssatz siehe Vertrag vom Mai; Sollzinssatz 2,15%"),
        Some(21_500)
    );
    assert_eq!(
        rate_in_text("Sollzinsen 12,34 EUR Sollzins. 2,1500"),
        Some(21_500)
    );
}

#[test]
fn a_refund_lowers_its_month_and_keeps_the_rate() {
    // 12 000,00 at 6 %: January paid, refunded and paid again, February paid
    let plain = hist(
        vec![pay("2026-02-27", 300_00), pay("2026-01-30", 300_00)],
        Some(12_000_00),
        11_400_00,
        Some(60_000),
    );
    let refunded = hist(
        vec![
            pay("2026-02-27", 300_00),
            pay("2026-01-30", 300_00),
            pay("2026-01-29", -300_00),
            pay("2026-01-28", 300_00),
        ],
        Some(12_000_00),
        11_400_00,
        Some(60_000),
    );
    assert_eq!(refunded.paid_cents, 600_00);
    assert_eq!(refunded.interest_cents, plain.interest_cents);
    assert_eq!(refunded.principal_cents, plain.principal_cents);
}

#[test]
fn an_extra_after_the_balance_date_is_not_in_the_bank_balance() {
    let p = vec![pay("2026-02-27", 300_00), pay("2026-01-30", 300_00)];
    let input = |balance_date: &str| HistoryInput {
        payments: p.clone(),
        original: Some(12_000_00),
        remaining: 9_000_00,
        rate_ppm: Some(60_000),
        extras: vec![LoanExtraPayment {
            date: "2026-03-15".into(),
            amount_cents: 1_000_00,
        }],
        balance_date: balance_date.into(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: None,
    };
    let before = history_from(input("2026-02-28"));
    let after = history_from(input("2026-03-31"));
    assert_eq!(before.extras_cents, 1_000_00);
    assert_eq!(
        before.extra_principal_cents.unwrap() - after.extra_principal_cents.unwrap(),
        1_000_00
    );
}

#[test]
fn rates_that_start_long_after_the_loan_give_no_split() {
    let p = vec![pay("2026-06-30", 300_00), pay("2026-05-29", 300_00)];
    let input = |start: &str| HistoryInput {
        payments: p.clone(),
        original: Some(12_000_00),
        remaining: 10_000_00,
        rate_ppm: Some(60_000),
        extras: Vec::new(),
        balance_date: String::new(),
        start_date: start.into(),
        periods: Vec::new(),
        anchor: None,
    };
    // the account's first booking in March: rates from May are in time
    assert!(history_from(input("2026-03-02")).interest_cents.is_some());
    // first booking in January: the debt repaid before May is unknown
    let late = history_from(input("2026-01-05"));
    assert_eq!(late.interest_cents, None);
    assert_eq!(late.principal_cents, None);
    assert_eq!(late.paid_cents, 600_00);
}

#[test]
fn extra_repayments_merge_into_a_vault_that_has_none() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = bank_loan(&v);
    let other_dir = crate::test_support::TempDir::new("girocrab-extras");
    let other = other_dir.join("other.db");
    {
        let o = rusqlite::Connection::open(&other).unwrap();
        o.execute_batch(
            "CREATE TABLE loan_extra_repayments (account_id INTEGER PRIMARY KEY, entries TEXT NOT NULL DEFAULT '', updated_ms INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        o.execute(
            "INSERT INTO loan_extra_repayments(account_id, entries, updated_ms) VALUES (7, '2026-01-31=100000', 5)",
            [],
        )
        .unwrap();
    }
    let db = v.db().unwrap();
    assert!(!crate::schema::has_table(&db, "main", "loan_extra_repayments").unwrap());
    db.execute(
        "ATTACH DATABASE ?1 AS other KEY ''",
        [other.to_str().unwrap()],
    )
    .unwrap();
    let map: std::collections::HashMap<i64, i64> = [(7, loan)].into();
    super::merge_attached(&db, &map).unwrap();
    let theirs: i64 = db
        .query_row(
            "SELECT count(*) FROM other.loan_extra_repayments WHERE account_id = ?1",
            [loan],
            |r| r.get(0),
        )
        .unwrap();
    db.execute("DETACH DATABASE other", []).unwrap();
    drop(db);
    assert_eq!(theirs, 0);
    assert_eq!(
        v.loan_extra_payments(loan).unwrap(),
        vec![LoanExtraPayment {
            date: "2026-01-31".into(),
            amount_cents: 1_000_00
        }]
    );
}

#[test]
fn dates_amounts_and_other_rates_are_no_nominal_rate() {
    assert_eq!(rate_in_text("Zinssatz ab 01.02.2026 3,50 %"), Some(35_000));
    assert_eq!(rate_in_text("Zinssatz ab 2026-02-01 3,50 %"), Some(35_000));
    assert_eq!(rate_in_text("Zinssatz 3,50 % ab 2026-02-01"), Some(35_000));
    assert_eq!(rate_in_text("Effektivzinssatz 4,25 %"), None);
    assert_eq!(
        rate_in_text("Effektivzinssatz 4,25 % Sollzinssatz 3,90 %"),
        Some(39_000)
    );
    assert_eq!(rate_in_text("Sollzins 12,34 EUR"), None);
    assert_eq!(rate_in_text("Zinssatz 1.2.3"), None);
}

#[test]
fn a_repayment_percentage_or_an_extra_repayment_is_no_principal() {
    assert_eq!(principal_in_text("Tilgung 2,00 %"), None);
    assert_eq!(
        principal_in_text("Tilgung 2,00% Tilgung 140,00"),
        Some(140_00)
    );
    assert_eq!(principal_in_text("Sondertilgung 5.000,00"), None);
    assert_eq!(principal_in_text("Tilgung 1234,567"), None);
    assert_eq!(principal_in_text("Tilgung 100000000000000000,00"), None);
}

// Codex review 21.12.2026

#[test]
fn two_part_payments_are_one_rate_for_a_missing_month() {
    let h = hist(
        vec![
            pay("2026-03-20", 150_00),
            pay("2026-03-10", 150_00),
            pay("2026-01-20", 150_00),
            pay("2026-01-10", 150_00),
        ],
        Some(12_000_00),
        11_100_00,
        Some(60_000),
    );
    assert_eq!(h.assumed_months, vec!["2026-02".to_string()]);
    assert_eq!(h.assumed_cents, 300_00);
}

#[test]
fn a_refund_in_the_next_month_raises_the_debt_again() {
    // 12 000,00 at 6 %: January's rate is refunded in February, March is paid
    let h = hist(
        vec![
            pay("2026-03-30", 300_00),
            pay("2026-02-10", -300_00),
            pay("2026-01-30", 300_00),
        ],
        Some(12_000_00),
        12_000_00,
        Some(60_000),
    );
    assert_eq!(h.paid_cents, 300_00);
    // January 60,00 interest; the refund in February raises the debt to 12 060,00; March
    // 60,30 interest on it
    assert_eq!(h.interest_cents, Some(60_00 + 60_30));
    assert_eq!(h.principal_cents, Some(300_00 - 120_30));
}

#[test]
fn a_linked_payment_that_is_an_entered_extra_counts_once() {
    let extra = LoanExtraPayment {
        date: "2026-01-30".into(),
        amount_cents: 5_000_00,
    };
    let h = history_from(HistoryInput {
        payments: vec![
            pay("2026-02-27", 300_00),
            pay("2026-01-30", 5_000_00),
            pay("2026-01-29", 300_00),
        ],
        original: Some(12_000_00),
        remaining: 6_493_80,
        rate_ppm: Some(60_000),
        extras: vec![extra],
        balance_date: "2026-02-28".into(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: None,
    });
    // the rates stay 300,00, February is no assumed 5 000,00
    assert!(h.assumed_months.is_empty());
    assert_eq!(h.interest_cents, Some(60_00 + 33_80));
    assert_eq!(h.principal_cents, Some(600_00 - 93_80));
    assert_eq!(h.extra_principal_cents, None);
}

#[test]
fn principal_after_the_balance_date_is_not_compared_with_it() {
    // 10 000,00, balance 9 000,00 on 31 January; rates with "Tilgung 250,00" in January and
    // February: the 750,00 repaid besides by 31 January are an unknown extra
    let rate = |d: &str| LoanPayment {
        text: "Tilgung 250,00".into(),
        ..pay(d, 300_00)
    };
    let h = history_from(HistoryInput {
        payments: vec![rate("2026-02-27"), rate("2026-01-30")],
        original: Some(10_000_00),
        remaining: 9_000_00,
        rate_ppm: None,
        extras: Vec::new(),
        balance_date: "2026-01-31".into(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: None,
    });
    assert_eq!(h.extra_principal_cents, Some(750_00));
}

/// Codex review 21.12.2026: a manual loan whose rates all follow its stand date starts from the
/// stand, not from the loan amount; no rate entered means no interest.
#[test]
fn a_manual_loan_counts_from_its_stand_and_its_own_rate() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = v
        .create_manual_loan(setup(
            "2026-07-31",
            12_000_00,
            Some(60_000),
            "Kreditvertrag",
        ))
        .unwrap();
    let h = v.loan_rate_history(loan).unwrap();
    // 12 000,00 at 6 %: 60,00, 58,80, 57,59 (not from the loan amount of 15 000,00)
    assert_eq!(h.interest_cents, Some(60_00 + 58_80 + 57_59));
    let (v, _dir) = temp_vault();
    seed(&v);
    let free = v
        .create_manual_loan(setup("2026-07-31", 12_000_00, None, "Kreditvertrag"))
        .unwrap();
    assert_eq!(v.loan_rate_history(free).unwrap().interest_cents, Some(0));
}

/// Earlier interest rates: each month at the rate valid in it, the debt computed back from a
/// manual loan's stand (made-up loan: 1,5 % up to February, then 4 %).
#[test]
fn earlier_rates_split_each_month_at_its_own_rate_back_from_the_stand() {
    let periods = vec![LoanRatePeriod {
        until: "2025-02-28".into(),
        rate_ppm: 15_000,
    }];
    let months: Vec<(i32, u32)> = (0..24)
        .map(|i| (2024 + i / 12, (i % 12) as u32 + 1))
        .collect();
    // forward from a known debt, as the bank would book it
    let mut debt = 85_000_00i64;
    let mut interest = 0i64;
    let mut payments = Vec::new();
    for (y, m) in &months {
        let (r, rate) = if (*y, *m) <= (2025, 2) {
            (15_000i64, 250_00i64)
        } else {
            (40_000, 350_00)
        };
        let i = (debt as i128 * r as i128 + 6_000_000) as i64 / 12_000_000;
        interest += i;
        debt -= rate - i;
        payments.push(pay(&format!("{y}-{m:02}-28"), rate));
    }
    let h = history_from(HistoryInput {
        payments,
        original: Some(100_000_00),
        remaining: debt,
        rate_ppm: Some(40_000),
        extras: Vec::new(),
        balance_date: "2025-12-31".into(),
        start_date: String::new(),
        periods,
        anchor: Some(("2025-12-31".into(), debt)),
    });
    let got = h.interest_cents.unwrap();
    assert!((got - interest).abs() <= 24, "{got} vs {interest}");
    // 14 months at 1,5 % and 10 at 4 % on about 84 000 €
    assert!(interest > 4_000_00 && interest < 4_500_00, "{interest}");
    assert_eq!(h.extra_principal_cents, None);
}

#[test]
fn earlier_rates_are_stored_checked_and_passed_on() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = v
        .create_manual_loan(setup(
            "2026-07-31",
            12_000_00,
            Some(60_000),
            "Kreditvertrag",
        ))
        .unwrap();
    let before = balance(&v, loan).0;
    let list = vec![
        LoanRatePeriod {
            until: "2026-12-31".into(),
            rate_ppm: 0,
        },
        LoanRatePeriod {
            until: "2020-01-31".into(),
            rate_ppm: 10_000,
        },
    ];
    v.set_loan_rate_periods(loan, list).unwrap();
    let stored = v.loan_rate_periods(loan).unwrap();
    assert_eq!(stored[0].until, "2020-01-31");
    // no interest up to the end of 2026: the balance falls by the whole rates
    assert!(balance(&v, loan).0 > before);
    assert!(
        v.set_loan_rate_periods(
            loan,
            vec![LoanRatePeriod {
                until: "2026-02-30".into(),
                rate_ppm: 1
            }]
        )
        .is_err()
    );
    let other = v
        .create_manual_loan(setup("2026-07-31", 1_000_00, None, ""))
        .unwrap();
    let db = v.db().unwrap();
    pass_on(&db, loan, other).unwrap();
    assert_eq!(periods(&db, other).unwrap().len(), 2);
    assert!(periods(&db, loan).unwrap().is_empty());
}

/// Codex review of 22.12.2026.
#[test]
fn the_nearest_payment_is_the_extra_and_no_part_of_the_plan_s_rate() {
    let extra = |d: &str, c: i64| LoanExtraPayment {
        date: d.into(),
        amount_cents: c,
    };
    // newest first, as they are read
    let p = [pay("2026-01-30", 300_00), pay("2026-01-25", 300_00)];
    assert_eq!(
        paid_extras(&p, &[extra("2026-01-25", 300_00)]),
        [false, true]
    );

    let (v, _dir) = temp_vault();
    let (_, rates, _) = seed(&v);
    let loan = bank_loan(&v);
    v.set_loan_match_expr(loan, "4711".into()).unwrap();
    let last: String = {
        let db = v.db().unwrap();
        let d: String = db
            .query_row(
                "SELECT max(booking_date) FROM transactions WHERE id IN (SELECT transaction_id FROM loan_links)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
             SELECT account_id, 'extra', booking_date, -500000, counterparty, 'Kreditvertrag 4711 Sondertilgung'
               FROM transactions WHERE id = ?1",
            [rates[0]],
        )
        .unwrap();
        db.execute(
            "UPDATE transactions SET booking_date = ?1 WHERE external_id = 'extra'",
            [&d],
        )
        .unwrap();
        crate::loans::apply_loan_rules(&db).unwrap();
        d
    };
    let rate = || last_rate(&v.db().unwrap(), loan).unwrap();
    assert_eq!(rate(), Some(5_300_00));
    v.set_loan_extra_payments(loan, vec![extra(&last, 5_000_00)])
        .unwrap();
    assert_eq!(rate(), Some(300_00));
}

#[test]
fn a_late_refund_adds_no_assumed_rates() {
    let h = hist(
        vec![pay("2026-04-28", -300_00), pay("2026-01-28", 300_00)],
        Some(10_000_00),
        10_000_00,
        Some(60_000),
    );
    assert!(h.assumed_months.is_empty(), "{:?}", h.assumed_months);
    assert_eq!(h.assumed_cents, 0);
}

#[test]
fn back_from_the_stand_a_refund_and_a_small_payment_count_like_forward() {
    // 10 000,00 at 12 %: January 300,00 (100,00 interest), February 300,00 back, March 50,00
    // (less than the interest: no principal)
    let h = history_from(HistoryInput {
        payments: vec![
            pay("2026-03-28", 50_00),
            pay("2026-02-25", -300_00),
            pay("2026-01-28", 300_00),
        ],
        original: None,
        remaining: 10_100_00,
        rate_ppm: Some(120_000),
        extras: Vec::new(),
        balance_date: "2026-03-31".into(),
        start_date: String::new(),
        periods: Vec::new(),
        anchor: Some(("2026-03-31".into(), 10_100_00)),
    });
    assert_eq!(h.interest_cents, Some(100_00 + 50_00));
    assert_eq!(h.extra_principal_cents, None);
}

#[test]
fn an_earlier_rate_has_the_limit_of_the_loan_s_own() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let loan = bank_loan(&v);
    let p = |ppm| {
        vec![LoanRatePeriod {
            until: "2025-12-31".into(),
            rate_ppm: ppm,
        }]
    };
    assert!(v.set_loan_rate_periods(loan, p(300_000)).is_ok());
    assert!(v.set_loan_rate_periods(loan, p(300_001)).is_err());
}

#[test]
fn a_folded_twin_s_expression_keeps_its_links() {
    let (v, _dir) = temp_vault();
    seed(&v);
    let keep = bank_loan(&v);
    let twin = v
        .create_offline_loan("Zwilling".into(), "EUR".into(), 200_000_00, 150_000_00)
        .unwrap();
    v.set_loan_match_expr(twin, "4711".into()).unwrap();
    assert_eq!(v.list_loan_links().unwrap().len(), 3);
    let db = v.db().unwrap();
    db.execute("UPDATE loan_links SET loan_account_id = ?1", [keep])
        .unwrap();
    crate::loans::match_rule::pass_on(&db, twin, keep).unwrap();
    let n: i64 = db
        .query_row(
            "SELECT count(*) FROM loan_links WHERE loan_account_id = ?1",
            [keep],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 3);
}
