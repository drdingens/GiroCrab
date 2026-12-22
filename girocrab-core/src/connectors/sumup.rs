//! SumUp (GroupBanking): card payments, refunds, fees and payouts of a SumUp
//! merchant account via the official SumUp API (<https://developer.sumup.com/api>).
//! Authentication is an API key (`sup_sk_…`) sent as `Authorization: Bearer`.
//! SumUp knows no reading-only key: this connector only ever sends GET requests.
//!
//!  GET /v0.1/me                  -> `merchant_profile.merchant_code`, `.default_currency`
//!  GET /v2.1/merchants/{code}/transactions/history?limit=100&order=ascending&oldest_time=…
//!                                -> `items[]`: `transaction_code`, `amount` (major units),
//!                                   `currency`, `timestamp`, `status`, `type`
//!                                   (PAYMENT, REFUND, CHARGE_BACK), `product_summary`;
//!                                   `links[]` with `rel` "next" and a query string `href`
//!  GET /v1.0/merchants/{code}/payouts?start_date=…&end_date=…&limit=…
//!                                -> `[]`: `id`, `type` (PAYOUT, REFUND_DEDUCTION, …),
//!                                   `amount` (net, major units), `fee`, `date`, `status`,
//!                                   `reference`, `transaction_code`
//!
//! A payment is booked with the amount the customer paid; its fee, as SumUp
//! states it in the payout records of that payment, is a second booking
//! (`…:fee`). The payout records of one bank transfer (same `reference`) are
//! one booking "Auszahlung". A refund is booked from the history; the
//! deduction records only say from which later payout SumUp takes it back.
//! SumUp lists every payout attempt, failed ones included: only successful
//! records count, each once.
//!
//! SumUp has no balance endpoint. The balance is what was paid in the last
//! [`BALANCE_DAYS`] days and not yet paid out, less the fees already known.
//! Only `https://api.sumup.com` receives the key. A 429 is waited out and retried.

use std::collections::{BTreeMap, HashMap, HashSet};

use async_trait::async_trait;
use serde_json::Value;

use super::{
    BankConnector, CancelFlag, ChallengeResponse, ConnectContext, FetchResult, Phase,
    RemoteAccount, RemoteTransaction,
};
use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::models::AccountKind;
use crate::secret::SecretString;

const BASE: &str = "https://api.sumup.com";
/// External ref of an account: this prefix and the ISO currency code.
pub(crate) const ACCOUNT_PREFIX: &str = "sumup:";
const COUNTERPARTY: &str = "SumUp";
const PAGE_SIZE: &str = "100";
/// Upper bound against an endless list: 100 000 transactions.
const MAX_PAGES: usize = 1000;
/// Payout records are asked for in slices of this many days.
const PAYOUT_SLICE_DAYS: i64 = 90;
/// SumUp accepts at most this limit; a slice that fills it may be cut.
const PAYOUT_LIMIT: usize = 9999;
/// Days the balance looks back; SumUp pays out within a few days.
const BALANCE_DAYS: i64 = 60;
const RATE_LIMIT_TRIES: u32 = 4;
const RATE_LIMIT_WAIT_CAP: u64 = 10;

fn incomplete() -> CoreError {
    CoreError::protocol(tr(
        "SumUp: Unvollständige Daten in der Antwort. Es wurden keine Daten übernommen.",
    ))
}

fn text(v: &Value) -> &str {
    v.as_str().map(str::trim).unwrap_or("")
}

fn retry_wait(retry_after: Option<&str>, tries: u32) -> u64 {
    retry_after
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1u64 << tries.min(3))
        .clamp(1, RATE_LIMIT_WAIT_CAP)
}

/// Amount in major units (SumUp sends numbers like `10.1`) as cents.
fn cents(v: &Value) -> Option<i64> {
    let x = v.as_f64()?;
    if !x.is_finite() || x.abs() > 1e13 {
        return None;
    }
    Some((x * 100.0).round() as i64)
}

/// Local day of a SumUp timestamp (ISO 8601).
fn local_day(ts: &str) -> Option<String> {
    let t: jiff::Timestamp = ts.trim().parse().ok()?;
    Some(crate::dates::iso(crate::dates::local_date(t)))
}

fn parse_day(s: &str) -> Option<jiff::civil::Date> {
    s.trim().get(..10)?.parse().ok()
}

