//! MoneyStats CSV export: every account of the budget app in one comma CSV.
//!
//! Parsed by the generic CSV import ([`super::moneymoney_import`]), which calls
//! in here for what differs: „Konto“ names the source account (not a
//! counterparty IBAN), „Titel“ names the booking, „Verwendung“ is the purpose,
//! and balance rows and planned bookings are no bookings. An import fills one
//! account, so [`select_account`] keeps the rows of one source account.

use rusqlite::{Connection, OptionalExtension};

use super::moneymoney_import::{Field, MmRow, account_name_from_file};
use crate::error::{CoreError, CoreResult};
use crate::i18n::trf;

/// Columns of the export beyond those the generic CSV import maps.
pub(super) struct Layout {
    konto: Option<usize>,
    titel: Option<usize>,
    today: String,
}

impl Layout {
    /// Recognises the export by its normalised headers and fixes the column
    /// mapping of the generic import. `None` = another format.
    pub(super) fn detect(headers: &[String], cols: &mut [Option<Field>]) -> Option<Self> {
        let col = |name: &str| headers.iter().position(|h| h == name);
        col("zahlungsstatus")?;
        let titel = Some(col("titel")?);
        let konto = col("konto");
        if let Some(i) = konto {
            cols[i] = None;
        }
        if let Some(i) = col("verwendung") {
            cols[i] = Some(Field::Purpose);
        }
        Some(Self {
            konto,
            titel,
            today: crate::dates::today_iso(),
        })
    }

    /// Fills in the source account and the booking title. `false` = drop the
    /// row: not a booking ([`is_booking`]) and no source account. A row of a
    /// known account stays until [`select_account`] has chosen the account,
    /// so an account with only a balance row still counts as one of the file.
    pub(super) fn complete(&self, row: &mut MmRow, cells: &[String]) -> bool {
        let cell = |c: Option<usize>| {
            c.and_then(|i| cells.get(i))
                .map(|s| crate::text::clean_bank_text(s.trim()))
                .unwrap_or_default()
        };
        row.source_account = cell(self.konto);
        if row.name.is_empty() {
            row.name = cell(self.titel);
        }
        !row.source_account.is_empty() || is_booking(row, &self.today)
    }
}

/// Not a balance row (amount 0) nor a planned booking after `today`.
fn is_booking(row: &MmRow, today: &str) -> bool {
    row.amount_cents != 0 && row.booking_date.as_str() <= today
}

/// Keeps the bookings of one source account: the one named like the target
/// account, else like the file („Gemeinsam.txt“), else the only one. Rows
/// without a source account (every other format) pass unchanged.
pub(super) fn select_account(
    conn: &Connection,
    rows: Vec<MmRow>,
    file_name: &str,
    target: Option<i64>,
) -> CoreResult<Vec<MmRow>> {
    let rows = select_source_account(conn, rows, file_name, target)?;
    only_target_currency(conn, rows, target)
}

/// A file with several currencies (Outbank's PayPal export holds EUR, USD, GBP, …
/// of one account): into a target account only the rows of its currency, so the
/// same file can be imported into each currency account in turn.
fn only_target_currency(
    conn: &Connection,
    rows: Vec<MmRow>,
    target: Option<i64>,
) -> CoreResult<Vec<MmRow>> {
    let Some(id) = target else { return Ok(rows) };
    let Some(currency) = conn
        .query_row(
            "SELECT currency FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(rows);
    };
    let named = |r: &MmRow| r.currency.eq_ignore_ascii_case(&currency);
    // A file with no row naming the account's currency is imported as it is (#2884): its
    // bookings keep their currency and never match the bank's. A row without a currency
    // does not count as one in the account's: it would let the named rows fall out
    // (Codex 21.12.2026).
    if !rows.iter().any(named) {
        return Ok(rows);
    }
    Ok(rows
        .into_iter()
        .filter(|r| r.currency.is_empty() || named(r))
        .collect())
}

