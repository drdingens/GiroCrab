//! Manually configured loans (GiroCrab/GiroCrab#36), e.g. a car loan paid
//! from the Girokonto without an account of its own at the bank.
//!
//! A manual loan stores a *Stand*: the outstanding balance at the end of an
//! anchor date (`loan_terms`). Bookings of other accounts are linked to it
//! (`loan_links`), either by hand or by the loan's search expression. The
//! outstanding balance is the anchor balance minus the repayments booked after
//! the anchor date; with an interest rate, only the principal share of each
//! payment counts (interest accrues day by day, actual/365). Anything missing
//! or off is fixed by setting a new Stand, so the loan never depends on old
//! bookings still being in the vault.

use std::collections::{HashMap, HashSet};

use jiff::civil::Date;
use rusqlite::{Connection, OptionalExtension, params};

use crate::dates::parse_iso;
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::models::*;
use crate::rules::RuleRow;
use crate::schema::has_table;
use crate::search_expr::SearchExpr;
use crate::vault::{LIVE_BOOKINGS_SQL, Vault, sql_int_list};

mod account_plan;
#[cfg(test)]
mod follow_up_tests;
mod history;
#[cfg(test)]
mod link_tests;
mod plan;
pub(crate) mod rate_match;
pub use rate_match::{LoanPayment, LoanPaymentHistory};
#[cfg(test)]
mod plan_tests;
pub use history::LoanPaymentMonth;
pub use plan::{
    LoanExtraPayment, LoanFollowUp, LoanRatePeriod, LoanRepaymentChange, LoanSchedule,
    LoanScheduleInput, LoanSchedulePeriod, loan_schedule_for,
};

pub(crate) const LOAN_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS loan_terms (
    account_id           INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    anchor_date          TEXT    NOT NULL,           -- YYYY-MM-DD, Stand at the end of this day
    anchor_balance_cents INTEGER NOT NULL,           -- outstanding balance (positive, i64 cents)
    interest_rate_ppm    INTEGER,                    -- nominal rate p.a. in millionths (4.99 % = 49900)
    match_expr           TEXT    NOT NULL DEFAULT '' -- search expression that links bookings ('' = none)
);
CREATE TABLE IF NOT EXISTS loan_links (
    transaction_id  INTEGER PRIMARY KEY REFERENCES transactions(id) ON DELETE CASCADE,
    loan_account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    source          TEXT    NOT NULL DEFAULT 'manual'  -- manual | rule | excluded
);
CREATE INDEX IF NOT EXISTS loan_links_loan ON loan_links(loan_account_id);";

/// Highest accepted interest rate (30 % p.a.).
const MAX_RATE_PPM: i64 = 300_000;
/// Longest accepted loan name (characters).
const MAX_NAME_CHARS: usize = 100;
/// Upper bound for the remaining-term estimate (100 years of monthly payments).
const MAX_MONTHS: u32 = 1200;

/// What the user configures for a manual loan.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanSetup {
    pub name: String,
    /// Original loan amount (drives the progress bar); `None` = the anchor balance.
    pub original_cents: Option<i64>,
    /// Stand date, `YYYY-MM-DD`; payments booked after this day reduce the balance.
    pub anchor_date: String,
    /// Outstanding balance at the end of `anchor_date` (positive cents).
    pub anchor_balance_cents: i64,
    /// Nominal interest rate p.a. in millionths (4.99 % = 49_900); `None` = no interest.
    pub interest_rate_ppm: Option<i64>,
    /// Search expression (rule syntax) that links bookings automatically; "" = none.
    pub match_expr: String,
}

/// Computed state of a manual loan.
#[derive(Debug, Clone, PartialEq, Default, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanStatus {
    /// Outstanding balance after all counted payments (positive, never below 0).
    pub remaining_cents: i64,
    /// Date the balance refers to: the last counted payment, else the anchor date.
    pub as_of_date: String,
    /// Linked payments booked after the anchor date.
    pub payment_count: u32,
    /// Sum of those payments (positive = paid to the lender).
    pub paid_cents: i64,
    /// Part of the payments that reduced the debt.
    pub principal_cents: i64,
    /// Part of the payments that went to interest (0 without a rate).
    pub interest_cents: i64,
    /// Linked bookings on or before the anchor date (shown, not counted).
    pub before_anchor_count: u32,
    pub last_payment_cents: Option<i64>,
    pub last_payment_date: String,
    /// Monthly payments still needed at the last payment's amount; `None` when
    /// there is no payment yet or it doesn't cover the interest.
    pub months_left: Option<u32>,
}

/// A manual loan with its setup and current state.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ManualLoan {
    pub account_id: i64,
    pub setup: LoanSetup,
    pub status: LoanStatus,
}

/// Live preview for the loan editor (nothing stored).
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanPreview {
    pub status: LoanStatus,
    /// Bookings the expression links (newest first, at most `limit`).
    pub matches: Vec<Booking>,
    pub match_count: u32,
}

/// A booking (or split part, #2345) linked to a manual loan.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanLink {
    pub transaction_id: i64,
    /// Split part UUID (`""` = whole booking, #2345).
    #[uniffi(default = "")]
    #[cfg_attr(feature = "serde", serde(default))]
    pub part_uuid: String,
    pub loan_account_id: i64,
    /// Linked by the loan's search expression (not by hand).
    pub by_rule: bool,
}

fn compile_expr(src: &str) -> CoreResult<Option<SearchExpr>> {
    if src.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(SearchExpr::parse_supported(src)?))
}

