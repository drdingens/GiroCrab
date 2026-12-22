//! Repayment plan calculator (GiroCrab/GiroCrab#2247, nothing is stored).
//!
//! Payments fall due on the start day each month (the last day of a shorter
//! month). Interest is [`interest`] (actual/365), added at each step like in
//! `compute_status`. The last payment is the remainder; after `MAX_MONTHS`
//! payments the plan stops without a payoff date. Years sum the months.
//!
//! An extra repayment counts with the first payment due on or after its day,
//! after that payment: its interest is not split by the day (a deliberate
//! simplification). It is capped at the balance; once the balance is 0 the
//! plan ends and later extra repayments are ignored. So an extra repayment
//! between the last due day on or before `fixed_until` and `fixed_until` is
//! missing in `balance_at_fixed_end_cents`; it shows up in the first row with
//! `after_fixed = true` (decided so: it counts with the next payment).
//!
//! A repayment change applies from the first payment due on or after its day,
//! also after the end of the fixed rate. A payment wins over a repayment rate;
//! a rate is taken from the loan amount (without it the balance) like at the
//! start. A rate that rounds to a payment of 0 keeps the previous payment (the
//! plan must not run on without payments); a rate outside 0 to 30 % is
//! rejected, even next to a payment. Without a start payment the plan stays empty, even if a later change
//! has a payment: no payment is defined before it.
//!
//! Follow-up contracts form a chain. A fixed rate always ends on a payment day
//! (checked only when follow-ups are given). A follow-up starts on its day, or
//! at the end of the previous fixed rate; after a variable rate (no end) the
//! day is required. It never starts before the previous fixed rate ends. It
//! applies from the first payment due after its start, for that whole month (the
//! interest is not split by the day). It needs a payment or a repayment rate;
//! the rate is taken from the balance at its start (a given balance replaces
//! the calculated one). In a gap between the end and the start the old rate and
//! payment go on. A follow-up without an end is variable and runs until the
//! payoff or the next follow-up. Changes and follow-ups apply in the order of
//! their days; on the same day the repayment change wins. So a repayment
//! change on the start day of a follow-up applies only from the first rate
//! after that day (without an own start that is the day the fixed rate ends;
//! the rate on that day stays unchanged). A given balance
//! differs from the calculated one by `adjustment_cents` (negative: extra
//! repayment, positive: increase): start balance + adjustments = principal. An
//! increase that would only apply after the payoff is rejected.

use super::*;
use crate::dates::{clamped_ymd, iso};

/// Input of the calculator; tied to no account, so any loan can use it.
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanScheduleInput {
    pub start_date: String,
    pub balance_cents: i64,
    pub interest_rate_ppm: Option<i64>,
    /// Monthly payment; wins over the repayment rate. 0 or less = not given.
    pub payment_cents: Option<i64>,
    /// Initial repayment rate p. a. in millionths, used without a payment.
    pub repayment_rate_ppm: Option<i64>,
    /// Loan amount, basis of the repayment rate (without it the balance).
    pub original_cents: Option<i64>,
    /// End of the fixed interest rate (`YYYY-MM-DD`); the plan goes on after it.
    pub fixed_until: Option<String>,
    /// Extra repayments, in any order; each must fall after the start.
    pub extra_payments: Vec<LoanExtraPayment>,
    /// Repayment changes, in any order; each must fall after the start.
    pub repayment_changes: Vec<LoanRepaymentChange>,
    /// Follow-up contracts one after another, each with a payment or repayment rate.
    #[uniffi(default = [])]
    #[cfg_attr(feature = "serde", serde(default))]
    pub follow_ups: Vec<LoanFollowUp>,
}

/// A follow-up contract after the fixed rate (`YYYY-MM-DD` days).
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanFollowUp {
    /// Start day; without it the end of the previous fixed rate (required after a variable rate).
    pub start_date: Option<String>,
    /// New interest rate in millionths (0 to 30 %); without it the previous one goes on.
    pub interest_rate_ppm: Option<i64>,
    /// Monthly payment; wins over the repayment rate. 0 or less = not given.
    pub payment_cents: Option<i64>,
    /// Repayment rate p. a. in millionths (0 to 30 %; 0 = not given) of the balance at the start.
    pub repayment_rate_ppm: Option<i64>,
    /// End of the fixed rate, a payment day; without it the rate is variable.
    pub fixed_until: Option<String>,
    /// Balance at the start instead of the calculated one (lower or higher).
    pub balance_cents: Option<i64>,
}