/// One entry of the transaction history, as far as it moves money.
struct Tx {
    code: String,
    kind: String,
    day: String,
    amount_cents: i64,
    currency: String,
    summary: String,
}

/// The history entries that moved money: successful payments (also when
/// refunded later, the refund has its own entry), refunds and chargebacks.
/// Failed, cancelled and pending attempts and cash records are left out.
fn money_moved(item: &Value) -> CoreResult<Option<Tx>> {
    // cash the merchant only records in SumUp never reaches the SumUp balance
    if text(&item["payment_type"]).eq_ignore_ascii_case("CASH") {
        return Ok(None);
    }
    let kind = text(&item["type"]);
    let status = text(&item["status"]);
    let counts = match kind {
        "PAYMENT" => matches!(status, "SUCCESSFUL" | "REFUNDED"),
        "REFUND" | "CHARGE_BACK" => !matches!(status, "FAILED" | "CANCELLED" | "PENDING" | ""),
        _ => false,
    };
    if !counts {
        return Ok(None);
    }
    let code = text(&item["transaction_code"]);
    let currency = text(&item["currency"]).to_ascii_uppercase();
    if code.is_empty() || currency.is_empty() {
        return Err(incomplete());
    }
    let amount = cents(&item["amount"]).ok_or_else(incomplete)?.abs();
    let day = local_day(text(&item["timestamp"])).ok_or_else(incomplete)?;
    Ok(Some(Tx {
        code: code.into(),
        kind: kind.into(),
        day,
        amount_cents: if kind == "PAYMENT" { amount } else { -amount },
        currency,
        summary: text(&item["product_summary"]).into(),
    }))
}

fn label(kind: &str) -> String {
    match kind {
        "PAYMENT" => tr("Kartenzahlung").into(),
        "REFUND" => tr("Erstattung").into(),
        "CHARGE_BACK" => tr("Rückbuchung").into(),
        other => other.to_lowercase().replace('_', " "),
    }
}

fn tx_booking(t: &Tx) -> RemoteTransaction {
    let booking_text = label(&t.kind);
    let purpose = if t.summary.is_empty() {
        booking_text.clone()
    } else if t.kind == "PAYMENT" {
        t.summary.clone()
    } else {
        trf("{0}: {1}", &[&booking_text, &t.summary])
    };
    RemoteTransaction {
        account_ref: format!("{ACCOUNT_PREFIX}{}", t.currency),
        external_id: format!("sumup:{}", t.code),
        booking_date: t.day.clone(),
        value_date: t.day.clone(),
        amount_cents: t.amount_cents,
        currency: t.currency.clone(),
        counterparty: COUNTERPARTY.into(),
        purpose,
        booking_text,
        ..Default::default()
    }
}

/// One successful payout record.
struct Record {
    kind: String,
    day: String,
    amount_cents: i64,
    fee_cents: i64,
    currency: String,
    reference: String,
    code: String,
}

/// The successful payout records, each once: SumUp repeats a failed payout
/// under a new reference and lists every attempt.
fn records(raw: &[Value]) -> CoreResult<Vec<Record>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in raw {
        if text(&r["status"]) != "SUCCESSFUL" {
            continue;
        }
        let id = match &r["id"] {
            Value::Number(n) => n.to_string(),
            v => text(v).to_string(),
        };
        let reference = text(&r["reference"]).to_string();
        // a successful payout without id cannot be told from a repeated one
        if id.is_empty() {
            return Err(incomplete());
        }
        if !seen.insert((id, reference.clone())) {
            continue;
        }
        let day = parse_day(text(&r["date"])).ok_or_else(incomplete)?;
        let currency = text(&r["currency"]).to_ascii_uppercase();
        if currency.is_empty() {
            return Err(incomplete());
        }
        out.push(Record {
            kind: text(&r["type"]).to_string(),
            day: crate::dates::iso(day),
            amount_cents: cents(&r["amount"]).ok_or_else(incomplete)?.abs(),
            fee_cents: cents(&r["fee"]).ok_or_else(incomplete)?.abs(),
            currency,
            reference,
            code: text(&r["transaction_code"]).to_string(),
        });
    }
    Ok(out)
}

