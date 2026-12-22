//! Vault side of syncs and transfers: storing fetch results, starting
//! sessions, statement automation and pending transfers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::error::{CoreError, CoreResult};
use crate::i18n::{tr, trf};
use crate::iban::{normalize_iban, validate_iban};
use crate::importers::portal_import::{CARD_BOOKING_TEXT, CARD_SEPARATOR};
use crate::models::{AccountKind, BatchTransferRequest, ConnectorKind, SepaTransferRequest};
use crate::secret::{SecretJson, SecretString};
use crate::vault::{PENDING_SQL, Vault};

use super::*;

pub(super) fn is_content_id(id: &str, prefix: char) -> bool {
    let mut c = id.chars();
    id.len() == 17 && c.next() == Some(prefix) && c.all(|c| c.is_ascii_hexdigit())
}

/// A depot position's purchase price as stored before a fetch (#1812).
struct KeptPurchase {
    isin: String,
    wkn: String,
    currency: String,
    purchase_price_cents: i64,
    native_purchase_price_cents: Option<i64>,
}

/// Purchase prices currently stored for a depot, including positions without
/// one (0): they make a position ambiguous in `kept_purchase_for`.
fn kept_purchase_prices(
    conn: &rusqlite::Connection,
    account_id: i64,
) -> CoreResult<Vec<KeptPurchase>> {
    let mut q = conn.prepare(
        "SELECT isin, wkn, currency, purchase_price_cents, native_purchase_price_cents
         FROM holdings WHERE account_id = ?1",
    )?;
    let rows = q.query_map([account_id], |r| {
        Ok(KeptPurchase {
            isin: r.get(0)?,
            wkn: r.get(1)?,
            currency: r.get(2)?,
            purchase_price_cents: r.get(3)?,
            native_purchase_price_cents: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The stored purchase price for `h`: every stored row of the same position
/// (ISIN, or WKN when one side lacks the ISIN) must agree on it, otherwise
/// none is returned. Never a row without a purchase price.
fn kept_purchase_for<'a>(
    old: &'a [KeptPurchase],
    h: &crate::models::Holding,
) -> Option<&'a KeptPurchase> {
    let mut hits = old.iter().filter(|o| {
        (!h.isin.is_empty() && o.isin == h.isin)
            || ((h.isin.is_empty() || o.isin.is_empty()) && !h.wkn.is_empty() && o.wkn == h.wkn)
    });
    let first = hits.next()?;
    let agree = hits.all(|o| {
        o.purchase_price_cents == first.purchase_price_cents
            && o.native_purchase_price_cents == first.native_purchase_price_cents
            && o.currency == first.currency
    });
    (agree && first.purchase_price_cents != 0).then_some(first)
}

/// A position without a purchase price takes the stored one, when it is unambiguous and its
/// currency does not contradict.
fn keep_purchase_price(old: &[KeptPurchase], h: &mut crate::models::Holding) {
    if h.purchase_price_cents == 0
        && h.profit_loss_purchase_cents.is_none()
        && let Some(o) = kept_purchase_for(old, h)
        && (o.currency.is_empty() || h.currency.is_empty() || o.currency == h.currency)
    {
        h.purchase_price_cents = o.purchase_price_cents;
        if h.native_purchase_price_cents.is_none() && o.currency == h.currency {
            h.native_purchase_price_cents = o.native_purchase_price_cents;
        }
    }
}

/// The stored positions of `to` take the purchase prices `from` has for them (#2997).
pub(super) fn take_purchase_prices(
    conn: &rusqlite::Connection,
    from: i64,
    to: i64,
) -> CoreResult<()> {
    let old = kept_purchase_prices(conn, from)?;
    let mut q = conn.prepare(
        "SELECT id, isin, wkn, currency, purchase_price_cents, profit_loss_purchase_cents,
                native_purchase_price_cents
           FROM holdings WHERE account_id = ?1",
    )?;
    let rows = q
        .query_map([to], |r| {
            let h = crate::models::Holding {
                isin: r.get(1)?,
                wkn: r.get(2)?,
                currency: r.get(3)?,
                purchase_price_cents: r.get(4)?,
                profit_loss_purchase_cents: r.get(5)?,
                native_purchase_price_cents: r.get(6)?,
                ..Default::default()
            };
            Ok((r.get::<_, i64>(0)?, h))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, mut h) in rows {
        keep_purchase_price(&old, &mut h);
        conn.execute(
            "UPDATE holdings SET purchase_price_cents = ?2, native_purchase_price_cents = ?3
              WHERE id = ?1",
            params![id, h.purchase_price_cents, h.native_purchase_price_cents],
        )?;
    }
    Ok(())
}

/// One-time migration of ids from older versions: a booking stored under a
/// legacy content id (`h…`, `DefaultHasher` / list position) with exactly the
/// same content gets the new id instead of being imported a second time.
/// Older versions stored the `Cdtr`/`Dbtr` name, so a booking whose ultimate
/// party replaced it matches by `original_counterparty` (#1721). The IBAN alone
/// is no identity: another booking at the same payment provider can share it
/// and every other compared field.
/// This lists those rows for one fetched booking, best first, with their
/// current id; [`plan_switched_rows`] pairs them one-to-one together with the
/// rows of the other source, so nothing is renamed here.
fn legacy_candidates(
    tx: &rusqlite::Connection,
    account_id: i64,
    t: &RemoteTransaction,
) -> CoreResult<Vec<(i64, String)>> {
    if !is_content_id(&t.external_id, CONTENT_ID_PREFIX) {
        return Ok(Vec::new());
    }
    let pattern = format!("h{}", "[0-9a-f]".repeat(16));
    let mut stmt = tx.prepare_cached(
        "SELECT id, external_id FROM transactions
          WHERE account_id = ?1 AND external_id GLOB ?2
            AND booking_date = ?3 AND value_date = ?4 AND amount_cents = ?5
            AND purpose = ?7
            AND (counterparty = ?6
                 OR (?8 != '' AND counterparty = ?8))
          ORDER BY (?8 != '' AND counterparty = ?8) DESC,
                   (counterparty = ?6) DESC, id",
    )?;
    let rows = stmt
        .query_map(
            params![
                account_id,
                pattern,
                t.booking_date,
                t.value_date,
                t.amount_cents,
                t.counterparty,
                t.purpose,
                t.original_counterparty
            ],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    Ok(rows)
}

/// `source_url != ''` repeats the condition of the partial index
/// `booking_documents_source`, so the row is found through that index and not
/// by scanning the table (`documents::DOCUMENT_EXISTS_SQL`).
pub(crate) const LINK_RECEIPT_BOOKING_SQL: &str = "UPDATE booking_documents SET booking_id = ?1
                      WHERE source_url = ?2 AND source_url != '' AND booking_id IS NULL
                        AND NOT EXISTS (SELECT 1 FROM settings
                              WHERE key = 'doc.unlinked.' || booking_documents.id)
                        AND EXISTS (SELECT 1 FROM transactions WHERE id = ?1 AND deleted_ms IS NULL)
                        AND account_id IN (SELECT id FROM accounts WHERE connection_id = ?3
                              AND deleted_ms IS NULL AND archived_unix IS NULL)";

/// Same index term as `LINK_RECEIPT_BOOKING_SQL`.
pub(crate) const ASSIGN_DOCUMENT_ACCOUNT_SQL: &str = "UPDATE booking_documents SET account_id = ?1
                              WHERE source_url = ?2 AND source_url != '' AND account_id IS NULL AND booking_id IS NULL
                              RETURNING id";

/// Id prefix of camt entries with a bank reference (`fints/camt.rs`).
const CAMT_ID_PREFIX: &str = "camt:";

/// A FinTS account can deliver the same booking via MT940 (content id `c…`)
/// and later via camt (`camt:<ref>`) (#1715). A stored MT940 row with the same
/// content takes the camt id instead of being imported a second time. This
/// lists those rows for one fetched camt booking, best first, with their
/// current id. Rows whose id the same account delivers in this fetch are
/// skipped (`fetched` holds `(account id, external id)`; content ids do not
/// include the account), so two real, identical bookings stay two rows.
/// Another currency is no match (an empty fetched one does not decide).
/// Deleted rows are no candidates: the repair step (#2114) leaves the MT940
/// row of a merged pair deleted, its booking lives on under its camt id, and a
/// new identical camt booking must not take that row (it would stay hidden).
/// The MT940 id keeps its deleted row, so an MT940 fetch still skips it.
/// `deleted_since` (the repair of that step, #2404) lists rows deleted at or
/// after that time too.
/// A stored row with another end-to-end id than the fetched booking is another
/// booking (#2404): a camt document gives content ids to bookings whose bank
/// reference it already used, and MT940 rows carry no end-to-end id.
/// An MT940 row the user deleted comes back anyway, as the new camt row (#2502),
/// and the other deleted MT940 rows (pending, pre-booked or no-movement entries
/// an older version stored) have no matching camt booking, so excluding them
/// suppresses nothing that a fetch would bring back.
/// The other way round is no switch: a stored `camt:<AcctSvcrRef>` is the
/// only copy of the bank reference (the camt export writes it from there), so a
/// fetched MT940 booking must not rename that row. A camt row matching a fetched
/// MT940 booking (camt first, MT940 as fallback later, #2549) is listed all the
/// same when `mt940_fetch` says the account's bookings came via MT940
/// (`FetchResult::mt940_accounts`; a camt entry without a bank reference, or
/// with one reused (`reused_refs`), also gets a content id and is never paired
/// so): `store_fetch` then leaves the booking out and the row as it is.
/// `store_fetch` pairs the lists one-to-one ([`assign_one_to_one`]) and checks
/// that no row holds the new id yet.
fn switched_source_candidates(
    tx: &rusqlite::Connection,
    account_id: i64,
    t: &RemoteTransaction,
    fetched: &HashSet<(i64, &str)>,
    mt940_fetch: bool,
    deleted_since: Option<i64>,
) -> CoreResult<Vec<(i64, String)>> {
    // The stored row comes from the other source: MT940 when the fetched booking is camt.
    let stored_is_mt940 = t.external_id.starts_with(CAMT_ID_PREFIX);
    let other = if stored_is_mt940 {
        format!("{CONTENT_ID_PREFIX}{}", "[0-9a-f]".repeat(16))
    } else if mt940_fetch && is_content_id(&t.external_id, CONTENT_ID_PREFIX) {
        format!("{CAMT_ID_PREFIX}*")
    } else {
        return Ok(Vec::new());
    };
    // Purpose and name differ in form between the two formats, so they are
    // compared normalised here instead of in SQL (`switch_purpose`, `same_party`).
    // `+external_id`: the GLOB's prefix (`c`) would otherwise range-scan the
    // `(account_id, external_id)` key, which also holds every `camt:` row. In
    // the ORDER BY too: sorting along that key reads every row of the account
    // (1.5 s instead of 18 ms for 200 camt bookings among 30k, #2404).
    // only a stored camt row names the purpose code (#2278)
    let code = if stored_is_mt940 {
        "''"
    } else {
        "purpose_code"
    };
    let mut candidates = tx.prepare_cached(&format!(
        "SELECT id, external_id, counterparty, purpose, counterparty_iban,
                COALESCE(text_ms, 0), end_to_end_id, {code} FROM transactions
          WHERE account_id = ?1 AND +external_id GLOB ?2
            AND (deleted_ms IS NULL OR deleted_ms >= ?7)
            AND booking_date = ?3 AND value_date = ?4 AND amount_cents = ?5
            AND (?6 = '' OR upper(currency) = upper(?6))
          ORDER BY +external_id"
    ))?;
    let rows = candidates.query_map(
        params![
            account_id,
            other,
            t.booking_date,
            t.value_date,
            t.amount_cents,
            t.currency,
            deleted_since.unwrap_or(i64::MAX)
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?.unwrap_or_default(),
            ))
        },
    )?;
    let purpose = switch_purpose(&t.purpose);
    let mut found = Vec::new();
    for row in rows {
        let (
            id,
            external_id,
            counterparty,
            stored_purpose,
            stored_iban,
            text_ms,
            end_to_end,
            stored_code,
        ) = row?;
        if fetched.contains(&(account_id, external_id.as_str()))
            || iban_conflict(&stored_iban, &t.counterparty_iban)
            || ref_conflict(&end_to_end, &t.end_to_end_id)
        {
            continue;
        }
        // A row whose text the user edited (`text_ms`, #2429, #2622) no longer
        // carries the bank's text: purpose and name do not decide, and the rank
        // does not depend on them. Day, amount and currency were matched in SQL.
        if text_ms > 0 {
            found.push(((true, true), id, external_id));
            continue;
        }
        // MT940 may put the code camt names as `Purp/Cd` in front of its purpose (#2278).
        let (mt940, camt, code) = if stored_is_mt940 {
            (
                stored_purpose.as_str(),
                purpose.clone(),
                t.purpose_code.as_str(),
            )
        } else {
            (
                t.purpose.as_str(),
                switch_purpose(&stored_purpose),
                stored_code.as_str(),
            )
        };
        if switch_purpose(mt940) != camt
            && switch_purpose(without_purpose_code(mt940, code)) != camt
        {
            continue;
        }
        if let Some(rank) = party_rank(
            &counterparty,
            &t.counterparty,
            &t.original_counterparty,
            &purpose,
            stored_is_mt940,
        ) {
            found.push((rank, id, external_id));
        }
    }
    // Stable: equal ranks keep the external id order of the query (the same
    // on every device, unlike row ids).
    found.sort_by_key(|(rank, _, _)| *rank);
    Ok(found
        .into_iter()
        .map(|(_, id, external_id)| (id, external_id))
        .collect())
}

/// Lowercase text without whitespace: camt joins parts with spaces, MT940
/// joins `?2x`/`?3x` parts without a separator (#1715).
fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Purpose as both FinTS formats carry it (#1715): camt writes the SEPA tags
/// (`EREF+… MREF+… SVWZ+text`), MT940 often only the `SVWZ` text. Compares the
/// text after `SVWZ+` up to the next SEPA tag, as the MT940 parser stores it
/// (`mt940::sepa_purpose`), else the whole purpose.
fn switch_purpose(purpose: &str) -> String {
    squash(&crate::connectors::fints::mt940::sepa_purpose(purpose))
}

/// MT940 purpose without the SEPA purpose code in front of it (#2278): Deutsche Bank
/// writes `OTHR text` into MT940 where camt has `text` and `Purp/Cd` `OTHR`. Only the
/// code the camt booking names is removed, so a purpose that merely starts with
/// capitals ("MIETE …") stays as it is.
fn without_purpose_code<'a>(purpose: &'a str, code: &str) -> &'a str {
    let text = purpose.trim_start();
    match text.strip_prefix(code) {
        Some(rest) if !code.is_empty() && rest.starts_with(char::is_whitespace) => rest,
        _ => purpose,
    }
}

/// Both sides name a counterparty IBAN and they differ (#1715): then the rows
/// are different payments even when everything else matches. A missing IBAN on
/// either side is no conflict.
fn iban_conflict(stored: &str, fetched: &str) -> bool {
    let (a, b) = (squash(stored), squash(fetched));
    !a.is_empty() && !b.is_empty() && a != b
}

/// Both sides name an end-to-end id and they differ (#2404): different payments.
fn ref_conflict(stored: &str, fetched: &str) -> bool {
    let (a, b) = (stored.trim(), fetched.trim());
    !a.is_empty() && !b.is_empty() && a != b
}

/// Same counterparty across camt and MT940 (#1715): equal without whitespace,
/// or the stored MT940 name, which MT940 cuts (`?32`+`?33`), is a prefix of at
/// least 20 characters of the fetched camt one. Never the other way round: a
/// shorter camt name is another party. An empty name never matches.
fn same_party(stored: &str, fetched: &str) -> bool {
    let (short, long) = (squash(stored), squash(fetched));
    !short.is_empty()
        && (short == long || (short.chars().count() >= 20 && long.starts_with(short.as_str())))
}

/// Rank of a stored row's counterparty for a fetched booking (#1715), lower is
/// better: by the original counterparty, by the name, and last, when the MT940
/// side carries no name at all (MT940 without name data), by the other fields
/// alone. `stored_is_mt940` says which side that is (the stored row when the
/// fetched booking is camt). A nameless camt entry never takes a named MT940
/// row by purpose alone. That last case needs a purpose (`switch_purpose`,
/// non-empty): date and amount alone are no identity. A named row always ranks
/// before it, and an empty name still never equals a name ([`same_party`]).
/// `None`: different parties.
fn party_rank(
    stored: &str,
    name: &str,
    original: &str,
    purpose: &str,
    stored_is_mt940: bool,
) -> Option<(bool, bool)> {
    // `same_party` takes the MT940 name first
    let same = |fetched: &str| {
        if stored_is_mt940 {
            same_party(stored, fetched)
        } else {
            same_party(fetched, stored)
        }
    };
    let by_original = same(original);
    let by_name = same(name);
    let nameless = if stored_is_mt940 {
        squash(stored).is_empty()
    } else {
        squash(name).is_empty() && squash(original).is_empty()
    };
    (by_original || by_name || (nameless && !purpose.is_empty()))
        .then_some((!by_original, !by_name))
}

/// Gives the stored row `(id, id when paired)` that was paired with a fetched
/// booking that booking's id. False when there is no row or it changed its id
/// since the pairing.
fn take_switched_row(
    tx: &rusqlite::Connection,
    row: Option<&(i64, String)>,
    external_id: &str,
) -> CoreResult<bool> {
    let Some((id, old)) = row else {
        return Ok(false);
    };
    let n = tx
        .prepare_cached(
            "UPDATE transactions SET external_id = ?1 WHERE id = ?2 AND external_id = ?3",
        )?
        .execute(params![external_id, *id, old.as_str()])?;
    Ok(n > 0)
}

/// Pairs fetched bookings `(fetch index, account id, booking)` with stored rows
/// one-to-one across the whole fetch before any of them changes its id. Rows
/// under a legacy content id (`h…`, listed first) and rows of the other source
/// (MT940 <-> camt, #1715) enter the same allocation, sorted so the fetch order
/// does not decide which booking gets which row: a booking whose only row is
/// an `h…` row gets it even when another booking could also take that row.
/// A repeated `(account, id)` is planned once: only its first entry could take
/// a row. Returns, per fetch index, the row and its id at planning time.
/// `mt940_accounts`: accounts whose bookings came via MT940, which may also
/// pair with a stored camt row (#2549).
fn plan_switched_rows<'a>(
    tx: &rusqlite::Connection,
    fetch: impl IntoIterator<Item = (usize, i64, &'a RemoteTransaction)>,
    fetched: &HashSet<(i64, &str)>,
    mt940_accounts: &HashSet<i64>,
) -> CoreResult<std::collections::HashMap<usize, (i64, String)>> {
    let mut known =
        tx.prepare_cached("SELECT 1 FROM transactions WHERE account_id = ?1 AND external_id = ?2")?;
    let mut open: Vec<((i64, &'a str), usize, Vec<i64>)> = Vec::new();
    let mut planned: HashSet<(i64, &'a str)> = HashSet::new();
    let mut old_ids = std::collections::HashMap::new();
    for (i, acc_id, t) in fetch {
        if known.exists(params![acc_id, t.external_id])? {
            continue;
        }
        let mut rows = legacy_candidates(tx, acc_id, t)?;
        let mt940_fetch = mt940_accounts.contains(&acc_id);
        rows.extend(switched_source_candidates(
            tx,
            acc_id,
            t,
            fetched,
            mt940_fetch,
            None,
        )?);
        if rows.is_empty() || !planned.insert((acc_id, t.external_id.as_str())) {
            continue;
        }
        let ids = rows.iter().map(|(id, _)| *id).collect();
        old_ids.extend(rows);
        open.push(((acc_id, t.external_id.as_str()), i, ids));
    }
    open.sort_by(|a, b| a.0.cmp(&b.0));
    let (order, lists): (Vec<usize>, Vec<Vec<i64>>) =
        open.into_iter().map(|(_, i, ids)| (i, ids)).unzip();
    Ok(order
        .into_iter()
        .zip(assign_one_to_one(&lists))
        .filter_map(|(i, row)| {
            let row = row?;
            Some((i, (row, old_ids.get(&row)?.clone())))
        })
        .collect())
}

#[cfg(test)]
mod switch_planning_tests {
    use super::*;

    fn content_id(n: u64) -> String {
        format!("{CONTENT_ID_PREFIX}{n:016x}")
    }

    fn db(rows: &[&str]) -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE transactions(id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL,
               external_id TEXT NOT NULL, booking_date TEXT, value_date TEXT,
               amount_cents INTEGER, counterparty TEXT, purpose TEXT, counterparty_iban TEXT,
               deleted_ms INTEGER, currency TEXT NOT NULL DEFAULT 'EUR',
               text_ms INTEGER NOT NULL DEFAULT 0,
               end_to_end_id TEXT NOT NULL DEFAULT '',
               UNIQUE(account_id, external_id))",
        )
        .unwrap();
        for id in rows {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, value_date,
                   amount_cents, counterparty, purpose)
                 VALUES (1, ?1, '2026-11-02', '2026-11-02', -1999, 'Stadtwerke Musterstadt',
                   'Abschlag November')",
                [*id],
            )
            .unwrap();
        }
        db
    }

    fn booking(id: &str) -> RemoteTransaction {
        RemoteTransaction {
            account_ref: "giro".into(),
            external_id: id.into(),
            booking_date: "2026-11-02".into(),
            value_date: "2026-11-02".into(),
            amount_cents: -1999,
            counterparty: "Stadtwerke Musterstadt".into(),
            purpose: "Abschlag November".into(),
            ..Default::default()
        }
    }

    fn plan(
        db: &rusqlite::Connection,
        fetch: &[RemoteTransaction],
    ) -> std::collections::HashMap<usize, (i64, String)> {
        let fetched: HashSet<(i64, &str)> =
            fetch.iter().map(|t| (1, t.external_id.as_str())).collect();
        plan_switched_rows(
            db,
            fetch.iter().enumerate().map(|(i, t)| (i, 1, t)),
            &fetched,
            &HashSet::new(),
        )
        .unwrap()
    }

    #[test]
    fn repeated_id_reserves_one_row() {
        let db = db(&[&content_id(8), &content_id(9)]);
        let plan = plan(&db, &[booking("camt:a"), booking("camt:a")]);
        assert_eq!(plan.len(), 1);
        assert!(plan.contains_key(&0));
    }

    #[test]
    fn legacy_row_and_switched_row_go_to_different_bookings() {
        for reversed in [false, true] {
            let db = db(&["h0000000000000001", &content_id(9)]);
            let (one, two) = (content_id(1), "camt:a".to_string());
            let mut fetch = vec![booking(&one), booking(&two)];
            if reversed {
                fetch.reverse();
            }
            let plan = plan(&db, &fetch);
            // Planning renames nothing; both rows are shared out one-to-one,
            // the legacy row first, independent of the fetch order.
            let old_of = |id: &str| {
                let i = fetch.iter().position(|t| t.external_id == id).unwrap();
                plan[&i].1.as_str()
            };
            assert_eq!(plan.len(), 2, "reversed: {reversed}");
            assert_eq!(old_of(&one), "h0000000000000001", "reversed: {reversed}");
            assert_eq!(old_of(&two), content_id(9), "reversed: {reversed}");
        }
    }

    #[test]
    fn purpose_matches_across_camt_and_mt940() {
        assert_eq!(
            switch_purpose(
                "EREF+E2E-1 MREF+M-7 CRED+DE98ZZZ09999999999 SVWZ+Abschlag November Kd 4711"
            ),
            switch_purpose("Abschlag NovemberKd 4711")
        );
        assert_eq!(
            switch_purpose("SVWZ+Miete Dezember ABWA+Hausverwaltung"),
            switch_purpose("Miete Dezember")
        );
        assert_ne!(
            switch_purpose("SVWZ+Abschlag Oktober"),
            switch_purpose("Abschlag November")
        );
    }

    #[test]
    fn party_matches_a_cut_mt940_name() {
        assert!(same_party(
            "Stadtwerke Musterstadt",
            "Stadtwerke  Musterstadt"
        ));
        assert!(same_party(
            "Stadtwerke Musterstadt Versorgungs GmbHund Co",
            "Stadtwerke Musterstadt Versorgungs GmbH und Co KG Nord"
        ));
        // Only MT940 cuts names: a shorter camt name is another party.
        assert!(!same_party(
            "Stadtwerke Musterstadt Versorgungs GmbH und Co KG Nord",
            "Stadtwerke Musterstadt Versorgungs GmbHund Co"
        ));
        assert!(!same_party("Stadtwerke", "Stadtwerke Nord"));
        assert!(!same_party("", ""));
    }
}

/// Single-booking form for the unit tests below: the best free candidate of
/// one booking, `fetched` being ids of the same account.
#[cfg(test)]
fn adopt_switched_source_id(
    tx: &rusqlite::Connection,
    account_id: i64,
    t: &RemoteTransaction,
    fetched: &HashSet<&str>,
) -> CoreResult<bool> {
    let fetched: HashSet<(i64, &str)> = fetched.iter().map(|id| (account_id, *id)).collect();
    let rows = switched_source_candidates(tx, account_id, t, &fetched, false, None)?;
    take_switched_row(tx, rows.first(), &t.external_id)
}

/// Pairs fetched bookings with stored rows one-to-one (#1715): `candidates[i]`
/// lists the rows booking `i` may take, best first. An augmenting path moves an
/// earlier booking to its next row when a later one has no other choice, so
/// every booking gets a row whenever the lists allow it; otherwise earlier
/// bookings keep their better row.
fn assign_one_to_one(candidates: &[Vec<i64>]) -> Vec<Option<i64>> {
    fn augment(
        i: usize,
        candidates: &[Vec<i64>],
        owner: &mut std::collections::HashMap<i64, usize>,
        seen: &mut HashSet<i64>,
    ) -> bool {
        // A free row first: moving another booking is only for the case that
        // no row is free, so equal candidate lists keep the best row in order.
        for &row in &candidates[i] {
            if !owner.contains_key(&row) && seen.insert(row) {
                owner.insert(row, i);
                return true;
            }
        }
        for &row in &candidates[i] {
            if !seen.insert(row) {
                continue;
            }
            let free = match owner.get(&row).copied() {
                None => true,
                Some(j) => augment(j, candidates, owner, seen),
            };
            if free {
                owner.insert(row, i);
                return true;
            }
        }
        false
    }
    let mut owner = std::collections::HashMap::new();
    for i in 0..candidates.len() {
        augment(i, candidates, &mut owner, &mut HashSet::new());
    }
    let mut assigned = vec![None; candidates.len()];
    for (row, i) in owner {
        assigned[i] = Some(row);
    }
    assigned
}

#[cfg(test)]
mod switch_pairing_tests {
    use super::assign_one_to_one;

    /// Stored rows A (1) and B (2) with equal content: R1 may take both (A
    /// first via its original counterparty), R2 only A. Both bookings get a
    /// row of their own, whichever comes first in the fetch.
    #[test]
    fn crossed_counterparties_pair_regardless_of_fetch_order() {
        assert_eq!(
            assign_one_to_one(&[vec![1, 2], vec![1]]),
            [Some(2), Some(1)]
        );
        assert_eq!(
            assign_one_to_one(&[vec![1], vec![1, 2]]),
            [Some(1), Some(2)]
        );
    }

    #[test]
    fn equal_lists_keep_the_best_row_for_the_first() {
        assert_eq!(
            assign_one_to_one(&[vec![1, 2], vec![1, 2]]),
            [Some(1), Some(2)]
        );
    }

    #[test]
    fn ranking_decides_when_rows_are_free() {
        assert_eq!(
            assign_one_to_one(&[vec![1, 2], vec![2, 1]]),
            [Some(1), Some(2)]
        );
    }

    #[test]
    fn a_row_is_taken_at_most_once() {
        assert_eq!(
            assign_one_to_one(&[vec![7], vec![7], vec![]]),
            [Some(7), None, None]
        );
    }
}

#[cfg(test)]
mod joint_planning_tests {
    use super::*;

    fn content_id(n: u64) -> String {
        format!("{CONTENT_ID_PREFIX}{n:016x}")
    }

    fn booking(external_id: String, name: &str, original: &str) -> RemoteTransaction {
        RemoteTransaction {
            external_id,
            amount_cents: -1250,
            counterparty: name.into(),
            original_counterparty: original.into(),
            purpose: "Rechnung 42".into(),
            ..Default::default()
        }
    }

    /// Account 1 with stored rows `(external id, counterparty)`, otherwise
    /// with the content of `t`.
    fn with_rows(t: &RemoteTransaction, rows: &[(&str, &str)]) -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE transactions(id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL,
               external_id TEXT NOT NULL, booking_date TEXT, value_date TEXT,
               amount_cents INTEGER, counterparty TEXT, purpose TEXT, counterparty_iban TEXT,
               deleted_ms INTEGER, currency TEXT NOT NULL DEFAULT 'EUR',
               text_ms INTEGER NOT NULL DEFAULT 0,
               end_to_end_id TEXT NOT NULL DEFAULT '',
               UNIQUE(account_id, external_id))",
        )
        .unwrap();
        for (id, name) in rows {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, value_date,
                   amount_cents, counterparty, purpose) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    t.booking_date,
                    t.value_date,
                    t.amount_cents,
                    name,
                    t.purpose
                ],
            )
            .unwrap();
        }
        db
    }

    /// Plans `fetch` in this order, applies the plan and returns the stored
    /// `(external id, counterparty)` rows.
    fn store(db: &rusqlite::Connection, fetch: &[&RemoteTransaction]) -> Vec<(String, String)> {
        let fetched: HashSet<(i64, &str)> =
            fetch.iter().map(|t| (1, t.external_id.as_str())).collect();
        let plan = plan_switched_rows(
            db,
            fetch.iter().enumerate().map(|(i, t)| (i, 1, *t)),
            &fetched,
            &HashSet::new(),
        )
        .unwrap();
        for (i, t) in fetch.iter().enumerate() {
            assert!(
                take_switched_row(db, plan.get(&i), &t.external_id).unwrap(),
                "{} got no row",
                t.external_id
            );
        }
        db.prepare("SELECT external_id, counterparty FROM transactions ORDER BY external_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(String, String)>>>()
            .unwrap()
    }

    /// MT940 `c1` (B, original A) and `c2` (A) both match the legacy row A.
    /// Planning is sorted by id, so `c1` gets it in either fetch order and
    /// `c2` stays a new booking.
    #[test]
    fn legacy_row_goes_to_the_same_booking_in_any_fetch_order() {
        let c1 = booking(content_id(1), "B", "A");
        let c2 = booking(content_id(2), "A", "");
        for fetch in [[&c1, &c2], [&c2, &c1]] {
            let db = with_rows(&c1, &[("h0000000000000001", "A")]);
            let fetched: HashSet<(i64, &str)> =
                fetch.iter().map(|t| (1, t.external_id.as_str())).collect();
            let plan = plan_switched_rows(
                &db,
                fetch.iter().enumerate().map(|(i, t)| (i, 1, *t)),
                &fetched,
                &HashSet::new(),
            )
            .unwrap();
            assert_eq!(plan.len(), 1);
            let (&i, _) = plan.iter().next().unwrap();
            assert_eq!(fetch[i].external_id, c1.external_id);
        }
    }

    #[test]
    fn ordinary_legacy_row_is_adopted() {
        let c = booking(content_id(1), "A", "");
        let db = with_rows(&c, &[("h0000000000000001", "A")]);
        assert_eq!(
            store(&db, &[&c]),
            [(c.external_id.clone(), "A".to_string())]
        );
    }

    /// MT940 delivered the booking without name data; camt later with name.
    #[test]
    fn nameless_mt940_row_is_taken_by_camt() {
        let camt = booking("camt:ref-1".into(), "Stadtwerke", "");
        let mt940 = content_id(1);
        let db = with_rows(&camt, &[(mt940.as_str(), "")]);
        assert_eq!(
            store(&db, &[&camt]),
            [("camt:ref-1".to_string(), String::new())]
        );
    }

    #[test]
    fn other_named_party_keeps_its_row() {
        let camt = booking("camt:ref-1".into(), "Stadtwerke", "");
        let mt940 = content_id(1);
        let db = with_rows(&camt, &[(mt940.as_str(), "Max Muster")]);
        let fetched = HashSet::from([(1, "camt:ref-1")]);
        assert!(
            plan_switched_rows(&db, [(0, 1, &camt)], &fetched, &HashSet::new())
                .unwrap()
                .is_empty()
        );
    }

    /// Stored `h…` (A) and `camt:old` (B) with equal content; c1 is B with the
    /// original counterparty A, c2 is A. Fetched MT940 bookings never take the
    /// camt row, in either fetch order: its id is the only stored copy of the
    /// bank reference.
    #[test]
    fn mt940_bookings_never_take_a_camt_row_in_any_fetch_order() {
        let c1 = booking(content_id(1), "B", "A");
        let c2 = booking(content_id(2), "A", "");
        let db = with_rows(&c1, &[("h0000000000000001", "A"), ("camt:old", "B")]);
        let fetched = HashSet::from([(1, c1.external_id.as_str()), (1, c2.external_id.as_str())]);
        for order in [[&c1, &c2], [&c2, &c1]] {
            let plan = plan_switched_rows(
                &db,
                order.iter().enumerate().map(|(i, t)| (i, 1, *t)),
                &fetched,
                &HashSet::new(),
            )
            .unwrap();
            assert!(plan.iter().all(|(_, (_, old))| old.as_str() != "camt:old"));
        }
    }

    /// camt → MT940: the stored `camt:<AcctSvcrRef>` row keeps its id (the
    /// bank reference the camt export writes), the MT940 booking gets no row.
    #[test]
    fn fetched_mt940_keeps_stored_camt_reference() {
        let mt940 = booking(content_id(1), "Max Muster", "");
        let db = with_rows(&mt940, &[("camt:ref-1", "Max Muster")]);
        let fetched = HashSet::from([(1, mt940.external_id.as_str())]);
        assert!(
            plan_switched_rows(&db, [(0, 1, &mt940)], &fetched, &HashSet::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn nameless_side_needs_a_purpose_and_ranks_last() {
        // Nameless stored MT940 row, named camt booking.
        assert_eq!(
            party_rank("", "Stadtwerke", "", "abschlag", true),
            Some((true, true))
        );
        // Nameless fetched MT940 booking, named stored camt row.
        assert_eq!(
            party_rank("Stadtwerke", "", "", "abschlag", false),
            Some((true, true))
        );
        assert_eq!(party_rank("", "Stadtwerke", "", "", true), None);
        assert_eq!(party_rank("Max", "Stadtwerke", "", "abschlag", true), None);
        assert_eq!(
            party_rank("Stadtwerke", "Stadtwerke", "", "abschlag", true),
            Some((true, false))
        );
        assert_eq!(
            party_rank("Stadtwerke", "Stadtwerke", "", "abschlag", false),
            Some((true, false))
        );
    }

    #[test]
    fn nameless_camt_side_never_takes_a_named_mt940_row_by_purpose() {
        // Fetched camt booking without any name vs. a named stored MT940 row.
        assert_eq!(party_rank("Stadtwerke", "", "", "abschlag", true), None);
        // Nameless stored camt row vs. a named fetched MT940 booking.
        assert_eq!(party_rank("", "Stadtwerke", "", "abschlag", false), None);
    }

    #[test]
    fn switch_purpose_stops_at_every_sepa_tag_like_mt940() {
        assert_eq!(
            switch_purpose("EREF+X1 SVWZ+Gehalt 10/2026 PURP+SALA"),
            switch_purpose("Gehalt 10/2026")
        );
        assert_eq!(switch_purpose("SVWZ+Miete ABWA+Hausverwaltung"), "miete");
        assert_eq!(switch_purpose("Miete  Oktober"), "mieteoktober");
    }

    #[test]
    fn differing_ibans_conflict_missing_ones_do_not() {
        assert!(iban_conflict(
            "DE02120300000000202051",
            "DE02500105170137075030"
        ));
        assert!(!iban_conflict(
            "DE02 1203 0000 0000 2020 51",
            "de02120300000000202051"
        ));
        assert!(!iban_conflict("", "DE02120300000000202051"));
        assert!(!iban_conflict("DE02120300000000202051", ""));
        assert!(!iban_conflict("", ""));
    }
}

#[cfg(test)]
mod source_switch_tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE transactions(id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL,
                external_id TEXT NOT NULL, booking_date TEXT, value_date TEXT,
                amount_cents INTEGER, counterparty TEXT, purpose TEXT, counterparty_iban TEXT,
                deleted_ms INTEGER, currency TEXT NOT NULL DEFAULT 'EUR',
                text_ms INTEGER NOT NULL DEFAULT 0,
                end_to_end_id TEXT NOT NULL DEFAULT '',
                UNIQUE(account_id, external_id))",
        )
        .unwrap();
        db
    }

    fn booking(external_id: &str) -> RemoteTransaction {
        RemoteTransaction {
            external_id: external_id.into(),
            booking_date: "2026-11-02".into(),
            value_date: "2026-11-02".into(),
            amount_cents: -1999,
            counterparty: "Muster GmbH".into(),
            purpose: "Abo Monat 11".into(),
            ..Default::default()
        }
    }

    fn store(db: &rusqlite::Connection, t: &RemoteTransaction) {
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, value_date,
                    amount_cents, counterparty, purpose) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                t.external_id,
                t.booking_date,
                t.value_date,
                t.amount_cents,
                t.counterparty,
                t.purpose
            ],
        )
        .unwrap();
    }

    fn ids(db: &rusqlite::Connection) -> Vec<String> {
        let mut q = db
            .prepare("SELECT external_id FROM transactions ORDER BY id")
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn cid(n: u64) -> String {
        format!("{CONTENT_ID_PREFIX}{n:016x}")
    }

    fn adopt(db: &rusqlite::Connection, t: &RemoteTransaction, fetch: &[&str]) -> bool {
        let fetched: HashSet<&str> = fetch.iter().copied().collect();
        adopt_switched_source_id(db, 1, t, &fetched).unwrap()
    }

    #[test]
    fn mt940_rows_take_camt_ids_one_each() {
        let db = db();
        store(&db, &booking(&cid(1)));
        store(&db, &booking(&cid(2)));
        let fetch = ["camt:R1", "camt:R2", "camt:R3"];
        assert!(adopt(&db, &booking("camt:R1"), &fetch));
        assert!(adopt(&db, &booking("camt:R2"), &fetch));
        // A third identical booking is new: no stored row is left for it.
        assert!(!adopt(&db, &booking("camt:R3"), &fetch));
        assert_eq!(ids(&db), ["camt:R1", "camt:R2"]);
    }

    #[test]
    fn camt_row_keeps_its_reference_when_mt940_is_fetched() {
        let db = db();
        store(&db, &booking("camt:R1"));
        let id = cid(1);
        assert!(!adopt(&db, &booking(&id), &[id.as_str()]));
        assert_eq!(ids(&db), ["camt:R1"]);
    }

    #[test]
    fn row_delivered_in_the_same_fetch_is_not_taken() {
        let db = db();
        store(&db, &booking(&cid(1)));
        assert!(!adopt(
            &db,
            &booking("camt:R1"),
            &["camt:R1", cid(1).as_str()]
        ));
        assert_eq!(ids(&db), [cid(1)]);
    }

    #[test]
    fn same_source_or_other_content_is_not_adopted() {
        let db = db();
        store(&db, &booking(&cid(1)));
        let id = cid(2);
        assert!(!adopt(&db, &booking(&id), &[id.as_str()]));
        let mut other = booking("camt:R9");
        other.amount_cents = -2000;
        assert!(!adopt(&db, &other, &["camt:R9"]));
        assert_eq!(ids(&db), [cid(1)]);
    }
}