/// From a day (`YYYY-MM-DD`) on a new monthly payment or repayment rate applies.
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanRepaymentChange {
    pub date: String,
    /// New monthly payment; wins over the repayment rate. 0 or less = not given.
    pub payment_cents: Option<i64>,
    /// New repayment rate p. a. in millionths (0 to 30 %; 0 = not given), used without a payment.
    pub repayment_rate_ppm: Option<i64>,
}

/// An extra repayment on a day (`YYYY-MM-DD`), in the loan's currency.
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanExtraPayment {
    pub date: String,
    pub amount_cents: i64,
}

/// An earlier interest rate of a loan, valid up to and including `until` (`YYYY-MM-DD`); the
/// loan's own rate applies after the last one (GroupBanking).
#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanRatePeriod {
    pub until: String,
    pub rate_ppm: i64,
}

/// The rate on `day` (`YYYY-MM-DD`): the first period that has not ended, else `current`.
/// `periods` sorted by `until`.
pub(crate) fn rate_on(periods: &[LoanRatePeriod], current: Option<i64>, day: &str) -> Option<i64> {
    periods
        .iter()
        .find(|p| day <= p.until.as_str())
        .map(|p| Some(p.rate_ppm))
        .unwrap_or(current)
}

/// One month (`2027-03`) or one year (`2027`) of the plan.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanSchedulePeriod {
    pub period: String,
    pub payment_cents: i64,
    pub interest_cents: i64,
    /// Repaid of the balance: payment − interest + extra repayments.
    pub principal_cents: i64,
    /// Extra repayments counted in this period (not part of `payment_cents`).
    pub extra_cents: i64,
    /// Given balance of a follow-up minus the calculated one (negative: extra repayment, positive: increase).
    pub adjustment_cents: i64,
    pub balance_cents: i64,
    /// Due after the end of the fixed rate (a year: its last month is).
    pub after_fixed: bool,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LoanSchedule {
    pub start_date: String,
    pub start_balance_cents: i64,
    pub months: Vec<LoanSchedulePeriod>,
    pub years: Vec<LoanSchedulePeriod>,
    pub payoff_date: Option<String>,
    pub total_interest_cents: i64,
    /// Payment used (0 without a plan).
    pub payment_cents: i64,
    pub fixed_until: Option<String>,
    /// Balance after the last step on or before `fixed_until` (the start balance without one).
    /// An extra repayment after that step but on or before `fixed_until` is not in it.
    pub balance_at_fixed_end_cents: Option<i64>,
    /// Like `balance_at_fixed_end_cents` for the end of each follow-up (`None` without an end).
    pub follow_up_balances_at_fixed_end_cents: Vec<Option<i64>>,
}

/// `YYYY-MM-DD` exactly: ten characters, a real day, no trailing text
/// (`parse_iso` alone reads only the first ten characters).
pub(super) fn strict_date(s: &str) -> CoreResult<Date> {
    parse_iso(s)
        .filter(|d| iso(*d) == s)
        .ok_or_else(|| CoreError::invalid(tr("Ungültiges Stichtagsdatum.")))
}

struct FollowUp {
    start: Date,
    ppm: Option<i64>,
    pay: Option<i64>,
    rate: Option<i64>,
    balance: Option<i64>,
}

/// Fixed rates end on a payment day (the start day, or the last day of a shorter month).
fn ends_on_payment_day(d: Date, start: Date) -> bool {
    clamped_ymd(d.year() as i32, d.month() as u32, start.day() as u32) == Some(d)
}