fn validate(setup: &LoanSetup) -> CoreResult<LoanSetup> {
    let name = setup.name.trim().to_string();
    if name.is_empty() {
        return Err(CoreError::invalid(tr(
            "Bitte einen Namen für das Darlehen angeben.",
        )));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(CoreError::invalid(trf(
            "Der Name ist zu lang (höchstens {0} Zeichen).",
            &[&MAX_NAME_CHARS],
        )));
    }
    let Some(date) = parse_iso(&setup.anchor_date) else {
        return Err(CoreError::invalid(tr("Ungültiges Stichtagsdatum.")));
    };
    if date > crate::dates::today() {
        return Err(CoreError::invalid(tr(
            "Der Stichtag darf nicht in der Zukunft liegen.",
        )));
    }
    if setup.anchor_balance_cents < 0 {
        return Err(CoreError::invalid(tr(
            "Die Restschuld darf nicht negativ sein.",
        )));
    }
    if setup.original_cents.is_some_and(|c| c <= 0) {
        return Err(CoreError::invalid(tr(
            "Der Kreditbetrag muss größer als 0 sein.",
        )));
    }
    if setup
        .interest_rate_ppm
        .is_some_and(|r| !(0..=MAX_RATE_PPM).contains(&r))
    {
        return Err(CoreError::invalid(tr(
            "Der Zinssatz muss zwischen 0 und 30 % liegen.",
        )));
    }
    compile_expr(&setup.match_expr)?;
    Ok(LoanSetup {
        name,
        anchor_date: crate::dates::iso(date),
        match_expr: setup.match_expr.trim().to_string(),
        interest_rate_ppm: setup.interest_rate_ppm.filter(|r| *r > 0),
        ..setup.clone()
    })
}

/// Interest on `balance` over `days` at `ppm` p.a. (actual/365), rounded. Used by the plan.
fn interest(balance: i64, ppm: i64, days: i64) -> i64 {
    if balance <= 0 || ppm <= 0 || days <= 0 {
        return 0;
    }
    let num = balance as i128 * ppm as i128 * days as i128;
    let den = 1_000_000i128 * 365;
    ((num + den / 2) / den) as i64
}

/// Interest of the months from the one after `from` up to the one of `to`, each due month at
/// the rate valid in it and a twelfth of a year, like the bank's monthly statement. A rate
/// booked in the first days of a month counts for the month before (`due_month`).
fn interest_between(
    balance: i64,
    current: i64,
    periods: &[LoanRatePeriod],
    from: &str,
    to: &str,
) -> i64 {
    let (Some(a), Some(b)) = (rate_match::due_month(from), rate_match::due_month(to)) else {
        return 0;
    };
    if balance <= 0 {
        return 0;
    }
    let mut total = 0;
    let (mut y, mut m) = a;
    while (y, m) < b {
        m += 1;
        if m == 13 {
            y += 1;
            m = 1;
        }
        let ppm = plan::rate_on(periods, Some(current), &format!("{y:04}-{m:02}-01")).unwrap_or(0);
        if ppm > 0 {
            let den = 1_000_000i128 * 12;
            total += ((balance as i128 * ppm as i128 + den / 2) / den) as i64;
        }
    }
    total
}

/// Monthly payments of `payment` still needed to clear `balance`.
fn months_left(balance: i64, payment: i64, ppm: i64) -> Option<u32> {
    if balance <= 0 {
        return Some(0);
    }
    if payment <= 0 {
        return None;
    }
    let monthly = |b: i64| -> i64 {
        let num = b as i128 * ppm as i128;
        let den = 1_000_000i128 * 12;
        ((num + den / 2) / den) as i64
    };
    if ppm > 0 && payment <= monthly(balance) {
        return None;
    }
    let mut rest = balance;
    let mut n = 0u32;
    while rest > 0 {
        if n >= MAX_MONTHS {
            return None;
        }
        rest = rest + monthly(rest) - payment;
        n += 1;
    }
    Some(n)
}

/// Pure balance computation. `bookings` are (booking_date, amount_cents) of
/// the linked bookings as seen from the paying account (debit = negative).
pub(crate) fn compute_status(
    setup: &LoanSetup,
    periods: &[LoanRatePeriod],
    bookings: &[(String, i64)],
) -> LoanStatus {
    let ppm = setup.interest_rate_ppm.unwrap_or(0);
    let mut events: Vec<(Date, &str, i64)> = Vec::new();
    let mut before = 0u32;
    let anchor = parse_iso(&setup.anchor_date);
    for (d, amount) in bookings {
        match (parse_iso(d), anchor) {
            (Some(date), Some(a)) if date > a => events.push((date, d.as_str(), -amount)),
            _ => before += 1,
        }
    }
    events.sort_by_key(|e| e.0);
    let mut st = LoanStatus {
        remaining_cents: setup.anchor_balance_cents,
        as_of_date: setup.anchor_date.clone(),
        before_anchor_count: before,
        ..Default::default()
    };
    let mut balance = setup.anchor_balance_cents;
    let mut last = anchor.map(|_| setup.anchor_date.as_str());
    for (_, raw, payment) in events {
        let int = last.map_or(0, |l| interest_between(balance, ppm, periods, l, raw));
        balance = balance + int - payment;
        last = Some(raw);
        st.payment_count += 1;
        st.paid_cents += payment;
        st.interest_cents += int;
        st.principal_cents += payment - int;
        st.last_payment_cents = Some(payment);
        st.last_payment_date = raw.get(..10).unwrap_or(raw).to_string();
        st.as_of_date = st.last_payment_date.clone();
    }
    st.remaining_cents = balance.max(0);
    st.months_left = st
        .last_payment_cents
        .and_then(|p| months_left(st.remaining_cents, p, ppm));
    st
}

/// Whether a booking currency matches a loan's currency (#569, #2335).
/// Empty currency defaults to the other side (EUR).
fn same_currency(booking: &str, loan: &str) -> bool {
    booking.is_empty() || loan.is_empty() || booking.eq_ignore_ascii_case(loan)
}

/// SQL predicate: booking `t` (on account `ta`) has the same effective currency as
/// loan account `la` (blank booking currency inherits `ta.currency`, like balance queries).
const SAME_CURRENCY_SQL: &str = "(COALESCE(NULLIF(t.currency, ''), ta.currency) = '' \
    OR la.currency = '' \
    OR upper(COALESCE(NULLIF(t.currency, ''), ta.currency)) = upper(la.currency))";