/// Fee bookings (one per payment, all its records summed, on the first day a
/// fee was taken) and payout bookings (one per bank transfer). Kinds of
/// deduction this connector does not know are returned for a warning.
fn record_bookings(
    recs: &[Record],
    summaries: &HashMap<String, String>,
) -> (Vec<RemoteTransaction>, Vec<String>) {
    let mut fees: BTreeMap<(String, String), (String, i64)> = BTreeMap::new();
    let mut payouts: BTreeMap<(String, String), (String, i64)> = BTreeMap::new();
    let mut unknown: Vec<String> = Vec::new();
    for r in recs {
        if r.fee_cents != 0 && r.code.is_empty() {
            let k = "FEE_WITHOUT_TRANSACTION".to_string();
            if !unknown.contains(&k) {
                unknown.push(k);
            }
        }
        if r.fee_cents != 0 && !r.code.is_empty() {
            let e = fees
                .entry((r.code.clone(), r.currency.clone()))
                .or_insert_with(|| (r.day.clone(), 0));
            e.0 = e.0.clone().min(r.day.clone());
            e.1 += r.fee_cents;
        }
        match r.kind.as_str() {
            "PAYOUT" => {
                let key = if r.reference.is_empty() {
                    format!("{}:{}", r.day, r.code)
                } else {
                    r.reference.clone()
                };
                let e = payouts
                    .entry((key, r.currency.clone()))
                    .or_insert_with(|| (r.day.clone(), 0));
                e.0 = e.0.clone().min(r.day.clone());
                e.1 += r.amount_cents;
            }
            // the refund or chargeback itself is booked from the history
            "REFUND_DEDUCTION" | "CHARGE_BACK_DEDUCTION" => {}
            other => {
                if !unknown.iter().any(|u| u == other) {
                    unknown.push(other.to_string());
                }
            }
        }
    }
    let fee_text: String = tr("SumUp-Gebühr").into();
    let payout_text: String = tr("Auszahlung").into();
    let mut out = Vec::new();
    for ((code, currency), (day, fee)) in fees {
        let purpose = match summaries.get(&code).filter(|s| !s.is_empty()) {
            Some(s) => trf("{0}: {1}", &[&fee_text, s]),
            None => fee_text.clone(),
        };
        out.push(RemoteTransaction {
            account_ref: format!("{ACCOUNT_PREFIX}{currency}"),
            external_id: format!("sumup:{code}:fee"),
            booking_date: day.clone(),
            value_date: day,
            amount_cents: -fee,
            currency,
            counterparty: COUNTERPARTY.into(),
            purpose,
            booking_text: fee_text.clone(),
            ..Default::default()
        });
    }
    for ((key, currency), (day, amount)) in payouts {
        if amount == 0 {
            continue;
        }
        out.push(RemoteTransaction {
            account_ref: format!("{ACCOUNT_PREFIX}{currency}"),
            external_id: format!("sumup:payout:{key}"),
            booking_date: day.clone(),
            value_date: day,
            amount_cents: -amount,
            currency,
            counterparty: COUNTERPARTY.into(),
            purpose: payout_text.clone(),
            booking_text: payout_text.clone(),
            ..Default::default()
        });
    }
    (out, unknown)
}

/// The payments and refunds of the history. An entry on two pages (the list moved while paging)
/// counts once; a pending attempt does not count and must not hide the payment it becomes.
fn counted(history: &[Value]) -> CoreResult<Vec<Tx>> {
    let mut txs = Vec::new();
    let mut ids = HashSet::new();
    for item in history {
        let Some(t) = money_moved(item)? else {
            continue;
        };
        let id = text(&item["id"]);
        let key = if id.is_empty() { t.code.as_str() } else { id };
        if ids.insert(format!("{}:{key}", t.kind)) {
            txs.push(t);
        }
    }
    Ok(txs)
}