/// Checks the chain of follow-ups (see the module comment); empty without any.
fn follow_ups(
    input: &LoanScheduleInput,
    start: Date,
    fixed: Option<Date>,
) -> CoreResult<Vec<FollowUp>> {
    let bad = |t: &'static str| CoreError::invalid(tr(t));
    let mut out = Vec::with_capacity(input.follow_ups.len());
    if input.follow_ups.is_empty() {
        return Ok(out);
    }
    let day_err = || bad("Die Zinsbindung muss an einem Ratentag enden.");
    if fixed.is_some_and(|f| !ends_on_payment_day(f, start)) {
        return Err(day_err());
    }
    let (mut prev_end, mut prev_start) = (fixed, start);
    for f in &input.follow_ups {
        let own = match &f.start_date {
            Some(s) => Some(
                strict_date(s).map_err(|_| bad("Ungültiger Beginn eines Anschlussvertrags."))?,
            ),
            None => None,
        };
        let from = own.or(prev_end).ok_or_else(|| {
            bad("Ein Anschlussvertrag nach einem variablen Zins braucht einen Beginn.")
        })?;
        if prev_end.is_some_and(|e| from < e) || from <= prev_start {
            return Err(bad(
                "Ein Anschlussvertrag muss nach dem Beginn des vorherigen Vertrags und darf nicht vor dem Ende seiner Zinsbindung beginnen.",
            ));
        }
        let end = match &f.fixed_until {
            Some(e) => {
                let e = strict_date(e).map_err(|_| bad("Ungültiges Ende der Zinsbindung."))?;
                if e <= from {
                    return Err(bad(
                        "Die Zinsbindung eines Anschlussvertrags muss nach seinem Beginn enden.",
                    ));
                }
                if !ends_on_payment_day(e, start) {
                    return Err(day_err());
                }
                Some(e)
            }
            None => None,
        };
        let range = 0..=MAX_RATE_PPM;
        if !range.contains(&f.interest_rate_ppm.unwrap_or(0)) {
            return Err(bad("Der Zinssatz muss zwischen 0 und 30 % liegen."));
        }
        if !range.contains(&f.repayment_rate_ppm.unwrap_or(0)) {
            return Err(bad("Der Tilgungssatz muss zwischen 0 und 30 % liegen."));
        }
        let pay = f.payment_cents.filter(|p| *p > 0);
        let rate = f.repayment_rate_ppm.filter(|r| *r > 0);
        if pay.is_none() && rate.is_none() {
            return Err(bad(
                "Ein Anschlussvertrag braucht eine Rate oder einen Tilgungssatz bis 30 %.",
            ));
        }
        if f.balance_cents.is_some_and(|b| b < 0) {
            return Err(bad("Die Restschuld darf nicht negativ sein."));
        }
        out.push(FollowUp {
            start: from,
            ppm: f.interest_rate_ppm,
            pay,
            rate,
            balance: f.balance_cents,
        });
        (prev_end, prev_start) = (end, from);
    }
    Ok(out)
}

/// Monthly payment of an initial repayment rate on the loan amount `base`, rounded to cents.
pub(super) fn payment_from_rate(base: i128, ppm: i64, repayment_ppm: i64) -> i64 {
    ((base * (ppm + repayment_ppm) as i128 + 6_000_000) / 12_000_000) as i64
}