/// Safety net for every connector: repairs UTF-8/Latin-1 mojibake in a
/// fetched booking's texts. Includes `original_counterparty`, since older
/// versions stored that name cleaned and legacy ids are adopted by it (#1721).
/// The id stays as it is: `external_id` is not recomputed here, and
/// `original_counterparty` is not part of the content key (booking and value
/// date, amount, counterparty, purpose).
fn clean_fetched_text(t: &mut RemoteTransaction) {
    t.counterparty = crate::text::clean_bank_text(&t.counterparty);
    t.original_counterparty = crate::text::clean_bank_text(&t.original_counterparty);
    t.purpose = crate::text::clean_bank_text(&t.purpose);
    t.booking_text = crate::text::clean_bank_text(&t.booking_text);
}

/// The ultimate party's name (#1721) for a known booking that still holds the
/// `Cdtr`/`Dbtr` name an older version stored; `None` for any other stored
/// name, so names from other sources stay untouched.
fn ultimate_rename<'a>(stored: &str, t: &'a RemoteTransaction) -> Option<&'a str> {
    let original = t.original_counterparty.trim();
    let fresh = t.counterparty.trim();
    (!original.is_empty() && !fresh.is_empty() && original != fresh && stored.trim() == original)
        .then_some(t.counterparty.as_str())
}

/// The new name for a booking that already has one: an ultimate party replacing the
/// `Cdtr`/`Dbtr` name (#1721) or a name the bank corrected (#2009). A name replaced
/// before does not come back: deliveries of one booking can disagree (another camt
/// view, an older period), and merchant, rules and category would move with the name
/// on every sync. The replaced names stay in the vault under the row's id and the
/// booking's bank id: SQLite reuses the row id of a deleted booking.
fn replacing_name<'a>(
    tx: &rusqlite::Connection,
    s: &Stored,
    t: &'a RemoteTransaction,
) -> CoreResult<Option<&'a str>> {
    let Some(name) = ultimate_rename(&s.counterparty, t).or_else(|| corrected_name(s, t)) else {
        return Ok(None);
    };
    let key = format!("tx.replaced_names.{}.{}", s.id, t.external_id);
    let replaced: String = tx
        .prepare_cached("SELECT value FROM settings WHERE key = ?1")?
        .query_row([&key], |r| r.get(0))
        .optional()?
        .unwrap_or_default();
    let fresh = squash(name);
    if replaced.lines().any(|old| old == fresh) {
        return Ok(None);
    }
    let replaced = format!("{replaced}\n{}", squash(&s.counterparty));
    Vault::set_setting_inner(tx, &key, &replaced)?;
    Ok(Some(name))
}

/// The name the bank gives a booking now when it corrects the one it gave before
/// (#2009: first the clearing house, later the merchant). Only for a booking
/// with a bank reference (`camt:`): it is the same booking whatever its name, while
/// a booking with a content id would be another row. The name is not empty here
/// (an empty one is filled by `named`), and one the user edited is kept by the caller.
/// A row an import created (`import_fp`) is no proof that its name is the bank's: the
/// import may carry a name the user chose there, so it keeps it.
/// A damaged name is no correction: the repair of damaged names (`heal`) would bring
/// the former one back, and the two would alternate.
fn corrected_name<'a>(s: &Stored, t: &'a RemoteTransaction) -> Option<&'a str> {
    let stored = &s.counterparty;
    (t.external_id.starts_with(CAMT_ID_PREFIX)
        && s.import_fp.is_empty()
        && crate::text::is_clean(&t.counterparty)
        && !squash(&t.counterparty).is_empty()
        && !squash(stored).is_empty()
        && squash(stored) != squash(&t.counterparty))
    .then_some(t.counterparty.as_str())
}

/// A MoneyMoney row that just took over a fetched booking (adoption or twin
/// merge) gets the ultimate party's name like a known row in
/// [`refresh_existing`] (#1721), but only while it still holds exactly the
/// ordinary name. Only the counterparty changes: category, note and the other
/// manual fields stay.
fn rename_taken_over(
    tx: &rusqlite::Connection,
    account_id: i64,
    t: &RemoteTransaction,
) -> CoreResult<()> {
    let Some(name) = ultimate_rename(&t.original_counterparty, t) else {
        return Ok(());
    };
    tx.prepare_cached(
        "UPDATE transactions SET counterparty = ?1
          WHERE account_id = ?2 AND external_id = ?3 AND deleted_ms IS NULL
            AND trim(counterparty) = ?4",
    )?
    .execute(params![
        name,
        account_id,
        t.external_id,
        t.original_counterparty.trim()
    ])?;
    Ok(())
}

/// Test helper for `legacy_adoption_tests`: gives the best row of
/// [`legacy_candidates`] the booking's id. Production code pairs and renames
/// in [`plan_switched_rows`] / [`take_switched_row`] instead.
#[cfg(test)]
fn adopt_legacy_content_id(
    tx: &rusqlite::Connection,
    account_id: i64,
    t: &RemoteTransaction,
) -> CoreResult<bool> {
    let Some((id, _)) = legacy_candidates(tx, account_id, t)?.into_iter().next() else {
        return Ok(false);
    };
    let n = tx.execute(
        "UPDATE transactions SET external_id = ?1 WHERE id = ?2",
        params![t.external_id, id],
    )?;
    Ok(n > 0)
}

#[cfg(test)]
mod legacy_adoption_tests;

mod switch_repair;
pub(crate) use switch_repair::{
    merge_coded_duplicates, merge_switched_duplicates, restore_separate_bookings,
};
mod reused_refs;

/// The row stored under a fetched booking's `(account_id, external_id)`,
/// soft-deleted ones included: the one read that decides whether the booking
/// is new, deleted or known. Holds the columns [`refresh_existing`] compares.
struct Stored {
    id: i64,
    deleted: bool,
    counterparty: String,
    purpose: String,
    purpose_code: String,
    gvc: String,
    end_to_end_id: String,
    mandate_id: String,
    creditor_id: String,
    item_refs: String,
    booking_text: String,
    text_ms: i64,
    import_fp: String,
}

impl Stored {
    fn read(
        tx: &rusqlite::Connection,
        account_id: i64,
        external_id: &str,
    ) -> CoreResult<Option<Self>> {
        Ok(tx
            .prepare_cached(
                "SELECT id, deleted_ms IS NOT NULL, counterparty, purpose, purpose_code, gvc,
                        end_to_end_id, mandate_id, creditor_id, item_refs, booking_text, text_ms, import_fp
                   FROM transactions WHERE account_id = ?1 AND external_id = ?2",
            )?
            .query_row(params![account_id, external_id], |r| {
                Ok(Self {
                    id: r.get(0)?,
                    deleted: r.get(1)?,
                    counterparty: r.get(2)?,
                    purpose: r.get(3)?,
                    purpose_code: r.get(4)?,
                    gvc: r.get(5)?,
                    end_to_end_id: r.get(6)?,
                    mandate_id: r.get(7)?,
                    creditor_id: r.get(8)?,
                    item_refs: r.get(9)?,
                    booking_text: r.get(10)?,
                    text_ms: r.get(11)?,
                    import_fp: r.get(12)?,
                })
            })
            .optional()?)
    }
}