/// Balance per currency: payments of the window less the fees and payouts of
/// those payments, less what refunds and chargebacks took. A refund SumUp takes
/// back from later payouts shows twice, as the refund in the history and as
/// deduction records of the payments it was taken from; it counts once, as the
/// larger of the two sums, so a refund from before the window whose deduction
/// falls into it is counted too.
fn balances(txs: &[Tx], recs: &[Record], from: &str) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    let mut refunded: BTreeMap<String, i64> = BTreeMap::new();
    let mut deducted: BTreeMap<String, i64> = BTreeMap::new();
    let mut paid: HashSet<&str> = HashSet::new();
    for t in txs.iter().filter(|t| t.day.as_str() >= from) {
        if t.kind == "PAYMENT" {
            *out.entry(t.currency.clone()).or_default() += t.amount_cents;
            paid.insert(t.code.as_str());
        } else {
            *refunded.entry(t.currency.clone()).or_default() -= t.amount_cents;
        }
    }
    for r in recs.iter().filter(|r| paid.contains(r.code.as_str())) {
        let e = out.entry(r.currency.clone()).or_default();
        *e -= r.fee_cents;
        match r.kind.as_str() {
            "PAYOUT" => *e -= r.amount_cents,
            "REFUND_DEDUCTION" | "CHARGE_BACK_DEDUCTION" => {
                *deducted.entry(r.currency.clone()).or_default() += r.amount_cents;
            }
            _ => {}
        }
    }
    for (currency, r) in &refunded {
        let d = deducted.get(currency).copied().unwrap_or(0);
        *out.entry(currency.clone()).or_default() -= (*r).max(d);
    }
    for (currency, d) in &deducted {
        if !refunded.contains_key(currency) {
            *out.entry(currency.clone()).or_default() -= d;
        }
    }
    out
}

// ------------------------------------------------------------------ connector

#[derive(Default)]
pub struct SumUpConnector {
    client: Option<reqwest::Client>,
    key: SecretString,
    merchant: String,
    currency: String,
}

impl SumUpConnector {
    pub fn new() -> Self {
        Self::default()
    }

    /// One GET of `path?query`; nothing is sent once the user cancelled the sync.
    async fn get(&self, cancelled: &CancelFlag, path: &str, query: &str) -> CoreResult<Value> {
        let client = self.client.as_ref().ok_or(CoreError::SessionClosed)?;
        let url = if query.is_empty() {
            format!("{BASE}{path}")
        } else {
            format!("{BASE}{path}?{query}")
        };
        let mut tries = 0;
        let resp = loop {
            if cancelled.is_set() {
                return Err(CoreError::SessionClosed);
            }
            let resp = client
                .get(&url)
                .bearer_auth(self.key.expose())
                .header("Accept", "application/json")
                .send()
                .await?;
            tries += 1;
            if resp.status().as_u16() != 429 || tries >= RATE_LIMIT_TRIES {
                break resp;
            }
            let wait = retry_wait(
                resp.headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|h| h.to_str().ok()),
                tries,
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        };
        let status = resp.status().as_u16();
        let v = super::read_json_or_null(resp).await;
        match status {
            200..=299 if v.is_object() || v.is_array() => Ok(v),
            401 => Err(CoreError::Authentication {
                message: tr("SumUp: Der API-Schlüssel ist ungültig oder wurde widerrufen. Bitte unter me.sumup.com › Einstellungen › Für Entwickler › API-Schlüssel prüfen.").into(),
            }),
            403 => Err(CoreError::Authentication {
                message: tr("SumUp: Der Schlüssel darf diese Daten nicht lesen.").into(),
            }),
            429 | 500..=599 => Err(CoreError::Network {
                message: trf(
                    "SumUp: Die API antwortet nicht (HTTP {0}). Bitte später erneut versuchen.",
                    &[&status],
                ),
            }),
            _ => Err(CoreError::protocol(trf(
                "SumUp: Unerwartete Antwort der API (HTTP {0}).",
                &[&status],
            ))),
        }
    }

    fn list_incomplete() -> CoreError {
        CoreError::protocol(tr(
            "SumUp: Die Liste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten.",
        ))
    }