fn select_source_account(
    conn: &Connection,
    rows: Vec<MmRow>,
    file_name: &str,
    target: Option<i64>,
) -> CoreResult<Vec<MmRow>> {
    let mut names: Vec<&str> = rows.iter().map(|r| r.source_account.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    if names.iter().all(|n| n.is_empty()) {
        return Ok(rows);
    }
    let target_name = match target {
        Some(id) => conn
            .query_row(
                "SELECT name FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?,
        None => None,
    };
    let stem = account_name_from_file(file_name);
    let stem = stem.strip_suffix(" (Import)").unwrap_or(&stem);
    let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
    let pick = [target_name.as_deref(), Some(stem)]
        .into_iter()
        .flatten()
        .find_map(|want| names.iter().find(|n| same(n, want)))
        .or((names.len() == 1).then(|| &names[0]))
        .map(|n| n.to_string());
    let Some(pick) = pick else {
        return Err(CoreError::invalid(trf(
            "Die Datei enthält Buchungen mehrerer Konten: {0}. Wählen Sie als Ziel ein Konto mit einem dieser Namen oder benennen Sie die Datei nach einem davon (z. B. „{1}.txt“).",
            &[&names.join(", "), &names[0]],
        )));
    };
    let today = crate::dates::today_iso();
    let rows: Vec<MmRow> = rows
        .into_iter()
        .filter(|r| r.source_account == pick && is_booking(r, &today))
        .collect();
    if rows.is_empty() {
        return Err(CoreError::invalid(trf(
            "Die Datei enthält für das Konto „{0}“ keine Buchungen.",
            &[&pick],
        )));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::moneymoney_import::parse_export;
    use crate::vault::Vault;

    fn vault() -> (crate::test_support::TempDir, Arc<Vault>) {
        let dir = crate::test_support::TempDir::new("moneystats");
        let path = dir.join("v.db");
        let v = Vault::open(path.to_string_lossy().to_string(), vec![5u8; 32]).unwrap();
        (dir, v)
    }

    /// Synthetic export: two accounts, „Betrag“/„Währung“ twice, a balance
    /// row, a planned booking and two identical bookings.
    const CSV: &str = "\"Konto\",\"Datum\",\"Betrag\",\"Währung\",\"Kontostand\",\"Währung\",\"Titel\",\"Empfänger\",\"Verwendung\",\"Kategorie\",\"Notiz\",\"Tags\",\"Betrag\",\"Währung\",\"Wechselkurs\",\"Zahlungsstatus\",\"Markierung\"
\"Haushalt\",\"02.01.2024\",\"-12,34\",\"EUR\",\"0,00\",\"EUR\",\"Lebensmittel\",\"\",\"Wochenmarkt\",\"Essen\",\"Obst\",\"\",\"-12,34\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
\"Haushalt\",\"03.01.2024\",\"100,00\",\"EUR\",\"0,00\",\"EUR\",\"Umbuchung\",\"\",\"Reise\",\"Umbuchung\",\"\",\"\",\"100,00\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
\"Haushalt\",\"03.01.2024\",\"100,00\",\"EUR\",\"0,00\",\"EUR\",\"Umbuchung\",\"\",\"Reise\",\"Umbuchung\",\"\",\"\",\"100,00\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
\"Reise\",\"03.01.2024\",\"-200,00\",\"EUR\",\"0,00\",\"EUR\",\"Umbuchung\",\"\",\"Haushalt\",\"Umbuchung\",\"\",\"\",\"-200,00\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
\"Reise\",\"06.01.2024\",\"0,00\",\"EUR\",\"1234,56\",\"EUR\",\"Kontostand\",\"\",\"\",\"\",\"\",\"\",\"0,00\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
\"Haushalt\",\"01.01.2999\",\"-9,99\",\"EUR\",\"0,00\",\"EUR\",\"Abo\",\"\",\"Geplant\",\"Freizeit\",\"\",\"\",\"-9,99\",\"EUR\",\"1,00\",\"bezahlt\",\"\"
";

    #[test]
    fn maps_columns_and_keeps_rows_until_the_account_is_chosen() {
        // balance and planned rows stay until the account is chosen
        let rows = parse_export(CSV.as_bytes()).unwrap();
        assert_eq!(rows.len(), 6);
        let r = &rows[0];
        assert_eq!(r.source_account, "Haushalt");
        assert_eq!(r.booking_date, "2024-01-02");
        assert_eq!(r.amount_cents, -1234);
        assert_eq!(r.currency, "EUR");
        assert_eq!(r.name, "Lebensmittel"); // „Titel“ stands in for the empty payee
        assert_eq!(r.purpose, "Wochenmarkt");
        assert_eq!(r.category_path(), vec!["Essen".to_string()]);
        assert_eq!(r.note, "Obst");
        assert_eq!(r.iban, ""); // „Konto“ is the source account, never an IBAN
    }

    #[test]
    fn imports_the_rows_of_one_account() {
        let (_dir, v) = vault();
        let data = || CSV.as_bytes().to_vec();
        // several accounts and nothing names one: refused, nothing stored
        let err = v
            .preview_moneymoney_import(data(), "export.txt".into(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Haushalt, Reise"), "{err}");
        assert!(
            v.import_moneymoney_data(data(), "export.txt".into(), None, true, true)
                .is_err()
        );

        // the file name picks the account; identical rows are both kept
        let a = v
            .import_moneymoney_data(data(), "Haushalt.txt".into(), None, true, true)
            .unwrap();
        assert_eq!((a.total_rows, a.imported), (3, 3));

        // the target account's name picks it too; a re-import adds nothing
        v.db()
            .unwrap()
            .execute(
                "UPDATE accounts SET name = 'Haushalt' WHERE id = ?1",
                [a.account_id],
            )
            .unwrap();
        let p = v
            .preview_moneymoney_import(data(), "export.txt".into(), Some(a.account_id))
            .unwrap();
        assert_eq!((p.total_rows, p.new_bookings), (3, 0));

        let b = v
            .import_moneymoney_data(data(), "reise.txt".into(), None, true, true)
            .unwrap();
        assert_eq!((b.imported, b.balance_cents), (1, -20000));
    }

    #[test]
    fn an_account_with_only_a_balance_row_is_still_an_account_of_the_file() {
        let (_dir, v) = vault();
        let csv = CSV.replace("\"Reise\",\"06.01.2024\"", "\"Bar\",\"06.01.2024\"");
        let data = || csv.as_bytes().to_vec();
        // „Bar“ holds only its balance: the file has three accounts, not one
        let err = v
            .preview_moneymoney_import(data(), "export.txt".into(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Bar, Haushalt, Reise"), "{err}");
        // named after it: no bookings, never those of another account
        let err = v
            .import_moneymoney_data(data(), "Bar.txt".into(), None, true, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("„Bar“"), "{err}");
    }
}