/// A booking the bank delivers again: fills bank fields an older version did
/// not store yet (codes, SEPA references, product ids, an empty counterparty) and heals corrupted text
/// (U+FFFD / mojibake) with the freshly decoded one. Writes only when a column
/// changes, since most bookings of every fetch are already stored.
fn refresh_existing(
    tx: &rusqlite::Connection,
    s: &Stored,
    t: &RemoteTransaction,
    tr_transfer_reference: bool,
) -> CoreResult<()> {
    // A group is filled only while all of it is empty, so a row never mixes
    // codes or references of two deliveries.
    fn fill<'a, const N: usize>(stored: [&str; N], fresh: [&'a String; N]) -> [Option<&'a str>; N] {
        let take = stored.iter().all(|s| s.is_empty()) && fresh.iter().any(|f| !f.is_empty());
        fresh.map(|f| take.then_some(f.as_str()))
    }
    fn heal<'a>(stored: &str, fresh: &'a str) -> Option<&'a str> {
        let clean = crate::text::is_clean;
        (!clean(stored) && !fresh.is_empty() && clean(fresh)).then_some(fresh)
    }
    let [code, gvc] = fill([&s.purpose_code, &s.gvc], [&t.purpose_code, &t.gvc]);
    let [e2e, mandate, creditor] = fill(
        [&s.end_to_end_id, &s.mandate_id, &s.creditor_id],
        [&t.end_to_end_id, &t.mandate_id, &t.creditor_id],
    );
    let [items] = fill([&s.item_refs], [&t.item_refs]);
    // a counterparty the bank (or a newer version) names now fills an empty one,
    // e.g. the merchant of a comdirect card payment (#1135)
    let [named] = fill([&s.counterparty], [&t.counterparty]);
    // likewise a booking text, e.g. the booking key of a Hanseatic interest booking
    let [text] = fill([&s.booking_text], [&t.booking_text]);
    // Trade Republic used the same status in both fields before it read the
    // reference. Correct only that legacy value and respect manual text edits.
    let purpose = if tr_transfer_reference && s.text_ms != 0 {
        None
    } else if tr_transfer_reference
        && s.purpose == s.booking_text
        && super::trade_republic::is_transfer_status(&s.purpose)
    {
        Some(t.purpose.as_str())
    } else {
        heal(&s.purpose, &t.purpose)
    };
    // A name the user edited or cleared (`text_ms`, #2622) stays as it is:
    // neither the bank's name nor an ultimate party refills it, also not after
    // a source switch adopted the row or a reference match reused it.
    let counterparty_update = if s.text_ms != 0 {
        None
    } else {
        match heal(&s.counterparty, &t.counterparty).or(named) {
            Some(name) => Some(name),
            None => replacing_name(tx, s, t)?,
        }
    };
    let set = [
        counterparty_update,
        purpose,
        code,
        gvc,
        e2e,
        mandate,
        creditor,
        items,
        text,
    ];
    if set == [None; 9] {
        return Ok(());
    }
    let [
        counterparty,
        purpose,
        code,
        gvc,
        e2e,
        mandate,
        creditor,
        items,
        text,
    ] = set;
    tx.prepare_cached(
        "UPDATE transactions SET counterparty = COALESCE(?2, counterparty), purpose = COALESCE(?3, purpose),
                purpose_code = COALESCE(?4, purpose_code), gvc = COALESCE(?5, gvc),
                end_to_end_id = COALESCE(?6, end_to_end_id), mandate_id = COALESCE(?7, mandate_id),
                creditor_id = COALESCE(?8, creditor_id), item_refs = COALESCE(?9, item_refs),
                booking_text = COALESCE(?10, booking_text)
          WHERE id = ?1",
    )?
    .execute(params![
        s.id,
        counterparty,
        purpose,
        code,
        gvc,
        e2e,
        mandate,
        creditor,
        items,
        text
    ])?;
    Ok(())
}

/// Persists accounts, bookings and documents of one fetch (shared by bank
/// syncs and the keyless web-portal / statement import).
/// Bank dates as stored: real `YYYY-MM-DD` days, since period filters, sums and file names
/// read them as such. A booking date that is no day takes the value date, then today (as
/// connectors already do for an empty one); a value date that is no day is left empty.
fn store_dates(t: &mut RemoteTransaction) {
    let value = crate::dates::parse_iso(&t.value_date);
    let booking = crate::dates::parse_iso(&t.booking_date)
        .or(value)
        .unwrap_or_else(crate::dates::today);
    t.booking_date = crate::dates::iso(booking);
    t.value_date = value.map(crate::dates::iso).unwrap_or_default();
}

/// The days a fetched booking is looked for among imported rows: its booking date and,
/// only when that finds nothing, the payment day of a card payment (value date before
/// the booking date). An import may carry the payment day as its booking date (#2878).
/// Searching the booking date first leaves every match as it was; a later value date is
/// no hint for a twin.
fn match_days(t: &RemoteTransaction) -> impl Iterator<Item = &str> {
    std::iter::once(t.booking_date.as_str()).chain(
        Some(t.value_date.as_str()).filter(|v| !v.is_empty() && *v < t.booking_date.as_str()),
    )
}

use crate::importers::moneymoney_import::{
    TwinOutcome, adopt_import_or_original, merge_synced_twin_or_original,
};

pub(crate) fn store_fetch(
    vault: &Vault,
    kind: ConnectorKind,
    connection_id: i64,
    data: FetchResult,
) -> CoreResult<SyncSummary> {
    store_fetch_with_portal_context(vault, kind, connection_id, data, false)
}