    /// Every history entry created on or after `from` (YYYY-MM-DD), oldest first.
    async fn history(&self, cancelled: &CancelFlag, from: &str) -> CoreResult<Vec<Value>> {
        let path = format!("/v2.1/merchants/{}/transactions/history", self.merchant);
        // a day earlier: the local midnight of `from` lies before its UTC midnight
        let start = parse_day(from)
            .and_then(|d| d.yesterday().ok())
            .map_or_else(|| from.to_string(), crate::dates::iso);
        let mut query = format!("limit={PAGE_SIZE}&order=ascending&oldest_time={start}T00:00:00Z");
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for _ in 0..MAX_PAGES {
            let v = self.get(cancelled, &path, &query).await?;
            out.extend(
                v["items"]
                    .as_array()
                    .ok_or_else(incomplete)?
                    .iter()
                    .cloned(),
            );
            let next = v["links"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|l| text(&l["rel"]) == "next")
                .map(|l| text(&l["href"]).to_string());
            match next {
                None => return Ok(out),
                // a query string for the same path; anything else is not followed
                Some(h)
                    if !h.is_empty()
                        && !h.contains("://")
                        && !h.contains('#')
                        && !h.starts_with('/')
                        && seen.insert(h.clone()) =>
                {
                    query = h.trim_start_matches('?').to_string();
                }
                Some(_) => return Err(incomplete()),
            }
        }
        Err(Self::list_incomplete())
    }

    /// Every payout record dated from `from` to today, slice by slice.
    async fn payouts(
        &self,
        cancelled: &CancelFlag,
        from: jiff::civil::Date,
    ) -> CoreResult<Vec<Value>> {
        let path = format!("/v1.0/merchants/{}/payouts", self.merchant);
        let today = crate::dates::today();
        let mut start = from;
        let mut out = Vec::new();
        let mut slice = PAYOUT_SLICE_DAYS;
        while start <= today {
            let end = start
                .checked_add(jiff::Span::new().days(slice - 1))
                .unwrap_or(today)
                .min(today);
            let q = format!(
                "start_date={}&end_date={}&limit={PAYOUT_LIMIT}&order=asc",
                crate::dates::iso(start),
                crate::dates::iso(end)
            );
            let v = self.get(cancelled, &path, &q).await?;
            let page = v.as_array().ok_or_else(incomplete)?;
            if page.len() >= PAYOUT_LIMIT {
                // a full answer may be cut: the same start with half the days
                if slice > 1 {
                    slice = (slice / 2).max(1);
                    continue;
                }
                return Err(Self::list_incomplete());
            }
            out.extend(page.iter().cloned());
            start = match end.tomorrow() {
                Ok(d) => d,
                Err(_) => break,
            };
        }
        Ok(out)
    }
}

#[async_trait]
impl BankConnector for SumUpConnector {
    async fn begin(&mut self, ctx: &ConnectContext) -> CoreResult<Phase> {
        let key = ctx.secret.expose().trim();
        if key.is_empty() {
            return Err(CoreError::Authentication {
                message: tr("SumUp: API-Schlüssel erforderlich.").into(),
            });
        }
        if !key.starts_with("sup_sk_") {
            return Err(CoreError::Authentication {
                message: tr("SumUp: Bitte den geheimen API-Schlüssel verwenden (beginnt mit „sup_sk_“). Ein öffentlicher Schlüssel („sup_pk_“) kann keine Umsätze lesen.").into(),
            });
        }
        self.key = SecretString::new(key.to_string());
        self.client = Some(
            super::client_builder(std::time::Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        );
        let me = self.get(&ctx.cancelled, "/v0.1/me", "").await?;
        let profile = &me["merchant_profile"];
        let merchant = text(&profile["merchant_code"]);
        // the code goes into the path: only letters and digits
        if merchant.is_empty() || !merchant.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(incomplete());
        }
        self.merchant = merchant.to_string();
        self.currency = text(&profile["default_currency"]).to_ascii_uppercase();
        Ok(Phase::Ready)
    }

    async fn respond(&mut self, _ctx: &ConnectContext, _r: ChallengeResponse) -> CoreResult<Phase> {
        Ok(Phase::Ready)
    }

