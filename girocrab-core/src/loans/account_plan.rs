//! Repayment plan of a loan account (GiroCrab/GiroCrab#2247). Puts the input of the calculator
//! (`plan.rs`) together from the vault; nothing is stored.
//!
//! - Manual loan: start and balance are its status (`compute_status`, as in `list_manual_loans`),
//!   the rate is the one of its setup, the loan amount its original amount.
//! - Bank or offline loan: balance is the debt on the account row, start its balance date, the rate
//!   comes from the stored terms, the loan amount from the opening balance. Payments fall on the
//!   day of the month of that date, not on the real due day.
//! - A payment comes from the stored terms (monthly payment or repayment rate). A bank loan without
//!   one takes the last of its linked rates and, without a stored rate, the nominal rate of its
//!   newest booking text (GroupBanking). Otherwise the plan is empty (no error); the last counted
//!   payment of a manual loan is not taken as one.
//! - A date that is empty or carries a time is cut to `YYYY-MM-DD`; unreadable means today.
//! - No fixed-rate end stored: the stored rate holds for the whole plan (variable loan). An end
//!   before the start: the plan runs with the stored rate, keeps `fixed_until`, marks every row
//!   `after_fixed` and has no `balance_at_fixed_end_cents`, so a front end can ask for a new end.

use super::conditions::{require_loan, stored};
use super::plan::{compute_schedule, strict_date};
use super::*;
use crate::dates::{iso, today_iso};

/// `YYYY-MM-DD` of a stored date (which may be empty or carry a time), else today.
fn day(s: &str) -> String {
    parse_iso(s).map_or_else(today_iso, iso)
}

#[uniffi::export]
impl Vault {
    /// The repayment plan of a loan account from its balance (or manual status) and stored terms.
    /// Nothing is stored. Without a payment or debt the plan is empty.
    pub fn loan_schedule(&self, account_id: i64) -> Result<LoanSchedule, CoreError> {
        let db = self.db()?;
        require_loan(&db, account_id)?;
        let terms = stored(&db, account_id)?.map(|s| s.0).unwrap_or_default();
        let mut input = LoanScheduleInput {
            payment_cents: terms.payment_cents,
            repayment_rate_ppm: terms.repayment_rate_ppm,
            fixed_until: terms.fixed_until,
            ..Default::default()
        };
        if let Some(setup) = load_setup(&db, account_id)? {
            let st = compute_status(
                &setup,
                &super::rate_match::periods(&db, account_id)?,
                &linked_bookings(&db, account_id)?,
            );
            input.start_date = day(&st.as_of_date);
            input.balance_cents = st.remaining_cents;
            input.interest_rate_ppm = setup.interest_rate_ppm;
            input.original_cents = setup.original_cents;
        } else {
            let (balance, date, initial): (i64, String, Option<i64>) = db.query_row(
                "SELECT balance_cents, balance_date, initial_balance_cents FROM accounts WHERE id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            input.start_date = day(&date);
            input.balance_cents = (-balance).max(0);
            input.interest_rate_ppm = terms.interest_rate_ppm;
            input.original_cents = initial.map(i64::abs).filter(|c| *c > 0);
            // nothing stored: the rate of the linked rates and the nominal rate the bank writes in
            // its texts (GroupBanking)
            if input.payment_cents.is_none() && input.repayment_rate_ppm.is_none() {
                input.payment_cents = super::rate_match::last_rate(&db, account_id)?;
            }
            if input.interest_rate_ppm.is_none() {
                input.interest_rate_ppm = super::rate_match::rate_from_texts(&db, account_id)?;
            }
        }
        let expired = input.fixed_until.clone().filter(
            |f| matches!((strict_date(f), strict_date(&input.start_date)), (Ok(f), Ok(s)) if f < s),
        );
        if expired.is_some() {
            input.fixed_until = None;
        }
        let mut plan = compute_schedule(&input)?;
        if expired.is_some() {
            plan.fixed_until = expired;
            for p in plan.months.iter_mut().chain(plan.years.iter_mut()) {
                p.after_fixed = true;
            }
        }
        Ok(plan)
    }
}

#[cfg(test)]
#[path = "account_plan_tests.rs"]
mod tests;