/// A keyed portal card can also have the login's base reference. Only the
/// capture knows whether the portal actually supplied a key.
pub(crate) fn store_fetch_with_portal_context(
    vault: &Vault,
    kind: ConnectorKind,
    connection_id: i64,
    mut data: FetchResult,
    unkeyed_capture: bool,
) -> CoreResult<SyncSummary> {
    {
        let db = vault.db()?;
        // Document retrieval switched off: whatever a connector still delivers is not stored.
        let documents_enabled = documents_fetch_on(&db, connection_id)?;
        if !documents_enabled {
            data.documents.clear();
        }
        if let Some(rules) =
            super::document_matching::rules_for_connection(&db, connection_id, kind)?
        {
            super::document_matching::warm_open_pdf_cache(&db, connection_id, &rules)?;
        }
        let tx = db.unchecked_transaction()?;
        let active = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM bank_connections WHERE id = ?1 AND deleted_ms IS NULL)",
            [connection_id],
            |r| r.get::<_, bool>(0),
        )?;
        if !active {
            return Err(CoreError::NotFound {
                what: trf("Bankverbindung {0}", &[&connection_id]),
            });
        }
        if kind == ConnectorKind::Advanzia {
            super::advanzia::prepare_import(&tx, connection_id, &mut data)?;
        }
        if kind == ConnectorKind::EquatePlus {
            super::equateplus::prepare_import(&tx, connection_id, &mut data)?;
        }
        super::depot_split::follow_cash_half(&tx, connection_id, &mut data)?;
        let generic_bank_name = descriptor(kind).name;
        // No name from the bank: the connection's display name (the bank picked
        // when adding it, or renamed later) beats the generic "FinTS-Bank".
        let display_name: Option<String> = tx
            .query_row(
                "SELECT display_name FROM bank_connections WHERE id = ?1",
                [connection_id],
                |r| r.get(0),
            )
            .optional()?;
        let bank_name = data
            .bank_name
            .clone()
            .into_iter()
            .chain(display_name)
            .map(|b| b.trim().to_string())
            .find(|b| !b.is_empty())
            .unwrap_or_else(|| generic_bank_name.clone());
        super::account_selection::drop_accountless_entry(&tx, kind, connection_id, &data)?;
        let (blocked_refs, pending_refs) =
            super::account_selection::prepare(&tx, kind, connection_id, &data)?;
        let deferred = (!pending_refs.is_empty())
            .then(|| super::account_selection::deferred(&data, &pending_refs));
        let mut data = data;
        // safety net for every connector: repair UTF-8/Latin-1 mojibake
        for a in &mut data.accounts {
            a.name = crate::text::clean_bank_text(&a.name);
            a.owner = crate::text::clean_bank_text(&a.owner);
        }
        for t in &mut data.transactions {
            clean_fetched_text(t);
        }
        // A connector without a bank id must not collapse bookings into one
        // `(account, "")` row: give them a deterministic content id instead.
        let mut missing_ids: HashMap<String, ContentIds> = HashMap::new();
        for t in &mut data.transactions {
            if t.external_id.trim().is_empty() {
                t.external_id = missing_ids
                    .entry(t.account_ref.clone())
                    .or_default()
                    .next(t);
            }
            // After the content ids, so they stay what earlier syncs computed.
            store_dates(t);
        }
        for (old, new) in &data.renamed_refs {
            if old.is_empty() || new.is_empty() || old == new {
                continue;
            }
            // includes soft-deleted rows (the new ref must stay unique)
            tx.execute(
                "UPDATE accounts SET external_ref = ?3
                 WHERE connection_id = ?1 AND external_ref = ?2
                   AND NOT EXISTS (SELECT 1 FROM accounts WHERE connection_id = ?1 AND external_ref = ?3)",
                params![connection_id, old, new],
            )?;
        }
        // after the account renames: the lookup goes by the new ref (#2343)
        reused_refs::separate_reused_camt_refs(&tx, connection_id, &mut data.transactions)?;
        for (r, old_name, new_name) in &data.name_updates {
            if new_name.trim().is_empty() || old_name == new_name {
                continue;
            }
            tx.execute(
                "UPDATE accounts SET name = ?4 WHERE connection_id = ?1 AND external_ref = ?2 AND name = ?3",
                params![connection_id, r, old_name, new_name],
            )?;
        }
        let mut account_ids: HashMap<String, i64> = HashMap::new();
        let mut reported_card_zeros = HashSet::new();
        let visa = kind == ConnectorKind::AmazonVisa;
        let visa_date = (visa && !data.simulated).then(crate::dates::today_iso);
        let mut visa_derived = HashSet::new();
        // Archived accounts the bank still delivers: nothing is stored for
        // them (no balance, bookings, positions or documents).
        let mut archived_ids: HashMap<String, i64> = HashMap::new();
        // the deleted ones among them (their bookings are not "skipped")
        let mut deleted_refs: HashSet<String> = HashSet::new();
        let mut accounts_updated = 0u32;
        let had_accounts: i64 = tx.query_row(
            "SELECT count(*) FROM accounts WHERE connection_id = ?1 AND deleted_ms IS NULL",
            [connection_id],
            |r| r.get(0),
        )?;
        let mut new_accounts: Vec<String> = Vec::new();
        let fetched_cards: Vec<&str> = data
            .accounts
            .iter()
            .filter(|a| a.kind == AccountKind::CreditCard && !a.account_number.is_empty())
            .map(|a| a.account_number.as_str())
            .collect();
        // every fetched depot counts, also one without a number: with several,
        // the only imported depot is not handed to whichever comes first (#2112)
        let fetched_depots: Vec<&str> = data
            .accounts
            .iter()
            .filter(|a| a.kind == AccountKind::Brokerage)
            .map(|a| a.account_number.as_str())
            .collect();
        for acc in &data.accounts {
            let fetched_scalable: Vec<&str> = data
                .accounts
                .iter()
                .filter(|other| other.kind == acc.kind)
                .map(|other| other.external_ref.as_str())
                .collect();
            if blocked_refs.contains(&acc.external_ref) {
                continue;
            }
            let stored: Option<i64> = tx
                .query_row(
                    // includes soft-deleted rows
                    "SELECT id FROM accounts WHERE connection_id = ?1 AND external_ref = ?2",
                    params![connection_id, acc.external_ref],
                    |r| r.get(0),
                )
                .optional()?;
            // First sync after a MoneyMoney database import: take over the
            // unconnected imported account with the same IBAN (its bookings are
            // then adopted via the import fingerprint) instead of a second account.
            let mut ambiguous = false;
            let existing = match stored {
                Some(id) => Some(id),
                None => crate::importers::moneymoney_db::adopt_account_checked(
                    &tx,
                    connection_id,
                    &acc.external_ref,
                    &acc.iban,
                    &acc.account_number,
                    &acc.currency,
                    acc.kind,
                    if acc.external_ref.starts_with("sc:") {
                        &fetched_scalable
                    } else if acc.kind == AccountKind::Brokerage {
                        &fetched_depots
                    } else {
                        &fetched_cards
                    },
                    &mut ambiguous,
                )?,
            };
            // Sub-accounts known from an earlier import/sync without a connection
            // (e.g. comdirect Depot / Tagesgeld): link them to this connection.
            let existing = match existing {
                Some(id) => Some(id),
                None if ambiguous => None,
                None => adopt_unlinked(&tx, connection_id, &bank_name, acc, fetched_depots.len())?,
            };
            // A deleted duplicate of an imported account (created before the
            // import could be taken over) gives way to the imported account,
            // also when the connection was added again (which would revive it).
            let existing = match existing {
                Some(id)
                    if tx.query_row(
                        // includes soft-deleted rows
                        "SELECT deleted_ms IS NOT NULL FROM accounts WHERE id = ?1",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )? =>
                {
                    let replacement =
                        if acc.external_ref.starts_with("sc:") && acc.iban.trim().is_empty() {
                            let count = data
                                .accounts
                                .iter()
                                .filter(|other| other.kind == acc.kind)
                                .count();
                            crate::importers::moneymoney_db::adopt_deleted_scalable(
                                &tx,
                                connection_id,
                                id,
                                &acc.external_ref,
                                &acc.currency,
                                acc.kind,
                                count,
                            )?
                        } else {
                            adopt_past_deleted_twin(&tx, connection_id, id, acc)?
                        };
                    Some(replacement.unwrap_or(id))
                }
                other => other,
            };
            let mut retired_after = 0;
            let mut existing = existing;
            if let Some(id) = existing {
                if crate::sync_merge::fetch_keeps_account_deleted(&tx, connection_id, id)?
                    && !super::account_selection::reopen_requested(
                        &tx,
                        connection_id,
                        &acc.external_ref,
                    )?
                {
                    deleted_refs.insert(acc.external_ref.clone());
                    archived_ids.insert(acc.external_ref.clone(), id);
                    continue;
                }
                if crate::sync_merge::retire_deleted_account(&tx, id)? {
                    retired_after = tx.query_row(
                        "SELECT deleted_ms + 1 FROM accounts WHERE id = ?1",
                        [id],
                        |r| r.get(0),
                    )?;
                    existing = if unkeyed_capture
                        && stored == Some(id)
                        && acc.kind == AccountKind::CreditCard
                        && acc.iban.is_empty()
                        && acc.account_number.is_empty()
                        && data.accounts.len() == 1
                        && acc.external_ref
                            == crate::importers::portal_import::account_ref(kind, connection_id)
                    {
                        crate::importers::moneymoney_db::adopt_reimported_portal_card(
                            &tx,
                            connection_id,
                            id,
                            &acc.external_ref,
                            &acc.currency,
                            retired_after,
                        )?
                    } else {
                        None
                    };
                }
            }
            if let Some(id) = existing {
                let archived: bool = tx.query_row(
                    "SELECT archived_unix IS NOT NULL FROM accounts WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )?;
                if archived {
                    archived_ids.insert(acc.external_ref.clone(), id);
                    continue;
                }
            }
            let is_new = existing.is_none();
            // The account identity is resolved inside this transaction. Missing
            // Visa positions preserve a confirmed balance (including zero) and
            // its credit metadata, independently of other cards in this fetch.
            let mut preserve_visa = false;
            if visa && !data.balances_reported.contains(&acc.external_ref) {
                if let Some(id) = existing {
                    preserve_visa = crate::bank_balance::matches_stored(&tx, id)?;
                }
                if preserve_visa {
                    data.balances_unknown.push(acc.external_ref.clone());
                }
            }
            let adjust = if visa {
                !preserve_visa && !data.balances_reported.contains(&acc.external_ref)
            } else {
                data.adjust_balances
            };
            let id = match existing {
                Some(id) => {
                    if !adjust && !preserve_visa {
                        // Check the previous balance before this fetch changes its date,
                        // currency or origin. A placeholder must not revive an old zero (#3419).
                        let mut keep = data.balances_unknown.contains(&acc.external_ref);
                        if !keep
                            && acc.balance_cents == 0
                            && !data.balances_reported.contains(&acc.external_ref)
                            && kept_kind(&tx, id, acc.kind)? == AccountKind::CreditCard
                        {
                            // Two empty fetches can advance a plain placeholder's date.
                            // Preserve a derived balance for reconciliation below and
                            // never re-date a stored zero to match a stale observation.
                            let (preserve, reported): (bool, bool) = tx.query_row(
                                &format!(
                                    "SELECT a.balance_cents <> 0 OR a.card_balance_derived <> 0
                                         OR EXISTS (SELECT 1 FROM bank_balance_observations b
                                                    WHERE b.account_id = a.id AND b.balance_cents = 0),
                                            a.currency = ?2 AND {}
                                     FROM accounts a WHERE a.id = ?1",
                                    crate::bank_balance::REPORTED_CARD_ZERO
                                ),
                                params![id, acc.currency],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )?;
                            keep = preserve;
                            if reported {
                                reported_card_zeros.insert(id);
                            }
                        }
                        if keep {
                            tx.execute(
                                "UPDATE accounts SET currency = ?1 WHERE id = ?2",
                                params![acc.currency, id],
                            )?;
                        } else {
                            tx.execute(
                                "UPDATE accounts SET balance_cents = ?1, balance_date = ?2, currency = ?3,
                                        card_balance_derived = 0 WHERE id = ?4",
                                params![acc.balance_cents, acc.balance_date, acc.currency, id],
                            )?;
                        }
                    }
                    // Bank name / owner learned later (e.g. "C24" instead of the
                    // generic "Bank per PSD2"); never overwrite what is set, nor
                    // an owner the user cleared (owner_ms > 0, #2164).
                    if bank_name != generic_bank_name {
                        tx.execute(
                            "UPDATE accounts SET bank_name = ?1 WHERE id = ?2 AND bank_name IN (?3, '')",
                            params![bank_name, id, generic_bank_name],
                        )?;
                    }
                    if !acc.owner.is_empty() {
                        tx.execute(
                            "UPDATE accounts SET owner = ?1 WHERE id = ?2 AND IFNULL(owner, '') = '' AND owner_ms = 0",
                            params![acc.owner, id],
                        )?;
                    }
                    // Fill in an account number learned later (e.g. a BBAN of a
                    // PSD2 account without IBAN); never overwrite a known one.
                    if !acc.account_number.is_empty() {
                        tx.execute(
                            "UPDATE accounts SET account_number = ?1 WHERE id = ?2 AND IFNULL(account_number, '') = ''",
                            params![acc.account_number, id],
                        )?;
                    }
                    // Trade Republic cash side is a clearing account, not a Girokonto.
                    if kind == ConnectorKind::TradeRepublic
                        && acc.kind != AccountKind::Brokerage
                        && acc.name == "Verrechnungskonto"
                    {
                        tx.execute(
                            "UPDATE accounts SET name = ?1 WHERE id = ?2 AND name = 'Girokonto'",
                            params![acc.name, id],
                        )?;
                    }
                    // Brokerage: depots found later. Savings: PSD2 savings accounts
                    // first stored as checking (e.g. C24 PocketZINS, typed by product).
                    // Loan: a Schwäbisch Hall Bausparvertrag moving on to its loan phase
                    // (same contract id), which must not stay a savings account.
                    // BuildingSavings: Bausparverträge stored as savings before #1630.
                    // A stored Festgeld or Bausparvertrag stays one when the bank reports
                    // Savings (#1002, #1630): the user may have set it by hand.
                    if acc.kind == AccountKind::Brokerage
                        || acc.kind == AccountKind::Savings
                        || acc.kind == AccountKind::TimeDeposit
                        || acc.kind == AccountKind::BuildingSavings
                        || (acc.kind == AccountKind::Loan && kind == ConnectorKind::SchwaebischHall)
                    {
                        let (group, sym, order) = group_for(acc.kind);
                        let gid = Vault::ensure_group(&tx, group, sym, order)?;
                        let changed = tx.execute(
                            // a symbol the user picked (symbol_ms > 0) stays, and so
                            // does a kind the user picked (kind_ms > 0, #2164)
                            "UPDATE accounts SET kind = ?1, sf_symbol = CASE WHEN symbol_ms > 0 THEN sf_symbol ELSE ?2 END, group_id = ?3 WHERE id = ?4 AND kind <> ?1 AND kind_ms = 0 AND NOT (?1 = 'savings' AND kind IN ('time_deposit', 'building_savings'))",
                            params![acc.kind.as_str(), acc.kind.sf_symbol(), gid, id],
                        )?;
                        if changed > 0 {
                            // a history imported while it was another kind counts now (#578)
                            crate::depot_values::rebuild(&tx, id, None)?;
                        }
                    }
                    id
                }
                None => {
                    let (group, sym, order) = group_for(acc.kind);
                    let gid = Vault::ensure_group(&tx, group, sym, order)?;
                    // Order accounts (Amazon) are proof accounts: they start
                    // outside the overall money totals (#337); the user can
                    // switch each one back on. Stamp 0, so any explicit choice
                    // wins on sync. Only on creation — a re-fetch never resets
                    // a stored decision.
                    let include_in_total =
                        kind != ConnectorKind::AmazonOrders && acc.kind != AccountKind::Order;
                    tx.execute(
                        "INSERT INTO accounts(connection_id, group_id, external_ref, name, bank_name, owner, iban, account_number, currency, kind,
                                              balance_cents, balance_date, sf_symbol, sort_order, created_ms, include_in_total, total_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, (SELECT IFNULL(MAX(sort_order),0)+1 FROM accounts), ?14, ?15, 0)",
                        params![connection_id, gid, acc.external_ref, acc.name, bank_name, acc.owner, acc.iban, acc.account_number,
                                acc.currency, acc.kind.as_str(), acc.balance_cents, acc.balance_date, acc.kind.sf_symbol(),
                                crate::dates::now_ms().max(retired_after), include_in_total],
                    )?;
                    let id = tx.last_insert_rowid();
                    crate::user_groups::place_new_account(&tx, id)?;
                    id
                }
            };
            // An unconfirmed card zero can mean “no balance” (see kept_kind and
            // card_open_balance below). Depot totals of zero can likewise be placeholders.
            // Their position-based history already has its own sync path.
            if !data.simulated
                && !adjust
                && !data.balances_unknown.contains(&acc.external_ref)
                && (acc.balance_cents != 0
                    || data.balances_reported.contains(&acc.external_ref)
                    || (!matches!(
                        kept_kind(&tx, id, acc.kind)?,
                        AccountKind::CreditCard | AccountKind::Brokerage
                    ) && !is_amex_name(&acc.name)
                        && !is_amex_name(&bank_name)))
            {
                crate::bank_balance::record(&tx, id, crate::dates::now_ms())?;
            }
            let credit_limit = data
                .credit_limits
                .iter()
                .find(|(r, _)| *r == acc.external_ref)
                .map(|(_, cents)| *cents);
            if !preserve_visa && let Some(cents) = credit_limit {
                tx.execute(
                    "UPDATE accounts SET credit_limit_cents = ?1 WHERE id = ?2",
                    params![cents, id],
                )?;
            }
            // The bank's own figure goes with this fetch's balance: a fetch without it clears
            // the old one, which would no longer match the new balance (#2626).
            if !preserve_visa {
                let available_credit = data
                    .available_credits
                    .iter()
                    .find(|(r, _)| *r == acc.external_ref)
                    .map(|(_, cents)| *cents);
                tx.execute(
                    "UPDATE accounts SET available_credit_cents = ?1 WHERE id = ?2",
                    params![available_credit, id],
                )?;
                if kind == ConnectorKind::Advanzia && acc.kind == AccountKind::CreditCard {
                    // The saved limit can outlive a partial response. Certify the pair only
                    // when this fetch supplied both entries, and bind it to the account and date.
                    let observed = match (credit_limit, available_credit) {
                        (Some(limit), Some(available)) if limit > 0 && !data.simulated => {
                            format!(
                                "{}/{}/{limit}/{available}",
                                acc.external_ref, acc.balance_date
                            )
                        }
                        _ => String::new(),
                    };
                    Vault::set_setting_inner(
                        &tx,
                        &format!("advanzia.credit_observation.{id}"),
                        &observed,
                    )?;
                }
                if visa {
                    // Only this card's own complete issuer observation is evidence of freshness.
                    // Keep the date device-local alongside the credit values, not the login sync.
                    let observed = match (credit_limit, available_credit) {
                        (Some(limit), Some(_)) if limit > 0 => visa_date.as_deref().unwrap_or(""),
                        _ => "",
                    };
                    Vault::set_setting_inner(
                        &tx,
                        &Vault::visa_credit_observation_key(id),
                        observed,
                    )?;
                }
            }
            if visa && adjust {
                visa_derived.insert(id);
            }
            accounts_updated += 1;
            account_ids.insert(acc.external_ref.clone(), id);
            if is_new && had_accounts > 0 {
                new_accounts.push(acc.name.clone());
            }
            // Delivered again: access is back (e.g. included in a new consent).
            tx.execute(
                "UPDATE accounts SET access_revoked = 0 WHERE id = ?1 AND access_revoked != 0",
                [id],
            )?;
        }
        if visa {
            crate::importers::portal_import::prepare_amazon_visa_import(&tx, &account_ids, &data)?;
        }
        super::depot_split::share_out(&tx, connection_id, &data)?;
        let mut revoked_accounts: Vec<String> = Vec::new();
        let mut revoked_refs = data.revoked_refs.clone();
        // Archived accounts are the user's business: skipped above even when
        // the bank still delivers them, so they must not count as "missing".
        let delivered = |r: &str| {
            account_ids.contains_key(r) || archived_ids.contains_key(r) || blocked_refs.contains(r)
        };
        if data.accounts_complete && !data.accounts.is_empty() {
            let mut q = tx.prepare(
                "SELECT external_ref FROM accounts
                 WHERE connection_id = ?1 AND access_revoked = 0 AND archived_unix IS NULL AND deleted_ms IS NULL",
            )?;
            let stored: Vec<String> = q
                .query_map([connection_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            drop(q);
            revoked_refs.extend(stored.into_iter().filter(|r| !delivered(r)));
        }
        revoked_refs.sort();
        revoked_refs.dedup();
        for r in revoked_refs
            .iter()
            .filter(|r| !r.is_empty() && !delivered(r))
        {
            let name: Option<String> = tx
                .query_row(
                    "SELECT name FROM accounts WHERE connection_id = ?1 AND external_ref = ?2
                       AND access_revoked = 0 AND archived_unix IS NULL AND deleted_ms IS NULL",
                    params![connection_id, r],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(name) = name {
                tx.execute(
                    "UPDATE accounts SET access_revoked = 1 WHERE connection_id = ?1 AND external_ref = ?2",
                    params![connection_id, r],
                )?;
                revoked_accounts.push(name);
            }
        }
        // #212: a connector without balances accumulates the bookings; such an
        // account's balance can start from an opening balance.
        if !data.simulated {
            for acc in &data.accounts {
                if let Some(&id) = account_ids.get(&acc.external_ref) {
                    tx.execute(
                        "UPDATE accounts SET balance_derived = ?1 WHERE id = ?2",
                        params![
                            if visa {
                                visa_derived.contains(&id)
                            } else {
                                data.adjust_balances
                            },
                            id
                        ],
                    )?;
                }
            }
        }
        // Credit cards without a connector balance get their open amount, derived below once
        // this sync's bookings are stored and holds reconciled. Chosen here via the explicit
        // `card_balance_derived` flag: a card stored with 0 or with a previously derived balance,
        // never a balance the bank reported (even if its value happens to match the open sum).
        let mut open_cards: Vec<(i64, bool)> = Vec::new();
        if !visa && !data.adjust_balances {
            for acc in data.accounts.iter().filter(|a| {
                a.balance_cents == 0
                    && !data.balances_reported.contains(&a.external_ref)
                    && !data.balances_unknown.contains(&a.external_ref)
            }) {
                let Some(&id) = account_ids.get(&acc.external_ref) else {
                    continue;
                };
                if reported_card_zeros.contains(&id) {
                    continue;
                }
                let (stored, derived): (i64, bool) = tx.query_row(
                    "SELECT balance_cents, card_balance_derived FROM accounts WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if stored != 0 && !derived {
                    continue;
                }
                let is_card = kept_kind(&tx, id, acc.kind)? == AccountKind::CreditCard
                    || is_amex_name(&acc.name)
                    || is_amex_name(bank_name.as_str());
                if is_card {
                    open_cards.push((id, derived));
                }
            }
        }
        // Resolve each position to a stored account: external ref, else IBAN /
        // account number (depots often have no IBAN, numbers differ in leading
        // zeros), else the only depot of this fetch.
        let norm = |x: &str| {
            x.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .trim_start_matches('0')
                .to_uppercase()
        };
        let depots: Vec<&RemoteAccount> = data
            .accounts
            .iter()
            .filter(|a| !archived_ids.contains_key(&a.external_ref))
            .filter(|a| a.kind == AccountKind::Brokerage || a.name.to_lowercase().contains("depot"))
            .collect();
        let resolve = |r: &str| -> Option<i64> {
            if let Some(id) = account_ids.get(r) {
                return Some(*id);
            }
            let n = norm(r);
            if !n.is_empty() {
                for a in &data.accounts {
                    if [&a.external_ref, &a.iban, &a.account_number]
                        .iter()
                        .any(|f| !f.is_empty() && norm(f) == n)
                    {
                        return account_ids.get(&a.external_ref).copied();
                    }
                }
            }
            match depots.as_slice() {
                [only] => account_ids.get(&only.external_ref).copied(),
                _ => None,
            }
        };
        let mut by_account: HashMap<i64, Vec<&RemoteHolding>> = HashMap::new();
        // An explicitly empty inventory must remove stale positions too.
        for account_ref in &data.holdings_fetched {
            if let Some(id) = account_ids.get(account_ref) {
                by_account.entry(*id).or_default();
            }
        }
        let mut unresolved = 0usize;
        for h in &data.holdings {
            if let Some(id) = resolve(&h.account_ref) {
                by_account.entry(id).or_default().push(h);
            } else {
                unresolved += 1;
            }
        }
        crate::depot_debug::log(&format!(
            "store_fetch {kind:?}: incoming_holdings={} depot_accounts={} resolved_accounts={} unresolved={unresolved}",
            data.holdings.len(),
            depots.len(),
            by_account.len()
        ));
        // the inventory before this fetch: a position missing from the new one was sold (#578)
        let mut previous: HashMap<i64, Vec<String>> = HashMap::new();
        for acc_id in by_account.keys() {
            let held = crate::depot_values::positions::held_keys(&tx, *acc_id)?;
            previous.insert(*acc_id, held.into_iter().collect());
        }
        for (acc_id, list) in &by_account {
            // #1812: a fetch without a purchase price (FinTS MT535) keeps the one
            // already stored for the same position (e.g. from an import), but only
            // when it is unambiguous and its currency does not contradict the fetch.
            let old = kept_purchase_prices(&tx, *acc_id)?;
            tx.execute("DELETE FROM holdings WHERE account_id = ?1", [acc_id])?;
            for remote in list {
                let mut h = remote.holding.clone();
                keep_purchase_price(&old, &mut h);
                let h = &h;
                tx.execute(
                    "INSERT INTO holdings(account_id, isin, wkn, name, quantity, current_price_cents, purchase_price_cents, value_cents,
                            prev_day_price_cents, prev_day_value_cents, profit_loss_purchase_cents, profit_loss_purchase_rel,
                            profit_loss_prev_day_cents, profit_loss_prev_day_rel, custody_type,
                            currency, native_price_cents, native_purchase_price_cents, native_value_cents)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
                    params![acc_id, h.isin, h.wkn, h.name, h.quantity, h.current_price_cents, h.purchase_price_cents, h.value_cents,
                            h.prev_day_price_cents, h.prev_day_value_cents, h.profit_loss_purchase_cents, h.profit_loss_purchase_rel,
                            h.profit_loss_prev_day_cents, h.profit_loss_prev_day_rel, h.custody_type,
                            h.currency, h.native_price_cents, h.native_purchase_price_cents, h.native_value_cents],
                )?;
                tx.execute("INSERT INTO holding_classifications(holding_id,asset_class,instrument,direct_crypto) VALUES (?1,?2,?3,?4)",
                    params![tx.last_insert_rowid(),remote.classification.asset_class.map(|a|a.as_str()),remote.classification.instrument.map(|a|a.as_str()),remote.direct_crypto])?;
            }
        }
        let match_rules = super::document_matching::rules_for_connection(&tx, connection_id, kind)?;
        let mut new_booking_ids = HashSet::new();
        // every booking this fetch inserted or adopted from an import (settles planned
        // payments, #1881)
        let mut inserted_ids = HashSet::new();
        // FinTS holds this fetch stored for the first time (#3056)
        let mut new_holds: Vec<NewHold> = Vec::new();
        let mut changed_document_ids = HashSet::new();
        let mut imported = 0u32;
        let mut skipped_archived = 0u32;
        {
            let mut ins = tx.prepare(
                "INSERT INTO transactions(account_id, external_id, booking_date, value_date, amount_cents, currency,
                         counterparty, counterparty_iban, purpose, booking_text, purpose_code, gvc,
                         end_to_end_id, mandate_id, creditor_id, item_refs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )?;
            // (account, id) pairs this fetch delivers: a stored row under such an
            // id stays with its own booking. Per account, as content ids do not
            // include the account.
            let fetched: HashSet<(i64, &str)> = data
                .transactions
                .iter()
                .filter_map(|t| Some((*account_ids.get(&t.account_ref)?, t.external_id.as_str())))
                .collect();
            let mt940_accounts: HashSet<i64> = data
                .mt940_accounts
                .iter()
                .filter_map(|r| account_ids.get(r).copied())
                .collect();
            // Rows under legacy content ids and of the other source (MT940 <->
            // camt, #1715), paired one-to-one before any booking is applied.
            let switched = plan_switched_rows(
                &tx,
                data.transactions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| Some((i, *account_ids.get(&t.account_ref)?, t))),
                &fetched,
                &mt940_accounts,
            )?;
            let observed_ms = crate::dates::now_ms();
            for (i, t) in data.transactions.iter().enumerate() {
                let Some(acc_id) = account_ids.get(&t.account_ref) else {
                    if let Some(id) = archived_ids.get(&t.account_ref)
                        && !deleted_refs.contains(&t.account_ref)
                    {
                        let known = Stored::read(&tx, *id, &t.external_id)?.is_some();
                        skipped_archived += u32::from(!known);
                    }
                    continue;
                };
                // An MT940 booking whose camt row is stored (#2549): that row stays
                // as it is, the booking is not stored a second time.
                if switched
                    .get(&i)
                    .is_some_and(|(_, old)| old.starts_with(CAMT_ID_PREFIX))
                {
                    continue;
                }
                // Legacy and switched rows take the new id as planned (`plan_switched_rows`).
                let stored = match Stored::read(&tx, *acc_id, &t.external_id)? {
                    None if take_switched_row(&tx, switched.get(&i), &t.external_id)? => {
                        Stored::read(&tx, *acc_id, &t.external_id)?
                    }
                    stored => stored,
                };
                // A hold never takes over or merges with an imported row: it
                // is dropped once posted and would take the row with it.
                let is_advanzia_hold = super::advanzia::is_advanzia_hold(&t.external_id);
                let hold = t.external_id.starts_with("pending-") || is_advanzia_hold;
                let advanzia_hold = kind == ConnectorKind::Advanzia
                    && is_advanzia_hold
                    && !data.holds_incomplete.contains(&t.account_ref);
                match stored {
                    // Known: an untouched duplicate of an imported row gives way to
                    // it, anything else is refreshed.
                    Some(stored) => {
                        if advanzia_hold {
                            if !super::advanzia::report_open_hold(&tx, stored.id, observed_ms)? {
                                continue;
                            }
                        } else if stored.deleted
                            // a bank booking the user deleted comes back (#2502),
                            // any other deletion stays
                            && (hold
                                || !crate::sync_merge::restore_withdrawn_booking(
                                    &tx,
                                    stored.id,
                                    observed_ms,
                                )?)
                        {
                            continue;
                        }
                        let tr_transfer_reference = kind == ConnectorKind::TradeRepublic
                            && t.account_ref == "tr:cash"
                            && super::trade_republic::is_transfer_status(&t.booking_text)
                            && !t.purpose.is_empty()
                            && t.purpose != t.booking_text
                            && crate::text::is_clean(&t.purpose);
                        let mut merged = false;
                        if !(hold || (tr_transfer_reference && stored.text_ms != 0)) {
                            for date in match_days(t) {
                                match merge_synced_twin_or_original(
                                    &tx,
                                    stored.id,
                                    date,
                                    t.amount_cents,
                                    &t.counterparty_iban,
                                    &t.counterparty,
                                    &t.original_counterparty,
                                    &t.purpose,
                                )? {
                                    TwinOutcome::Done => merged = true,
                                    TwinOutcome::NoCandidate => continue,
                                    // ambiguous on the booking date: no guess on the value date
                                    TwinOutcome::Ambiguous => {}
                                }
                                break;
                            }
                        }
                        if !merged {
                            refresh_existing(&tx, &stored, t, tr_transfer_reference)?;
                        } else {
                            rename_taken_over(&tx, *acc_id, t)?;
                        }
                    }
                    // New: adopt the row imported from MoneyMoney (keeps category +
                    // note), else insert it.
                    None => {
                        let mut adopted = false;
                        if !hold {
                            for date in match_days(t) {
                                match adopt_import_or_original(
                                    &tx,
                                    *acc_id,
                                    &t.external_id,
                                    date,
                                    t.amount_cents,
                                    &t.currency,
                                    &t.counterparty_iban,
                                    &t.counterparty,
                                    &t.original_counterparty,
                                    &t.purpose,
                                    &t.booking_text,
                                    &t.end_to_end_id,
                                )? {
                                    TwinOutcome::Done => adopted = true,
                                    TwinOutcome::NoCandidate => continue,
                                    // ambiguous on the booking date: no guess on the value date
                                    TwinOutcome::Ambiguous => {}
                                }
                                break;
                            }
                        }
                        if adopted {
                            rename_taken_over(&tx, *acc_id, t)?;
                        }
                        if !adopted {
                            ins.execute(params![
                                acc_id,
                                t.external_id,
                                t.booking_date,
                                t.value_date,
                                t.amount_cents,
                                t.currency,
                                t.counterparty,
                                t.counterparty_iban,
                                t.purpose,
                                t.booking_text,
                                t.purpose_code,
                                t.gvc,
                                t.end_to_end_id,
                                t.mandate_id,
                                t.creditor_id,
                                t.item_refs
                            ])?;
                            let new_id = tx.last_insert_rowid();
                            if advanzia_hold {
                                super::advanzia::report_open_hold(&tx, new_id, observed_ms)?;
                            } else if match_rules.is_some() && !hold {
                                new_booking_ids.insert(new_id);
                            }
                            inserted_ids.insert(new_id);
                            if t.external_id.starts_with(super::fints::camt::HOLD_PREFIX) {
                                new_holds.push(NewHold {
                                    account_id: *acc_id,
                                    cents: t.amount_cents,
                                    currency: t.currency.clone(),
                                    iban: t.counterparty_iban.clone(),
                                    e2e: t.end_to_end_id.clone(),
                                });
                            }
                            imported += 1;
                            if t.checked {
                                tx.prepare_cached(
                                    "UPDATE transactions SET checked = 1 WHERE account_id = ?1 AND external_id = ?2",
                                )?
                                .execute(params![acc_id, t.external_id])?;
                            }
                            if !visa && data.adjust_balances {
                                tx.prepare_cached(
                                    "UPDATE accounts SET balance_cents = balance_cents + ?1, balance_date = ?2 WHERE id = ?3",
                                )?
                                .execute(params![t.amount_cents, t.booking_date, acc_id])?;
                            }
                        } else if let Some(adopted) = Stored::read(&tx, *acc_id, &t.external_id)? {
                            // an adopted import is new to this fetch as well (#1881)
                            inserted_ids.insert(adopted.id);
                            if match_rules.is_some() {
                                new_booking_ids.insert(adopted.id);
                            }
                        }
                    }
                }
                // Portal card bookings stored before their card was known (#243).
                if t.booking_text
                    .starts_with(&format!("{CARD_BOOKING_TEXT}{CARD_SEPARATOR}"))
                {
                    tx.execute(
                        "UPDATE transactions SET booking_text = ?1
                          WHERE account_id = ?2 AND external_id = ?3 AND booking_text = ?4",
                        params![t.booking_text, acc_id, t.external_id, CARD_BOOKING_TEXT],
                    )?;
                }
            }
        }
        // These banks abbreviate the tax lines that MoneyMoney shows in full.
        if matches!(
            kind,
            ConnectorKind::FordMoney | ConnectorKind::OpelDirektbank
        ) {
            for id in account_ids.values() {
                crate::importers::moneymoney_import::merge_synced_tax_twins(&tx, *id)?;
            }
        }
        // Securities transactions (#314): beside the cash bookings, then matched to them.
        // Standing orders: complete per account, so the stored ones are replaced.
        for r in &data.standing_orders_fetched {
            if let Some(id) = resolve(r) {
                let orders: Vec<&RemoteStandingOrder> = data
                    .standing_orders
                    .iter()
                    .filter(|o| &o.account_ref == r)
                    .collect();
                crate::standing_orders::replace_for_account(&tx, id, &orders)?;
            }
        }
        // Scheduled transfers: complete per account, matched with the ones this app placed.
        // Those the bank lists as open are kept out of the amount/IBAN match below (#3660).
        let mut confirmed_orders: HashSet<i64> = HashSet::new();
        for r in &data.scheduled_transfers_fetched {
            if let Some(id) = resolve(r) {
                let orders: Vec<&crate::connectors::RemoteScheduledTransfer> = data
                    .scheduled_transfers
                    .iter()
                    .filter(|o| &o.account_ref == r)
                    .collect();
                confirmed_orders.extend(crate::planned::reconcile_scheduled(&tx, id, &orders)?);
            }
        }
        // Scheduled transfers of a list the bank did not deliver completely (#3660): only the
        // orders read are updated, nothing is settled.
        let mut partial: Vec<&String> = data
            .scheduled_transfers
            .iter()
            .map(|o| &o.account_ref)
            .filter(|r| !data.scheduled_transfers_fetched.contains(r))
            .collect();
        partial.sort();
        partial.dedup();
        for r in partial {
            if let Some(id) = resolve(r) {
                let orders: Vec<&crate::connectors::RemoteScheduledTransfer> = data
                    .scheduled_transfers
                    .iter()
                    .filter(|o| &o.account_ref == r)
                    .collect();
                confirmed_orders.extend(crate::planned::update_scheduled(&tx, id, &orders)?);
            }
        }
        for st in &data.security_transactions {
            if let Some(id) = resolve(&st.account_ref) {
                let mut t = st.transaction.clone();
                t.external_id = st.external_id.clone();
                crate::security_transactions::upsert(&tx, id, &t)?;
                crate::security_transactions::link_by_external_id(
                    &tx,
                    id,
                    &t.external_id,
                    &st.cash_external_id,
                )?;
            }
        }
        if !data.security_transactions.is_empty() || !data.transactions.is_empty() {
            crate::security_transactions::link_cash_bookings(&tx)?;
        }
        // Drop optimistic transfer bookings once the bank's real booking arrived
        // (same account, amount and recipient IBAN; a batch: amount only) or after 14 days.
        // Connectors that report their complete open-hold list (`hold_prefix`) manage
        // those holds below (#1111) so same-amount payments or >14d holds are not dropped early.
        // FinTS holds also when this fetch's list is incomplete (a failed or cut camt
        // request, #1043): only a complete list removes them.
        let fints_hold_like = format!("{}%", super::fints::camt::HOLD_PREFIX);
        let managed_hold_like = data
            .hold_prefix
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| format!("{}%", p.replace('%', "").replace('_', "\\_")))
            .unwrap_or_default();
        tx.execute(
            "UPDATE transactions SET deleted_ms = ?1
              WHERE external_id LIKE 'pending-%' AND deleted_ms IS NULL
                -- web-portal holds (#629) are settled or discarded explicitly
                AND external_id NOT LIKE 'pending-hold-portal-%'
                AND external_id NOT LIKE ?3
                AND (?2 = '' OR external_id NOT LIKE ?2 ESCAPE '\\') AND (
                imported_unix < strftime('%s','now') - 14*86400 OR EXISTS (
                    SELECT 1 FROM transactions r WHERE r.account_id = transactions.account_id
                      AND r.deleted_ms IS NULL
                      AND r.external_id NOT LIKE 'pending-%' AND r.external_id NOT LIKE 'advanzia-hold-%' AND r.amount_cents = transactions.amount_cents
                      AND (r.counterparty_iban = transactions.counterparty_iban
                           -- a batch booking carries no recipient IBAN; banks put
                           -- whatever they like there (often the own account). So a
                           -- batch only matches a booking that says \"Sammel…\" itself,
                           -- shortly after it was placed: a same-sized single payment
                           -- must not hide it.
                           OR (transactions.booking_text LIKE 'Sammelüberweisung%'
                               AND (r.booking_text LIKE '%Sammel%' OR r.purpose LIKE '%Sammel%')
                               AND r.booking_date <= date(transactions.booking_date, '+7 days')))
                      AND r.booking_date >= transactions.booking_date))",
            params![crate::dates::now_ms(), managed_hold_like, fints_hold_like],
        )?;
        // the bank's FinTS hold for an order replaces its optimistic booking (#3056)
        settle_by_new_holds(&tx, new_holds)?;
        // Entries the connector recognised as no real movement (stored by an older version).
        for (account_ref, external_id) in &data.withdrawn {
            let Some(acc_id) = account_ids.get(account_ref) else {
                continue;
            };
            let row: Option<i64> = tx
                .query_row(
                    "SELECT id FROM transactions WHERE account_id = ?1 AND external_id = ?2 AND deleted_ms IS NULL",
                    params![acc_id, external_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(row_id) = row {
                crate::sync_merge::soft_delete_booking(&tx, row_id)?;
            }
        }
        // Card holds: keep exactly the ones the bank still reports as open.
        if let Some(prefix) = data.hold_prefix.as_deref().filter(|p| !p.is_empty()) {
            // Advanzia retains the original IDs of already imported reservations.
            let legacy_prefix = (prefix == super::advanzia::HOLD_PREFIX)
                .then_some(super::advanzia::LEGACY_HOLD_PREFIX);
            // per account: content-based hold ids of two cards can be equal
            let mut current: HashMap<&str, HashSet<&str>> = HashMap::new();
            for t in data.transactions.iter().filter(|t| {
                t.external_id.starts_with(prefix)
                    || legacy_prefix.is_some_and(|p| t.external_id.starts_with(p))
            }) {
                current
                    .entry(t.account_ref.as_str())
                    .or_default()
                    .insert(t.external_id.as_str());
            }
            let none = HashSet::new();
            let like = format!("{}%", prefix.replace('%', "").replace('_', "\\_"));
            let legacy_like = legacy_prefix.map(|p| format!("{p}%"));
            let observed_ms = crate::dates::now_ms();
            for (account_ref, acc_id) in &account_ids {
                // this account's list is not complete: its holds stay (#2155)
                if data.holds_incomplete.contains(account_ref) {
                    continue;
                }
                let current = current.get(account_ref.as_str()).unwrap_or(&none);
                let stale: Vec<(i64, String)> = {
                    let mut q = tx.prepare(
                        "SELECT id, external_id FROM transactions
                         WHERE account_id = ?1 AND deleted_ms IS NULL
                           AND (external_id LIKE ?2 ESCAPE '\\' OR external_id LIKE ?3)",
                    )?;
                    let rows = q.query_map(params![acc_id, like, legacy_like], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                    rows.collect::<Result<_, _>>()?
                };
                let mut vanished = Vec::new();
                for (row_id, ext) in stale {
                    if !current.contains(ext.as_str()) {
                        if kind == ConnectorKind::Advanzia {
                            // hidden, not gone: it comes back with its entries, so
                            // they are not copied to a booking as well
                            super::advanzia::withdraw_hold(&tx, row_id, observed_ms)?;
                        } else {
                            crate::sync_merge::soft_delete_booking(&tx, row_id)?;
                            vanished.push(row_id);
                        }
                    }
                }
                take_over_hold_entries(&tx, &vanished, &inserted_ids, &like)?;
                // FinTS card holds stored as bookings by older versions (#2113): the
                // ones still open came again above as holds, the rest are booked or gone.
                // The stored columns can't tell such a row from a booked payment whose
                // merchant or second line starts with "Vorgemerkt". So a row goes only
                // when the bank no longer reports it under its id although the fetch
                // covers its day: a reported booking never goes.
                if prefix == super::fints::camt::HOLD_PREFIX {
                    let reported: Vec<&RemoteTransaction> = data
                        .transactions
                        .iter()
                        .filter(|t| &t.account_ref == account_ref)
                        .collect();
                    let ids: HashSet<&str> =
                        reported.iter().map(|t| t.external_id.as_str()).collect();
                    // from the first day the request covered, else the earliest reported day
                    let from = data
                        .holds_since
                        .get(account_ref)
                        .map(String::as_str)
                        .or_else(|| reported.iter().map(|t| t.booking_date.as_str()).min());
                    let legacy: Vec<(i64, String)> = match from {
                        None => Vec::new(),
                        Some(from) => {
                            let mut q = tx.prepare(
                                "SELECT id, external_id FROM transactions
                                 WHERE account_id = ?1 AND deleted_ms IS NULL
                                   AND external_id NOT LIKE 'pending-%'
                                   AND booking_text = 'Kartenumsatz' AND booking_date >= ?2
                                   AND (purpose LIKE 'Vorgemerkt%' OR counterparty LIKE 'Vorgemerkt%')",
                            )?;
                            let rows =
                                q.query_map(params![acc_id, from], |r| Ok((r.get(0)?, r.get(1)?)))?;
                            rows.collect::<Result<_, _>>()?
                        }
                    };
                    let legacy = legacy
                        .into_iter()
                        .filter(|(_, ext)| !ids.contains(ext.as_str()))
                        .map(|(id, _)| id);
                    for row_id in legacy {
                        crate::sync_merge::soft_delete_booking(&tx, row_id)?;
                    }
                }
            }
        }
        if visa {
            crate::importers::portal_import::settle_amazon_visa_holds(&tx, &account_ids, &data)?;
            for id in visa_derived {
                // A former booked authorization may have been withdrawn, or a
                // posting restored. Recompute the booked sum, not just new rows.
                tx.execute(
                    "UPDATE accounts SET card_balance_derived = 0 WHERE id = ?1",
                    [id],
                )?;
                crate::opening_balance::recompute(&tx, id)?;
            }
        }
        // The open amount of the cards chosen above, now that this sync's bookings are stored
        // and its holds reconciled (#2155): as of today and dated today. A purchase of today
        // that came with this sync is in it, one the bank dates later is not, and the bookings
        // after today move it like a bank's balance (none is counted twice, whatever date the
        // bank gave).
        let today_iso = crate::dates::iso(crate::dates::today());
        for (id, was_derived) in open_cards {
            match card_open_balance_until(&tx, id, Some(&today_iso))? {
                Some(open) => {
                    tx.execute(
                        "UPDATE accounts SET balance_cents = ?1, balance_date = ?2,
                                card_balance_derived = 1 WHERE id = ?3",
                        params![open, today_iso, id],
                    )?;
                }
                None if was_derived => {
                    // All open holds/bookings disappeared since the last derived sync (#2155).
                    tx.execute(
                        "UPDATE accounts SET balance_cents = 0, balance_date = ?1,
                                card_balance_derived = 1 WHERE id = ?2",
                        params![today_iso, id],
                    )?;
                }
                None => {}
            }
        }
        let mut postbox_added = 0u32;
        let mut documents_stored = 0u32;
        // switched off at a bank that delivers documents: the log says so
        let documents_off = !documents_enabled && kind_delivers_documents(kind);
        let documents_incomplete = data.documents_incomplete;
        for d in &data.documents {
            if archived_ids.contains_key(&d.account_ref) || blocked_refs.contains(&d.account_ref) {
                continue;
            }
            let by_ref = |tx: &rusqlite::Transaction| -> Option<i64> {
                tx.query_row(
                    // includes soft-deleted rows
                    "SELECT id FROM accounts WHERE connection_id = ?1 AND external_ref = ?2",
                    params![connection_id, d.account_ref],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
            };
            // no account given: the document stays without one (PostBox, #838)
            let acc_id = if d.account_ref.is_empty() {
                None
            } else {
                let Some(id) = account_ids
                    .get(&d.account_ref)
                    .copied()
                    .or_else(|| by_ref(&tx))
                    .or_else(|| account_ids.values().next().copied())
                else {
                    continue;
                };
                Some(id)
            };
            let booking_id: Option<i64> = match (&d.booking_external_id, acc_id) {
                (Some(ext), Some(acc_id)) => tx
                    .query_row(
                        // includes soft-deleted rows
                        "SELECT id FROM transactions WHERE account_id = ?1 AND external_id = ?2",
                        params![acc_id, ext],
                        |r| r.get(0),
                    )
                    .optional()?,
                _ => None,
            };
            // A Trade Republic PDF can be filed at its depot while the booking lives at tr:cash.
            let booking_id = match (booking_id, &d.booking_external_id) {
                (None, Some(ext))
                    if kind == ConnectorKind::TradeRepublic && d.account_ref == "tr:depot" =>
                {
                    tx.query_row(
                        "SELECT t.id FROM transactions t JOIN accounts a ON a.id = t.account_id
                          WHERE a.connection_id = ?1 AND a.external_ref = 'tr:cash'
                            AND t.external_id = ?2",
                        params![connection_id, ext],
                        |r| r.get(0),
                    )
                    .optional()?
                }
                (booking, _) => booking,
            };
            // A known history receipt gets its direct link once its cash booking exists, also when the
            // document pass reaches it only in a later sync. Never against the user's own unlink, never
            // to a deleted booking; a receipt that already has a booking keeps it. Also for a receipt
            // downloaded again (no longer remembered as known): storing it again ignores the copy.
            if kind == ConnectorKind::TradeRepublic
                && !d.source_url.is_empty()
                && let Some(booking_id) = booking_id
            {
                tx.execute(
                    LINK_RECEIPT_BOOKING_SQL,
                    params![booking_id, d.source_url, connection_id],
                )?;
            }
            // without bytes (download failed) only a stored copy gets its account
            let added = if d.bytes.is_empty() {
                Ok(None)
            } else {
                crate::documents::insert_doc(
                    &tx,
                    booking_id,
                    acc_id,
                    &d.title,
                    &d.doc_type,
                    &d.mime_type,
                    &d.file_name,
                    &d.bytes,
                    &d.source_url,
                    &d.date,
                )
            };
            if let Ok(Some(id)) = &added {
                documents_stored += 1;
                // delivered later than its date: unread or read by the day it came
                if !d.delivered.is_empty() && d.delivered != d.date {
                    crate::documents::seen_by_delivery(&tx, *id, &d.delivered)?;
                }
                if match_rules.is_some() && booking_id.is_none() && acc_id.is_some() {
                    changed_document_ids.insert(*id);
                }
            }
            match (added, acc_id) {
                (Ok(Some(_)), _)
                    if d.source_url.starts_with("comdirect:postbox:")
                        || d.source_url
                            .starts_with(super::consorsbank_archive::SOURCE_PREFIX) =>
                {
                    postbox_added += 1
                }
                // stored before without an account: it gets the one found now
                (Ok(None), Some(acc_id)) if !d.source_url.is_empty() => {
                    let assigned: Option<i64> = tx
                        .query_row(
                            ASSIGN_DOCUMENT_ACCOUNT_SQL,
                            params![acc_id, d.source_url],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if match_rules.is_some()
                        && let Some(id) = assigned
                    {
                        changed_document_ids.insert(id);
                    }
                }
                _ => {}
            }
        }
        let postbox_documents = data.postbox_fetched.then_some(postbox_added);
        if data.postbox_fetched {
            tx.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![postbox_last_key(connection_id), today()],
            )?;
        }
        for r in &data.statements_fetched {
            if let Some(id) = account_ids.get(r) {
                tx.execute(
                    "INSERT INTO settings(key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![statements_last_key(*id), today()],
                )?;
            }
        }
        // by the kind the account now has: a kind the user picked stays (#2164)
        for acc in &data.accounts {
            if let Some(id) = account_ids.get(&acc.external_ref) {
                let loan: bool = tx.query_row(
                    "SELECT kind = 'loan' FROM accounts WHERE id = ?1",
                    [*id],
                    |r| r.get(0),
                )?;
                if loan {
                    Vault::derive_initial_balance(&tx, *id)?;
                }
            }
        }
        // Value history of depots (#578), after every balance update above: what this fetch
        // reported per depot. A depot whose inventory came (maybe an empty one) confirms a 0 and
        // closes sold positions; one whose total came without positions (an overview) records the
        // total alone. An unread balance records no total (its positions still count).
        let observed_ms = crate::dates::now_ms();
        let unknown: std::collections::HashSet<i64> = data
            .balances_unknown
            .iter()
            .filter_map(|r| account_ids.get(r).copied())
            .collect();
        // every fetched account once: with its inventory, or (an overview) the total alone
        let fetched = data
            .accounts
            .iter()
            .filter_map(|acc| account_ids.get(&acc.external_ref).copied())
            .chain(by_account.keys().copied())
            .collect::<std::collections::BTreeSet<i64>>();
        for id in fetched {
            let positions: Option<Vec<&crate::models::Holding>> = by_account
                .get(&id)
                .map(|list| list.iter().map(|r| &r.holding).collect());
            crate::depot_values::record_fetch(
                &tx,
                id,
                positions.as_deref(),
                previous.get(&id).map_or(&[][..], |p| p.as_slice()),
                !unknown.contains(&id),
                observed_ms,
            )?;
        }
        // Repeated deliveries alone cannot re-create a link that the user removed.
        if let Some(rules) = match_rules
            && (!changed_document_ids.is_empty() || !new_booking_ids.is_empty())
        {
            super::document_matching::link_unlinked_by_content(
                &tx,
                connection_id,
                &rules,
                &changed_document_ids,
                &new_booking_ids,
            )?;
        }
        for id in account_ids.values() {
            crate::planned::drop_booked(&tx, *id, &inserted_ids, &confirmed_orders)?;
        }
        if kind == ConnectorKind::TradeRepublic
            && let Some(&cash_id) = account_ids.get("tr:cash")
        {
            imported += super::trade_republic::ensure_saveback_credits(&tx, cash_id)?;
        }
        let categorized = Vault::apply_rules_inner(&tx, true)?;
        if let Some(state) = &data.state {
            crate::vault::connections::store_state(&tx, connection_id, state)?;
        }
        // one account: the others are as old as before (automatic sync, freshness);
        // the account itself notes its own time (#1716)
        if data.single_account {
            for id in account_ids.values() {
                tx.execute(
                    "UPDATE accounts SET last_fetch_unix = strftime('%s','now') WHERE id = ?1",
                    [id],
                )?;
            }
        } else {
            tx.execute(
                "UPDATE bank_connections SET last_sync_unix = strftime('%s','now') WHERE id = ?1",
                [connection_id],
            )?;
        }
        // Accounts by the name they carry here instead of their bank reference (an IBAN),
        // in warnings and hints alike (e.g. "Depotbestand … nicht angeboten", #1743).
        let mut warnings = std::mem::take(&mut data.warnings);
        let mut hints = std::mem::take(&mut data.hints);
        if !warnings.is_empty() || !hints.is_empty() {
            for acc in data.accounts.iter().filter(|a| !a.external_ref.is_empty()) {
                let name: Option<String> = tx
                    .query_row(
                        "SELECT name FROM accounts WHERE connection_id = ?1 AND external_ref = ?2 AND deleted_ms IS NULL",
                        params![connection_id, acc.external_ref],
                        |r| r.get(0),
                    )
                    .optional()?;
                let name = name.unwrap_or_else(|| acc.name.clone());
                for w in warnings.iter_mut().chain(hints.iter_mut()) {
                    *w = w.replace(&acc.external_ref, &name);
                }
            }
        }
        tx.commit()?;
        if let Some(data) = deferred {
            vault
                .pending_account_fetches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(connection_id, (kind, data));
        } else if kind == ConnectorKind::EquatePlus {
            // A fresh snapshot supersedes any previously deferred program selection.
            vault
                .pending_account_fetches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&connection_id);
        }
        // The catch-up after switching retrieval on again is done once a sync brings no new document
        // and left none out (a failed request, a limit).
        if documents_stored == 0
            && !documents_incomplete
            && !data.single_account
            && documents_fetch_on(&db, connection_id)?
        {
            db.execute(
                "DELETE FROM settings WHERE key = ?1",
                [documents_catchup_key(connection_id)],
            )?;
        }
        Ok(SyncSummary {
            accounts_updated,
            transactions_imported: imported,
            transactions_categorized: categorized,
            transactions_skipped_archived: skipped_archived,
            new_accounts,
            revoked_accounts,
            postbox_documents,
            warnings,
            hints,
            documents_imported: documents_stored,
            security_transactions: data.security_transactions.len() as u32,
            holdings: data.holdings.len() as u32,
            history_incomplete: data.history_incomplete,
            history_remaining: data.history_remaining,
            history_total: data.history_total,
            documents_off,
            approval_skipped: data.approval_skipped,
        })
    }
}

/// Sidebar sections of the "by kind" view (fixed order): one per account kind (#1003).
/// Step 37 of `schema.rs` moves old vaults to these; its sections must match.
/// A vault stores a section's place when it creates the section, so a new kind takes the next
/// free place instead of renumbering the others: "Bausparen" (#1630) comes after the loans, the
/// phase a Bausparvertrag moves on to.
pub(crate) fn group_for(kind: AccountKind) -> (&'static str, &'static str, i32) {
    match kind {
        AccountKind::Checking => ("Girokonten", "building.columns", 1),
        AccountKind::Savings => ("Tagesgeld / Sparen", "banknote", 2),
        AccountKind::TimeDeposit => ("Festgeld", "lock", 3),
        AccountKind::Cash => ("Bargeld", "eurosign.circle", 4),
        AccountKind::PaymentService => ("Zahlungsdienste", "wallet.pass", 5),
        AccountKind::CreditCard => ("Kreditkarten", "creditcard", 6),
        AccountKind::Brokerage => ("Depots & ETFs", "chart.pie", 7),
        AccountKind::Loan => ("Darlehen & Kredite", "house", 8),
        AccountKind::BuildingSavings => ("Bausparen", "house.circle", 9),
        AccountKind::Order => ("Bestellkonten", "shippingbox", 10),
    }
}

/// The section of an account kind in the "Kontoart" sidebar view (`group_for`): its name in the
/// current language and its place. Views that group accounts by kind elsewhere (Vermögen › Cash
/// nach Kontoart, #1631) take both from here, so they cannot drift apart from the sidebar.
pub fn account_kind_section(kind: AccountKind) -> crate::models::AccountKindSection {
    account_kind_section_in(crate::i18n::current(), kind)
}

pub(crate) fn account_kind_section_in(
    lang: crate::i18n::Lang,
    kind: AccountKind,
) -> crate::models::AccountKindSection {
    let (name, _, sort_order) = group_for(kind);
    crate::models::AccountKindSection {
        name: crate::i18n::display_name_in(lang, name),
        sort_order,
    }
}

/// Day retrieval was switched off; moved to the catch-up key once it is switched on again.
fn documents_off_since_key(connection_id: i64) -> String {
    format!("documents.fetch.off_since.{connection_id}")
}

/// Oldest day still to catch up on after retrieval was switched on again.
fn documents_catchup_key(connection_id: i64) -> String {
    format!("documents.fetch.catchup.{connection_id}")
}

/// Vault setting key: document retrieval of this connection (`0` = off; absent = on).
pub(crate) fn documents_fetch_key(connection_id: i64) -> String {
    format!("documents.fetch.{connection_id}")
}

/// Forgets the document retrieval settings of a deleted connection.
pub(crate) fn clear_documents_settings(
    db: &rusqlite::Connection,
    connection_id: i64,
) -> CoreResult<()> {
    db.execute(
        "DELETE FROM settings WHERE key IN (?1, ?2, ?3)",
        params![
            documents_fetch_key(connection_id),
            documents_off_since_key(connection_id),
            documents_catchup_key(connection_id)
        ],
    )?;
    Ok(())
}

/// Whether the bank of this connector delivers documents (`Capability::Documents` in the bank matrix).
pub(crate) fn kind_delivers_documents(kind: ConnectorKind) -> bool {
    super::catalog::BANK_MATRIX.iter().any(|e| {
        e.kind == Some(kind)
            && e.capabilities
                .contains(&super::catalog::Capability::Documents)
    })
}

/// Whether the connection fetches documents (default: yes).
pub(crate) fn documents_fetch_on(
    db: &rusqlite::Connection,
    connection_id: i64,
) -> CoreResult<bool> {
    let value: Option<String> = db
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [documents_fetch_key(connection_id)],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("0"))
}
/// Days between two automatic statement fetches of one account.
const STATEMENTS_AUTO_DAYS: i64 = 7;

/// Vault setting key: fetch PDF statements of this account automatically.
pub(crate) fn statements_auto_key(account_id: i64) -> String {
    format!("statements.auto.{account_id}")
}

/// Vault setting key: fetch the comdirect PostBox through the REST API next
/// to this FinTS login (#838).
pub(crate) fn postbox_key(connection_id: i64) -> String {
    format!("comdirect.postbox.{connection_id}")
}

/// Vault setting key: date (YYYY-MM-DD) of the last PostBox fetch of a login.
pub(crate) fn postbox_last_key(connection_id: i64) -> String {
    format!("comdirect.postbox.last.{connection_id}")
}

/// Days between two PostBox fetches during regular syncs: each needs its own
/// approval in the photoTAN app.
const POSTBOX_DAYS: i64 = 7;

/// Whether a sync may add the PostBox fetch (#838).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PostboxMode {
    /// Never: an automatic sync must not ask for an approval. Also a sync of
    /// one account or of statements only; none of these starts an account
    /// without bookings further back than 90 days (#1043).
    Off,
    /// When it is on for the login and due.
    Due,
    /// Now ("Postbox jetzt abrufen").
    Now,
}