    async fn fetch(&mut self, ctx: &ConnectContext) -> CoreResult<FetchResult> {
        if self.merchant.is_empty() {
            return Err(CoreError::SessionClosed);
        }
        let cancelled = &ctx.cancelled;
        let today = crate::dates::today();
        let balance_from = today
            .checked_sub(jiff::Span::new().days(BALANCE_DAYS))
            .unwrap_or(today);
        let wanted = parse_day(&ctx.since);
        // the balance needs its window even when the sync asks for less
        let from = wanted.map_or(balance_from, |d| d.min(balance_from));
        let from_iso = crate::dates::iso(from);

        let txs = counted(&self.history(cancelled, &from_iso).await?)?;
        let recs = records(&self.payouts(cancelled, from).await?)?;
        let summaries: HashMap<String, String> = txs
            .iter()
            .map(|t| (t.code.clone(), t.summary.clone()))
            .collect();

        let mut by_currency = balances(&txs, &recs, &crate::dates::iso(balance_from));
        if !self.currency.is_empty() {
            by_currency.entry(self.currency.clone()).or_default();
        }
        let (rec_bookings, unknown) = record_bookings(&recs, &summaries);

        let mut out = FetchResult::default();
        let wanted_iso = wanted.map(crate::dates::iso).unwrap_or_default();
        for b in txs.iter().map(tx_booking).chain(rec_bookings) {
            if !wanted_iso.is_empty() && b.booking_date < wanted_iso {
                continue;
            }
            by_currency.entry(b.currency.clone()).or_default();
            out.transactions.push(b);
        }
        for kind in unknown {
            out.warnings.push(trf(
                "SumUp: Abzüge der Art „{0}“ sind nicht übernommen. Der Kontostand kann deshalb abweichen.",
                &[&kind],
            ));
        }
        for (currency, balance_cents) in by_currency {
            let account_ref = format!("{ACCOUNT_PREFIX}{currency}");
            out.accounts.push(RemoteAccount {
                external_ref: account_ref.clone(),
                name: if currency == self.currency
                    || (self.currency.is_empty() && currency == "EUR")
                {
                    "SumUp".into()
                } else {
                    format!("SumUp ({currency})")
                },
                owner: String::new(),
                iban: String::new(),
                account_number: String::new(),
                currency,
                kind: AccountKind::PaymentService,
                balance_cents,
                balance_date: super::today(),
            });
            out.balances_reported.push(account_ref);
        }
        Ok(out)
    }