/// Pure calculation, no database and no clock.
pub(super) fn compute_schedule(input: &LoanScheduleInput) -> CoreResult<LoanSchedule> {
    let start = strict_date(&input.start_date)?;
    let ppm = input.interest_rate_ppm.unwrap_or(0);
    if !(0..=MAX_RATE_PPM).contains(&ppm) {
        return Err(CoreError::invalid(tr(
            "Der Zinssatz muss zwischen 0 und 30 % liegen.",
        )));
    }
    let rep = input.repayment_rate_ppm.unwrap_or(0);
    if !(0..=MAX_RATE_PPM).contains(&rep) {
        return Err(CoreError::invalid(tr(
            "Der Tilgungssatz muss zwischen 0 und 30 % liegen.",
        )));
    }
    let fixed = match &input.fixed_until {
        Some(f) => {
            let d = strict_date(f)
                .map_err(|_| CoreError::invalid(tr("Ungültiges Ende der Zinsbindung.")))?;
            if d < start {
                return Err(CoreError::invalid(tr(
                    "Die Zinsbindung darf nicht vor dem Start enden.",
                )));
            }
            Some(d)
        }
        None => None,
    };
    let mut extras = Vec::with_capacity(input.extra_payments.len());
    for e in &input.extra_payments {
        let d = strict_date(&e.date)
            .map_err(|_| CoreError::invalid(tr("Ungültiges Datum einer Sondertilgung.")))?;
        if d <= start {
            return Err(CoreError::invalid(tr(
                "Eine Sondertilgung muss nach dem Start liegen.",
            )));
        }
        if e.amount_cents <= 0 {
            return Err(CoreError::invalid(tr(
                "Eine Sondertilgung muss größer als 0 sein.",
            )));
        }
        extras.push((d, e.amount_cents));
    }
    extras.sort();
    let mut changes = Vec::with_capacity(input.repayment_changes.len());
    for c in &input.repayment_changes {
        let d = strict_date(&c.date)
            .map_err(|_| CoreError::invalid(tr("Ungültiges Datum eines Tilgungswechsels.")))?;
        if d <= start {
            return Err(CoreError::invalid(tr(
                "Ein Tilgungswechsel muss nach dem Start liegen.",
            )));
        }
        let pay = c.payment_cents.filter(|p| *p > 0);
        if !(0..=MAX_RATE_PPM).contains(&c.repayment_rate_ppm.unwrap_or(0)) {
            return Err(CoreError::invalid(tr(
                "Der Tilgungssatz muss zwischen 0 und 30 % liegen.",
            )));
        }
        let rate = c.repayment_rate_ppm.filter(|r| *r > 0);
        if pay.is_none() && rate.is_none() {
            return Err(CoreError::invalid(tr(
                "Ein Tilgungswechsel braucht eine Rate oder einen Tilgungssatz bis 30 %.",
            )));
        }
        changes.push((d, pay, rate));
    }
    changes.sort();
    if changes.windows(2).any(|w| w[0].0 == w[1].0) {
        return Err(CoreError::invalid(tr(
            "An einem Tag ist nur ein Tilgungswechsel möglich.",
        )));
    }
    let mut follow_ups = follow_ups(input, start, fixed)?.into_iter().peekable();
    let mut changes = changes.into_iter().peekable();
    let mut extras = extras.into_iter().peekable();
    let mut plan = LoanSchedule {
        start_date: input.start_date.clone(),
        start_balance_cents: input.balance_cents,
        months: vec![],
        years: vec![],
        payoff_date: None,
        total_interest_cents: 0,
        payment_cents: 0,
        fixed_until: input.fixed_until.clone(),
        balance_at_fixed_end_cents: fixed.map(|_| input.balance_cents),
        follow_up_balances_at_fixed_end_cents: input
            .follow_ups
            .iter()
            .map(|f| f.fixed_until.as_ref().map(|_| input.balance_cents))
            .collect(),
    };
    let ends: Vec<Option<Date>> = input
        .follow_ups
        .iter()
        .map(|f| f.fixed_until.as_deref().and_then(parse_iso))
        .collect();
    let base = input.original_cents.filter(|o| *o > 0);
    let mut base = base.unwrap_or(input.balance_cents) as i128;
    let mut ppm = ppm;
    let mut payment = match input.payment_cents.filter(|p| *p > 0) {
        Some(p) => p,
        None if rep > 0 => payment_from_rate(base, ppm, rep),
        None => 0,
    };
    let mut balance = input.balance_cents;
    if balance <= 0 || payment <= 0 {
        return Ok(plan);
    }
    plan.payment_cents = payment;
    let (mut last, mut month_index) = (start, start.year() as i32 * 12 + start.month() as i32 - 1);
    for _ in 0..MAX_MONTHS {
        month_index += 1;
        let Some(due) = clamped_ymd(
            month_index.div_euclid(12),
            month_index.rem_euclid(12) as u32 + 1,
            start.day() as u32,
        ) else {
            break;
        };
        let mut adjustment = 0i64;
        loop {
            let next_start = follow_ups.peek().map(|f| f.start);
            // A change on the day a follow-up starts waits for it (it wins).
            let due_change = |d: &Date| *d <= due && !(next_start == Some(*d) && *d >= due);
            let change = changes.peek().filter(|(d, ..)| due_change(d)).map(|c| c.0);
            let follow = follow_ups.peek().filter(|f| f.start < due).map(|f| f.start);
            if follow.is_some_and(|f| change.is_none_or(|c| f <= c)) {
                let f = follow_ups.next().expect("peeked");
                ppm = f.ppm.unwrap_or(ppm);
                if let Some(b) = f.balance {
                    // 0 here: an earlier follow-up before this payment paid the loan off.
                    if balance == 0 && b > 0 {
                        return Err(CoreError::invalid(tr(
                            "Eine Aufstockung nach vollständiger Tilgung ist nicht möglich.",
                        )));
                    }
                    adjustment = adjustment.saturating_add(b.saturating_sub(balance));
                    balance = b;
                }
                base = balance as i128;
                payment = f
                    .pay
                    .or(f
                        .rate
                        .map(|r| payment_from_rate(base, ppm, r))
                        .filter(|p| *p > 0))
                    .unwrap_or(payment);
            } else if let Some((_, pay, rate)) = changes.next_if(|(d, ..)| due_change(d)) {
                payment = pay
                    .or(rate
                        .map(|r| payment_from_rate(base, ppm, r))
                        .filter(|p| *p > 0))
                    .unwrap_or(payment);
            } else {
                break;
            }
        }
        let int = interest(balance, ppm, crate::dates::days_between(last, due));
        balance = balance.saturating_add(int);
        let paid = payment.min(balance);
        balance -= paid;
        let mut extra = 0i64;
        while let Some((_, a)) = extras.next_if(|(d, _)| *d <= due) {
            extra = extra.saturating_add(a.min(balance - extra));
        }
        balance -= extra;
        last = due;
        plan.total_interest_cents = plan.total_interest_cents.saturating_add(int);
        plan.months.push(LoanSchedulePeriod {
            period: iso(due)[..7].to_string(),
            payment_cents: paid,
            interest_cents: int,
            principal_cents: paid - int + extra,
            extra_cents: extra,
            adjustment_cents: adjustment,
            balance_cents: balance,
            after_fixed: fixed.is_some_and(|f| due > f),
        });
        if fixed.is_some_and(|f| due <= f) {
            plan.balance_at_fixed_end_cents = Some(balance);
        }
        for (e, slot) in ends
            .iter()
            .zip(&mut plan.follow_up_balances_at_fixed_end_cents)
        {
            if e.is_some_and(|e| due <= e) {
                *slot = Some(balance);
            }
        }
        if balance == 0 {
            if follow_ups.any(|f| f.balance.is_some_and(|b| b > 0)) {
                return Err(CoreError::invalid(tr(
                    "Eine Aufstockung nach vollständiger Tilgung ist nicht möglich.",
                )));
            }
            plan.payoff_date = Some(iso(due));
            break;
        }
    }
    for m in &plan.months {
        let year = &m.period[..4];
        match plan.years.last_mut().filter(|y| y.period == year) {
            Some(y) => {
                y.payment_cents = y.payment_cents.saturating_add(m.payment_cents);
                y.interest_cents = y.interest_cents.saturating_add(m.interest_cents);
                y.principal_cents = y.principal_cents.saturating_add(m.principal_cents);
                y.extra_cents = y.extra_cents.saturating_add(m.extra_cents);
                y.adjustment_cents = y.adjustment_cents.saturating_add(m.adjustment_cents);
                y.balance_cents = m.balance_cents;
                y.after_fixed = m.after_fixed;
            }
            None => plan.years.push(LoanSchedulePeriod {
                period: year.to_string(),
                ..m.clone()
            }),
        }
    }
    Ok(plan)
}

pub fn loan_schedule_for(input: LoanScheduleInput) -> Result<LoanSchedule, CoreError> {
    compute_schedule(&input)
}