/// Vault setting key: date (YYYY-MM-DD) of the last automatic statement fetch.
pub(crate) fn statements_last_key(account_id: i64) -> String {
    format!("statements.last.{account_id}")
}

#[uniffi::export]
impl Vault {
    /// Prepares a sync for one bank connection. `secret` is the PIN/password
    /// (wiped from memory when the session ends). With `demo = true` the bank
    /// is simulated (push-TAN / code challenge included) – no network.
    pub fn begin_sync(
        self: Arc<Self>,
        connection_id: i64,
        secret: String,
        demo: bool,
    ) -> Result<Arc<SyncSession>, CoreError> {
        self.begin_sync_inner(connection_id, secret, demo, None, PostboxMode::Due, None)
    }

    /// Like [`begin_sync`](Self::begin_sync) for an automatic sync in the
    /// background: nothing in it may need a new approval, so the comdirect
    /// PostBox fetch (#838) is left out, and the fetch asks for no TAN (#1730).
    pub fn begin_quiet_sync(
        self: Arc<Self>,
        connection_id: i64,
        secret: String,
        demo: bool,
    ) -> Result<Arc<SyncSession>, CoreError> {
        let session =
            self.begin_sync_inner(connection_id, secret, demo, None, PostboxMode::Off, None)?;
        session.set_quiet();
        Ok(session)
    }

    /// Like [`begin_sync`](Self::begin_sync) for one account of its login
    /// ("<Konto> abrufen", #1124): only its balance and bookings are fetched
    /// and stored; the login's other accounts stay as they are. An account
    /// still under a MoneyMoney ref (imported and not yet taken over, or
    /// marked by „Abrufweg umstellen“) is not known to the bank under it, so
    /// it gets a sync of the whole login, documents included (see
    /// `single_account_ref`, #1417).
    /// Documents
    /// wait for the next full sync: connectors remember what they downloaded,
    /// and a document of another account would be remembered but not stored.
    pub fn begin_account_sync(
        self: Arc<Self>,
        account_id: i64,
        secret: String,
        demo: bool,
    ) -> Result<Arc<SyncSession>, CoreError> {
        let (conn_id, ext) = self.account_login(account_id)?;
        let only = single_account_ref(ext, || {
            super::account_selection::skipped_refs(&*self.db()?, conn_id)
        })?;
        self.begin_sync_inner(conn_id, secret, demo, None, PostboxMode::Off, only)
    }

    /// Whether this account can be fetched under its current bank reference.
    pub fn account_has_scoped_sync(&self, account_id: i64, connection_id: i64) -> CoreResult<bool> {
        let (actual, ext) = self.account_login(account_id)?;
        Ok(actual == connection_id && !ext.is_empty() && !requires_full_account_sync(&ext))
    }

    /// Run only the requested account. Never fall back to the full login when
    /// the account was moved or its bank reference has yet to be taken over.
    pub fn begin_strict_account_sync(
        self: Arc<Self>,
        account_id: i64,
        connection_id: i64,
        secret: String,
        demo: bool,
    ) -> CoreResult<Arc<SyncSession>> {
        let (actual, ext) = self.account_login(account_id)?;
        if actual != connection_id || ext.is_empty() || requires_full_account_sync(&ext) {
            return Err(CoreError::invalid(tr(
                "Für dieses Konto ist kein Einzelabruf möglich.",
            )));
        }
        self.begin_sync_inner(
            connection_id,
            secret,
            demo,
            None,
            PostboxMode::Off,
            Some(ext),
        )
    }