/// Bookings of non-loan accounts. `unlinked_only` skips bookings that already
/// have a link row (except exclusions, which only block their own loan).
/// `only`: just that booking (a split removed, #1662), else all.
fn candidates(
    conn: &Connection,
    unlinked_only: bool,
    only: Option<i64>,
) -> CoreResult<Vec<(RuleRow, Option<i64>, String)>> {
    let sql = format!(
        "SELECT {}, CASE WHEN l.source = 'excluded' THEN l.loan_account_id END,
                COALESCE(NULLIF(t.currency, ''), a.currency)
           FROM transactions t JOIN accounts a ON a.id = t.account_id
           LEFT JOIN loan_links l ON l.transaction_id = t.id AND l.part_uuid = ''
          WHERE a.kind != 'loan' AND a.deleted_ms IS NULL AND t.deleted_ms IS NULL
            AND NOT EXISTS (SELECT 1 FROM transaction_splits sp WHERE sp.transaction_id = t.id) {} {}",
        RuleRow::COLUMNS,
        if unlinked_only {
            "AND (l.transaction_id IS NULL OR l.source = 'excluded')"
        } else {
            ""
        },
        only.map(|id| format!("AND t.id = {id}")).unwrap_or_default()
    );
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map([], |r| {
        Ok((RuleRow::read(r)?, r.get::<_, Option<i64>>(12)?, r.get(13)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_setup(conn: &Connection, account_id: i64) -> CoreResult<Option<LoanSetup>> {
    Ok(conn
        .query_row(
            "SELECT a.name, a.initial_balance_cents, l.anchor_date, l.anchor_balance_cents,
                    l.interest_rate_ppm, l.match_expr
               FROM loan_terms l JOIN accounts a ON a.id = l.account_id
              WHERE l.account_id = ?1 AND a.kind = 'loan' AND a.deleted_ms IS NULL",
            [account_id],
            |r| {
                Ok(LoanSetup {
                    name: r.get(0)?,
                    // a repaid loan saved without an amount stores its anchor 0 in
                    // its place: no amount for the editor (`validate` wants > 0)
                    original_cents: r.get::<_, Option<i64>>(1)?.map(i64::abs).filter(|c| *c > 0),
                    anchor_date: r.get(2)?,
                    anchor_balance_cents: r.get(3)?,
                    interest_rate_ppm: r.get(4)?,
                    match_expr: r.get(5)?,
                })
            },
        )
        .optional()?)
}

fn require_setup(conn: &Connection, account_id: i64) -> CoreResult<LoanSetup> {
    load_setup(conn, account_id)?.ok_or_else(|| CoreError::NotFound {
        what: trf("Darlehen {0}", &[&account_id]),
    })
}

fn linked_bookings(conn: &Connection, loan_id: i64) -> CoreResult<Vec<(String, i64)>> {
    let mut st = conn.prepare(&format!(
        "SELECT t.booking_date,
                SUM(CASE WHEN l.part_uuid = '' THEN t.amount_cents ELSE sp.amount_cents END)
           FROM loan_links l
           JOIN transactions t ON t.id = l.transaction_id
           JOIN accounts ta ON ta.id = t.account_id
           JOIN accounts la ON la.id = l.loan_account_id
           LEFT JOIN transaction_splits sp
             ON l.part_uuid != '' AND sp.transaction_id = l.transaction_id AND sp.uuid = l.part_uuid
          WHERE l.loan_account_id = ?1
            AND l.source != 'excluded'
            AND t.deleted_ms IS NULL
            AND (l.part_uuid = '' OR sp.id IS NOT NULL)
            AND {SAME_CURRENCY_SQL}
          GROUP BY t.id
          ORDER BY t.booking_date, t.id"
    ))?;
    let rows = st.query_map([loan_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Writes the computed balance of a manual loan to its account row.
fn refresh(conn: &Connection, loan_id: i64) -> CoreResult<LoanStatus> {
    let setup = require_setup(conn, loan_id)?;
    let st = compute_status(
        &setup,
        &rate_match::periods(conn, loan_id)?,
        &linked_bookings(conn, loan_id)?,
    );
    conn.execute(
        "UPDATE accounts SET balance_cents = ?1, balance_date = ?2 WHERE id = ?3",
        params![-st.remaining_cents, st.as_of_date, loan_id],
    )?;
    Ok(st)
}

pub(crate) fn is_manual_loan(conn: &Connection, account_id: i64) -> CoreResult<bool> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(false);
    }
    Ok(load_setup(conn, account_id)?.is_some())
}

/// Historical balance of a manual loan as of end-of-day `date` (`YYYY-MM-DD`):
/// `None` if `account_id` is not a manual loan, `Some(None)` before its anchor date,
/// else `Some(Some((negative_remaining_cents, as_of_date)))`.
pub(crate) fn manual_loan_balance_on(
    conn: &Connection,
    account_id: i64,
    date: &str,
) -> CoreResult<Option<Option<(i64, String)>>> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(None);
    }
    let Some(setup) = load_setup(conn, account_id)? else {
        return Ok(None);
    };
    if date < setup.anchor_date.as_str() {
        return Ok(Some(None));
    }
    let bookings: Vec<(String, i64)> = linked_bookings(conn, account_id)?
        .into_iter()
        .filter(|(d, _)| d.as_str() <= date)
        .collect();
    let st = compute_status(&setup, &rate_match::periods(conn, account_id)?, &bookings);
    Ok(Some(Some((-st.remaining_cents, st.as_of_date))))
}

/// Anchor date of a manual loan, `None` if `account_id` is no manual loan (#3016).
pub(crate) fn manual_loan_anchor(conn: &Connection, account_id: i64) -> CoreResult<Option<String>> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(None);
    }
    Ok(load_setup(conn, account_id)?.map(|s| s.anchor_date))
}

/// End-of-day balances of a manual loan on `dates` (`YYYY-MM-DD`, #3016), as
/// [`manual_loan_balance_on`] computes them but with its rates loaded once: the anchor
/// value before the anchor day; empty if `account_id` is no manual loan.
pub(crate) fn manual_loan_balances(
    conn: &Connection,
    account_id: i64,
    dates: &[String],
) -> CoreResult<Vec<i64>> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(Vec::new());
    }
    let Some(setup) = load_setup(conn, account_id)? else {
        return Ok(Vec::new());
    };
    // ordered by booking date: the rates up to a day are a prefix
    let bookings = linked_bookings(conn, account_id)?;
    let periods = rate_match::periods(conn, account_id)?;
    Ok(dates
        .iter()
        .map(|day| {
            let n = bookings.partition_point(|(d, _)| d.as_str() <= day.as_str());
            -compute_status(&setup, &periods, &bookings[..n]).remaining_cents
        })
        .collect())
}