    async fn finish(&mut self, _ctx: &ConnectContext) {
        self.client = None;
        self.key = SecretString::default();
        self.merchant.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(code: &str, kind: &str, status: &str, amount: f64, ts: &str) -> Value {
        json!({"transaction_code": code, "type": kind, "status": status, "amount": amount,
               "currency": "EUR", "timestamp": ts, "product_summary": format!("Order number {code}")})
    }

    fn rec(
        id: i64,
        kind: &str,
        status: &str,
        amount: f64,
        fee: f64,
        date: &str,
        reference: &str,
        code: &str,
    ) -> Value {
        json!({"id": id, "type": kind, "status": status, "amount": amount, "fee": fee,
               "date": date, "currency": "EUR", "reference": reference, "transaction_code": code})
    }

    #[test]
    fn only_money_that_moved_is_booked() {
        let ok = money_moved(&item(
            "A",
            "PAYMENT",
            "SUCCESSFUL",
            10.1,
            "2026-11-25T10:00:00.000Z",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(ok.amount_cents, 1010);
        assert!(
            money_moved(&item("B", "PAYMENT", "FAILED", 5.0, "2026-11-25T10:00:00Z"))
                .unwrap()
                .is_none()
        );
        assert!(
            money_moved(&item(
                "C",
                "PAYMENT",
                "PENDING",
                5.0,
                "2026-11-25T10:00:00Z"
            ))
            .unwrap()
            .is_none()
        );
        let refund = money_moved(&item(
            "D",
            "REFUND",
            "REFUNDED",
            5.0,
            "2026-11-25T10:00:00Z",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(refund.amount_cents, -500);
        assert_eq!(tx_booking(&refund).purpose, "Erstattung: Order number D");
        assert_eq!(tx_booking(&ok).purpose, "Order number A");
        assert_eq!(tx_booking(&ok).external_id, "sumup:A");
        let mut broken = item("E", "PAYMENT", "SUCCESSFUL", 5.0, "2026-11-25T10:00:00Z");
        broken["amount"] = json!("5.00");
        assert!(money_moved(&broken).is_err());
    }

    /// The case seen at SumUp: a refund of 528.17 taken back from the payouts
    /// of two payments; afterwards nothing is left on the account.
    #[test]
    fn a_refund_taken_from_later_payouts_leaves_a_balance_of_zero() {
        let txs: Vec<Tx> = [
            item(
                "P1",
                "PAYMENT",
                "SUCCESSFUL",
                385.01,
                "2026-11-25T09:00:00Z",
            ),
            item(
                "P2",
                "PAYMENT",
                "SUCCESSFUL",
                246.74,
                "2026-11-25T11:00:00Z",
            ),
            item("R1", "REFUND", "REFUNDED", 528.17, "2026-11-25T15:00:00Z"),
        ]
        .iter()
        .filter_map(|i| money_moved(i).unwrap())
        .collect();
        let raw = vec![
            rec(
                1,
                "REFUND_DEDUCTION",
                "SUCCESSFUL",
                377.69,
                7.32,
                "2026-11-26",
                "X1",
                "P1",
            ),
            rec(
                2,
                "REFUND_DEDUCTION",
                "SUCCESSFUL",
                150.48,
                0.0,
                "2026-11-26",
                "X1",
                "P2",
            ),
            rec(
                3,
                "PAYOUT",
                "SUCCESSFUL",
                91.57,
                4.69,
                "2026-11-26",
                "X1",
                "P2",
            ),
            // a failed attempt, repeated with a new reference: counted once
            rec(3, "PAYOUT", "FAILED", 91.57, 4.69, "2026-11-26", "X0", "P2"),
        ];
        let recs = records(&raw).unwrap();
        assert_eq!(recs.len(), 3);
        let b = balances(&txs, &recs, "2026-11-01");
        assert_eq!(b["EUR"], 0);
        let (bookings, unknown) = record_bookings(&recs, &HashMap::new());
        assert!(unknown.is_empty());
        let sum: i64 = txs.iter().map(|t| t.amount_cents).sum::<i64>()
            + bookings.iter().map(|b| b.amount_cents).sum::<i64>();
        assert_eq!(sum, 0);
        let payout: Vec<_> = bookings
            .iter()
            .filter(|b| b.external_id.starts_with("sumup:payout:"))
            .collect();
        assert_eq!(payout.len(), 1);
        assert_eq!(payout[0].amount_cents, -9157);
        let fees: Vec<_> = bookings
            .iter()
            .filter(|b| b.external_id.ends_with(":fee"))
            .collect();
        assert_eq!(fees.len(), 2);
        assert!(
            fees.iter()
                .any(|f| f.external_id == "sumup:P1:fee" && f.amount_cents == -732)
        );
    }

    /// Codex review 21.12.2026: the refund lies before the window, its deduction
    /// from two payments of the window inside it: still nothing left.
    #[test]
    fn a_refund_before_the_window_deducted_inside_it_leaves_zero() {
        let txs: Vec<Tx> = [
            item(
                "P1",
                "PAYMENT",
                "SUCCESSFUL",
                385.01,
                "2026-11-25T09:00:00Z",
            ),
            item(
                "P2",
                "PAYMENT",
                "SUCCESSFUL",
                246.74,
                "2026-11-25T11:00:00Z",
            ),
            item("R1", "REFUND", "REFUNDED", 528.17, "2026-10-01T15:00:00Z"),
        ]
        .iter()
        .filter_map(|i| money_moved(i).unwrap())
        .collect();
        let raw = vec![
            rec(
                1,
                "REFUND_DEDUCTION",
                "SUCCESSFUL",
                377.69,
                7.32,
                "2026-11-26",
                "X1",
                "P1",
            ),
            rec(
                2,
                "REFUND_DEDUCTION",
                "SUCCESSFUL",
                150.48,
                0.0,
                "2026-11-26",
                "X1",
                "P2",
            ),
            rec(
                3,
                "PAYOUT",
                "SUCCESSFUL",
                91.57,
                4.69,
                "2026-11-26",
                "X1",
                "P2",
            ),
        ];
        let recs = records(&raw).unwrap();
        assert_eq!(balances(&txs, &recs, "2026-11-01")["EUR"], 0);
        // a refund in the window not yet taken back stays in the balance
        let open: Vec<Tx> = [
            item("P3", "PAYMENT", "SUCCESSFUL", 50.0, "2026-11-25T09:00:00Z"),
            item("R3", "REFUND", "REFUNDED", 20.0, "2026-11-27T09:00:00Z"),
        ]
        .iter()
        .filter_map(|i| money_moved(i).unwrap())
        .collect();
        assert_eq!(balances(&open, &[], "2026-11-01")["EUR"], 3000);
    }

    #[test]
    fn cash_is_no_money_on_the_sumup_account() {
        let mut cash = item("C1", "PAYMENT", "SUCCESSFUL", 50.0, "2026-11-25T10:00:00Z");
        cash["payment_type"] = json!("CASH");
        assert!(money_moved(&cash).unwrap().is_none());
        let mut card = cash.clone();
        card["payment_type"] = json!("POS");
        assert!(money_moved(&card).unwrap().is_some());
    }

    #[test]
    fn a_successful_payout_without_id_is_an_incomplete_answer() {
        let mut r = rec(
            1,
            "PAYOUT",
            "SUCCESSFUL",
            10.0,
            0.3,
            "2026-11-26",
            "X1",
            "P1",
        );
        r["id"] = json!("");
        assert!(records(&[r]).is_err());
    }

    #[test]
    fn one_transfer_is_one_payout_and_an_open_payment_stays_in_the_balance() {
        let txs: Vec<Tx> = [
            item("A", "PAYMENT", "SUCCESSFUL", 50.0, "2026-12-01T10:00:00Z"),
            item("B", "PAYMENT", "SUCCESSFUL", 30.0, "2026-12-01T12:00:00Z"),
            item("C", "PAYMENT", "SUCCESSFUL", 20.0, "2026-12-02T12:00:00Z"),
        ]
        .iter()
        .filter_map(|i| money_moved(i).unwrap())
        .collect();
        let raw = vec![
            rec(
                1,
                "PAYOUT",
                "SUCCESSFUL",
                49.05,
                0.95,
                "2026-12-02",
                "R1",
                "A",
            ),
            rec(
                2,
                "PAYOUT",
                "SUCCESSFUL",
                29.43,
                0.57,
                "2026-12-02",
                "R1",
                "B",
            ),
            // paid out, but its payment lies before the balance window
            rec(
                3,
                "PAYOUT",
                "SUCCESSFUL",
                10.0,
                0.2,
                "2026-12-01",
                "R0",
                "OLD",
            ),
        ];
        let recs = records(&raw).unwrap();
        assert_eq!(balances(&txs, &recs, "2026-11-01")["EUR"], 2000);
        let (bookings, _) = record_bookings(&recs, &HashMap::new());
        let r1 = bookings
            .iter()
            .find(|b| b.external_id == "sumup:payout:R1")
            .unwrap();
        assert_eq!(r1.amount_cents, -7848);
        assert_eq!(r1.booking_date, "2026-12-02");
    }

    #[test]
    fn unknown_deductions_are_reported() {
        let recs = records(&[rec(
            9,
            "BALANCE_DEDUCTION",
            "SUCCESSFUL",
            3.0,
            0.0,
            "2026-12-02",
            "R9",
            "",
        )])
        .unwrap();
        let (bookings, unknown) = record_bookings(&recs, &HashMap::new());
        assert!(bookings.is_empty());
        assert_eq!(unknown, vec!["BALANCE_DEDUCTION".to_string()]);
    }

    #[test]
    fn an_entry_on_two_pages_counts_once_also_when_it_was_pending_before() {
        let entry = |id: &str, status: &str| {
            json!({"id": id, "transaction_code": format!("C{id}"), "type": "PAYMENT", "status": status,
                "currency": "EUR", "amount": 10.0, "timestamp": "2026-12-02T10:00:00.000Z"})
        };
        let list = [
            entry("1", "PENDING"),
            entry("2", "SUCCESSFUL"),
            entry("2", "SUCCESSFUL"),
            entry("1", "SUCCESSFUL"),
        ];
        let got: Vec<String> = counted(&list)
            .unwrap()
            .into_iter()
            .map(|t| t.code)
            .collect();
        assert_eq!(got, ["C2", "C1"]);
    }

    #[test]
    fn amounts_and_days() {
        assert_eq!(cents(&json!(10.1)), Some(1010));
        assert_eq!(cents(&json!(0.29)), Some(29));
        assert_eq!(cents(&json!("1")), None);
        assert_eq!(
            parse_day("2026-12-02").map(crate::dates::iso),
            Some("2026-12-02".into())
        );
        assert!(local_day("2026-12-02T10:00:00.000Z").is_some());
        assert!(local_day("gestern").is_none());
    }
}