    /// Turns the PostBox fetch through comdirect's REST API on or off for a
    /// comdirect FinTS login (#838). Needs the API's client id and secret.
    /// For a Consorsbank FinTS login it switches the Online-Archiv (#1024),
    /// which logs in with the login's own account number and PIN.
    pub fn set_comdirect_postbox(
        &self,
        connection_id: i64,
        enabled: bool,
    ) -> Result<(), CoreError> {
        let db = self.db()?;
        if !enabled {
            db.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2)",
                params![postbox_key(connection_id), postbox_last_key(connection_id)],
            )?;
            return Ok(());
        }
        let key: String = db
            .query_row(
                "SELECT connector FROM bank_connections WHERE id = ?1 AND deleted_ms IS NULL",
                [connection_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| CoreError::NotFound {
                what: trf("Bankzugang {0}", &[&connection_id]),
            })?;
        if is_consorsbank_fints(&key) {
            db.execute(
                "INSERT INTO settings(key, value) VALUES (?1, '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [postbox_key(connection_id)],
            )?;
            return Ok(());
        }
        if !is_comdirect_fints(&key) {
            return Err(CoreError::invalid(tr(
                "Die Postbox lässt sich nur für comdirect-Zugänge per FinTS zusätzlich abrufen.",
            )));
        }
        for k in ["comdirect.client_id", "comdirect.client_secret"] {
            if Vault::setting_inner(&db, k)?.is_none_or(|v| v.trim().is_empty()) {
                return Err(CoreError::MissingSetting { key: k.into() });
            }
        }
        db.execute(
            "INSERT INTO settings(key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = '1'",
            [postbox_key(connection_id)],
        )?;
        Ok(())
    }

    /// Is the PostBox fetch through comdirect's REST API on for this login?
    pub fn comdirect_postbox_enabled(&self, connection_id: i64) -> Result<bool, CoreError> {
        let db = self.db()?;
        Ok(Vault::setting_inner(&db, &postbox_key(connection_id))?.as_deref() == Some("1"))
    }

    /// Syncs a comdirect FinTS login and fetches its PostBox now, whenever it
    /// was fetched last (#838). Same session / TAN flow as `begin_sync`, with
    /// the PostBox approval first.
    pub fn fetch_comdirect_postbox(
        self: Arc<Self>,
        connection_id: i64,
        secret: String,
        demo: bool,
    ) -> Result<Arc<SyncSession>, CoreError> {
        if !self.comdirect_postbox_enabled(connection_id)? {
            return Err(CoreError::invalid(tr(
                "Der Postbox-Abruf ist für diesen Zugang nicht eingeschaltet.",
            )));
        }
        if !documents_fetch_on(&*self.db()?, connection_id)? {
            return Err(CoreError::invalid(tr(
                "Der Dokumentenabruf ist für diesen Zugang ausgeschaltet.",
            )));
        }
        self.begin_sync_inner(connection_id, secret, demo, None, PostboxMode::Now, None)
    }

    /// Whether this connection's bank delivers documents at all (`Capability::Documents` of its
    /// row in the bank matrix): only then the settings offer to switch the retrieval.
    pub fn documents_fetch_supported(&self, connection_id: i64) -> Result<bool, CoreError> {
        let (kind, _) = self.portal_connection(connection_id)?;
        Ok(super::catalog::BANK_MATRIX.iter().any(|e| {
            e.kind == Some(kind)
                && e.capabilities
                    .contains(&super::catalog::Capability::Documents)
        }))
    }

    /// Whether syncs of this connection fetch documents (PDFs: receipts, statements, PostBox).
    /// On unless switched off; what is stored stays either way.
    pub fn documents_fetch_enabled(&self, connection_id: i64) -> Result<bool, CoreError> {
        let db = self.db()?;
        documents_fetch_on(&db, connection_id)
    }

    /// Switches the document retrieval of a connection on or off. Off: no new documents, nothing
    /// remembered of them. On again: the next syncs reach back to the day it was switched off
    /// (until a sync brings no new document), so what was left out is fetched.
    pub fn set_documents_fetch(&self, connection_id: i64, enabled: bool) -> Result<(), CoreError> {
        let db = self.db()?;
        let upsert = "INSERT INTO settings(key, value) VALUES (?1, ?2)
                      ON CONFLICT(key) DO UPDATE SET value = excluded.value";
        if enabled {
            let off_since = Vault::setting_inner(&db, &documents_off_since_key(connection_id))?;
            if let Some(off) = off_since {
                // keep the oldest day if an earlier catch-up is still running
                let oldest = match Vault::setting_inner(&db, &documents_catchup_key(connection_id))?
                {
                    Some(c) if c < off => c,
                    _ => off,
                };
                db.execute(
                    upsert,
                    params![documents_catchup_key(connection_id), oldest],
                )?;
            }
            db.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2)",
                params![
                    documents_fetch_key(connection_id),
                    documents_off_since_key(connection_id)
                ],
            )?;
        } else {
            db.execute(upsert, params![documents_fetch_key(connection_id), "0"])?;
            db.execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)",
                params![documents_off_since_key(connection_id), today()],
            )?;
        }
        Ok(())
    }

    /// Turns the automatic PDF statement fetch (FinTS HKEKA, at most weekly,
    /// during regular syncs) of one account on or off.
    pub fn set_auto_statements(&self, account_id: i64, enabled: bool) -> Result<(), CoreError> {
        let db = self.db()?;
        if enabled {
            db.execute(
                "INSERT INTO settings(key, value) VALUES (?1, '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [statements_auto_key(account_id)],
            )?;
        } else {
            db.execute(
                "DELETE FROM settings WHERE key IN (?1, ?2)",
                params![
                    statements_auto_key(account_id),
                    statements_last_key(account_id)
                ],
            )?;
        }
        Ok(())
    }

    /// Is the automatic statement fetch on for this account?
    pub fn auto_statements_enabled(&self, account_id: i64) -> Result<bool, CoreError> {
        let db = self.db()?;
        Ok(Vault::setting_inner(&db, &statements_auto_key(account_id))?.as_deref() == Some("1"))
    }

    /// Explicitly fetches the electronic bank statements (FinTS HKEKA, PDF) of ONE account
    /// into the document archive. Same session / TAN flow as `begin_sync`; bookings and
    /// balances stay untouched. Regular syncs never fetch statements.
    pub fn fetch_account_statements(
        self: Arc<Self>,
        account_id: i64,
        secret: String,
        demo: bool,
    ) -> Result<Arc<SyncSession>, CoreError> {
        let (conn_id, ext) = self.account_login(account_id)?;
        let kind: String = self.db()?.query_row(
            "SELECT connector FROM bank_connections WHERE id = ?1",
            [conn_id],
            |r| r.get(0),
        )?;
        let supports_statements = ConnectorKind::from_str(&kind).is_some_and(|k| {
            matches!(
                k,
                ConnectorKind::FinTsGeneric
                    | ConnectorKind::VolksbankKasselGoettingen
                    | ConnectorKind::Direkt1822
                    | ConnectorKind::Easybank
                    | ConnectorKind::FordMoney
                    | ConnectorKind::OpelDirektbank
                    | ConnectorKind::Bhw
                    | ConnectorKind::HanseaticBank
                    | ConnectorKind::Ffb
                    | ConnectorKind::VolkswagenBank
            )
        });
        if !supports_statements {
            return Err(CoreError::invalid(tr(
                "Für diese Bank können keine Kontoauszüge abgerufen werden.",
            )));
        }
        self.begin_sync_inner(conn_id, secret, demo, Some(ext), PostboxMode::Off, None)
    }
}