/// A manual loan whose kind the user changed (e.g. to cash) is an ordinary
/// account afterwards: its terms stay (for a change back), but it neither
/// links bookings nor gets its balance from them.
fn manual_loan_ids(conn: &Connection) -> CoreResult<Vec<i64>> {
    let mut st = conn.prepare(
        "SELECT account_id FROM loan_terms
          WHERE account_id IN (SELECT id FROM accounts WHERE kind = 'loan' AND deleted_ms IS NULL) ORDER BY account_id",
    )?;
    let rows = st.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Removes stored loan links (keeping `'excluded'` markers) whose effective booking
/// currency disagrees with the loan account's currency, refreshes affected manual
/// loans atomically in one transaction, and returns the number of removed links (#2335).
pub(crate) fn unlink_mismatched_currency_links(conn: &Connection) -> CoreResult<u32> {
    if !has_table(conn, "main", "loan_links")? || !has_table(conn, "main", "loan_terms")? {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let affected: Vec<i64> = {
        let mut st = tx.prepare(&format!(
            "SELECT DISTINCT l.loan_account_id
               FROM loan_links l
               JOIN transactions t ON t.id = l.transaction_id
               JOIN accounts ta ON ta.id = t.account_id
               JOIN accounts la ON la.id = l.loan_account_id
              WHERE l.source != 'excluded'
                AND NOT {SAME_CURRENCY_SQL}"
        ))?;
        let rows = st.query_map([], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    if affected.is_empty() {
        return Ok(0);
    }
    let removed = tx.execute(
        &format!(
            "DELETE FROM loan_links
              WHERE source != 'excluded'
                AND EXISTS (
                    SELECT 1 FROM transactions t
                      JOIN accounts ta ON ta.id = t.account_id
                      JOIN accounts la ON la.id = loan_links.loan_account_id
                     WHERE t.id = loan_links.transaction_id
                       AND NOT {SAME_CURRENCY_SQL}
                )"
        ),
        [],
    )? as u32;
    for loan_id in affected {
        if load_setup(&tx, loan_id)?.is_some() {
            refresh(&tx, loan_id)?;
        }
    }
    tx.commit()?;
    if removed > 0 {
        eprintln!("loans: unlinked {removed} booking(s) with mismatched currency");
    }
    Ok(removed)
}

/// Links unlinked bookings by the loans' search expressions (see `link_by_rules`),
/// then refreshes every manual loan's balance. Called after every
/// import (via `apply_rules_inner`) and after loan edits.
pub(crate) fn apply_loan_rules(conn: &Connection) -> CoreResult<u32> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(0);
    }
    let linked = link_by_rules(conn, None)?;
    for id in manual_loan_ids(conn)? {
        refresh(conn, id)?;
    }
    Ok(linked.len() as u32)
}

/// `apply_loan_rules` for one booking whose split was removed (#1662): the link the split took
/// away comes back at once, not only with the next rules run.
pub(crate) fn apply_loan_rules_for(conn: &Connection, transaction_id: i64) -> CoreResult<()> {
    if !has_table(conn, "main", "loan_terms")? {
        return Ok(());
    }
    // only a manual loan's balance comes from its links; an offline or bank loan has no setup
    for loan in link_by_rules(conn, Some(transaction_id))? {
        if is_manual_loan(conn, loan)? {
            refresh(conn, loan)?;
        }
    }
    Ok(())
}

/// The compiled expressions of the active bank and offline loans, with their account and currency.
fn other_loan_exprs(conn: &Connection) -> CoreResult<Vec<(i64, SearchExpr, String)>> {
    if !has_table(conn, "main", "loan_match_rules")? {
        return Ok(Vec::new());
    }
    let mut st = conn.prepare(
        "SELECT r.account_id, r.match_expr, a.currency FROM loan_match_rules r JOIN accounts a ON a.id = r.account_id
          WHERE r.match_expr != '' AND a.kind = 'loan' AND a.archived_unix IS NULL
            AND a.deleted_ms IS NULL AND r.account_id NOT IN (SELECT account_id FROM loan_terms)",
    )?;
    let rows: Vec<(i64, String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, e, curr)| {
            compile_expr(&rate_match::effective(&e))
                .ok()
                .flatten()
                .map(|x| (id, x, curr))
        })
        .collect())
}

/// Links the unlinked candidates (`only`: just that booking) to the loan whose search expression
/// matches them (#3376: also bank and offline loans); the loans it linked to. A booking several
/// manual loans match goes to the first (by id), as before. One that also matches a bank or
/// offline loan stays open for the user to link by hand.
fn link_by_rules(conn: &Connection, only: Option<i64>) -> CoreResult<Vec<i64>> {
    let loans: Vec<(i64, SearchExpr, String, bool)> = {
        let active = "a.kind = 'loan' AND a.archived_unix IS NULL AND a.deleted_ms IS NULL";
        let mut sql = format!(
            "SELECT l.account_id, l.match_expr, a.currency, 1 FROM loan_terms l JOIN accounts a ON a.id = l.account_id
              WHERE l.match_expr != '' AND {active}"
        );
        if has_table(conn, "main", "loan_match_rules")? {
            sql += &format!(
                " UNION ALL
                 SELECT r.account_id, r.match_expr, a.currency, 0 FROM loan_match_rules r JOIN accounts a ON a.id = r.account_id
                  WHERE r.match_expr != '' AND {active}
                    AND r.account_id NOT IN (SELECT account_id FROM loan_terms)"
            );
        }
        sql += " ORDER BY 1";
        let mut st = conn.prepare(&sql)?;
        let rows: Vec<(i64, String, String, bool)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        // A stored expression that no longer parses links nothing. In a bank or offline loan's, a
        // bare loan number matches as a whole number (GroupBanking).
        rows.into_iter()
            .filter_map(|(id, e, curr, manual)| {
                let e = if manual { e } else { rate_match::effective(&e) };
                compile_expr(&e)
                    .ok()
                    .flatten()
                    .map(|x| (id, x, curr, manual))
            })
            .collect()
    };
    let mut linked = Vec::new();
    if !loans.is_empty() {
        for (c, excluded_from, currency) in candidates(conn, true, only)? {
            let hits: Vec<_> = loans
                .iter()
                .filter(|(id, e, curr, _)| {
                    Some(*id) != excluded_from
                        && same_currency(&currency, curr)
                        && c.matches_expr(e)
                })
                .collect();
            let loan = match hits.as_slice() {
                [] => continue,
                [(id, ..)] => id,
                [(id, ..), ..] if hits.iter().all(|h| h.3) => id,
                _ => continue,
            };
            conn.execute(
                "INSERT OR REPLACE INTO loan_links(transaction_id, part_uuid, loan_account_id, source) VALUES (?1, '', ?2, 'rule')",
                params![c.id, loan],
            )?;
            linked.push(*loan);
        }
    }
    Ok(linked)
}

