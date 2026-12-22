//! Search expression of a bank or offline loan account (#3376), in the rule syntax of a manual
//! loan's. A manual loan keeps its own in `loan_terms`; a row there makes an account a manual
//! loan, so the others get this table. Bookings it matches are linked like a manual loan's
//! (`link_by_rules`); the bank's balance stays. When vaults are merged, the row with the newer
//! `updated_ms` wins; a cleared expression travels too.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::conditions::require_loan;
use super::{compile_expr, is_manual_loan, load_setup};
use crate::error::{CoreError, CoreResult};
use crate::i18n::tr;
use crate::schema::has_table;
use crate::vault::Vault;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS loan_match_rules (
    account_id  INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    match_expr  TEXT    NOT NULL DEFAULT '', -- search expression in rule syntax ('' = none)
    updated_ms  INTEGER NOT NULL DEFAULT 0
);";

/// Writes a row unless the stored one is as new or newer (equal stamps keep the own row).
const TAKE_NEWER: &str = "
INSERT INTO loan_match_rules(account_id, match_expr, updated_ms) VALUES (?1, ?2, ?3)
ON CONFLICT(account_id) DO UPDATE SET match_expr = excluded.match_expr,
    updated_ms = excluded.updated_ms
 WHERE excluded.updated_ms > loan_match_rules.updated_ms";

fn stored(conn: &Connection, account_id: i64) -> CoreResult<Option<(String, i64)>> {
    Ok(conn
        .query_row(
            "SELECT match_expr, updated_ms FROM loan_match_rules WHERE account_id = ?1",
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Hands the expression of a twin folded into its bank account on to the bank account by the
/// rule of the merge; the twin keeps no row.
pub(crate) fn pass_on(conn: &Connection, from: i64, to: i64) -> CoreResult<()> {
    let rule = stored(conn, from)?;
    // first: with the expression on both accounts every booking would match two loans
    conn.execute("DELETE FROM loan_match_rules WHERE account_id = ?1", [from])?;
    if let Some((expr, ms)) = rule
        && conn.execute(TAKE_NEWER, params![to, expr, ms])? > 0
    {
        drop_rule_links(conn, to)?;
        super::apply_loan_rules(conn)?;
    }
    Ok(())
}

/// Takes over the expressions of an attached vault (`other`). An account that is a folded twin
/// here hands its row to the bank account, as the terms do. The caller applies the rules once
/// the manual loans are there too: a booking two loans match must stay open.
pub(crate) fn merge_attached(conn: &Connection, acc_map: &HashMap<i64, i64>) -> CoreResult<()> {
    if !has_table(conn, "other", "loan_match_rules")? {
        return Ok(());
    }
    let rows: Vec<(i64, String, i64)> = conn
        .prepare("SELECT account_id, match_expr, updated_ms FROM other.loan_match_rules")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (oid, expr, ms) in rows {
        if let Some(&mapped) = acc_map.get(&oid) {
            let id = crate::sync_merge::twins::folded_into(conn, mapped)?.unwrap_or(mapped);
            // a newer expression from the other device: this one's rule links go, the new
            // expression links again (Codex 21.12.2026)
            if conn.execute(TAKE_NEWER, params![id, expr, ms])? > 0 {
                drop_rule_links(conn, id)?;
            }
        }
    }
    Ok(())
}

/// The links a loan's expression made (whole bookings); hand-made links and parts stay.
fn drop_rule_links(conn: &Connection, account_id: i64) -> CoreResult<()> {
    conn.execute(
        "DELETE FROM loan_links WHERE loan_account_id = ?1 AND part_uuid = '' AND source = 'rule'",
        [account_id],
    )?;
    Ok(())
}

#[uniffi::export]
impl Vault {
    /// The search expression of a loan account ("" = none); a manual loan's comes from its setup.
    pub fn loan_match_expr(&self, account_id: i64) -> Result<String, CoreError> {
        let db = self.db()?;
        require_loan(&db, account_id)?;
        if is_manual_loan(&db, account_id)? {
            return Ok(load_setup(&db, account_id)?
                .map(|s| s.match_expr)
                .unwrap_or_default());
        }
        Ok(stored(&db, account_id)?.map(|s| s.0).unwrap_or_default())
    }

    /// Stores the search expression of a bank or offline loan account; "" clears it. A manual
    /// loan's is part of its setup. Unchanged values write nothing; the links are derived anew either way.
    pub fn set_loan_match_expr(
        &self,
        account_id: i64,
        match_expr: String,
    ) -> Result<(), CoreError> {
        let expr = match_expr.trim().to_string();
        compile_expr(&expr)?;
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        require_loan(&tx, account_id)?;
        if is_manual_loan(&tx, account_id)? {
            return Err(CoreError::invalid(tr(
                "Der Suchausdruck eines manuellen Darlehens steht in dessen Einstellungen.",
            )));
        }
        let old = stored(&tx, account_id)?;
        // an unchanged value writes nothing, but its links are derived anew (a link made under an
        // earlier matching rule goes)
        if !old.as_ref().map_or(expr.is_empty(), |o| o.0 == expr) {
            let stamp = old.map_or(0, |o| o.1 + 1).max(crate::dates::now_ms());
            tx.execute(
                "INSERT INTO loan_match_rules(account_id, match_expr, updated_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id) DO UPDATE SET match_expr = ?2, updated_ms = ?3",
                params![account_id, expr, stamp],
            )?;
        }
        // the expression changed: re-derive this loan's rule links
        tx.execute(
            "DELETE FROM loan_links WHERE loan_account_id = ?1 AND part_uuid = '' AND source = 'rule'",
            [account_id],
        )?;
        super::apply_loan_rules(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "match_rule_tests.rs"]
mod tests;