impl Vault {
    /// Login (connection id) and external ref of a synced account.
    fn account_login(&self, account_id: i64) -> CoreResult<(i64, String)> {
        let (conn_id, ext): (Option<i64>, String) = self
            .db()?
            .query_row(
                "SELECT connection_id, external_ref FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| CoreError::NotFound {
                what: trf("Konto {0}", &[&account_id]),
            })?;
        let conn_id = conn_id
            .ok_or_else(|| CoreError::invalid(tr("Dieses Konto hat keine Bankverbindung.")))?;
        Ok((conn_id, ext))
    }

    /// The documents a sync of this connection fetches; `statements_only` =
    /// external ref of the account whose statements were asked for.
    pub(super) fn documents_request(
        &self,
        connection_id: i64,
        statements_only: Option<String>,
    ) -> CoreResult<Documents> {
        if !documents_fetch_on(&*self.db()?, connection_id)? {
            // an explicit request must not run for nothing: store_fetch would drop what it brings
            if statements_only.is_some() {
                return Err(CoreError::invalid(tr(
                    "Der Dokumentenabruf ist für diesen Zugang ausgeschaltet.",
                )));
            }
            return Ok(Documents::Off);
        }
        if let Some(account) = statements_only {
            return Ok(Documents::StatementsOnly(account));
        }
        Ok(Documents::On {
            statements: self.statements_due(connection_id)?,
            catchup_since: Vault::setting_inner(
                &*self.db()?,
                &documents_catchup_key(connection_id),
            )?,
        })
    }

    /// External refs of this connection's accounts whose automatic statement
    /// fetch is on and due (never, or more than `STATEMENTS_AUTO_DAYS` ago).
    pub(super) fn statements_due(&self, connection_id: i64) -> CoreResult<Vec<String>> {
        let db = self.db()?;
        let mut stmt = db.prepare(
            "SELECT id, external_ref FROM accounts WHERE connection_id = ?1 AND kind != 'loan' AND deleted_ms IS NULL",
        )?;
        let accounts: Vec<(i64, String)> = stmt
            .query_map([connection_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let today = crate::dates::today();
        let mut due = Vec::new();
        for (id, ext) in accounts {
            if Vault::setting_inner(&db, &statements_auto_key(id))?.as_deref() != Some("1") {
                continue;
            }
            let last = Vault::setting_inner(&db, &statements_last_key(id))?
                .and_then(|d| jiff::civil::Date::strptime("%Y-%m-%d", &d).ok());
            if last.is_none_or(|d| crate::dates::days_between(d, today) >= STATEMENTS_AUTO_DAYS) {
                due.push(ext);
            }
        }
        Ok(due)
    }

    fn begin_sync_inner(
        self: Arc<Self>,
        connection_id: i64,
        secret: String,
        demo: bool,
        statements_only: Option<String>,
        postbox: PostboxMode,
        only_account: Option<String>,
    ) -> Result<Arc<SyncSession>, CoreError> {
        // No PIN typed: use the one stored in the vault ("PIN im Tresor speichern").
        let secret = if secret.is_empty() {
            let db = self.db()?;
            Vault::setting_inner(&db, &crate::vault::connections::pin_key(connection_id))?
                .unwrap_or_default()
        } else {
            secret
        };
        let secret = SecretString::new(secret);
        let (
            kind,
            key_str,
            login,
            state,
            ctx_settings,
            since,
            history,
            bounded_history_from,
            skipped,
            demo,
        ) = {
            let db = self.db()?;
            let (kind, login, state): (String, String, SecretJson) = db
                .query_row(
                    "SELECT connector, login_name, state_json FROM bank_connections WHERE id = ?1 AND deleted_ms IS NULL",
                    [connection_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| CoreError::NotFound {
                    what: trf("Bankverbindung {0}", &[&connection_id]),
                })?;
            let key_str = kind.clone();
            // Magic demo login ("demo"): simulated bank, no network, no FinTS product ID.
            let magic = crate::demo::is_magic_demo_login(&login);
            let demo = demo || magic;
            if !magic {
                crate::banking_gate::check_connector(&key_str)?;
            }
            let kind = ConnectorKind::from_str(&kind)
                .ok_or_else(|| CoreError::invalid(format!("unknown connector {kind}")))?;
            // a statement the user deleted is fetched again: the remembered ones follow the vault
            let mut state = if kind == ConnectorKind::VolkswagenBank && !demo {
                super::volkswagen_bank::forget_missing(&db, &state)?.unwrap_or(state)
            } else if !demo
                && ConnectorKind::fints_blz(&key_str)
                    .and_then(super::sparkasse_postfach::portal_for_blz)
                    .is_some()
            {
                super::sparkasse_postfach::forget_missing(&db, connection_id, &state)?
                    .unwrap_or(state)
            } else {
                state
            };
            let mut settings = HashMap::new();
            for (key, ..) in crate::vault::KNOWN_SETTINGS {
                if let Some(v) = Vault::setting_inner(&db, key)? {
                    settings.insert(key.to_string(), SecretString::new(v));
                }
            }
            if descriptor(kind)
                .required_settings
                .iter()
                .any(|k| k == fints::product_id::OWN_KEY)
            {
                let mode =
                    Vault::setting_inner(&db, fints::product_id::MODE_KEY)?.unwrap_or_default();
                let own =
                    Vault::setting_inner(&db, fints::product_id::OWN_KEY)?.unwrap_or_default();
                if let Some((_, id)) = fints::product_id::resolve(&mode, &own) {
                    settings.insert(
                        fints::product_id::OWN_KEY.to_string(),
                        SecretString::new(id),
                    );
                }
            }
            if let Some(blz) = ConnectorKind::fints_blz(&key_str) {
                let k = format!("fints.url.{blz}");
                match Vault::setting_inner(&db, &k)? {
                    Some(v) if !v.is_empty() => {
                        // stored before the directory fix: move to the bank's current endpoint
                        let v = match fints_directory::replacement_for_retired_url(blz, &v) {
                            Some(url) => {
                                // the old endpoint assigned the customer system IDs
                                fints::forget_system_ids(&db, &key_str)?;
                                if let Some(s) = fints::without_system_id(&state) {
                                    state = s;
                                }
                                db.execute(
                                    "UPDATE settings SET value = ?1 WHERE key = ?2",
                                    params![url, k],
                                )?;
                                url.to_string()
                            }
                            None => v,
                        };
                        settings.insert(k, SecretString::new(v));
                    }
                    // e.g. a MoneyMoney import created the login without a URL
                    _ => {
                        if let Some(url) = fints_directory::url_for_blz(blz) {
                            settings.insert(k, SecretString::new(url.to_string()));
                        }
                    }
                }
            }
            let rah_key = format!("fints.rah10.private.{connection_id}");
            if let Some(value) = Vault::setting_inner(&db, &rah_key)? {
                // Reserve before any network access, even if sync is cancelled or fails.
                // The vault mutex serializes reservations for concurrent local sessions.
                let counter_key = format!("fints.rah10.counter.{connection_id}");
                let first: u64 = Vault::setting_inner(&db, &counter_key)?
                    .and_then(|v| v.parse().ok())
                    .ok_or(CoreError::SessionClosed)?;
                let limit = first
                    .checked_add(10_000)
                    .filter(|n| *n < 10_000_000_000_000_000)
                    .ok_or(CoreError::SessionClosed)?;
                db.execute(
                    "UPDATE settings SET value = ?1 WHERE key = ?2",
                    params![limit.to_string(), counter_key],
                )?;
                let bank_keys_key = format!("fints.rah10.bank_keys.{connection_id}");
                if let Some(keys) = Vault::setting_inner(&db, &bank_keys_key)? {
                    settings.insert(bank_keys_key, SecretString::new(keys));
                }
                settings.insert(rah_key, SecretString::new(value));
                settings.insert(
                    "fints.rah10.counter_start".into(),
                    SecretString::new(first.to_string()),
                );
            }
            // this login's TAN medium and chosen TAN method (#2047)
            for key in [
                format!("fints.tan_medium.{connection_id}"),
                // GroupBanking: the app asks for the TAN media list
                format!("fints.ask_tan_media.{connection_id}"),
                // GroupBanking: accounts left out of this fetch
                format!("fints.skip_accounts.{connection_id}"),
                fints::tan_function_key(connection_id),
            ] {
                if let Some(v) = Vault::setting_inner(&db, &key)?
                    && !v.trim().is_empty()
                {
                    settings.insert(key, SecretString::new(v));
                }
            }
            // this login's own Enable Banking application, if it has one (#824)
            crate::vault::enable_banking_apps::overlay(&db, connection_id, &mut settings)?;
            // this PayPal login's own credentials, if it has them (#1846)
            if kind == ConnectorKind::PayPal {
                crate::vault::paypal_logins::overlay(&db, connection_id, &mut settings)?;
            }
            // PayPal via API signature needs no REST app.
            let nvp = kind == ConnectorKind::PayPal && super::paypal::nvp_configured(&settings);
            if !demo && !nvp {
                for key in descriptor(kind).required_settings {
                    if !settings.contains_key(&key) {
                        return Err(CoreError::MissingSetting { key });
                    }
                }
            }
            // Incremental, per account: from its newest booking minus 10 days.
            let newest: Vec<(String, Option<String>)> = {
                let mut st = db.prepare(
                    "SELECT a.external_ref,
                            (SELECT MAX(t.booking_date) FROM transactions t
                              WHERE t.account_id = a.id AND t.external_id NOT LIKE 'pending-%' AND t.deleted_ms IS NULL)
                       FROM accounts a
                      WHERE a.connection_id = ?1 AND a.archived_unix IS NULL AND a.deleted_ms IS NULL",
                )?;
                let rows = st
                    .query_map([connection_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<(String, Option<String>)>, _>>()?;
                // one account: the window starts at its own newest booking
                rows.into_iter()
                    .filter(|(r, _)| only_account.as_ref().is_none_or(|o| o == r))
                    .collect()
            };
            let skipped = super::account_selection::skipped_refs(&db, connection_id)?;
            // one account, archived or switched off: store_fetch would drop all it brings
            if only_account.as_ref().is_some_and(|r| skipped.contains(r)) {
                return Err(CoreError::invalid(tr(
                    "Dieses Konto ist archiviert oder vom Abruf ausgenommen.",
                )));
            }
            // Only a full sync the user started starts accounts without bookings further
            // back than 90 days, or runs a pending full fetch (#1043): `PostboxMode::Off` is
            // an automatic one, one account or statements only.
            let user_full_sync = postbox != PostboxMode::Off;
            let days = super::history::first_fetch_days(&db, kind, user_full_sync)?;
            let pending_history = if user_full_sync || kind == ConnectorKind::EnableBanking {
                super::history::pending(&db, connection_id)?
            } else {
                None
            };
            let today = crate::dates::today();
            let bounded_history_from = pending_history
                .as_deref()
                .map(super::HistoryRange::parse)
                .filter(|range| {
                    kind == ConnectorKind::EnableBanking
                        && matches!(range, super::HistoryRange::Days { .. })
                })
                .map(|range| crate::dates::iso(today - crate::dates::days(range.days(kind))));
            let history = if user_full_sync {
                pending_history
            } else {
                None
            };
            let full_days = history
                .as_deref()
                .map(|v| super::history::HistoryRange::parse(v).days(kind));
            let since = since_window(today, days, &newest, full_days);
            (
                kind,
                key_str,
                login,
                state,
                settings,
                since,
                history,
                bounded_history_from,
                skipped,
                demo,
            )
        };
        let (since, since_by_account) = since;
        let state = match history {
            Some(_) => super::history::state_for_full_fetch(state)?,
            None => state,
        };
        let documents = match only_account {
            // see begin_account_sync
            Some(_) => Documents::Off,
            None => self.documents_request(connection_id, statements_only)?,
        };
        let ctx = ConnectContext {
            connection_id,
            login_name: login,
            secret,
            settings: ctx_settings,
            state,
            since,
            since_by_account,
            full_fetch: history.is_some(),
            bounded_history_from,
            documents,
            skipped_accounts: skipped.into_iter().collect(),
            only_account,
            // set by `SyncSession` when the fetch starts
            prompt: None,
            cancelled: Default::default(),
        };
        let mut connector = make_connector_for(kind, &key_str, demo);
        // FFB: the Postfach documents in the vault, so a sync loads only newer ones
        if !demo && kind == ConnectorKind::Ffb && ctx.documents.enabled() {
            connector = Box::new(super::ffb::FfbConnector::with_stored(
                self.ffb_stored_documents()?,
                self.newest_document_dates(connection_id)?,
            ));
        }
        // Opel Direktbank: loads only Postbox documents newer than those in the vault
        if !demo && kind == ConnectorKind::OpelDirektbank && ctx.documents.enabled() {
            connector = Box::new(super::opel::OpelDirektbankConnector::with_stored_newest(
                self.newest_document_dates(connection_id)?,
            ));
        }
        if !demo && is_comdirect_fints(&key_str) {
            if let Some(since) = self.postbox_since(connection_id, &ctx, postbox, true)? {
                connector = Box::new(super::comdirect_postbox::FintsWithPostbox::new(
                    connector, since,
                ));
            }
        } else if !demo
            && is_consorsbank_fints(&key_str)
            && let Some(since) = self.postbox_since(connection_id, &ctx, postbox, false)?
        {
            let known = self.consorsbank_known_documents(connection_id)?;
            connector = Box::new(super::comdirect_postbox::FintsWithPostbox::with_source(
                connector,
                Box::new(super::consorsbank_archive::ConsorsbankArchive::new(known)),
                since,
            ));
        }
        Ok(Arc::new(SyncSession::new(
            self.clone(),
            kind,
            connector,
            ctx,
            history,
        )))
    }

    /// `Some(oldest document date)` when this sync also fetches the comdirect
    /// PostBox (#838): switched on, client id and secret set, and due (never
    /// fetched, or `POSTBOX_DAYS` ago) or asked for now. A week of overlap
    /// covers documents dated a little before they appear; the unique
    /// `source_url` keeps them from being stored twice.
    fn postbox_since(
        &self,
        connection_id: i64,
        ctx: &ConnectContext,
        mode: PostboxMode,
        needs_api_keys: bool,
    ) -> CoreResult<Option<String>> {
        if mode == PostboxMode::Off
            || !documents_fetch_on(&*self.db()?, connection_id)?
            || !self.comdirect_postbox_enabled(connection_id)?
        {
            return Ok(None);
        }
        let api_keys: &[&str] = if needs_api_keys {
            &["comdirect.client_id", "comdirect.client_secret"]
        } else {
            &[]
        };
        for &k in api_keys {
            if let Err(e) = ctx.setting(k) {
                return if mode == PostboxMode::Now {
                    Err(e)
                } else {
                    Ok(None)
                };
            }
        }
        let last = {
            let db = self.db()?;
            Vault::setting_inner(&db, &postbox_last_key(connection_id))?
                .and_then(|d| jiff::civil::Date::strptime("%Y-%m-%d", &d).ok())
        };
        Ok(postbox_window(last, crate::dates::today(), mode))
    }
}

/// Is `key` a comdirect login via FinTS?
pub(super) fn is_comdirect_fints(key: &str) -> bool {
    ConnectorKind::fints_blz(key)
        .is_some_and(|b| super::fints_directory::COMDIRECT_BLZ.contains(&b))
}

/// Is `key` a Consorsbank login via FinTS (Online-Archiv, #1024)?
fn is_consorsbank_fints(key: &str) -> bool {
    ConnectorKind::fints_blz(key) == Some("76030080")
}

impl Vault {
    /// Stable ids (`_id<n>` of the bank's file name) of the Consorsbank
    /// archive documents already stored for this login: fetched before, or
    /// imported under the bank's file name. They are not downloaded again,
    /// which would also mark them read at the bank.
    /// Ids of the FFB Postfach documents in the vault (from `source_url`),
    /// read from the unique `source_url` index: the PDF bytes are never read.
    pub(crate) fn ffb_stored_documents(&self) -> CoreResult<std::collections::HashSet<String>> {
        let db = self.db()?;
        let prefix = super::ffb::POSTFACH_SOURCE;
        // `;` follows `:`: the range is every source_url with the prefix
        let end = format!("{};", prefix.trim_end_matches(':'));
        let mut st = db.prepare(
            "SELECT source_url FROM booking_documents
              WHERE source_url != '' AND source_url >= ?1 AND source_url < ?2",
        )?;
        let rows = st.query_map(params![prefix, end], |r| r.get::<_, String>(0))?;
        let mut stored = std::collections::HashSet::new();
        for source in rows {
            if let Some(id) = source?.strip_prefix(prefix) {
                stored.insert(id.to_string());
            }
        }
        Ok(stored)
    }

    /// Newest document date (`YYYY-MM-DD`) per account of the login (external
    /// ref), its bookings' documents included, whatever brought the document
    /// (bank, import, the user). Accounts without a dated document are missing.
    pub(crate) fn newest_document_dates(
        &self,
        connection_id: i64,
    ) -> CoreResult<HashMap<String, String>> {
        let db = self.db()?;
        // from the covering index only: the PDF bytes are never read
        let mut st = db.prepare(
            "SELECT a.external_ref, max(NULLIF(d.doc_date, ''))
               FROM booking_documents d INDEXED BY booking_documents_info
               LEFT JOIN transactions t ON t.id = d.booking_id
               JOIN accounts a ON a.id = coalesce(d.account_id, t.account_id)
              WHERE a.connection_id = ?1
              GROUP BY a.external_ref",
        )?;
        let rows = st.query_map([connection_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            if let (ext, Some(date)) = row? {
                out.insert(ext, date);
            }
        }
        Ok(out)
    }

    pub(crate) fn consorsbank_known_documents(
        &self,
        connection_id: i64,
    ) -> CoreResult<std::collections::HashSet<String>> {
        let db = self.db()?;
        // from the covering index only: the PDF bytes are never read
        let mut st = db.prepare(
            "SELECT d.file_name, d.source_url FROM booking_documents d INDEXED BY booking_documents_info
              WHERE d.account_id IN (SELECT id FROM accounts WHERE connection_id = ?1)
                 OR d.source_url LIKE 'consorsbank:archive:%'",
        )?;
        let rows = st.query_map([connection_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut known = std::collections::HashSet::new();
        for row in rows {
            let (file, source) = row?;
            if let Some(id) = source.strip_prefix(super::consorsbank_archive::SOURCE_PREFIX) {
                known.insert(id.to_string());
            } else if let Some(id) = super::consorsbank_archive::stable_id(&file) {
                known.insert(id.to_string());
            }
        }
        Ok(known)
    }
}

/// The PostBox window of a sync (see [`Vault::postbox_since`]).
pub(crate) fn postbox_window(
    last: Option<jiff::civil::Date>,
    today: jiff::civil::Date,
    mode: PostboxMode,
) -> Option<String> {
    match (mode, last) {
        (PostboxMode::Off, _) => None,
        (_, None) => Some(String::new()),
        (PostboxMode::Due, Some(d)) if crate::dates::days_between(d, today) < POSTBOX_DAYS => None,
        (_, Some(d)) => Some(crate::dates::iso(d - crate::dates::days(POSTBOX_DAYS))),
    }
}

#[uniffi::export]
impl Vault {
    /// Prepares a SEPA transfer from a FinTS account. `secret` = PIN (empty =
    /// PIN stored in the vault). `demo` simulates the bank.
    pub fn begin_transfer(
        self: Arc<Self>,
        request: SepaTransferRequest,
        secret: String,
        demo: bool,
    ) -> Result<Arc<TransferSession>, CoreError> {
        use crate::connectors::fints::sepa;
        if request.amount_cents <= 0 {
            return Err(CoreError::invalid(tr("Der Betrag muss größer als 0 sein.")));
        }
        if request.amount_cents > sepa::MAX_AMOUNT_CENTS {
            return Err(CoreError::invalid(tr(
                "Der Betrag ist größer als SEPA erlaubt (999.999.999,99 €).",
            )));
        }
        if !validate_iban(&request.recipient_iban) {
            return Err(CoreError::invalid(tr("Die Empfänger-IBAN ist ungültig.")));
        }
        if let Some(b) = request
            .recipient_bic
            .as_deref()
            .filter(|b| !b.trim().is_empty())
            && !sepa::validate_bic(b)
        {
            return Err(CoreError::invalid(tr("Die BIC ist ungültig.")));
        }
        if request.recipient_name.trim().is_empty() {
            return Err(CoreError::invalid(tr("Der Empfängername fehlt.")));
        }
        if request.purpose.chars().count() > 140 {
            return Err(CoreError::invalid(tr(
                "Der Verwendungszweck darf höchstens 140 Zeichen lang sein.",
            )));
        }
        let (connection_id, iban, owner, key_str, kind, demo) =
            self.transfer_source(request.account_id, demo)?;
        self.ensure_savings_transfer_to_own_checking(request.account_id, &request.recipient_iban)?;
        let exec_date = request
            .execution_date
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        if request.instant && exec_date.is_some() {
            return Err(CoreError::invalid(tr(
                "Echtzeitüberweisungen können nicht terminiert werden.",
            )));
        }
        if let Some(d) = &exec_date {
            let parsed = jiff::civil::Date::strptime("%Y-%m-%d", d).map_err(|_| {
                CoreError::invalid(tr("Das Ausführungsdatum ist ungültig (JJJJ-MM-TT)."))
            })?;
            if parsed <= crate::dates::today() {
                return Err(CoreError::invalid(tr(
                    "Das Ausführungsdatum muss in der Zukunft liegen.",
                )));
            }
        }
        if (request.instant || exec_date.is_some()) && matches!(kind, ConnectorKind::Bunq) {
            return Err(CoreError::invalid(tr(
                "Echtzeit- und Terminüberweisungen sind nur für FinTS-Konten möglich.",
            )));
        }
        // Reuse the sync session set-up (settings, PIN, connector state).
        let sync = self.clone().begin_sync(connection_id, secret, demo)?;
        let ctx = sync.clone_context()?;
        let job = TransferJob {
            source_iban: iban,
            source_owner: owner,
            recipient_name: request.recipient_name.trim().to_string(),
            recipient_iban: normalize_iban(&request.recipient_iban),
            recipient_bic: request
                .recipient_bic
                .filter(|b| !b.trim().is_empty())
                .map(|b| normalize_iban(&b)),
            amount_cents: request.amount_cents,
            purpose: request.purpose.trim().to_string(),
            instant: request.instant,
            execution_date: exec_date,
            end_to_end_id: new_end_to_end_id(),
        };
        Ok(Arc::new(TransferSession::new(
            self.clone(),
            make_connector_for(kind, &key_str, demo),
            ctx,
            OrderKind::Single(job),
            request.account_id,
        )))
    }

    /// Prepares a batch transfer (Sammelüberweisung, HKCCM). Validates every
    /// payment; the first faulty one aborts with its position.
    pub fn begin_batch_transfer(
        self: Arc<Self>,
        request: BatchTransferRequest,
        secret: String,
        demo: bool,
    ) -> Result<Arc<TransferSession>, CoreError> {
        use crate::connectors::fints::sepa;
        if request.payments.is_empty() {
            return Err(CoreError::invalid(tr(
                "Die Sammelüberweisung enthält keine Zahlung.",
            )));
        }
        let mut payments = Vec::with_capacity(request.payments.len());
        for (i, p) in request.payments.iter().enumerate() {
            let payment = sepa::BatchPayment {
                name: p.name.trim().to_string(),
                iban: normalize_iban(&p.iban),
                bic: p
                    .bic
                    .as_deref()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map(normalize_iban),
                amount_cents: p.amount_cents,
                purpose: p.purpose.trim().to_string(),
                end_to_end_id: new_end_to_end_id(),
            };
            sepa::validate_batch_payment(i + 1, &payment)?;
            payments.push(payment);
        }
        let total = sepa::batch_total_cents(&payments).ok_or_else(|| {
            CoreError::invalid(tr("Die Summe der Sammelüberweisung ist zu groß."))
        })?;
        let (connection_id, iban, owner, key_str, kind, demo) =
            self.transfer_source(request.account_id, demo)?;
        if !matches!(
            kind,
            ConnectorKind::VolksbankKasselGoettingen
                | ConnectorKind::Direkt1822
                | ConnectorKind::FinTsGeneric
        ) {
            return Err(CoreError::invalid(tr(
                "Sammelüberweisungen sind nur für FinTS-Konten möglich.",
            )));
        }
        // A savings account only books to own checking accounts: every payment counts (#1893).
        // The eligible IBANs are loaded once; the first foreign payment aborts with its position.
        if let Some(own) = self.savings_own_checking_ibans(request.account_id)? {
            for (i, p) in request.payments.iter().enumerate() {
                if !own.contains(&normalize_iban(&p.iban)) {
                    return Err(CoreError::invalid(trf(
                        "Zahlung {0}: {1}",
                        &[
                            &(i + 1),
                            &tr(
                                "Vom Tagesgeldkonto sind nur Umbuchungen auf eigene Girokonten möglich.",
                            ),
                        ],
                    )));
                }
            }
        }
        let exec_date = request
            .execution_date
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        if let Some(d) = &exec_date {
            let parsed = jiff::civil::Date::strptime("%Y-%m-%d", d).map_err(|_| {
                CoreError::invalid(tr("Das Ausführungsdatum ist ungültig (JJJJ-MM-TT)."))
            })?;
            if parsed <= crate::dates::today() {
                return Err(CoreError::invalid(tr(
                    "Das Ausführungsdatum muss in der Zukunft liegen.",
                )));
            }
        }
        let sync = self.clone().begin_sync(connection_id, secret, demo)?;
        let ctx = sync.clone_context()?;
        let summary = TransferJob {
            source_iban: iban.clone(),
            source_owner: owner.clone(),
            recipient_name: trf("Sammelüberweisung ({0} Zahlungen)", &[&payments.len()]),
            recipient_iban: String::new(),
            recipient_bic: None,
            amount_cents: total,
            purpose: String::new(),
            instant: false,
            execution_date: exec_date.clone(),
            end_to_end_id: new_end_to_end_id(),
        };
        let batch = BatchTransferJob {
            source_iban: iban,
            source_owner: owner,
            payments,
            batch_booking: request.batch_booking,
            execution_date: exec_date,
        };
        Ok(Arc::new(TransferSession::new(
            self.clone(),
            make_connector_for(kind, &key_str, demo),
            ctx,
            OrderKind::Batch { batch, summary },
            request.account_id,
        )))
    }

    /// Prepares creating, changing or deleting a standing order at the bank
    /// (HKCDE / HKCDN / HKCDL), confirmed with a TAN like a transfer. FinTS
    /// accounts only. Change and delete refer to a stored order by row id; the
    /// bank's order id and, for a deletion, the data to send come from the vault.
    pub fn begin_standing_order(
        self: Arc<Self>,
        request: crate::models::StandingOrderRequest,
        secret: String,
        demo: bool,
    ) -> Result<Arc<TransferSession>, CoreError> {
        use crate::models::StandingOrderAction as Action;
        let (connection_id, iban, owner, key_str, kind, demo) =
            self.transfer_source(request.account_id, demo)?;
        if !matches!(
            kind,
            ConnectorKind::VolksbankKasselGoettingen
                | ConnectorKind::Direkt1822
                | ConnectorKind::FinTsGeneric
        ) {
            return Err(CoreError::invalid(tr(
                "Daueraufträge lassen sich nur bei FinTS-Konten ändern.",
            )));
        }
        let order = match request.action {
            Action::Create | Action::Change => {
                let name = request.recipient_name.trim().to_string();
                if name.is_empty() || name.chars().count() > 70 {
                    return Err(CoreError::invalid(tr(
                        "Der Empfängername muss 1 bis 70 Zeichen lang sein.",
                    )));
                }
                let purpose = request.purpose.trim().to_string();
                if purpose.chars().count() > 140 {
                    return Err(CoreError::invalid(tr(
                        "Der Verwendungszweck darf höchstens 140 Zeichen lang sein.",
                    )));
                }
                let recipient_iban = normalize_iban(&request.recipient_iban);
                if !validate_iban(&recipient_iban) {
                    return Err(CoreError::invalid(tr("Die Empfänger-IBAN ist ungültig.")));
                }
                // Create/Change only; Delete stays possible so existing orders can be cancelled (#1893).
                self.ensure_savings_transfer_to_own_checking(request.account_id, &recipient_iban)?;
                if request.amount_cents <= 0 {
                    return Err(CoreError::invalid(tr("Der Betrag muss größer als 0 sein.")));
                }
                if request.amount_cents > crate::connectors::fints::sepa::MAX_AMOUNT_CENTS {
                    return Err(CoreError::invalid(tr(
                        "Der Betrag ist größer als SEPA erlaubt (999.999.999,99 €).",
                    )));
                }
                let today = crate::dates::today();
                let date = |d: &str| jiff::civil::Date::strptime("%Y-%m-%d", d.trim()).ok();
                let first = date(&request.first_date).ok_or_else(|| {
                    CoreError::invalid(tr("Der erste Termin ist ungültig (JJJJ-MM-TT)."))
                })?;
                if first <= today {
                    return Err(CoreError::invalid(tr(
                        "Der erste Termin muss in der Zukunft liegen.",
                    )));
                }
                let last = match request.last_date.as_deref().map(str::trim) {
                    None | Some("") => None,
                    Some(l) => {
                        let l = date(l).ok_or_else(|| {
                            CoreError::invalid(tr("Der letzte Termin ist ungültig (JJJJ-MM-TT)."))
                        })?;
                        if l < first {
                            return Err(CoreError::invalid(tr(
                                "Der letzte Termin darf nicht vor dem ersten liegen.",
                            )));
                        }
                        Some(l.to_string())
                    }
                };
                let max_day = match request.time_unit.as_str() {
                    "M" => 31,
                    "W" => 7,
                    _ => {
                        return Err(CoreError::invalid(tr(
                            "Der Rhythmus muss Monate oder Wochen sein.",
                        )));
                    }
                };
                if !(1..=99).contains(&request.interval) {
                    return Err(CoreError::invalid(tr(
                        "Der Rhythmus muss zwischen 1 und 99 liegen.",
                    )));
                }
                if !(1..=max_day).contains(&request.exec_day) {
                    return Err(CoreError::invalid(tr("Der Ausführungstag ist ungültig.")));
                }
                if !crate::standing_orders::first_date_fits(
                    first,
                    &request.time_unit,
                    request.exec_day,
                ) {
                    return Err(CoreError::invalid(tr(
                        "Die erste Ausführung passt nicht zum Ausführungstag.",
                    )));
                }
                let order_id = if request.action == Action::Change {
                    self.stored_order(&request)?.order_id
                } else {
                    String::new()
                };
                crate::connectors::StandingOrderJob {
                    action: request.action,
                    source_iban: iban,
                    source_owner: owner,
                    order_id,
                    recipient_name: name,
                    recipient_iban,
                    recipient_bic: request
                        .recipient_bic
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .map(normalize_iban),
                    amount_cents: request.amount_cents,
                    purpose,
                    first_date: first.to_string(),
                    last_date: last,
                    time_unit: request.time_unit.clone(),
                    interval: request.interval,
                    exec_day: request.exec_day,
                }
            }
            Action::Delete => {
                let o = self.stored_order(&request)?;
                if !o.can_delete {
                    return Err(CoreError::invalid(tr(
                        "Die Bank erlaubt nicht, diesen Dauerauftrag zu löschen.",
                    )));
                }
                crate::connectors::StandingOrderJob {
                    action: Action::Delete,
                    source_iban: iban,
                    source_owner: owner,
                    order_id: o.order_id,
                    recipient_name: o.recipient_name,
                    recipient_iban: o.recipient_iban,
                    recipient_bic: None,
                    amount_cents: o.amount_cents,
                    purpose: o.purpose,
                    first_date: o.first_date,
                    last_date: o.last_date,
                    time_unit: o.time_unit,
                    interval: o.interval,
                    exec_day: o.exec_day,
                }
            }
        };
        let sync = self.clone().begin_sync(connection_id, secret, demo)?;
        let ctx = sync.clone_context()?;
        Ok(Arc::new(TransferSession::new(
            self.clone(),
            make_connector_for(kind, &key_str, demo),
            ctx,
            OrderKind::Standing(order),
            request.account_id,
        )))
    }

    /// The stored order a change or deletion refers to: it must exist, belong to
    /// the account, carry the bank's order id and (for a change) be changeable.
    fn stored_order(
        &self,
        request: &crate::models::StandingOrderRequest,
    ) -> CoreResult<crate::standing_orders::StandingOrderInfo> {
        let o = request
            .order_row_id
            .map(|id| self.standing_order(id))
            .transpose()?
            .flatten()
            .filter(|o| o.account_id == request.account_id)
            .ok_or_else(|| {
                CoreError::invalid(tr(
                    "Der Dauerauftrag ist nicht mehr vorhanden. Bitte die Konten neu abrufen.",
                ))
            })?;
        if o.order_id.trim().is_empty() {
            return Err(CoreError::invalid(tr(
                "Die Bank hat für diesen Dauerauftrag keine Auftragsnummer gemeldet. Bitte in der Banking-App ändern.",
            )));
        }
        if request.action == crate::models::StandingOrderAction::Change && !o.can_change {
            return Err(CoreError::invalid(tr(
                "Die Bank erlaubt nicht, diesen Dauerauftrag zu ändern.",
            )));
        }
        Ok(o)
    }

    /// Prepares handing one file of a collection run (see
    /// `build_collection_files`) to the bank: HKDME/HKDSE and the COR1/B2B
    /// variants, confirmed with a TAN like a transfer. FinTS accounts only.
    pub fn begin_direct_debit(
        self: Arc<Self>,
        request: crate::mandates::DirectDebitRequest,
        secret: String,
        demo: bool,
    ) -> Result<Arc<TransferSession>, CoreError> {
        use crate::connectors::fints::pain008::DebitScheme;
        let plan =
            self.plan_collection(request.account_id, &request.items, &request.collection_date)?;
        // the items are one file's mandates: exactly one group, with the sequence
        // type the user saw; anything else means the mandates changed meanwhile
        let mut groups = plan.groups.into_iter();
        let group = match (groups.next(), groups.next()) {
            (Some(g), None) if g.sequence.code() == request.sequence => g,
            _ => {
                return Err(CoreError::invalid(tr(
                    "Die Mandate haben sich seit dem Erzeugen der Dateien geändert. Bitte die Dateien neu erzeugen.",
                )));
            }
        };
        let scheme = group.scheme.debit();
        if scheme == DebitScheme::B2b && !request.b2b_confirmed {
            return Err(CoreError::invalid(tr(
                "Bei Firmen-Lastschriften (B2B) muss bestätigt werden, dass die Mandate bei den Banken der Zahlungspflichtigen hinterlegt sind.",
            )));
        }
        let (connection_id, iban, _, key_str, kind, demo) =
            self.transfer_source(request.account_id, demo)?;
        if !matches!(
            kind,
            ConnectorKind::VolksbankKasselGoettingen
                | ConnectorKind::Direkt1822
                | ConnectorKind::FinTsGeneric
        ) {
            return Err(CoreError::invalid(tr(
                "Lastschriften können nur über FinTS-Konten eingereicht werden.",
            )));
        }
        let (ids, collections): (Vec<i64>, Vec<_>) = group.rows.into_iter().unzip();
        let sync = self.clone().begin_sync(connection_id, secret, demo)?;
        let ctx = sync.clone_context()?;
        let job = DebitJob {
            source_iban: iban,
            creditor_name: plan.creditor_name,
            creditor_id: plan.creditor_id,
            scheme,
            sequence: group.sequence,
            collection_date: request.collection_date,
            collections,
            batch_booking: request.batch_booking,
        };
        Ok(Arc::new(TransferSession::new(
            self.clone(),
            make_connector_for(kind, &key_str, demo),
            ctx,
            OrderKind::Debit(DebitSubmission {
                job,
                mandate_ids: ids,
            }),
            request.account_id,
        )))
    }
}

impl Vault {
    /// A savings account (Tagesgeld) only books to the user's own active checking accounts (#582, #1893).
    /// Enforced here so no front end can send it to a third party.
    fn ensure_savings_transfer_to_own_checking(
        &self,
        account_id: i64,
        recipient_iban: &str,
    ) -> CoreResult<()> {
        match self.savings_own_checking_ibans(account_id)? {
            Some(own) if !own.contains(&normalize_iban(recipient_iban)) => Err(CoreError::invalid(
                tr("Vom Tagesgeldkonto sind nur Umbuchungen auf eigene Girokonten möglich."),
            )),
            _ => Ok(()),
        }
    }

    /// `None` when `account_id` is not a savings account (or unknown: `transfer_source`
    /// reports that); otherwise the normalized IBANs of the user's own active checking accounts.
    fn savings_own_checking_ibans(
        &self,
        account_id: i64,
    ) -> CoreResult<Option<std::collections::HashSet<String>>> {
        let rows: Vec<(i64, String, String, bool)> = {
            let db = self.db()?;
            let mut stmt = db.prepare(
                "SELECT id, kind, iban, archived_unix IS NOT NULL FROM accounts WHERE deleted_ms IS NULL",
            )?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_, _>>()?
        };
        let Some((_, kind, _, _)) = rows.iter().find(|r| r.0 == account_id) else {
            return Ok(None);
        };
        if AccountKind::from_str(kind) != AccountKind::Savings {
            return Ok(None);
        }
        Ok(Some(
            rows.iter()
                .filter(|(id, k, _, archived)| {
                    *id != account_id
                        && !archived
                        && AccountKind::from_str(k) == AccountKind::Checking
                })
                .map(|(_, _, iban, _)| normalize_iban(iban))
                .collect(),
        ))
    }

    /// Debit account of a transfer: connection, IBAN, owner, connector and the
    /// gate/kind checks shared by single and batch transfers.
    #[allow(clippy::type_complexity)]
    pub(crate) fn transfer_source(
        &self,
        account_id: i64,
        demo: bool,
    ) -> CoreResult<(i64, String, String, String, ConnectorKind, bool)> {
        let (connection_id, iban, owner) = {
            let db = self.db()?;
            let row: (Option<i64>, String, String) = db
                .query_row(
                    "SELECT connection_id, iban, owner FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
                    [account_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| CoreError::NotFound {
                    what: trf("Konto {0}", &[&account_id]),
                })?;
            let cid = row
                .0
                .ok_or_else(|| CoreError::invalid(tr("Dieses Konto hat keine Bankverbindung.")))?;
            (cid, row.1, row.2)
        };
        if self.is_rah10_connection(connection_id)? {
            return Err(CoreError::invalid(tr(
                "RAH-10 unterstützt zunächst nur Kontoabrufe.",
            )));
        }
        let (key_str, login_name): (String, String) = {
            let db = self.db()?;
            db.query_row(
                "SELECT connector, login_name FROM bank_connections WHERE id = ?1",
                [connection_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        };
        let magic = crate::demo::is_magic_demo_login(&login_name);
        let demo = demo || magic;
        if !magic {
            crate::banking_gate::check_connector(&key_str)?;
        }
        let kind = ConnectorKind::from_str(&key_str)
            .ok_or_else(|| CoreError::invalid(format!("unknown connector {key_str}")))?;
        if !matches!(
            kind,
            ConnectorKind::VolksbankKasselGoettingen
                | ConnectorKind::Direkt1822
                | ConnectorKind::FinTsGeneric
                | ConnectorKind::Bunq
        ) {
            return Err(CoreError::invalid(tr(
                "Überweisungen sind nur für FinTS- und bunq-Konten möglich.",
            )));
        }
        if iban.is_empty() {
            return Err(CoreError::invalid(tr("Das Konto hat keine IBAN.")));
        }
        Ok((connection_id, iban, owner, key_str, kind, demo))
    }
}

/// A FinTS hold a fetch stored for the first time.
struct NewHold {
    account_id: i64,
    cents: i64,
    /// empty when the bank leaves it out: then any currency matches
    currency: String,
    iban: String,
    e2e: String,
}

/// The optimistic transfer bookings that a FinTS hold of this fetch stands for
/// (#3056): the bank reports a sent transfer as a hold before it books it. Only a hold
/// first stored by this fetch counts, and each one replaces at most one booking, so a
/// hold that stays listed for days cannot take a later order of the same amount.
/// A hold with an end-to-end id replaces the order with that id (also one of unclear
/// status: the hold proves the bank has it), or nothing when the id is none of ours;
/// a hold without one replaces the oldest order with the same amount, currency and
/// recipient IBAN, never one of unclear status. Holds with an id go first, so one without
/// cannot take their order. Batches wait for the bank's booking.
fn settle_by_new_holds(tx: &rusqlite::Connection, holds: Vec<NewHold>) -> CoreResult<()> {
    if holds.is_empty() {
        return Ok(());
    }
    let unclear = format!("%{}%", super::transfer_session::UNCLEAR_STATUS);
    let mut by_iban = tx.prepare_cached(
        "SELECT id FROM transactions
          WHERE account_id = ?1 AND deleted_ms IS NULL AND amount_cents = ?2
            AND counterparty_iban = ?3 AND (?5 = '' OR currency = ?5)
            AND external_id LIKE 'pending-%' AND external_id NOT LIKE 'pending-hold-%'
            AND booking_text NOT LIKE 'Sammelüberweisung%' AND booking_text NOT LIKE ?4
          ORDER BY imported_unix, id LIMIT 1",
    )?;
    let mut by_id = tx.prepare_cached(
        "SELECT id FROM transactions
          WHERE account_id = ?1 AND deleted_ms IS NULL AND external_id = ?2
            AND booking_text NOT LIKE 'Sammelüberweisung%'",
    )?;
    let (named, unnamed): (Vec<_>, Vec<_>) = holds.into_iter().partition(|h| !h.e2e.is_empty());
    for h in named.into_iter().chain(unnamed) {
        let row: Option<i64> = if h.e2e.is_empty() {
            if h.iban.is_empty() {
                continue;
            }
            by_iban
                .query_row(
                    params![h.account_id, h.cents, h.iban, unclear, h.currency],
                    |r| r.get(0),
                )
                .optional()?
        } else {
            by_id
                .query_row(params![h.account_id, format!("pending-{}", h.e2e)], |r| {
                    r.get(0)
                })
                .optional()?
        };
        if let Some(row) = row {
            crate::sync_merge::soft_delete_booking(tx, row)?;
        }
    }
    Ok(())
}

/// A bank links a card hold and its booking by no reference. So the category and note
/// the user set on a hold that `vanished` from one account go to the booking this fetch
/// stored in its place (#3232), but only when there is no doubt which: one vanished hold
/// of that amount, and one new booking of it from the hold's day to a week later. What
/// the booking already has of the user's stays.
fn take_over_hold_entries(
    tx: &rusqlite::Connection,
    vanished: &[i64],
    inserted: &HashSet<i64>,
    // LIKE pattern of the connector's open holds: never the booking
    open_like: &str,
) -> CoreResult<()> {
    let mut read = tx.prepare_cached(
        "SELECT account_id, amount_cents, currency, booking_date,
                category_source = 'manual' OR note <> ''
           FROM transactions WHERE id = ?1",
    )?;
    let holds = vanished
        .iter()
        .map(|&id| {
            read.query_row([id], |r| {
                Ok((
                    id,
                    r.get::<_, i64>(0)?,
                    (r.get::<_, i64>(1)?, r.get::<_, String>(2)?),
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (hold, account, amount, date, has_entries) in &holds {
        if !has_entries || holds.iter().filter(|h| h.2 == *amount).count() != 1 {
            continue;
        }
        let booked: Vec<i64> = tx
            .prepare_cached(
                "SELECT id FROM transactions
                  WHERE account_id = ?1 AND amount_cents = ?2 AND currency = ?3 AND deleted_ms IS NULL
                    AND external_id NOT LIKE 'pending-%' AND external_id NOT LIKE 'advanzia-hold-%'
                    AND external_id NOT LIKE ?5 ESCAPE '\\'
                    AND booking_date BETWEEN ?4 AND date(?4, '+7 days')",
            )?
            .query_map(params![account, amount.0, amount.1, date, open_like], |r| {
                r.get(0)
            })?
            .filter(|id| id.as_ref().map_or(true, |id| inserted.contains(id)))
            .collect::<Result<_, _>>()?;
        let [booking] = booked[..] else { continue };
        // SET expressions see the old values of the booking
        const TAKE: &str = "transactions.category_source <> 'manual' AND h.category_source = 'manual' AND h.category_id IS NOT NULL";
        tx.execute(
            &format!(
                "UPDATE transactions SET
                    note = CASE WHEN transactions.note = '' THEN h.note ELSE transactions.note END,
                    note_ms = CASE WHEN transactions.note = '' AND h.note <> '' THEN h.note_ms ELSE transactions.note_ms END,
                    category_id = CASE WHEN {TAKE} THEN h.category_id ELSE transactions.category_id END,
                    category_ms = CASE WHEN {TAKE} THEN h.category_ms ELSE transactions.category_ms END,
                    rule_id = CASE WHEN {TAKE} THEN NULL ELSE transactions.rule_id END,
                    category_source = CASE WHEN {TAKE} THEN 'manual' ELSE transactions.category_source END
                   FROM (SELECT note, note_ms, category_id, category_ms, category_source
                           FROM transactions WHERE id = ?2) AS h
                  WHERE transactions.id = ?1"
            ),
            params![booking, hold],
        )?;
        // an adopted import may be split: no category of its own next to the parts (#1662)
        crate::planning::enforce_split_rules_for(tx, booking)?;
    }
    Ok(())
}

impl Vault {
    /// Optimistic booking after a confirmed transfer. It disappears as soon
    /// as the bank's own booking for it arrives in a sync.
    pub(crate) fn record_pending_transfer(
        &self,
        account_id: i64,
        job: &TransferJob,
        booking_text: &str,
    ) -> CoreResult<()> {
        let db = self.db()?;
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, value_date, amount_cents, currency,
                     counterparty, counterparty_iban, purpose, booking_text)
             VALUES (?1, ?2, ?3, ?3, ?4, 'EUR', ?5, ?6, ?7, ?8)",
            params![
                account_id,
                format!("pending-{}", job.end_to_end_id),
                today(),
                -job.amount_cents,
                job.recipient_name,
                job.recipient_iban,
                job.purpose,
                booking_text
            ],
        )?;
        Vault::apply_rules_inner(&db, true)?;
        Ok(())
    }
}

impl Vault {
    /// After a confirmed batch transfer: scheduled ones go to "Geplant", the
    /// rest become optimistic bookings (one for the sum or one per payment).
    pub(crate) fn record_batch_transfer(
        &self,
        account_id: i64,
        batch: &BatchTransferJob,
        summary: &TransferJob,
    ) -> CoreResult<()> {
        if batch.execution_date.is_some() {
            return self.record_batch_planned(account_id, batch, summary);
        }
        self.record_batch_pending(account_id, batch, summary, "(vorgemerkt)")
    }

    fn record_batch_planned(
        &self,
        account_id: i64,
        batch: &BatchTransferJob,
        summary: &TransferJob,
    ) -> CoreResult<()> {
        if batch.batch_booking {
            return self.record_planned_transfer(account_id, summary);
        }
        for p in &batch.payments {
            self.record_planned_transfer(account_id, &payment_job(batch, p))?;
        }
        Ok(())
    }

    pub(crate) fn record_batch_pending(
        &self,
        account_id: i64,
        batch: &BatchTransferJob,
        summary: &TransferJob,
        state: &str,
    ) -> CoreResult<()> {
        if batch.batch_booking {
            return self.record_pending_transfer(
                account_id,
                summary,
                &format!("Sammelüberweisung {state}"),
            );
        }
        for p in &batch.payments {
            self.record_pending_transfer(
                account_id,
                &payment_job(batch, p),
                &format!("Überweisung {state}"),
            )?;
        }
        Ok(())
    }
}

impl Vault {
    /// After the bank accepted a collection: shows it under "Geplant" (as
    /// incoming, one sum or one line per collection) and advances the
    /// mandates (`RCUR` next; after `FNAL` they are switched off).
    pub(crate) fn record_direct_debit(
        &self,
        account_id: i64,
        d: &DebitSubmission,
    ) -> CoreResult<()> {
        use crate::connectors::fints::pain008::SequenceType;
        let job = &d.job;
        let db = self.db()?;
        // all or nothing: a half-recorded run would offer the same mandates again
        let tx = db.unchecked_transaction()?;
        let plan = |e2e: &str, name: &str, iban: &str, cents: i64, purpose: &str| {
            Vault::insert_planned_debit(
                &tx,
                account_id,
                e2e,
                &job.collection_date,
                name,
                iban,
                cents,
                purpose,
            )
        };
        if job.batch_booking {
            let total: i64 = job.collections.iter().map(|c| c.amount_cents).sum();
            let first = job.collections.first().map(|c| c.end_to_end_id.as_str());
            plan(
                &format!("{}-SUM", first.unwrap_or("GC")),
                &trf(
                    "Lastschrift-Einzug ({0} Lastschriften)",
                    &[&job.collections.len()],
                ),
                "",
                total,
                "",
            )?;
        } else {
            for c in &job.collections {
                plan(
                    &c.end_to_end_id,
                    &c.debtor_name,
                    &c.debtor_iban,
                    c.amount_cents,
                    &c.purpose,
                )?;
            }
        }
        for id in &d.mandate_ids {
            tx.execute(
                "UPDATE mandates SET last_collected = ?2 WHERE id = ?1
                   AND (last_collected IS NULL OR last_collected < ?2)",
                params![id, job.collection_date],
            )?;
            if job.sequence == SequenceType::Final {
                // the switch-off is an edit: the stamp lets a vault merge carry it over
                tx.execute(
                    "UPDATE mandates SET active = 0, updated_ms = ?2 WHERE id = ?1",
                    params![id, crate::dates::now_ms()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// One payment of a batch as a single-transfer job (for per-payment bookings).
fn payment_job(
    batch: &BatchTransferJob,
    p: &crate::connectors::fints::sepa::BatchPayment,
) -> TransferJob {
    TransferJob {
        source_iban: batch.source_iban.clone(),
        source_owner: batch.source_owner.clone(),
        recipient_name: p.name.clone(),
        recipient_iban: p.iban.clone(),
        recipient_bic: p.bic.clone(),
        amount_cents: p.amount_cents,
        purpose: p.purpose.clone(),
        instant: false,
        execution_date: batch.execution_date.clone(),
        end_to_end_id: p.end_to_end_id.clone(),
    }
}

/// `deleted` is a deleted account of this connection with `acc`'s external
/// ref: a duplicate the user removed because the connector had not taken over
/// the imported account. Only that case is handled: a live imported account
/// (`moneymoney-db:`) with the same IBAN and currency, parked on a PSD2
/// connection that never synced. The deleted row moves aside (its key gets a
/// suffix) and the imported one takes its place; it is stamped as created now,
/// so on other devices it wins over the deletion of that key. Any other
/// deleted account keeps its key and its fate (stays deleted or is revived).
fn adopt_past_deleted_twin(
    tx: &rusqlite::Connection,
    connection_id: i64,
    deleted: i64,
    acc: &RemoteAccount,
) -> CoreResult<Option<i64>> {
    let iban = crate::iban::normalize_iban(&acc.iban);
    if iban.is_empty() {
        return Ok(None);
    }
    // Only the connection's own row under this key (not an unlinked account
    // `adopt_unlinked` found, which keeps its key).
    let own: bool = tx.query_row(
        // includes soft-deleted rows
        "SELECT connection_id IS ?1 AND external_ref = ?2 FROM accounts WHERE id = ?3",
        params![connection_id, acc.external_ref, deleted],
        |r| r.get(0),
    )?;
    if !own {
        return Ok(None);
    }
    let currency = acc.currency.trim().to_uppercase();
    let twin: Option<i64> = tx
        .query_row(
            "SELECT a.id FROM accounts a JOIN bank_connections c ON c.id = a.connection_id
              WHERE a.deleted_ms IS NULL AND a.external_ref LIKE 'moneymoney-db:%'
                AND upper(replace(a.iban, ' ', '')) = ?1
                AND (?2 = '' OR upper(a.currency) IN ('', ?2))
                AND c.id <> ?3 AND c.connector LIKE 'enablebanking%' AND c.last_sync_unix IS NULL
              ORDER BY (upper(a.currency) <> ?2), a.id LIMIT 1",
            params![iban, currency, connection_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(twin) = twin else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE accounts SET external_ref = ?1 WHERE id = ?2",
        params![format!("{}#deleted-{deleted}", acc.external_ref), deleted],
    )?;
    tx.execute(
        "UPDATE accounts SET connection_id = ?1, external_ref = ?2, created_ms = ?3 WHERE id = ?4",
        params![
            connection_id,
            acc.external_ref,
            crate::dates::now_ms(),
            twin
        ],
    )?;
    Ok(Some(twin))
}

/// Links an unconnected stored account to `connection_id` when it alone matches the
/// remote one by account number / IBAN (ignoring spaces and leading zeros) or is
/// the single unlinked depot of the same bank while the fetch has at most one depot
/// (`fetched_depots`; several depots are matched by number only, #2112).
/// Sets `connection_id`, `external_ref` and `kind`;
/// a stored Festgeld or Bausparvertrag stays one when the bank reports Savings (#1002, #1630).
/// A new kind brings its symbol (unless the user picked one) and its section along, as in
/// `store_fetch`: that later update sees the kind already set and would skip both.
fn adopt_unlinked(
    tx: &rusqlite::Connection,
    connection_id: i64,
    bank_name: &str,
    acc: &RemoteAccount,
    fetched_depots: usize,
) -> CoreResult<Option<i64>> {
    let norm = |x: &str| {
        x.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .trim_start_matches('0')
            .to_uppercase()
    };
    let mut st = tx.prepare(
        // includes soft-deleted rows
        // never one in another currency, as in `adopt_account` (#2283)
        "SELECT id, IFNULL(iban,''), IFNULL(account_number,''), name, IFNULL(bank_name,'') FROM accounts
          WHERE connection_id IS NULL
            AND (?1 = '' OR upper(IFNULL(currency, '')) IN ('', ?1))",
    )?;
    let rows: Vec<(i64, String, String, String, String)> = st
        .query_map([acc.currency.trim().to_uppercase()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    drop(st);
    let ours = [
        norm(&acc.iban),
        norm(&acc.account_number),
        norm(&acc.external_ref),
    ];
    let matches: Vec<i64> = rows
        .iter()
        .filter(|(_, iban, num, _, _)| {
            [norm(iban), norm(num)]
                .iter()
                .any(|f| !f.is_empty() && ours.contains(f))
        })
        .map(|r| r.0)
        .collect();
    // several stored accounts fit (one IBAN twice, or one number without leading zeros
    // for a depot and its cash account): no guess, as in `adopt_account` (#2283)
    let mut found = match matches.as_slice() {
        [only] => Some(*only),
        _ => None,
    };
    // several depots in this fetch: the name says nothing about which one it is (#2112)
    if matches.is_empty()
        && fetched_depots <= 1
        && (acc.kind == AccountKind::Brokerage || acc.name.to_lowercase().contains("depot"))
    {
        let same_bank = |b: &str| b.eq_ignore_ascii_case(bank_name);
        let depots: Vec<i64> = rows
            .iter()
            .filter(|(_, _, _, name, bank)| {
                name.to_lowercase().contains("depot") && same_bank(bank)
            })
            .map(|r| r.0)
            .collect();
        if let [only] = depots.as_slice() {
            found = Some(*only);
        }
    }
    if let Some(id) = found {
        // a deleted account that stays deleted keeps its sync key
        if crate::sync_merge::fetch_keeps_account_deleted(tx, connection_id, id)? {
            return Ok(found);
        }
        tx.execute(
            "UPDATE accounts SET connection_id = ?1, external_ref = ?2 WHERE id = ?3",
            params![connection_id, acc.external_ref, id],
        )?;
        let (stored, picked): (String, bool) = tx.query_row(
            "SELECT kind, kind_ms > 0 FROM accounts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // like in the update of linked accounts in `store_fetch`: a kind the
        // user picked stays (#2164)
        let kept = picked
            || (acc.kind == AccountKind::Savings
                && matches!(stored.as_str(), "time_deposit" | "building_savings"));
        if !kept && stored != acc.kind.as_str() {
            let (group, sym, order) = group_for(acc.kind);
            let gid = Vault::ensure_group(tx, group, sym, order)?;
            tx.execute(
                // a symbol the user picked (symbol_ms > 0) stays
                "UPDATE accounts SET kind = ?1, sf_symbol = CASE WHEN symbol_ms > 0 THEN sf_symbol ELSE ?2 END,
                        group_id = ?3 WHERE id = ?4",
                params![acc.kind.as_str(), acc.kind.sf_symbol(), gid, id],
            )?;
            // a history imported while it was another kind counts now (#578)
            crate::depot_values::rebuild(tx, id, None)?;
        }
    }
    Ok(found)
}

/// The kind a fetched account has after the fetch: the one picked in the app
/// (`kind_ms > 0`, kept by the fetch, #2164), otherwise the one the bank reports.
fn kept_kind(
    conn: &rusqlite::Connection,
    id: i64,
    fetched: AccountKind,
) -> CoreResult<AccountKind> {
    let picked: Option<String> = conn.query_row(
        "SELECT CASE WHEN kind_ms > 0 THEN kind END FROM accounts WHERE id = ?1",
        [id],
        |r| r.get(0),
    )?;
    Ok(picked.map_or(fetched, |k| AccountKind::from_str(k.as_str())))
}

fn is_amex_name(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("amex") || l.contains("american express")
}

/// `open_card_balance` of an account's live bookings in the account's own currency;
/// `None` without matching bookings.
pub(crate) fn card_open_balance(
    conn: &rusqlite::Connection,
    account_id: i64,
) -> CoreResult<Option<i64>> {
    card_open_balance_until(conn, account_id, None)
}

/// As [`card_open_balance`], from the bookings up to `until` (inclusive) only: the open amount
/// at the end of that day. The histories end today, a purchase dated later is no part of it.
pub(crate) fn card_open_balance_until(
    conn: &rusqlite::Connection,
    account_id: i64,
    until: Option<&str>,
) -> CoreResult<Option<i64>> {
    let mut st = conn.prepare_cached(&format!(
        "SELECT substr(t.booking_date, 1, 10), t.amount_cents, t.counterparty || ' ' || t.purpose || ' ' || t.booking_text,
                {PENDING_SQL}
         FROM transactions t JOIN accounts a ON a.id = t.account_id
         WHERE t.account_id = ?1 AND t.deleted_ms IS NULL AND (?2 IS NULL OR t.booking_date < date(?2, '+1 day'))
           AND (t.currency = '' OR upper(t.currency) = upper(a.currency))
         ORDER BY t.booking_date, t.id"
    ))?;
    let mut rows = st.query(params![account_id, until])?;
    let mut booked = Vec::new();
    let mut pending = None;
    while let Some(row) = rows.next()? {
        let amount: i64 = row.get(1)?;
        if row.get::<_, bool>(3)? {
            // Even older holds stay open until the sync clears them. They neither pay
            // a bill nor belong to a settled cycle, regardless of their booking text.
            *pending.get_or_insert(0) += i128::from(amount);
        } else {
            booked.push((row.get(0)?, amount, row.get(2)?));
        }
    }
    Ok(open_card_balance_with_pending(&booked, pending))
}

/// Words of a credit on a card account that pays the card's bill. Only for credits on card
/// accounts: elsewhere these words mean other things. No bare „Zahlung erhalten“: a
/// merchant refund can read so and must not end the open billing cycle.
const CARD_SETTLEMENT_WORDS: [&str; 7] = [
    "KARTENABRECHNUNG",
    "LASTSCHRIFT",
    "AUSGLEICH",
    // Amex: „Zahlung/Überweisung erhalten Besten Dank“
    "ZAHLUNG/ÜBERWEISUNG ERHALTEN",
    "ZAHLUNG/UEBERWEISUNG ERHALTEN",
    // comdirect until 2025: „SUMME MONATSABRECHNUNG VISA“ (#3112)
    "MONATSABRECHNUNG VISA",
    // Consorsbank (#3270)
    "MONATLICHE ABRECHNUNG HAUPTKREDITKARTE",
];

/// A booking on a credit card account that settles the card's bill: a credit with one of
/// the `CARD_SETTLEMENT_WORDS` in `text` (counterparty, purpose and booking text). The open
/// card balance and the settlement pairs (`vault/transfer_pairs.rs`, #3112) share it.
pub(crate) fn is_card_settlement(amount_cents: i64, text: &str) -> bool {
    let t = text.to_uppercase();
    amount_cents > 0 && CARD_SETTLEMENT_WORDS.iter().any(|w| t.contains(w))
}

/// Open card balance (negative = owed) from booked rows sorted by booking date.
pub(crate) fn open_card_balance(rows: &[(String, i64, String)]) -> Option<i64> {
    open_card_balance_with_pending(rows, None)
}

/// Within a day, insertion order cannot tell which purchases the statement covers (#3420).
/// Treat settlement credits as closing the previous days. Include the current day in
/// that cycle only if the combined balance is exactly zero. Otherwise keep its entire
/// non-settlement net open: the fetch may have missed part of the previous cycle.
fn open_card_balance_with_pending(
    rows: &[(String, i64, String)],
    pending: Option<i128>,
) -> Option<i64> {
    if rows.is_empty() && pending.is_none() {
        return None;
    }
    let mut open = 0_i128;
    for day in rows.chunk_by(|a, b| a.0 == b.0) {
        let (mut settlements, mut net) = (0_i128, 0_i128);
        for (_, amount, text) in day {
            if *amount > 0 && is_card_settlement(*amount, text) {
                settlements += i128::from(*amount);
            } else {
                net += i128::from(*amount);
            }
        }
        open = if settlements == 0 {
            open + net
        } else if open + net + settlements == 0 {
            0
        } else {
            net
        };
    }
    open += pending.unwrap_or_default();
    // Saturate only the final amount. Earlier cycles can exceed i64 and still settle in full.
    Some(open.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
}

fn requires_full_account_sync(reference: &str) -> bool {
    reference.starts_with("moneymoney-db:")
}

/// The ref a single-account sync filters on (#1417). An account still under
/// a MoneyMoney ref – imported and not yet taken over, or marked by
/// "Abrufweg umstellen" (`moneymoney-db:switch:…`) – is not known to the bank
/// under it: filtering on it would drop everything and report success with 0
/// bookings. Only a sync of the whole login takes such an account over, so
/// it gets one (`None`). An archived or excluded account is refused as for a
/// single-account sync, before it would turn into a full one.
pub(super) fn single_account_ref(
    ext: String,
    skipped: impl FnOnce() -> CoreResult<Vec<String>>,
) -> CoreResult<Option<String>> {
    if !requires_full_account_sync(&ext) {
        return Ok(Some(ext));
    }
    let unmarked = ext.strip_prefix(crate::vault::connections::SWITCH_MARK);
    let skipped = skipped()?;
    if skipped.contains(&ext) || unmarked.is_some_and(|u| skipped.iter().any(|s| s == u)) {
        return Err(CoreError::invalid(tr(
            "Dieses Konto ist archiviert oder vom Abruf ausgenommen.",
        )));
    }
    Ok(None)
}