/// Takes over loan conditions (`loan_conditions`), search expressions (`loan_match_rules`), manual loans and their hand-made links from an attached vault
/// (`other`). Rule links are re-derived afterwards.
pub(crate) fn merge_attached(conn: &Connection, acc_map: &HashMap<i64, i64>) -> CoreResult<()> {
    conditions::merge_attached(conn, acc_map)?;
    match_rule::merge_attached(conn, acc_map)?;
    rate_match::merge_attached(conn, acc_map)?;
    if !has_table(conn, "other", "loan_terms")? || !has_table(conn, "other", "loan_links")? {
        // expressions taken over link here too
        apply_loan_rules(conn)?;
        return Ok(());
    }
    {
        let mut st = conn.prepare(
            "SELECT account_id, anchor_date, anchor_balance_cents, interest_rate_ppm, match_expr FROM other.loan_terms",
        )?;
        let rows: Vec<(i64, String, i64, Option<i64>, String)> = st
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<_, _>>()?;
        for (oid, date, bal, rate, expr) in rows {
            if let Some(id) = acc_map.get(&oid) {
                conn.execute(
                    "INSERT OR IGNORE INTO loan_terms(account_id, anchor_date, anchor_balance_cents, interest_rate_ppm, match_expr)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, date, bal, rate, expr],
                )?;
            }
        }
    }
    // links of live bookings only; a deleted booking has none
    let part_col = if crate::schema::has_column(conn, "other", "loan_links", "part_uuid")? {
        "l.part_uuid"
    } else {
        "''"
    };
    let stamp_col = if crate::schema::has_column(conn, "other", "loan_links", "updated_ms")? {
        "l.updated_ms"
    } else {
        "0"
    };
    let mut st = conn.prepare(&format!(
        "SELECT t.account_id, t.external_id, t.import_fp, {part_col}, l.loan_account_id, l.source, {stamp_col}
           FROM other.loan_links l JOIN other.transactions t ON t.id = l.transaction_id
          WHERE l.source != 'rule' AND t.deleted_ms IS NULL"
    ))?;
    let rows: Vec<(i64, String, String, String, i64, String, i64)> = st
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    for (oacc, ext, fp, part_uuid, oloan, source, other_ms) in rows {
        let (Some(acc), Some(&mapped)) = (acc_map.get(&oacc), acc_map.get(&oloan)) else {
            continue;
        };
        // a bank or offline loan folded here as a twin: the payment belongs to the bank's
        // account, like the terms do (#3376); a manual loan keeps its own links
        let loan = if load_setup(conn, mapped)?.is_some() {
            mapped
        } else {
            crate::sync_merge::twins::folded_into(conn, mapped)?.unwrap_or(mapped)
        };
        // the booking's key first; the fingerprint only when exactly one
        // booking carries it (a pair the merge has not renamed yet)
        let by_key: Option<(i64, bool)> = conn
            .query_row(
                // includes soft-deleted rows: a deleted match stays unlinked
                "SELECT id, deleted_ms IS NULL FROM transactions WHERE account_id = ?1 AND external_id = ?2",
                params![acc, ext],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let tx: Option<i64> = match by_key {
            Some((id, live)) => live.then_some(id),
            None if fp.is_empty() => None,
            None => {
                // includes soft-deleted rows: an ambiguous or deleted match links nothing;
                // `import_fp != ''` lets SQLite use the partial index `tx_import_fp`
                let ids: Vec<(i64, bool)> = conn
                    .prepare_cached(
                        "SELECT id, deleted_ms IS NULL FROM transactions
                          WHERE account_id = ?1 AND import_fp = ?2 AND import_fp != '' LIMIT 2",
                    )?
                    .query_map(params![acc, fp], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                match ids[..] {
                    [(id, true)] => Some(id),
                    _ => None,
                }
            }
        };
        let (loan_live, loan_currency): (bool, String) = conn.query_row(
            // includes soft-deleted rows
            "SELECT deleted_ms IS NULL, currency FROM accounts WHERE id = ?1",
            [loan],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let (Some(tx), true) = (tx, loan_live) {
            if !part_uuid.is_empty() {
                let part_exists: bool = conn.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM transaction_splits WHERE transaction_id = ?1 AND uuid = ?2)",
                )?
                .query_row(params![tx, &part_uuid], |r| r.get(0))?;
                if !part_exists {
                    continue;
                }
            }
            let currency_ok = if source == "excluded" {
                true
            } else {
                let (tx_currency, kind): (String, String) = conn.query_row(
                    "SELECT COALESCE(NULLIF(t.currency, ''), a.currency), a.kind
                       FROM transactions t JOIN accounts a ON a.id = t.account_id
                      WHERE t.id = ?1",
                    [tx],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                // a loan account pays no loan
                kind != "loan" && same_currency(&tx_currency, &loan_currency)
            };
            if currency_ok {
                let local: Option<(String, i64)> = conn
                    .prepare_cached(
                        "SELECT source, updated_ms FROM loan_links
                          WHERE transaction_id = ?1 AND part_uuid = ?2",
                    )?
                    .query_row(params![tx, &part_uuid], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                match local {
                    None => {
                        conn.execute(
                            "INSERT INTO loan_links(transaction_id, part_uuid, loan_account_id, source, updated_ms)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![tx, part_uuid, loan, source, other_ms],
                        )?;
                    }
                    // Newer user decision wins across devices (both unlink -> manual and manual -> unlink);
                    // any user decision beats a local automatic rule link.
                    Some((local_src, local_ms)) if local_src == "rule" || other_ms > local_ms => {
                        conn.execute(
                            "UPDATE loan_links
                                SET loan_account_id = ?3, source = ?4, updated_ms = ?5
                              WHERE transaction_id = ?1 AND part_uuid = ?2",
                            params![tx, part_uuid, loan, source, other_ms],
                        )?;
                    }
                    Some(_) => {}
                }
            }
        }
    }
    drop(st);
    apply_loan_rules(conn)?;
    Ok(())
}

/// Recomputes manual loan balances after bookings were deleted.
pub(crate) fn refresh_all(conn: &Connection) -> CoreResult<()> {
    for id in manual_loan_ids(conn)? {
        refresh(conn, id)?;
    }
    Ok(())
}

impl Vault {
    /// `editor`: an editor save of an existing loan. There a missing original
    /// amount means the user emptied the field (the editor shows the stored one),
    /// so the anchor balance in its place is a user edit and syncs.
    fn store_setup(conn: &Connection, id: i64, s: &LoanSetup, editor: bool) -> CoreResult<()> {
        let now = crate::dates::now_ms();
        conn.execute(
            "UPDATE accounts SET name = ?1, name_ms = ?2 WHERE id = ?3",
            params![s.name, now, id],
        )?;
        // an original amount the user entered or cleared in the editor syncs like
        // the name (#2164); the same amount is no edit. Otherwise the anchor
        // balance in its place is derived: not stamped, and it never replaces an
        // entered amount (stamp > 0).
        conn.execute(
            "UPDATE accounts SET initial_balance_cents = ?2,
                    initial_balance_ms = CASE WHEN ?4 THEN max(initial_balance_ms + 1, ?3) ELSE 0 END
              WHERE id = ?1 AND initial_balance_cents IS NOT ?2 AND (?4 OR initial_balance_ms = 0)",
            params![
                id,
                s.original_cents.unwrap_or(s.anchor_balance_cents),
                now,
                s.original_cents.is_some() || editor
            ],
        )?;
        conn.execute(
            "INSERT INTO loan_terms(account_id, anchor_date, anchor_balance_cents, interest_rate_ppm, match_expr)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id) DO UPDATE SET anchor_date = ?2, anchor_balance_cents = ?3,
                 interest_rate_ppm = ?4, match_expr = ?5",
            params![id, s.anchor_date, s.anchor_balance_cents, s.interest_rate_ppm, s.match_expr],
        )?;
        // the expression may have changed: re-derive this loan's rule links
        conn.execute(
            "DELETE FROM loan_links WHERE loan_account_id = ?1 AND part_uuid = '' AND source = 'rule'",
            [id],
        )?;
        apply_loan_rules(conn)?;
        Ok(())
    }
}

/// [`Vault::create_manual_loan`] inside an open transaction (also used by the demo seed).
pub(crate) fn create_in(conn: &Connection, setup: &LoanSetup) -> CoreResult<i64> {
    let s = validate(setup)?;
    let (group, sym, order) = crate::connectors::group_for(AccountKind::Loan);
    let gid = Vault::ensure_group(conn, group, sym, order)?;
    conn.execute(
        "INSERT INTO accounts(connection_id, group_id, external_ref, name, kind, sf_symbol, sort_order, created_ms)
         VALUES (NULL, ?1, ?2, ?3, 'loan', ?4, (SELECT IFNULL(MAX(sort_order),0)+1 FROM accounts), ?5)",
        params![
            gid,
            format!("manual-loan-{}", uuid::Uuid::new_v4()),
            s.name,
            AccountKind::Loan.sf_symbol(),
            crate::dates::now_ms()
        ],
    )?;
    let id = conn.last_insert_rowid();
    crate::user_groups::place_new_account(conn, id)?;
    Vault::store_setup(conn, id, &s, false)?;
    Ok(id)
}

#[uniffi::export]
impl Vault {
    /// All manual loans (archived ones included) with their computed state.
    pub fn list_manual_loans(&self) -> Result<Vec<ManualLoan>, CoreError> {
        let db = self.db()?;
        let mut out = Vec::new();
        for id in manual_loan_ids(&db)? {
            let setup = require_setup(&db, id)?;
            let status = compute_status(
                &setup,
                &rate_match::periods(&db, id)?,
                &linked_bookings(&db, id)?,
            );
            out.push(ManualLoan {
                account_id: id,
                setup,
                status,
            });
        }
        Ok(out)
    }

    /// Creates a loan account without a bank connection. Returns its account id.
    pub fn create_manual_loan(&self, setup: LoanSetup) -> Result<i64, CoreError> {
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        let id = create_in(&tx, &setup)?;
        tx.commit()?;
        Ok(id)
    }

    /// Changes name, amounts, Stand, rate and expression of a manual loan.
    pub fn update_manual_loan(&self, account_id: i64, setup: LoanSetup) -> Result<(), CoreError> {
        let s = validate(&setup)?;
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        require_setup(&tx, account_id)?;
        Self::store_setup(&tx, account_id, &s, true)?;
        tx.commit()?;
        Ok(())
    }

    /// Sets a new Stand (e.g. from the lender's annual statement). Reads the
    /// setup and stores the new one in one transaction under the same guard, so
    /// an edit in between cannot be written back with a stale original amount
    /// (which would get a new sync stamp and win on the other devices, #2164).
    pub fn set_loan_anchor(
        &self,
        account_id: i64,
        anchor_date: String,
        anchor_balance_cents: i64,
    ) -> Result<(), CoreError> {
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        let current = require_setup(&tx, account_id)?;
        let s = validate(&LoanSetup {
            anchor_date,
            anchor_balance_cents,
            ..current
        })?;
        Self::store_setup(&tx, account_id, &s, false)?;
        tx.commit()?;
        Ok(())
    }

    /// What `setup` would show, for the editor's live preview. With
    /// `account_id`, that loan's hand-made links count too.
    pub fn preview_manual_loan(
        &self,
        account_id: Option<i64>,
        setup: LoanSetup,
        limit: u32,
    ) -> Result<LoanPreview, CoreError> {
        let expr = compile_expr(&setup.match_expr)?;
        let db = self.db()?;
        let loan_currency: String = match account_id {
            Some(id) => db
                .query_row("SELECT currency FROM accounts WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .optional()?
                .unwrap_or_else(|| "EUR".into()),
            None => "EUR".into(),
        };
        let mut ids = HashSet::new();
        if let Some(expr) = &expr {
            // a booking a bank or offline loan's expression also matches stays open when saved
            // (`link_by_rules`): the preview leaves it out too (Codex 21.12.2026)
            let others = other_loan_exprs(&db)?;
            for (c, excluded_from, currency) in candidates(&db, false, None)? {
                if (excluded_from.is_none() || excluded_from != account_id)
                    && same_currency(&currency, &loan_currency)
                    && c.matches_expr(expr)
                    && !others.iter().any(|(id, e, curr)| {
                        Some(*id) != excluded_from
                            && same_currency(&currency, curr)
                            && c.matches_expr(e)
                    })
                {
                    ids.insert(c.id);
                }
            }
        }
        let mut st = db
            .prepare("SELECT transaction_id, part_uuid, loan_account_id, source FROM loan_links")?;
        let links: Vec<(i64, String, i64, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        let mut taken = HashSet::new();
        let mut manual = HashSet::new();
        let mut manual_parts: Vec<(i64, String)> = Vec::new();
        for (t, part_uuid, loan, src) in links {
            if part_uuid.is_empty() {
                if Some(loan) == account_id {
                    match src.as_str() {
                        "manual" => {
                            manual.insert(t);
                        }
                        "excluded" => {
                            taken.insert(t);
                        }
                        _ => {}
                    }
                } else if src != "excluded" {
                    taken.insert(t);
                }
            } else if Some(loan) == account_id && src == "manual" {
                manual_parts.push((t, part_uuid));
            }
        }
        // Status from (date, amount) of every match; only the listed ones are enriched.
        let wanted: Vec<i64> = manual
            .iter()
            .chain(ids.difference(&taken))
            .copied()
            .collect();
        let mut by_tx: HashMap<i64, (String, i64)> = HashMap::new();
        if !wanted.is_empty() {
            let mut st = db.prepare(&format!(
                "SELECT t.id, t.booking_date, t.amount_cents
                   FROM transactions t JOIN accounts a ON a.id = t.account_id
                  WHERE {LIVE_BOOKINGS_SQL} AND t.id IN ({})
                    AND (COALESCE(NULLIF(t.currency, ''), a.currency) = ''
                         OR ?1 = ''
                         OR upper(COALESCE(NULLIF(t.currency, ''), a.currency)) = upper(?1))",
                sql_int_list(&wanted)
            ))?;
            for row in st.query_map([&loan_currency], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (id, date, amt) = row?;
                by_tx.insert(id, (date, amt));
            }
        }
        let mut part_shares: HashMap<i64, i64> = HashMap::new();
        if !manual_parts.is_empty() {
            let mut st = db.prepare(&format!(
                "SELECT t.booking_date, sp.amount_cents
                   FROM transaction_splits sp
                   JOIN transactions t ON t.id = sp.transaction_id
                   JOIN accounts a ON a.id = t.account_id
                  WHERE {LIVE_BOOKINGS_SQL} AND sp.transaction_id = ?1 AND sp.uuid = ?2
                    AND (COALESCE(NULLIF(t.currency, ''), a.currency) = ''
                         OR ?3 = ''
                         OR upper(COALESCE(NULLIF(t.currency, ''), a.currency)) = upper(?3))"
            ))?;
            for (tx_id, uuid) in &manual_parts {
                if let Some((date, amt)) = st
                    .query_row(params![tx_id, uuid, &loan_currency], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })
                    .optional()?
                {
                    *part_shares.entry(*tx_id).or_default() += amt;
                    by_tx
                        .entry(*tx_id)
                        .and_modify(|e| e.1 += amt)
                        .or_insert((date, amt));
                }
            }
        }
        let mut matched: Vec<(String, i64, i64)> = by_tx
            .into_iter()
            .map(|(id, (date, amt))| (date, id, amt))
            .collect();
        matched.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let n = limit.max(1) as usize;
        let shown: Vec<i64> = matched.iter().take(n).map(|(_, id, _)| *id).collect();
        let pairs: Vec<(String, i64)> = matched
            .iter()
            .rev()
            .map(|(date, _, amt)| (date.clone(), *amt))
            .collect();
        let mut matches = self.bookings_by_ids(&db, &shown)?;
        for b in &mut matches {
            if let Some(&cents) = part_shares.get(&b.id)
                && cents != b.amount_cents
            {
                b.shown_cents = Some(cents);
            }
        }
        Ok(LoanPreview {
            status: compute_status(
                &setup,
                &match account_id {
                    Some(id) => rate_match::periods(&db, id)?,
                    None => Vec::new(),
                },
                &pairs,
            ),
            matches,
            match_count: pairs.len() as u32,
        })
    }

    /// All bookings (and split parts, #2345) currently linked to a loan account (exclusions left out).
    pub fn list_loan_links(&self) -> Result<Vec<LoanLink>, CoreError> {
        let db = self.db()?;
        let mut st = db.prepare(&format!(
            "SELECT l.transaction_id, l.part_uuid, l.loan_account_id, l.source = 'rule'
               FROM loan_links l
               JOIN transactions t ON t.id = l.transaction_id AND t.deleted_ms IS NULL
               JOIN accounts ta ON ta.id = t.account_id
               JOIN accounts la ON la.id = l.loan_account_id AND la.deleted_ms IS NULL AND la.kind = 'loan'
               LEFT JOIN transaction_splits sp
                 ON l.part_uuid != '' AND sp.transaction_id = l.transaction_id AND sp.uuid = l.part_uuid
              WHERE l.source != 'excluded'
                AND (l.part_uuid = '' OR sp.id IS NOT NULL)
                AND {SAME_CURRENCY_SQL}"
        ))?;
        let rows = st.query_map([], |r| {
            Ok(LoanLink {
                transaction_id: r.get(0)?,
                part_uuid: r.get(1)?,
                loan_account_id: r.get(2)?,
                by_rule: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Links a booking to a loan account by hand, or (`None`) unlinks it; an
    /// unlinked booking is not linked again by that loan's expression. Only a
    /// manual loan's balance follows its links: the balance of a bank or offline
    /// loan stays as it is (#3376).
    pub fn set_booking_loan(
        &self,
        transaction_id: i64,
        loan_account_id: Option<i64>,
    ) -> Result<(), CoreError> {
        self.set_entry_loan(transaction_id, "", loan_account_id)
    }

    /// Links one part of a split booking to a loan account by hand, or (`None`)
    /// unlinks that part (#2345).
    pub fn set_split_part_loan(
        &self,
        transaction_id: i64,
        part_uuid: String,
        loan_account_id: Option<i64>,
    ) -> Result<(), CoreError> {
        // a blank uuid names no part: it must not fall through to the whole booking
        let part_uuid = part_uuid.trim();
        if part_uuid.is_empty() {
            return Err(CoreError::invalid(tr("Bitte eine Teilbuchung angeben.")));
        }
        self.set_entry_loan(transaction_id, part_uuid, loan_account_id)
    }
}

// Not in the exported block: UniFFI exports every method there, private ones too.
impl Vault {
    /// The code of both setters above for one entry of a booking: `part_uuid`
    /// empty for the whole booking, else one part of a split booking.
    fn set_entry_loan(
        &self,
        transaction_id: i64,
        part_uuid: &str,
        loan_account_id: Option<i64>,
    ) -> Result<(), CoreError> {
        let whole = part_uuid.is_empty();
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        let booking_info: Option<(String, String)> = tx
            .query_row(
                "SELECT a.kind, COALESCE(NULLIF(t.currency, ''), a.currency)
                   FROM transactions t JOIN accounts a ON a.id = t.account_id
                  WHERE t.id = ?1 AND t.deleted_ms IS NULL AND a.deleted_ms IS NULL",
                [transaction_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let tx_currency = match booking_info {
            None => {
                return Err(CoreError::NotFound {
                    what: trf("Buchung {0}", &[&transaction_id]),
                });
            }
            Some((kind, _)) if kind == "loan" => {
                return Err(CoreError::invalid(tr(
                    "Buchungen eines Darlehenskontos lassen sich keinem anderen Darlehen zuordnen.",
                )));
            }
            Some((_, curr)) => curr,
        };
        if !whole {
            let part_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM transaction_splits WHERE transaction_id = ?1 AND uuid = ?2)",
                params![transaction_id, part_uuid],
                |r| r.get(0),
            )?;
            if !part_exists {
                return Err(CoreError::NotFound {
                    what: trf("Teilbuchung {0}", &[&part_uuid]),
                });
            }
        }
        let previous: Option<(i64, String)> = tx
            .query_row(
                "SELECT loan_account_id, source FROM loan_links WHERE transaction_id = ?1 AND part_uuid = ?2",
                params![transaction_id, part_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match loan_account_id {
            Some(loan) => {
                conditions::require_loan(&tx, loan)?;
                let loan_currency: String =
                    tx.query_row("SELECT currency FROM accounts WHERE id = ?1", [loan], |r| {
                        r.get(0)
                    })?;
                if !same_currency(&tx_currency, &loan_currency) {
                    return Err(CoreError::invalid(tr(
                        "Buchung und Darlehenskonto müssen dieselbe Währung haben.",
                    )));
                }
                if whole {
                    // a split booking counts by its parts, not as one loan payment (#1662)
                    let split = crate::planning::is_split(&tx, transaction_id)?;
                    if split {
                        return Err(CoreError::invalid(tr(
                            "Aufgeteilte Buchungen lassen sich keinem Darlehen zuordnen. Entfernen Sie zuerst die Aufteilung.",
                        )));
                    }
                }
                let now = crate::dates::now_ms();
                tx.execute(
                    "INSERT INTO loan_links(transaction_id, part_uuid, loan_account_id, source, updated_ms)
                     VALUES (?1, ?2, ?3, 'manual', ?4)
                     ON CONFLICT(transaction_id, part_uuid) DO UPDATE SET
                         loan_account_id = excluded.loan_account_id,
                         source = excluded.source,
                         updated_ms = MAX(loan_links.updated_ms + 1, excluded.updated_ms)",
                    params![transaction_id, part_uuid, loan, now],
                )?;
                if is_manual_loan(&tx, loan)? {
                    refresh(&tx, loan)?;
                }
            }
            None => {
                if let Some((_, src)) = &previous
                    && src != "excluded"
                {
                    tx.execute(
                        "UPDATE loan_links
                            SET source = 'excluded', updated_ms = MAX(updated_ms + 1, ?3)
                          WHERE transaction_id = ?1 AND part_uuid = ?2",
                        params![transaction_id, part_uuid, crate::dates::now_ms()],
                    )?;
                }
                if whole && previous.is_some() {
                    // another loan's expression may claim it now
                    apply_loan_rules(&tx)?;
                }
            }
        }
        if let Some((prev, src)) = previous
            && Some(prev) != loan_account_id
            // a part's earlier exclusion needs no refresh of its former loan
            && (whole || src != "excluded")
            && load_setup(&tx, prev)?.is_some()
        {
            refresh(&tx, prev)?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Entry (`transaction_id`, `part_uuid`; empty for the whole booking) → manual
/// loan, for the loan view and flow classification. Indexed by booking so that
/// each entry is one lookup.
pub(crate) fn link_map(conn: &Connection) -> CoreResult<HashMap<i64, Vec<(String, i64)>>> {
    let mut st = conn.prepare(&format!(
        "SELECT l.transaction_id, l.part_uuid, l.loan_account_id
           FROM loan_links l
           JOIN transactions t ON t.id = l.transaction_id
           JOIN accounts ta ON ta.id = t.account_id
           JOIN accounts la ON la.id = l.loan_account_id AND la.deleted_ms IS NULL AND la.kind = 'loan'
           LEFT JOIN transaction_splits sp
             ON l.part_uuid != '' AND sp.transaction_id = l.transaction_id AND sp.uuid = l.part_uuid
          WHERE l.source != 'excluded'
            AND (l.part_uuid = '' OR sp.id IS NOT NULL)
            AND {SAME_CURRENCY_SQL}"
    ))?;
    let mut out: HashMap<i64, Vec<(String, i64)>> = HashMap::new();
    for row in st.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (tx, uuid, loan) = row?;
        out.entry(tx).or_default().push((uuid, loan));
    }
    Ok(out)
}

pub(crate) mod conditions;
pub(crate) mod match_rule;
pub use conditions::LoanConditions;

#[cfg(test)]
mod tests;
