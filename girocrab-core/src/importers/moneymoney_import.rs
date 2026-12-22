//! Import of MoneyMoney CSV / XML exports and C24 CSV exports.
//!
//! * Parses German and English CSV headers (`;` `,` or tab) and the XML
//!   `<transactions><transaction>…` export.
//! * Reads C24 category / subcategory columns as literal tree components.
//! * Keeps hierarchical categories (`Haushalt\Lebensmittel`, `Steuern / Büro`)
//!   as a category tree and the user's notes in `transactions.note`.
//! * Idempotent: every row gets a deterministic fingerprint
//!   (`booking_date + amount + counterparty IBAN/name + purpose`). Re-importing a
//!   file, or importing a range that overlaps bookings already fetched via
//!   FinTS, never duplicates – existing rows are enriched instead. A later
//!   FinTS sync adopts imported rows (see [`adopt_import`]).

use std::borrow::{Borrow, Cow};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};

use super::moneymoney_db::{MoneyMoneyDbBookingIssue, MoneyMoneyDbIssueKind, row_issue};
use super::portal_import::{parse_date, split_csv};
use crate::dates::now_ms;
use crate::error::{CoreError, CoreResult};
use crate::fnv::fnv1a64;
use crate::i18n::{tr, trf};
use crate::iban::{normalize_iban, validate_iban};
use crate::merchants::{FlowKind, MerchantResolver, MerchantRules};
use crate::models::*;
use crate::money::parse_cents;
use crate::text::parse_bool_loose;
use crate::vault::{Vault, enrich};

const ARCHIVE_GROUP: &str = "Importierte Konten";

/// One normalised MoneyMoney booking.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MmRow {
    pub booking_date: String,
    pub value_date: String,
    pub amount_cents: i64,
    pub currency: String,
    pub name: String,
    pub iban: String,
    pub bic: String,
    pub purpose: String,
    pub booking_text: String,
    /// Raw category as exported (`A\B`, `A / B`).
    pub category: String,
    /// Exact category path when known (database import); takes precedence over
    /// splitting `category`, so names containing " / " stay intact.
    pub category_parts: Vec<String>,
    pub note: String,
    pub checkmark: bool,
    pub mandate_ref: String,
    pub creditor_id: String,
    pub end_to_end: String,
    /// Database import source identity. File exports have no row identity.
    pub(crate) source_key: Option<String>,
    /// Source account in an export that holds several accounts
    /// ([`super::moneystats`]). Empty = the whole file is one account.
    pub(crate) source_account: String,
    /// Own IBAN the export names for the row (Outbank's „Konto“); empty = unknown.
    /// An import into an account with another IBAN is refused ([`check_own_iban`]).
    pub(crate) own_iban: String,
    /// Parts of a split booking (database import, #877): the row is stored as a
    /// GiroCrab split booking. Empty = no split.
    pub splits: Vec<MmSplit>,
    /// The rows the parts were imported as before #877. Taken instead of this
    /// row when one of them is already in the account (earlier import), so the
    /// whole booking is never added next to its parts.
    pub parts: Vec<MmRow>,
    /// Set on the rows of parts that do not form the split of their booking (they do
    /// not add up, or the booking is pending): that booking as it would be imported,
    /// one shared allocation per booking. When it is in the account already, it stays
    /// and the parts are not imported next to it.
    pub whole: Option<Arc<MmRow>>,
}

/// One part of a split booking.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MmSplit {
    pub amount_cents: i64,
    /// Category path (empty = uncategorised).
    pub category_parts: Vec<String>,
    /// The part's own note.
    pub note: String,
    /// The part's name / purpose where it differs from the booking's.
    pub text: String,
}

// ------------------------------------------------------------ fingerprinting

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// [`norm`] without accents, for comparing names and purposes of one booking
/// from two sources: MoneyMoney writes "Muller" where the bank sends "Müller".
/// Only for comparisons – fingerprints keep [`norm`], so stored import keys
/// stay valid.
fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in norm(s).chars() {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ą' | 'ă' => out.push('a'),
            'ç' | 'č' | 'ć' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' | 'ė' => out.push('e'),
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => out.push('i'),
            'ñ' | 'ń' | 'ň' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => out.push('o'),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' | 'ų' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'š' | 'ś' => out.push('s'),
            'ž' | 'ź' | 'ż' => out.push('z'),
            'ł' => out.push('l'),
            'ß' => out.push_str("ss"),
            'đ' => out.push('d'),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'ř' | 'ŕ' => out.push('r'),
            'ť' | 'ț' => out.push('t'),
            'ď' => out.push('d'),
            'ğ' => out.push('g'),
            'ş' | 'ș' => out.push('s'),
            'ľ' | 'ĺ' => out.push('l'),
            _ => out.push(c),
        }
    }
    out
}

/// Deterministic de-duplication key (stable across Rust versions: FNV-1a 64).
pub fn fingerprint(date: &str, cents: i64, iban: &str, name: &str, purpose: &str) -> String {
    let who = if iban.trim().is_empty() {
        norm(name)
    } else {
        norm(iban)
    };
    let key = format!("{date}|{cents}|{who}|{}", norm(purpose));
    format!("{:016x}", fnv1a64(key))
}

/// Key without the purpose (see `Existing::weak`). Without name and IBAN that
/// would be date and amount only and join unrelated bookings (#1995), so it
/// keeps the purpose then, minus the references MoneyMoney appends.
fn weak_key(date: &str, cents: i64, iban: &str, name: &str, purpose: &str) -> String {
    let bare = norm(iban).is_empty() && norm(name).is_empty();
    let purpose = if bare {
        purpose_text(purpose)
    } else {
        String::new()
    };
    fingerprint(date, cents, iban, name, &purpose)
}

/// The purpose without the SEPA references of MoneyMoney's exports (CSV
/// ", Mandatsref: …, Gläubiger: …", camt `EREF+…`/`MREF+…`/`CRED+…` and `SVWZ+`)
/// and of [`MmRow::stored_purpose`] (`EREF: …`).
fn purpose_text(p: &str) -> String {
    let cut = ["Mandatsref:", "Gläubiger:"]
        .iter()
        .filter_map(|m| p.find(m))
        .filter(|&i| i == 0 || p[..i].ends_with(", "))
        .min()
        .unwrap_or(p.len());
    purpose_without_refs(p[..cut].trim_end_matches([',', ' ']))
        .split(' ')
        .filter(|w| !["EREF+", "MREF+", "CRED+"].iter().any(|t| w.starts_with(t)))
        .map(|w| w.strip_prefix("SVWZ+").unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A SEPA end-to-end reference, whole (it can hold spaces, #3571); `NOTPROVIDED` counts
/// as none.
fn e2e_ref(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && !s.eq_ignore_ascii_case("NOTPROVIDED")).then_some(s)
}

/// Two end-to-end references of one payment: equal, or one is a single word an older
/// import kept of the other ("Rechnung" of "Rechnung 101"); "Rechnung 101" and
/// "Rechnung 102" are two payments (Codex 21.12.2026).
fn refs_same(a: &str, b: &str) -> bool {
    let first = |s: &str| s.split_whitespace().next().unwrap_or("").to_string();
    a == b
        || (!a.contains(char::is_whitespace) && first(b) == a)
        || (!b.contains(char::is_whitespace) && first(a) == b)
}

/// The end-to-end reference inside a stored purpose (`EREF: …` from
/// [`MmRow::stored_purpose`], `EREF+…` from camt).
fn e2e_in_purpose(p: &str) -> Option<&str> {
    let mut words = p.split_whitespace();
    while let Some(w) = words.next() {
        if w == "EREF:" {
            // the purpose holds the reference as one word
            return e2e_ref(words.next()?);
        }
        if let Some(v) = w.strip_prefix("EREF+") {
            return e2e_ref(v);
        }
    }
    None
}

impl MmRow {
    /// Category path parts (empty = uncategorised).
    pub(crate) fn category_path(&self) -> Vec<String> {
        if self.category_parts.is_empty() {
            split_category(&self.category)
        } else {
            self.category_parts.clone()
        }
    }

    pub(crate) fn fp(&self) -> String {
        fingerprint(
            &self.booking_date,
            self.amount_cents,
            &self.iban,
            &self.name,
            &self.purpose,
        )
    }

    /// See [`weak_key`].
    fn weak_fp(&self) -> String {
        weak_key(
            &self.booking_date,
            self.amount_cents,
            &self.iban,
            &self.name,
            &self.purpose,
        )
    }

    /// End-to-end reference: the EREF column, else an `EREF:` in the purpose
    /// (same fallback as `load_existing`), so a CSV without that column keeps
    /// conflicting references apart (#1995).
    fn e2e(&self) -> Option<&str> {
        e2e_ref(&self.end_to_end).or_else(|| e2e_in_purpose(&self.purpose))
    }

    /// The end-to-end reference as stored: the whole EREF column, as the bank sends it
    /// (it can hold spaces, #3571), else [`Self::e2e`].
    fn stored_e2e(&self) -> &str {
        match e2e_ref(&self.end_to_end) {
            Some(_) => self.end_to_end.trim(),
            None => self.e2e().unwrap_or(""),
        }
    }

    /// Date, amount and name (see `Existing::named`); only for a row without
    /// counterparty IBAN but with a name.
    fn named_fp(&self) -> Option<String> {
        (self.iban.trim().is_empty() && !self.name.trim().is_empty())
            .then(|| fingerprint(&self.booking_date, self.amount_cents, "", &self.name, ""))
    }

    /// Purpose as stored: the original text plus SEPA references that MoneyMoney
    /// keeps in separate columns (nothing is lost).
    fn stored_purpose(&self) -> String {
        let mut p = self.purpose.trim().to_string();
        for (label, v) in [
            ("EREF", &self.end_to_end),
            ("MREF", &self.mandate_ref),
            ("CRED", &self.creditor_id),
        ] {
            let v = v.trim();
            if !v.is_empty() && !p.contains(v) {
                if !p.is_empty() {
                    p.push(' ');
                }
                p.push_str(&format!("{label}: {v}"));
            }
        }
        p
    }
}

/// Splits `Haushalt\Lebensmittel`, `Haushalt/Lebensmittel`, `Steuern › Büro`,
/// `A : B`, `A -> B`, `A > B` into path parts (parent first).
/// `find_or_create_category` resolves the parts recursively via `parent_id`.
pub fn split_category(raw: &str) -> Vec<String> {
    raw.replace("->", "\\")
        .replace(" > ", "\\")
        .split(['\\', '/', '›', ':'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

// ------------------------------------------------------------------ parsing

fn decode(data: &[u8]) -> String {
    let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    match std::str::from_utf8(data) {
        Ok(s) => s.to_string(),
        // Older MoneyMoney exports / Excel round-trips: Windows-1252.
        Err(_) => data
            .iter()
            .map(|&b| if b == 0x80 { '€' } else { b as char })
            .collect(),
    }
}

/// Amount cell; a currency code or symbol next to the number is ignored.
fn amount(s: &str) -> Option<i64> {
    let cleaned: String = s
        .chars()
        .filter(|c| !matches!(c, '$' | '£') && !c.is_alphabetic())
        .collect();
    parse_cents(&cleaned).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Field {
    Date,
    Value,
    Category,
    Subcategory,
    Name,
    Purpose,
    Iban,
    Bic,
    Amount,
    Currency,
    Note,
    Mandate,
    Creditor,
    EndToEnd,
    Text,
    Check,
}

fn field_for(header: &str) -> Option<Field> {
    let h: String = header
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    Some(match h.as_str() {
        // ING: „Buchung“ (#3014).
        "datum" | "buchung" | "buchungstag" | "buchungsdatum" | "date" | "bookingdate"
        | "booking" => Field::Date,
        "wertstellung" | "wertstellungsdatum" | "valuedate" | "valuta" | "valutadatum" => {
            Field::Value
        }
        "kategorie" | "category" => Field::Category,
        "unterkategorie" | "subcategory" => Field::Subcategory,
        "name"
        | "empfänger"
        | "empfaenger"
        | "auftraggeber"
        | "zahlungsempfänger"
        | "zahlungsempfaenger"
        | "empfängerauftraggeber"
        | "empfaengerauftraggeber"
        // ING: „Auftraggeber/Empfänger“ (#3014).
        | "auftraggeberempfänger"
        | "auftraggeberempfaenger"
        | "payee"
        | "counterparty"
        | "payer"
        // VIMpay: „Absender / Empfänger“, „IBAN des Absenders / Empfängers“.
        | "absenderempfänger"
        | "absenderempfaenger" => Field::Name,
        "verwendungszweck" | "purpose" | "zweck" | "reference" => Field::Purpose,
        "konto"
        | "iban"
        | "account"
        | "kontonummer"
        | "accountnumber"
        | "gegenkonto"
        | "ibandesabsendersempfängers"
        | "ibandesabsendersempfaengers" => Field::Iban,
        "bank" | "bic" | "blz" | "bankcode" | "bankleitzahl" => Field::Bic,
        "betrag" | "amount" | "umsatz" | "value" => Field::Amount,
        "währung" | "waehrung" | "currency" => Field::Currency,
        "notiz" | "kommentar" | "comment" | "note" | "bemerkung" | "notizen" | "notes" => {
            Field::Note
        }
        "mandatsreferenz" | "mandatereference" | "mandate" | "mandatsref" => Field::Mandate,
        "gläubigerid" | "glaeubigerid" | "creditorid" | "gläubigeridentifikationsnummer" => {
            Field::Creditor
        }
        "endtoendreferenz" | "endtoendreference" | "endtoend" | "eref" => Field::EndToEnd,
        "buchungstext" | "bookingtext" | "art" | "transactiontype" => Field::Text,
        "haken" | "checkmark" | "geprüft" | "geprueft" | "checked" => Field::Check,
        _ => return None,
    })
}

fn detect_delimiter(text: &str) -> char {
    let first = text.lines().next().unwrap_or("");
    if let Some(rest) = first.strip_prefix("sep=")
        && let Some(c) = rest.chars().next()
    {
        return c;
    }
    let header = text
        .lines()
        .filter(|l| !l.starts_with("sep="))
        .find(|l| {
            let low = l.to_lowercase();
            ["datum", "date", "buchungstag", "betrag", "amount"]
                .iter()
                .any(|k| low.contains(k))
        })
        .unwrap_or(first);
    [';', '\t', ',']
        .into_iter()
        .max_by_key(|d| header.matches(*d).count())
        .unwrap_or(';')
}

fn build_row(get: impl Fn(Field) -> String) -> Option<MmRow> {
    let date = parse_date(&get(Field::Date))?;
    let cents = amount(&get(Field::Amount))?;
    let value = parse_date(&get(Field::Value)).unwrap_or_default();
    let clean = |s: String| crate::text::clean_bank_text(s.trim());
    Some(MmRow {
        booking_date: date,
        value_date: value,
        amount_cents: cents,
        // empty when the file names none: the account's currency then
        currency: get(Field::Currency).trim().to_uppercase(),
        name: clean(get(Field::Name)),
        iban: normalize_iban(&get(Field::Iban)),
        bic: get(Field::Bic).trim().to_string(),
        purpose: clean(get(Field::Purpose)),
        booking_text: clean(get(Field::Text)),
        category: get(Field::Category).trim().to_string(),
        category_parts: Vec::new(),
        note: get(Field::Note).trim().to_string(),
        checkmark: parse_bool_loose(&get(Field::Check)),
        mandate_ref: get(Field::Mandate).trim().to_string(),
        creditor_id: get(Field::Creditor).trim().to_string(),
        end_to_end: get(Field::EndToEnd).trim().to_string(),
        ..Default::default()
    })
}

pub fn parse_csv_export(text: &str) -> CoreResult<Vec<MmRow>> {
    let delim = detect_delimiter(text);
    let body: String = text
        .lines()
        .filter(|l| !l.starts_with("sep="))
        .collect::<Vec<_>>()
        .join("\n");
    let rows = split_csv(&body, delim);
    let (hi, mut cols) = rows
        .iter()
        .enumerate()
        .find_map(|(i, r)| {
            let map: Vec<Option<Field>> = r.iter().map(|c| field_for(c)).collect();
            (map.contains(&Some(Field::Date)) && map.contains(&Some(Field::Amount)))
                .then_some((i, map))
        })
        .ok_or_else(|| CoreError::InvalidInput {
            message: tr("Keine Kopfzeile (Datum/Buchungstag und Betrag) gefunden.").into(),
        })?;
    // C24's Kontonummer belongs to the source account, not the counterparty.
    // Keep the two category columns as literal path components (names may
    // contain separators that MoneyMoney uses for its single category field).
    // Resolve format-specific columns once, rather than normalising and
    // searching the same headers again for every booking.
    let headers: Vec<String> = rows[hi].iter().map(|h| norm(h)).collect();
    // „Buchung“ is ING's date column; next to another date column it may hold
    // something else, so the explicit one keeps the date.
    if headers
        .iter()
        .zip(&cols)
        .any(|(h, f)| *f == Some(Field::Date) && h != "buchung")
    {
        for (header, field) in headers.iter().zip(cols.iter_mut()) {
            if header == "buchung" {
                *field = None;
            }
        }
    }
    let has_subcategory = cols.contains(&Some(Field::Subcategory));
    let is_c24 = has_subcategory && headers.iter().any(|h| h == "transaktionstyp");
    if is_c24 {
        for (header, field) in headers.iter().zip(cols.iter_mut()) {
            if header == "kontonummer" {
                *field = None;
            }
        }
    }
    // Outbank: „Konto“ is the own IBAN, „Nummer“ the counterparty's, „SEPA Referenz“
    // the end-to-end reference. Rows dated after today are holds and stay out.
    let is_outbank = ["konto", "nummer", "kategoriepfad"]
        .iter()
        .all(|n| headers.iter().any(|h| h == n));
    let mut own_iban_column = None;
    if is_outbank {
        for (i, (header, field)) in headers.iter().zip(cols.iter_mut()).enumerate() {
            match header.as_str() {
                "konto" => {
                    *field = None;
                    own_iban_column = Some(i);
                }
                "nummer" => *field = Some(Field::Iban),
                "separeferenz" => *field = Some(Field::EndToEnd),
                _ => {}
            }
        }
    }
    let today = crate::dates::today_iso();
    let moneystats = super::moneystats::Layout::detect(&headers, &mut cols);
    let booking_text_columns =
        ["beschreibung", "transaktionstyp"].map(|name| headers.iter().position(|h| h == name));
    let mut out = Vec::new();
    for r in rows.iter().skip(hi + 1) {
        // First column wins when a header occurs twice (e.g. "Konto" + "IBAN").
        let mut seen: HashMap<Field, String> = HashMap::new();
        for (i, f) in cols.iter().enumerate() {
            if let (Some(f), Some(v)) = (f, r.get(i)) {
                let e = seen.entry(*f).or_default();
                if e.trim().is_empty() {
                    *e = v.clone();
                }
            }
        }
        if let Some(mut row) = build_row(|f| seen.get(&f).cloned().unwrap_or_default()) {
            if let Some(m) = &moneystats
                && !m.complete(&mut row, r)
            {
                continue;
            }
            if has_subcategory {
                row.category_parts = [Field::Category, Field::Subcategory]
                    .iter()
                    .filter_map(|f| seen.get(f))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if is_outbank {
                if row.booking_date > today {
                    continue;
                }
                row.own_iban = own_iban_column
                    .and_then(|i| r.get(i))
                    .map(|v| normalize_iban(v))
                    .unwrap_or_default();
            }
            if is_c24 {
                row.booking_text = booking_text_columns
                    .iter()
                    .flatten()
                    .find_map(|&i| r.get(i).filter(|s| !s.trim().is_empty()))
                    .map(|s| crate::text::clean_bank_text(s.trim()))
                    .unwrap_or_default();
            }
            out.push(row);
        }
    }
    Ok(out)
}

fn xml_unescape(s: &str) -> String {
    // One pass over all entities: a decoded `&` must not start another one
    // (`&#38;lt;` is the text "&lt;", not "<").
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(?:#(x?[0-9a-fA-F]+)|(lt|gt|quot|apos|amp));").unwrap());
    let s = s.trim();
    let s = s
        .strip_prefix("<![CDATA[")
        .and_then(|x| x.strip_suffix("]]>"))
        .map(|x| x.to_string())
        .unwrap_or_else(|| {
            ENTITY
                .replace_all(s, |c: &regex::Captures| {
                    if let Some(v) = c.get(1) {
                        let v = v.as_str();
                        let n = match v.strip_prefix('x') {
                            Some(h) => u32::from_str_radix(h, 16).ok(),
                            None => v.parse().ok(),
                        };
                        return n
                            .and_then(char::from_u32)
                            .map(|c| c.to_string())
                            .unwrap_or_default();
                    }
                    match &c[2] {
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        "apos" => "'",
                        _ => "&",
                    }
                    .to_string()
                })
                .into_owned()
        });
    s.trim().to_string()
}

pub fn parse_xml_export(text: &str) -> CoreResult<Vec<MmRow>> {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<transaction(?:\s[^>]*)?>(.*?)</transaction\s*>").unwrap()
    });
    static LEAF: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<([A-Za-z_][\w.\-]*)(?:\s[^>]*)?>(.*?)</([A-Za-z_][\w.\-]*)\s*>").unwrap()
    });
    let mut out = Vec::new();
    for b in BLOCK.captures_iter(text) {
        let mut fields: HashMap<Field, String> = HashMap::new();
        for l in LEAF.captures_iter(&b[1]) {
            if !l[1].eq_ignore_ascii_case(&l[3]) {
                continue;
            }
            let tag = l[1].to_lowercase();
            let f = match tag.as_str() {
                "bookingdate" | "date" => Some(Field::Date),
                "valuedate" => Some(Field::Value),
                "accountnumber" | "iban" => Some(Field::Iban),
                "bankcode" | "bic" => Some(Field::Bic),
                "booking" | "bookingtext" => Some(Field::Text),
                "mandatereference" => Some(Field::Mandate),
                "creditorid" => Some(Field::Creditor),
                "endtoendreference" => Some(Field::EndToEnd),
                "checkmark" => Some(Field::Check),
                other => field_for(other),
            };
            if let Some(f) = f {
                fields.entry(f).or_insert_with(|| xml_unescape(&l[2]));
            }
        }
        if let Some(row) = build_row(|f| fields.get(&f).cloned().unwrap_or_default()) {
            out.push(row);
        }
    }
    Ok(out)
}

fn remote_to_row(t: crate::connectors::RemoteTransaction) -> MmRow {
    MmRow {
        booking_date: t.booking_date,
        value_date: t.value_date,
        amount_cents: t.amount_cents,
        currency: if t.currency.is_empty() {
            "EUR".into()
        } else {
            t.currency
        },
        name: t.counterparty,
        iban: t.counterparty_iban,
        purpose: t.purpose,
        booking_text: t.booking_text,
        ..Default::default()
    }
}

/// CAMT.053 (ISO 20022 account statement) file → rows.
pub fn parse_camt_statement(xml: &str) -> Vec<MmRow> {
    let (txs, _) = crate::connectors::fints::camt::parse(xml, "");
    txs.into_iter().map(remote_to_row).collect()
}

fn looks_like_mt940(text: &str) -> bool {
    let t = text.replace("\r", "");
    t.contains(":61:") && (t.contains(":20:") || t.contains(":25:") || t.contains(":60F:"))
}

/// MT940 (`.sta` / `.mt940`) file → rows.
pub fn parse_mt940_statement(text: &str) -> Vec<MmRow> {
    let (txs, _) = crate::connectors::fints::mt940::parse(text, "", "EUR");
    txs.into_iter().map(remote_to_row).collect()
}

/// Largest accepted export file (CAMT/MT940/CSV/XML).
const MAX_EXPORT_BYTES: usize = 50 * 1024 * 1024;

/// Detects CAMT.053 / MT940 / MoneyMoney XML / CSV by content and parses. Errors when nothing was found.
pub fn parse_export(data: &[u8]) -> CoreResult<Vec<MmRow>> {
    if data.len() > MAX_EXPORT_BYTES {
        return Err(CoreError::InvalidInput {
            message: tr("Die Datei ist zu groß (maximal 50 MB).").into(),
        });
    }
    let text = decode(data);
    let rows = if text.trim_start().starts_with('<') {
        if text.contains("<BkToCstmr") || text.contains(":BkToCstmr") {
            parse_camt_statement(&text)
        } else {
            parse_xml_export(&text)?
        }
    } else if looks_like_mt940(&text) {
        parse_mt940_statement(&text)
    } else {
        parse_csv_export(&text)?
    };
    if rows.is_empty() {
        return Err(CoreError::InvalidInput {
            message: tr("Keine Umsätze erkannt.").into(),
        });
    }
    Ok(rows)
}

// ------------------------------------------------------------------ import

#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) total: u32,
    pub(crate) new: u32,
    pub(crate) duplicates: u32,
    pub(crate) enriched: u32,
    pub(crate) notes: u32,
    pub(crate) categories_created: u32,
    pub(crate) account_id: i64,
    pub(crate) account_created: bool,
    pub(crate) balance_cents: i64,
    /// Split bookings whose old parts stay bookings of their own (#877, `account` empty).
    pub(crate) issues: Vec<MoneyMoneyDbBookingIssue>,
    /// Split bookings in the account already whose parts stay out (`MmRow::whole`):
    /// their issue does not say "imported separately".
    pub(crate) held: Vec<Arc<MmRow>>,
    /// The bookings ([`Existing::id`]) the whole of a `held` split booking took
    /// (`without_held_parts`): no other row gets them.
    pub(crate) held_ids: Vec<i64>,
}

pub(crate) struct Existing {
    pub(crate) id: i64,
    /// Exact fingerprint (date, amount, counterparty, purpose).
    fp: String,
    /// Without the purpose: MoneyMoney's exports append the SEPA references
    /// to the purpose (CSV ", Mandatsref: …", camt "EREF+… SVWZ+…"), while
    /// the database keeps them apart. Keeps the purpose without name and IBAN
    /// ([`weak_key`]).
    weak: String,
    /// End-to-end reference (column, else from the stored purpose).
    e2e: Option<String>,
    /// Date, amount and name only: the database import fills in the own IBAN
    /// for transfers that MoneyMoney only knows by account number (#94), the
    /// export leaves it empty.
    named: String,
    category_source: String,
    note: String,
    /// Soft-deleted: counts as present, but is never updated.
    pub(crate) deleted: bool,
    booking_date: String,
    amount_cents: i64,
    currency: String,
    bare_bank_purpose: Option<String>,
    /// A fetched booking with a name but no IBAN (card payments: comdirect sends the
    /// merchant as name, Outbank's export leaves it empty and keeps it in the purpose):
    /// its purpose, for [`match_row_without_counterparty`].
    named_bank_purpose: Option<String>,
    /// The purpose (without SEPA references) of a booking without IBAN, for
    /// [`match_same_purpose`]; None when too short to tell bookings apart.
    purpose_key: Option<String>,
    /// Counterparty IBAN and accent-free name, for [`match_folded_name`].
    iban_norm: String,
    name_fold: String,
    /// The name's words folded and sorted: "隼 仲長" and "仲長 隼" (PayPal and Outbank
    /// order a name differently).
    name_words: String,
    /// The purpose without SEPA references, folded: two purposes that say different
    /// things keep a row and a booking apart ([`purposes_contradict`]).
    purpose_fold: String,
    split_set: bool,
    /// A bank booking a switch of the fetch way marked (`mm-switch-…`).
    switched: bool,
    /// (date, amount) of a booking an import brought over (`mm-…`; not one a switch of
    /// the fetch way marked, `mm-switch-…`: those come from the bank).
    imported: Option<(String, i64)>,
    from_import: bool,
}

/// The account's rows an import matches against, deleted ones included (a
/// booking the user deleted is not imported again). Dropped holds are left
/// out: one carries the date, amount and text of the payment, so the posted
/// booking would match it and never be imported (#1134). That covers settled
/// holds, holds dropped by „Abrufweg umstellen“ (`switch-stale-…:pending-…`)
/// and the card holds an older switch had marked (`mm-switch-pending-hold-…`).
pub(crate) fn load_existing(conn: &Connection, account_id: i64) -> CoreResult<Vec<Existing>> {
    let mut q = conn.prepare(
        "SELECT id, booking_date, amount_cents, counterparty_iban, counterparty, purpose,
                import_fp, category_source, note, deleted_ms IS NOT NULL, external_id,
                splits_ms != 0 OR EXISTS (SELECT 1 FROM transaction_splits s WHERE s.transaction_id = transactions.id),
                external_id LIKE 'mm-%' AND external_id NOT LIKE 'mm-switch-%',
                external_id LIKE 'mm-%' OR import_fp != '', end_to_end_id, booking_text, currency
         FROM transactions WHERE account_id = ?1
           AND NOT (deleted_ms IS NOT NULL
                    AND (external_id LIKE 'pending-%' OR external_id LIKE 'mm-switch-pending-hold-%'
                         OR (external_id LIKE 'switch-stale-%' AND external_id LIKE '%:pending-%')))
         ORDER BY id",
    )?;
    let it = q.query_map([account_id], |r| {
        let (date, cents, iban, name, purpose): (String, i64, String, String, String) =
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
        let fp: String = r.get(6)?;
        let external_id: String = r.get(10)?;
        let bare =
            !external_id.starts_with("mm-") && norm(&name).is_empty() && norm(&iban).is_empty();
        let named_bank =
            !external_id.starts_with("mm-") && !norm(&name).is_empty() && norm(&iban).is_empty();
        Ok(Existing {
            id: r.get(0)?,
            fp: if fp.is_empty() {
                fingerprint(&date, cents, &iban, &name, &purpose)
            } else {
                fp
            },
            weak: weak_key(&date, cents, &iban, &name, &purpose),
            e2e: e2e_ref(&r.get::<_, String>(14)?)
                .or_else(|| e2e_in_purpose(&purpose))
                .map(str::to_string),
            named: fingerprint(&date, cents, "", &name, ""),
            category_source: r.get(7)?,
            note: r.get(8)?,
            deleted: r.get(9)?,
            // Some banks (apoBank) send the text of a booking without counterparty
            // as booking text and leave the purpose empty.
            bare_bank_purpose: bare.then(|| {
                let text: String = if norm(&purpose).is_empty() {
                    r.get(15).unwrap_or_default()
                } else {
                    purpose.clone()
                };
                fold(&purpose_without_refs(&text))
            }),
            named_bank_purpose: named_bank.then(|| fold(&purpose_without_refs(&purpose))),
            purpose_key: norm(&iban)
                .is_empty()
                .then(|| fold(&purpose_without_refs(&purpose)))
                .filter(|p| p.chars().count() >= PURPOSE_KEY_MIN),
            iban_norm: norm(&iban),
            name_fold: fold(&name),
            name_words: name_words(&name),
            purpose_fold: fold(&purpose_without_refs(&purpose)),
            booking_date: date.clone(),
            amount_cents: cents,
            currency: r.get(16)?,
            split_set: r.get(11)?,
            switched: external_id.starts_with("mm-switch-"),
            imported: r.get::<_, bool>(12)?.then_some((date, cents)),
            from_import: r.get(13)?,
        })
    })?;
    Ok(it.collect::<Result<_, _>>()?)
}

#[derive(Default)]
pub(crate) struct KnownKeys {
    /// Fingerprints of every imported booking: a split booking that is here itself.
    whole: HashSet<String>,
    /// Keys of the bookings that can be parts (not marked by a switch of the fetch way).
    fp: HashSet<String>,
    weak: HashSet<String>,
    named: HashSet<String>,
    imported: HashMap<(String, i64), u32>,
}

/// The keys of `rows`: a booking with one of them is that row's, never a part of
/// another row ([`Existing::is_row_of`]).
fn row_keys<R: Borrow<MmRow>>(rows: &[R]) -> HashSet<String> {
    let mut keys = HashSet::new();
    for r in rows {
        let r = r.borrow();
        keys.insert(r.fp());
        keys.insert(r.weak_fp());
        keys.extend(r.named_fp());
    }
    keys
}

impl Existing {
    fn is_row_of(&self, row_keys: &HashSet<String>) -> bool {
        row_keys.contains(&self.fp)
            || row_keys.contains(&self.weak)
            || row_keys.contains(&self.named)
    }
}

impl KnownKeys {
    /// The bookings an import brought over. Only those that are no row of `rows` count
    /// as parts by date and amount.
    pub(crate) fn from_existing<R: Borrow<MmRow>>(existing: &[Existing], rows: &[R]) -> Self {
        let mut keys = Self::default();
        let row_keys = row_keys(rows);
        for e in existing.iter().filter(|e| e.from_import) {
            keys.whole.insert(e.fp.clone());
            if e.switched {
                continue; // from the bank, never a part
            }
            keys.fp.insert(e.fp.clone());
            keys.weak.insert(e.weak.clone());
            keys.named.insert(e.named.clone());
            if let Some((date, cents)) = &e.imported
                && !e.is_row_of(&row_keys)
            {
                keys.insert_imported(date.clone(), *cents);
            }
        }
        keys
    }

    pub(crate) fn insert_imported(&mut self, date: String, cents: i64) {
        *self.imported.entry((date, cents)).or_default() += 1;
    }

    fn contains(&self, r: &MmRow) -> bool {
        self.fp.contains(&r.fp())
            || self.weak.contains(&r.weak_fp())
            || r.named_fp().is_some_and(|k| self.named.contains(&k))
    }

    /// Whether one of `parts` (of a row taken apart) is not here, judged as
    /// [`Self::has_parts`] takes them: a part by its own key or, its texts changed
    /// since, by date and amount. Each booking stands for one part only. A part of 0.00
    /// missing loses nothing (`fold_plan` leaves those out too).
    fn misses_part(&self, parts: &[MmRow]) -> bool {
        let mut left: HashMap<(&str, i64), u32> = HashMap::new();
        for p in parts {
            left.entry((&p.booking_date, p.amount_cents))
                .or_insert_with(|| {
                    self.imported
                        .get(&(p.booking_date.clone(), p.amount_cents))
                        .copied()
                        .unwrap_or(0)
                });
        }
        // a part here by its own key takes its own booking's place first
        for p in parts.iter().filter(|p| self.contains(p)) {
            if let Some(n) = left.get_mut(&(p.booking_date.as_str(), p.amount_cents)) {
                *n = n.saturating_sub(1);
            }
        }
        parts
            .iter()
            .filter(|p| p.amount_cents != 0 && !self.contains(p))
            .any(|p| {
                let Some(n) = left.get_mut(&(p.booking_date.as_str(), p.amount_cents)) else {
                    return true;
                };
                let missing = *n == 0;
                *n = n.saturating_sub(1);
                missing
            })
    }

    fn has_parts(&self, parts: &[MmRow]) -> bool {
        if parts.iter().any(|p| self.contains(p)) {
            return true;
        }
        if parts.len() < 2 {
            return false;
        }
        let mut need: HashMap<(&str, i64), u32> = HashMap::new();
        for p in parts {
            *need.entry((&p.booking_date, p.amount_cents)).or_default() += 1;
        }
        need.iter().all(|(&(date, cents), n)| {
            self.imported
                .get(&(date.to_string(), cents))
                .is_some_and(|have| have >= n)
        })
    }
}

/// #877: the split bookings among `rows` (by index) whose parts an import before #877
/// brought over as bookings of their own, with the ids of those bookings in the order of
/// the row's splits: one live, unsplit MoneyMoney row without a stored document or loan link per
/// part ≠ 0, same date and amount, adding up to the booking. The exact fingerprint finds a
/// part; otherwise only the one MoneyMoney row of that date and amount (deleted ones count),
/// and not when the booking itself is here already (its fingerprint).
/// A booking that matches a row of this import is that row's and never taken for a part. Such a booking is imported whole and the parts
/// folded into it ([`fold_old_parts`]). Any part not found, deleted, split or with a
/// document or loan link: the row stays with [`with_known_parts`]. Beside the plan, why
/// such a row's parts stay, when an old part or a booking taken for one is still there
/// (otherwise the parts were never imported or are gone).
fn fold_plan(
    conn: &Connection,
    rows: &[MmRow],
    existing: &[Existing],
) -> CoreResult<(
    HashMap<usize, Vec<i64>>,
    HashMap<usize, MoneyMoneyDbIssueKind>,
)> {
    let mut plan = HashMap::new();
    let mut kept = HashMap::new();
    if rows.iter().all(|r| r.splits.is_empty()) {
        return Ok((plan, kept));
    }
    // a booking that matches a row of this import is that row's, never a part
    let row_keys = row_keys(rows);
    let twin = |e: &Existing| e.is_row_of(&row_keys);
    // MoneyMoney rows by (date, amount), deleted ones included
    let mut by_key: HashMap<(&str, i64), Vec<usize>> = HashMap::new();
    for (j, e) in existing.iter().enumerate() {
        if e.imported.is_some() && !twin(e) {
            by_key
                .entry((e.booking_date.as_str(), e.amount_cents))
                .or_default()
                .push(j);
        }
    }
    // fingerprints of imported bookings: a row whose whole an import brought over takes
    // only exact parts (a bank booking with the row's texts, also one a switch of the
    // fetch way marked, is the duplicate to fold into)
    let here: HashSet<&str> = existing
        .iter()
        .filter(|e| e.from_import && !e.switched)
        .map(|e| e.fp.as_str())
        .collect();
    let mut used = vec![false; existing.len()];
    for (i, r) in rows.iter().enumerate() {
        let parts: Vec<&MmRow> = r.parts.iter().filter(|p| p.amount_cents != 0).collect();
        let whole_here = here.contains(r.fp().as_str());
        if r.splits.is_empty() || parts.len() < 2 {
            continue;
        }
        let mut found: Vec<usize> = Vec::new();
        // a part without a single candidate / with several, one of them live
        let (mut missing, mut ambiguous) = (false, false);
        for p in &parts {
            let candidates = by_key
                .get(&(p.booking_date.as_str(), p.amount_cents))
                .map_or(&[][..], Vec::as_slice);
            let fp = p.fp();
            let exact = candidates
                .iter()
                .copied()
                .find(|&j| !used[j] && !found.contains(&j) && existing[j].fp == fp);
            let hit = exact.or(match candidates {
                [j] if !whole_here && !used[*j] && !found.contains(j) => Some(*j),
                _ => None,
            });
            let free = || {
                candidates
                    .iter()
                    .filter(|j| !used[**j] && !found.contains(j))
            };
            match hit {
                Some(j) => found.push(j),
                // the whole here: a part without its exact booking is not here
                None if whole_here || free().next().is_none() => missing = true,
                None => ambiguous |= free().any(|&j| !existing[j].deleted),
            }
        }
        let sum: i64 = found.iter().map(|&j| existing[j].amount_cents).sum();
        let live = found.iter().any(|&j| !existing[j].deleted);
        if missing || found.len() != parts.len() || sum != r.amount_cents {
            let kind = if missing {
                // some old parts are here, another is not
                (live || ambiguous).then_some(MoneyMoneyDbIssueKind::OldPartsIncomplete)
            } else {
                (ambiguous || live).then_some(MoneyMoneyDbIssueKind::OldPartsAmbiguous)
            };
            if let Some(kind) = kind {
                kept.insert(i, kind);
            }
            continue;
        }
        if found
            .iter()
            .any(|&j| existing[j].deleted || existing[j].split_set)
        {
            if live {
                kept.insert(i, MoneyMoneyDbIssueKind::OldPartsChanged);
            }
            continue;
        }
        let ids: Vec<i64> = found.iter().map(|&j| existing[j].id).collect();
        let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        // a stored document or a loan link would be lost with the part
        let keep: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM booking_documents WHERE booking_id IN ({list}))
                     OR EXISTS(SELECT 1 FROM loan_links WHERE transaction_id IN ({list}))"
            ),
            [],
            |r| r.get(0),
        )?;
        if keep {
            kept.insert(i, MoneyMoneyDbIssueKind::OldPartsLinked);
            continue;
        }
        for &j in &found {
            used[j] = true;
        }
        plan.insert(i, ids);
    }
    Ok((plan, kept))
}

/// Folds the bookings `ids` an earlier import made of `r`'s parts (in the order of its
/// splits) into the booking `id` as its splits, with what the user set on them since
/// ([`fold_imported_parts`](super::portal_import::fold_imported_parts)). Each split's
/// note: the booking's note and, as on a new import, the part's own text.
fn fold_old_parts(conn: &Connection, id: i64, r: &MmRow, ids: &[i64]) -> CoreResult<()> {
    let mut parts = Vec::with_capacity(ids.len());
    for (part, split) in ids.iter().zip(&r.splits) {
        let (cents, category, note, checked): (i64, Option<i64>, String, bool) = conn.query_row(
            "SELECT amount_cents, category_id, note, checked FROM transactions WHERE id = ?1",
            [part],
            |q| Ok((q.get(0)?, q.get(1)?, q.get(2)?, q.get(3)?)),
        )?;
        let text = split.text.trim();
        let note = if note.contains(text) {
            note
        } else {
            join_notes([note.trim().to_string(), text.to_string()])
        };
        parts.push((*part, cents, category, note, checked));
    }
    let checked: bool = conn.query_row(
        "SELECT checked FROM transactions WHERE id = ?1",
        [id],
        |q| q.get(0),
    )?;
    super::portal_import::fold_imported_parts(conn, id, r.amount_cents, checked, &parts)
}

/// `rows` for [`merge_rows`]: the rows not in `plan` as [`with_known_parts`] leaves them,
/// then the rows in `plan` whole. Beside each row its index in `rows` and the part
/// bookings to fold into it, for a row in `plan`; and the rows (indexes in `rows`) taken
/// apart with parts left out.
fn with_folds<'a>(
    rows: &'a [MmRow],
    plan: &HashMap<usize, Vec<i64>>,
    existing: &[Existing],
) -> (Cow<'a, [MmRow]>, Vec<Option<(usize, Vec<i64>)>>, Vec<usize>) {
    let keys = || KnownKeys::from_existing(existing, rows);
    if plan.is_empty() {
        let (all, cut) = with_known_parts(rows, keys);
        let none = vec![None; all.len()];
        return (all, none, cut);
    }
    let index: Vec<usize> = (0..rows.len()).filter(|i| !plan.contains_key(i)).collect();
    let plain: Vec<MmRow> = index.iter().map(|&i| rows[i].clone()).collect();
    let (all, cut) = with_known_parts(&plain, keys);
    let cut = cut.into_iter().map(|i| index[i]).collect();
    let mut all = all.into_owned();
    let mut folds = vec![None; all.len()];
    for (i, r) in rows.iter().enumerate() {
        if let Some(ids) = plan.get(&i) {
            all.push(r.clone());
            folds.push(Some((i, ids.clone())));
        }
    }
    (Cow::Owned(all), folds, cut)
}

/// `rows` without the parts of a split booking that is in the account already
/// ([`MmRow::whole`]): an earlier import took it whole (pending or unreadable parts),
/// so parts that do not add up to it are not bookings of their own next to it. Only
/// once they add up does that booking become the split booking. Beside the rows, the
/// bookings that are here, one per split booking, and the ids of the existing bookings
/// they took: the matching of [`merge_rows`] and the check after the import leave
/// those to the split booking.
///
/// In the account already is what the import takes for the same booking, by its own
/// matching ([`match_unused`]: every pass, a deleted booking too, each booking
/// once). First the old part bookings the import takes ([`fold_plan`],
/// [`with_known_parts`]): a folded one is gone by the end of the import. Then the
/// other rows and each split booking that came apart, pass by pass: in a pass the
/// rows go first, so a plain row keeps the booking that is its by fingerprint even
/// when a split booking has the same one, and one that is alike only by date, amount
/// and counterparty does not take it from the split booking that has it by
/// fingerprint. A split booking that takes no booking that way is not
/// here, and its parts are bookings of their own: they take theirs before it (#2740),
/// so a booking imported as a part stays that part's, whatever is alike to it.
pub(crate) fn without_held_parts<'a>(
    rows: &'a [MmRow],
    existing: &[Existing],
) -> (Cow<'a, [MmRow]>, Vec<Arc<MmRow>>, Vec<i64>) {
    if rows.iter().all(|r| r.whole.is_none()) {
        return (Cow::Borrowed(rows), Vec::new(), Vec::new());
    }
    // what the import matches: the plain rows and the parts of the split bookings in
    // `apart`, in the order of `rows`, then each split booking that came apart, told
    // apart by the booking the parts share, not by its data (two alike in every field
    // are two). Rows first: in a pass a row keeps a booking it has the same key as a
    // split booking for; the split booking takes one only by an earlier pass.
    let build = |apart: Option<&HashSet<*const MmRow>>| {
        let mut seq: Vec<&MmRow> = Vec::with_capacity(rows.len());
        let mut whole_of: Vec<Option<Arc<MmRow>>> = Vec::with_capacity(rows.len());
        let mut wholes: Vec<&Arc<MmRow>> = Vec::new();
        let mut seen: HashSet<*const MmRow> = HashSet::new();
        for r in rows {
            match &r.whole {
                None => {
                    seq.push(r);
                    whole_of.push(None);
                }
                Some(w) => {
                    if seen.insert(Arc::as_ptr(w)) {
                        wholes.push(w);
                    }
                    if apart.is_some_and(|a| a.contains(&Arc::as_ptr(w))) {
                        seq.push(r);
                        whole_of.push(None);
                    }
                }
            }
        }
        for w in wholes {
            seq.push(w.as_ref());
            whole_of.push(Some(w.clone()));
        }
        (seq, whole_of)
    };
    let (seq, whole_of) = build(None);
    // the old part bookings the import takes too, each by itself
    let keys = KnownKeys::from_existing(existing, &seq);
    let old: Vec<&MmRow> = seq
        .iter()
        .filter(|r| !r.parts.is_empty())
        .flat_map(|r| r.parts.iter().filter(|p| keys.contains(p)))
        .collect();
    // one matching: the split bookings that are here and the bookings they took, and
    // those that came apart and are not here
    let run = |seq: &[&MmRow], whole_of: &[Option<Arc<MmRow>>]| {
        let mut used = vec![false; existing.len()];
        match_unused(&old, existing, &mut used);
        let (mut held, mut ids, mut apart) = (Vec::new(), Vec::new(), HashSet::new());
        for (m, w) in match_unused(seq, existing, &mut used)
            .into_iter()
            .zip(whole_of)
        {
            match (m, w) {
                (Some(j), Some(w)) => {
                    held.push(w.clone());
                    ids.push(existing[j].id);
                }
                (None, Some(w)) => {
                    apart.insert(Arc::as_ptr(w));
                }
                (_, None) => {}
            }
        }
        (held, ids, apart)
    };
    // until no other split booking comes apart: once its parts take a booking, the
    // split booking that needed it is not here either, and its parts compete too.
    // Each round only adds rows, so what came apart stays apart and this ends.
    let (mut held, mut ids, mut apart) = run(&seq, &whole_of);
    let mut all_apart = HashSet::new();
    while !apart.is_subset(&all_apart) {
        all_apart.extend(apart);
        let (seq, whole_of) = build(Some(&all_apart));
        (held, ids, apart) = run(&seq, &whole_of);
    }
    (held_back(rows, &held), held, ids)
}

/// `rows` without the parts of the split bookings in `held` (each once, however many
/// parts carry it), for [`without_held_parts`] and the check after the import.
pub(crate) fn held_back<'a>(rows: &'a [MmRow], held: &[Arc<MmRow>]) -> Cow<'a, [MmRow]> {
    if held.is_empty() {
        return Cow::Borrowed(rows);
    }
    Cow::Owned(
        rows.iter()
            .filter(|r| {
                r.whole
                    .as_ref()
                    .is_none_or(|w| !held.iter().any(|h| Arc::ptr_eq(h, w)))
            })
            .cloned()
            .collect(),
    )
}

/// `rows`, a split booking whose parts are here as bookings of their own (an import
/// before #877) replaced by those of its parts that are here. Beside it, the rows (by
/// index) taken apart with a part not here: that part is not imported.
pub(crate) fn with_known_parts(
    rows: &[MmRow],
    keys: impl FnOnce() -> KnownKeys,
) -> (Cow<'_, [MmRow]>, Vec<usize>) {
    if rows.iter().all(|r| r.parts.is_empty()) {
        return (Cow::Borrowed(rows), Vec::new());
    }
    let keys = keys();
    // not once the whole booking is here (parts folded into it, #877)
    let taken_apart = |r: &MmRow| !keys.whole.contains(&r.fp()) && keys.has_parts(&r.parts);
    if !rows.iter().any(taken_apart) {
        return (Cow::Borrowed(rows), Vec::new());
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut cut = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if taken_apart(r) {
            if keys.misses_part(&r.parts) {
                cut.push(i);
            }
            out.extend(r.parts.iter().filter(|p| keys.contains(p)).cloned());
        } else {
            out.push(r.clone());
        }
    }
    (Cow::Owned(out), cut)
}

fn write_splits(
    conn: &Connection,
    id: i64,
    splits: &[MmSplit],
    preserve_notes: bool,
    cat_cache: &mut HashMap<String, i64>,
    st: &mut Stats,
) -> CoreResult<()> {
    let mut lines = Vec::with_capacity(splits.len());
    for s in splits {
        let cat = if s.category_parts.is_empty() {
            None
        } else {
            Some(find_or_create_category(
                conn,
                &s.category_parts,
                cat_cache,
                &mut st.categories_created,
            )?)
        };
        if preserve_notes && !s.note.trim().is_empty() {
            st.notes += 1;
        }
        lines.push(crate::models::TransactionSplitInput {
            uuid: None,
            category_id: cat,
            amount_cents: s.amount_cents,
            note: split_note(s, preserve_notes),
        });
    }
    crate::planning::store_splits(conn, id, &lines)?;
    // the same import on two devices gives the same part UUIDs (CodeRabbit #1853)
    crate::planning::derive_split_uuids(conn, id)
}

fn split_note(s: &MmSplit, own_note: bool) -> String {
    let own = if own_note { s.note.trim() } else { "" };
    join_notes([own, s.text.trim()].map(str::to_string))
}

fn join_notes(notes: impl IntoIterator<Item = String>) -> String {
    notes
        .into_iter()
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// For each row the existing booking it duplicates (index into `existing`), among
/// the bookings not `used` so far; each one is used once (multiset – two identical
/// coffees on one day stay two rows). A row and a booking whose end-to-end
/// references or currencies differ never match ([`never_same`]):
/// 0. same date, amount and end-to-end reference (#1995),
/// 1. exact fingerprint,
/// 2. rows still unmatched: same date, amount and counterparty (purpose
///    ignored unless both are missing, [`weak_key`]), in order,
/// 3. rows without counterparty IBAN: same date, amount and name,
/// 4. [`match_folded_name`],
/// 5. [`match_bank_without_counterparty`],
/// 6. [`match_row_without_counterparty`],
/// 7. [`match_same_purpose`],
/// 8. [`match_bare_without_purpose`].
///
/// Marks the bookings it takes.
fn match_unused<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    used: &mut [bool],
) -> Vec<Option<usize>> {
    let mut out: Vec<Option<usize>> = vec![None; rows.len()];
    let e2e_key =
        |date: &str, cents: i64, id: Option<&str>| id.map(|id| format!("{date}|{cents}|{id}"));
    let mut pass = |row_key: &dyn Fn(&MmRow) -> Option<String>,
                    key: &dyn Fn(&Existing) -> Option<String>| {
        match_by_key(rows, existing, &mut out, used, row_key, key)
    };
    pass(
        &|r| e2e_key(&r.booking_date, r.amount_cents, r.e2e()),
        &|e| e2e_key(&e.booking_date, e.amount_cents, e.e2e.as_deref()),
    );
    pass(&|r| Some(r.fp()), &|e| Some(e.fp.clone()));
    pass(&|r| Some(r.weak_fp()), &|e| Some(e.weak.clone()));
    pass(&MmRow::named_fp, &|e| Some(e.named.clone()));
    match_folded_name(rows, existing, &mut out, used);
    match_bank_without_counterparty(rows, existing, &mut out, used);
    match_row_without_counterparty(rows, existing, &mut out, used);
    match_same_purpose(rows, existing, &mut out, used);
    match_bare_without_purpose(rows, existing, &mut out, used);
    out
}

/// Shortest purpose [`match_same_purpose`] trusts on its own.
const PURPOSE_KEY_MIN: usize = 10;

/// Same date, amount and purpose (accents, case, spaces and punctuation aside),
/// neither side with an IBAN, the names differing: Outbank shortens card
/// merchants ("Apple" for the bank's "APPLE.COM/BILL", purpose "Apple.Com/Bill
/// Itunes.Com" for "APPLE.COM/BILL ITUNES.COM"). As a multiset, like the
/// fingerprint passes.
pub(crate) fn match_same_purpose<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
) {
    let key = |date: &str, cents: i64, p: &str| format!("{date}|{cents}|{p}");
    match_by_key_if(
        rows,
        existing,
        out,
        used,
        &|r| {
            let p = fold(&purpose_without_refs(&r.purpose));
            (norm(&r.iban).is_empty() && p.chars().count() >= PURPOSE_KEY_MIN)
                .then(|| key(&r.booking_date, r.amount_cents, &p))
        },
        &|e| {
            e.purpose_key
                .as_deref()
                .map(|p| key(&e.booking_date, e.amount_cents, p))
        },
        &|r, e| names_compatible(&r.name, e),
    );
}

/// The row has no purpose and no IBAN, only a name, and the fetched booking has
/// neither name nor IBAN: PayPal's top-ups from the bank or card, which Outbank
/// names "Bank Account (direct debit)" and Enable Banking leaves without
/// counterparty. Same date and amount.
pub(crate) fn match_bare_without_purpose<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
) {
    // As a multiset: two top-ups of 2,49 on one day are two rows and two bookings,
    // and nothing on either side tells them apart.
    let key = |date: &str, cents: i64| format!("{date}|{cents}");
    match_by_key_if(
        rows,
        existing,
        out,
        used,
        &|r| {
            (norm(&r.iban).is_empty() && fold(&purpose_without_refs(&r.purpose)).is_empty())
                .then(|| key(&r.booking_date, r.amount_cents))
        },
        &|e| {
            e.bare_bank_purpose
                .is_some()
                .then(|| key(&e.booking_date, e.amount_cents))
        },
        // a row with a name only takes a booking whose text names it: a refund from a
        // merchant is not the bank's nameless interest of the same amount
        &|r, e| {
            let n = fold(&r.name);
            // Outbank names a PayPal top-up "Bank Account (direct debit)"
            n.is_empty()
                || n.starts_with("bankaccount")
                || e.bare_bank_purpose
                    .as_deref()
                    .is_some_and(|p| n.chars().count() >= 3 && p.contains(&n))
        },
    );
}

/// The row has neither name nor IBAN, the fetched booking a name (comdirect card
/// payments: "CCV*DE NOTENSTOLP" as name, Outbank only in the purpose
/// "CCV*DE NOTENSTOLP, DEN BURG NL Karte Nr. …"). Same date and amount, the row's
/// purpose starts with the booking's name and both purposes share a long start;
/// only when exactly one booking fits.
pub(crate) fn match_row_without_counterparty<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
) {
    for (r, m) in rows.iter().zip(out.iter_mut()) {
        if m.is_some() {
            continue;
        }
        let row = r.borrow();
        if !norm(&row.name).is_empty() || !norm(&row.iban).is_empty() {
            continue;
        }
        let purpose = fold(&purpose_without_refs(&row.purpose));
        let mut hits = existing.iter().enumerate().filter(|(j, e)| {
            !used[*j]
                && e.booking_date == row.booking_date
                && e.amount_cents == row.amount_cents
                && e.name_fold.chars().count() >= 3
                && purpose.starts_with(&e.name_fold)
                && e.named_bank_purpose
                    .as_deref()
                    .is_some_and(|p| p == purpose || purpose_cut_off(p, &purpose))
                && !never_same(row, e)
        });
        if let (Some((j, _)), None) = (hits.next(), hits.next()) {
            used[j] = true;
            *m = Some(j);
        }
    }
}

/// Same date, amount and name apart from accents ("Müller" from the bank,
/// "Muller" from MoneyMoney), the IBANs not contradicting each other (one side
/// without, or both the same). Pass 3 compares names exactly and only for
/// rows without IBAN, so an accent or an IBAN on one side only kept them
/// apart. In order, like the other passes.
/// One name is the other cut off (a long foreign name: Outbank "… Luana Got", the
/// bank "… Luana Gote"); the shorter one long enough not to be a common prefix.
fn cut_name(a: &str, b: &str) -> bool {
    const MIN: usize = 20;
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short.chars().count() >= MIN && long.starts_with(short)
}

/// The words of a name, each [`fold`]ed, sorted and joined.
fn name_words(name: &str) -> String {
    let mut w: Vec<String> = name
        .split_whitespace()
        .map(fold)
        .filter(|w| !w.is_empty())
        .collect();
    w.sort_unstable();
    w.join(" ")
}

pub(crate) fn match_folded_name<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
) {
    for i in named_currency_first(rows) {
        if out[i].is_some() {
            continue;
        }
        let row = rows[i].borrow();
        let (name, iban) = (fold(&row.name), norm(&row.iban));
        if name.len() < 3 {
            continue;
        }
        let words = name_words(&row.name);
        let hit = existing.iter().enumerate().position(|(j, e)| {
            !used[j]
                && e.booking_date == row.booking_date
                && e.amount_cents == row.amount_cents
                && (e.name_fold == name
                    || ((e.name_words == words || cut_name(&e.name_fold, &name))
                        && !purposes_contradict(&row.purpose, e)))
                && (iban.is_empty() || e.iban_norm.is_empty() || e.iban_norm == iban)
                && !never_same(row, e)
        });
        if let Some(j) = hit {
            used[j] = true;
            out[i] = Some(j);
        }
    }
}

/// The order in which every pass gives out bookings: the rows naming a currency
/// first. A row without one matches any currency and would take the booking a
/// later row needs (#2884).
fn named_currency_first<R: Borrow<MmRow>>(rows: &[R]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    // stable: otherwise in file order
    order.sort_by_key(|&i| rows[i].borrow().currency.is_empty());
    order
}

/// Pass 1 of [`match_unused`]: exact fingerprint, as a multiset, among the bookings
/// not `used` already. Returns the matches and which existing bookings are used.
pub(crate) fn match_by_fingerprint<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    mut used: Vec<bool>,
) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut out = vec![None; rows.len()];
    match_by_key(
        rows,
        existing,
        &mut out,
        &mut used,
        &|r| Some(r.fp()),
        &|e| Some(e.fp.clone()),
    );
    (out, used)
}

/// One multiset pass: each unmatched row takes the first unused booking with
/// the same key whose end-to-end reference does not contradict it.
fn match_by_key<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
    row_key: &dyn Fn(&MmRow) -> Option<String>,
    key: &dyn Fn(&Existing) -> Option<String>,
) {
    match_by_key_if(rows, existing, out, used, row_key, key, &|_, _| true);
}

/// [`match_by_key`], taking only a booking `ok` accepts for the row.
fn match_by_key_if<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
    row_key: &dyn Fn(&MmRow) -> Option<String>,
    key: &dyn Fn(&Existing) -> Option<String>,
    ok: &dyn Fn(&MmRow, &Existing) -> bool,
) {
    let mut by_key: HashMap<String, std::collections::VecDeque<usize>> = HashMap::new();
    for (j, e) in existing.iter().enumerate().filter(|(j, _)| !used[*j]) {
        if let Some(k) = key(e) {
            by_key.entry(k).or_default().push_back(j);
        }
    }
    for i in named_currency_first(rows) {
        if out[i].is_some() {
            continue;
        }
        let row = rows[i].borrow();
        let Some(k) = row_key(row) else { continue };
        let Some(q) = by_key.get_mut(&k) else {
            continue;
        };
        let hit = q
            .iter()
            .position(|&j| !never_same(row, &existing[j]) && ok(row, &existing[j]));
        if let Some(j) = hit.and_then(|at| q.remove(at)) {
            used[j] = true;
            out[i] = Some(j);
        }
    }
}

/// Row and booking both carry an end-to-end reference (#1995) or a currency
/// (#2884) and they differ: never the same booking, whatever else matches. The
/// fingerprint leaves the currency out.
fn never_same(r: &MmRow, e: &Existing) -> bool {
    matches!((r.e2e(), e.e2e.as_deref()), (Some(a), Some(b)) if !refs_same(a, b))
        || (!r.currency.is_empty()
            && !e.currency.is_empty()
            && !r.currency.eq_ignore_ascii_case(&e.currency))
}

#[test]
fn row_e2e_falls_back_to_purpose_reference() {
    let row = |end_to_end: &str, purpose: &str| MmRow {
        end_to_end: end_to_end.into(),
        purpose: purpose.into(),
        ..Default::default()
    };
    // No EREF column: the reference in the purpose counts, so A and B stay apart.
    let a = row("", "Abschlag EREF: RG2024-0001");
    let b = row("", "Abschlag EREF: RG2024-0002");
    assert!(a.e2e().is_some());
    assert!(b.e2e().is_some());
    assert_ne!(a.e2e(), b.e2e());
    assert_eq!(a.e2e(), e2e_in_purpose("Abschlag EREF: RG2024-0001"));
    // An explicit EREF column wins over the purpose.
    assert_eq!(
        row("RG2024-COL", "Abschlag EREF: RG2024-0002").e2e(),
        e2e_ref("RG2024-COL")
    );
    // Neither source: still no reference (missing-reference matching unchanged).
    assert_eq!(row("", "Abschlag").e2e(), None);
}

/// A bank booking without counterparty (no name, no IBAN) that was fetched
/// before the import, e.g. comdirect's interest statement via FinTS, whose
/// MoneyMoney twin carries the first line as name ("Abschluss Zinsen Kto …")
/// and the rest as purpose. Same rule as the sync takes ([`find_twin`]): same
/// amount, booking date within ±2 days, and the MoneyMoney name inside the
/// bank's purpose or both purposes starting alike. Only a unique candidate
/// counts – a guess would put the category on the wrong booking.
pub(crate) fn match_bank_without_counterparty<R: Borrow<MmRow>>(
    rows: &[R],
    existing: &[Existing],
    out: &mut [Option<usize>],
    used: &mut [bool],
) {
    let days = |a: &str, b: &str| {
        let d = |s: &str| jiff::civil::Date::strptime("%Y-%m-%d", s).ok();
        Some(crate::dates::days_between(d(a)?, d(b)?).abs())
    };
    for i in named_currency_first(rows) {
        if out[i].is_some() {
            continue;
        }
        let row = rows[i].borrow();
        let (name, purpose) = (fold(&row.name), fold(&purpose_without_refs(&row.purpose)));
        // Neither side names a counterparty: only the purpose tells them apart,
        // so a shared prefix ("… Filiale A" / "… Filiale B") is not enough (#1995).
        let nameless = norm(&row.name).is_empty() && norm(&row.iban).is_empty();
        let mut hits = existing.iter().enumerate().filter(|(j, e)| {
            !used[*j]
                && e.amount_cents == row.amount_cents
                && days(&e.booking_date, &row.booking_date).is_some_and(|d| d <= 2)
                && e.bare_bank_purpose.as_deref().is_some_and(|p| {
                    if nameless {
                        !purpose.is_empty() && (p == purpose || cut_off_start(p, &purpose))
                    } else {
                        (name.len() >= 3 && p.contains(&name)) || purposes_alike(p, &purpose)
                    }
                })
                && !never_same(row, e)
        });
        if let (Some((j, _)), None) = (hits.next(), hits.next()) {
            used[j] = true;
            out[i] = Some(j);
        }
    }
}

/// Live categories under `parent` named `name`, ignoring case for every
/// letter (like the import's path keys, not only ASCII as SQLite's NOCASE);
/// the exact spelling first, then by id. More than one is an ambiguous path
/// (#1992).
pub(crate) fn categories_named(
    conn: &Connection,
    parent: Option<i64>,
    name: &str,
) -> CoreResult<Vec<i64>> {
    let want = name.to_lowercase();
    let mut st = conn.prepare_cached(
        "SELECT id, name FROM categories WHERE parent_id IS ?1 AND deleted_ms IS NULL
          ORDER BY name = ?2 DESC, id",
    )?;
    let rows = st.query_map(params![parent, name], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, n) = row?;
        if n.to_lowercase() == want {
            out.push(id);
        }
    }
    Ok(out)
}

/// Category paths of the file that differ from another only in case, every
/// spelling in file order (#2133). `find_or_create_category` compares names
/// ignoring case, so their bookings would land in one category. Only the
/// first level that differs is listed. (Categories with the very same name
/// can't be told apart in an export at all.)
fn case_variant_paths(rows: &[MmRow]) -> Vec<String> {
    // One node per level, found by its parent and its name in lower case like in
    // `find_or_create_category`. It keeps only the spellings of its own name, so a
    // path costs one entry per level however deep it is. Node 0 is the root.
    let mut nodes: Vec<(usize, Vec<String>)> = vec![(0, Vec::new())];
    let mut index: HashMap<(usize, String), usize> = HashMap::new();
    for r in rows {
        let mut parent = 0;
        for part in r.category_path() {
            let name = part.trim();
            let next = nodes.len();
            let node = *index.entry((parent, name.to_lowercase())).or_insert(next);
            if node == next {
                nodes.push((parent, Vec::new()));
            }
            let spellings = &mut nodes[node].1;
            if !spellings.iter().any(|s| s == name) {
                spellings.push(name.to_string());
            }
            parent = node;
        }
    }
    // A parent comes before its children, so one pass in file order knows
    // whether a level above already differs (that one is listed instead).
    let mut above = vec![false; nodes.len()];
    let mut out = Vec::new();
    for (n, (parent, spellings)) in nodes.iter().enumerate().skip(1) {
        above[n] = above[*parent] || nodes[*parent].1.len() > 1;
        if above[n] || spellings.len() < 2 {
            continue;
        }
        let mut path = Vec::new();
        let mut p = *parent;
        while p != 0 {
            path.push(nodes[p].1[0].as_str());
            p = nodes[p].0;
        }
        path.reverse();
        for s in spellings {
            path.push(s.as_str());
            out.push(path.join(" › "));
            path.pop();
        }
    }
    out
}

/// Key of a category path in the creation cache of `find_or_create_category`
/// (also used to look up colours and roles). Each name carries its length, so
/// a name containing the separator cannot imitate two names (`New␁One` ≠ `New › One`).
pub(crate) fn category_cache_key(path: &[String]) -> String {
    let mut key = String::new();
    for part in path {
        push_category_key_part(&mut key, part);
    }
    key
}

/// Appends one path component to a `category_cache_key`: trimmed, lowercased, length-prefixed.
pub(crate) fn push_category_key_part(key: &mut String, part: &str) {
    let folded = part.trim().to_lowercase();
    key.push('\u{1}');
    key.push_str(&folded.len().to_string());
    key.push(':');
    key.push_str(&folded);
}

#[cfg(test)]
#[test]
fn category_cache_key_keeps_names_apart() {
    let two = ["New".to_string(), "One".to_string()];
    let one = ["New\u{1}One".to_string()];
    assert_ne!(category_cache_key(&two), category_cache_key(&one));
    assert_eq!(
        category_cache_key(&[" Essen ".to_string()]),
        category_cache_key(&["essen".to_string()])
    );
}

pub(crate) fn find_or_create_category(
    conn: &Connection,
    path: &[String],
    cache: &mut HashMap<String, i64>,
    created: &mut u32,
) -> CoreResult<i64> {
    let mut parent: Option<i64> = None;
    let mut key = String::new();
    for part in path {
        let trimmed = part.trim();
        push_category_key_part(&mut key, trimmed);
        if let Some(id) = cache.get(&key) {
            parent = Some(*id);
            continue;
        }
        let found = match categories_named(conn, parent, trimmed)?.as_slice() {
            [] => None,
            [id] => Some(*id),
            _ => {
                return Err(CoreError::invalid(trf(
                    "Der Kategorienpfad „{0}“ ist mehrdeutig.",
                    &[&path.join(" › ")],
                )));
            }
        };
        let id = match found {
            Some(id) => {
                // An imported path is user-owned even when it reuses a starter
                // row. Its literal name must survive a UI language switch.
                conn.execute("UPDATE categories SET builtin_role=NULL WHERE id=?1", [id])?;
                id
            }
            None => {
                let order: i32 = conn.query_row(
                    "SELECT IFNULL(MAX(sort_order), 0) + 1 FROM categories WHERE parent_id IS ?1",
                    [parent],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO categories(parent_id, name, sf_symbol, color_hex, sort_order, name_ms, parent_ms, symbol_ms, color_ms, order_ms, uuid)
                     VALUES (?1, ?2, 'tag', '#8E8E93', ?3, ?4, ?4, ?4, ?4, ?4, ?5)",
                    params![parent, trimmed, order, now_ms(), uuid::Uuid::new_v4().to_string()],
                )?;
                *created += 1;
                conn.last_insert_rowid()
            }
        };
        // Preserve the importer's established transfer semantics explicitly;
        // this role never grants localisation of an imported name. The `neutral`
        // role (stamp 0, like schema step 48 seeds it) is what classifies the
        // bookings (#931); it never overrides a role choice (`role_ms > 0`,
        // including a reset to inherit).
        if matches!(
            trimmed.to_lowercase().as_str(),
            "umbuchung" | "umbuchungen" | "geldtransit" | "transfer" | "transfers"
        ) {
            conn.execute(
                "UPDATE categories SET builtin_role = 'import:transfers',
                        role = CASE WHEN role IS NULL AND role_ms = 0 THEN 'neutral' ELSE role END
                  WHERE id = ?1",
                [id],
            )?;
        }
        cache.insert(key.clone(), id);
        parent = Some(id);
    }
    parent.ok_or_else(|| CoreError::InvalidInput {
        message: "empty category".into(),
    })
}

/// The own account of a single-account statement file: camt.053 `<Acct>`
/// (IBAN + currency) or MT940 `:25:` when it holds an IBAN. Files with
/// several statements name no single account.
fn statement_account(text: &str) -> Option<(String, String)> {
    static STMT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<(?:\w+:)?(?:Stmt|Rpt|Ntfctn)>").unwrap());
    static ACCT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<(?:\w+:)?Acct>(.*?)</(?:\w+:)?Acct>").unwrap());
    static IBAN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<(?:\w+:)?IBAN>\s*([^<]+?)\s*<").unwrap());
    static CCY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<(?:\w+:)?Ccy>\s*([^<]+?)\s*<").unwrap());
    static FIELD_25: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^:25:(.+)$").unwrap());
    if text.contains("BkToCstmr") {
        // camt.053 `Stmt`, camt.052 `Rpt`, camt.054 `Ntfctn`.
        if STMT.find_iter(text).count() != 1 {
            return None;
        }
        let block = ACCT.captures(text)?.get(1)?.as_str();
        let i = normalize_iban(IBAN.captures(block)?.get(1)?.as_str());
        let c = CCY
            .captures(block)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_uppercase())
            .unwrap_or_default();
        return validate_iban(&i).then_some((i, c));
    }
    // CSV mit Kopfblock (z. B. ING): Zeile `IBAN;DE89 …` vor der Kopfzeile.
    // Ganze CSV-Datensätze (ein mehrzeiliges Feld in Anführungszeichen bleibt
    // ein Feld) und nur bis zur Kopfzeile der Buchungen: eine IBAN in einem
    // Verwendungszweck ist nie das eigene Konto.
    let csv: Vec<String> = [';', ',', '\t']
        .iter()
        .map(|&d| {
            super::portal_import::split_csv(text, d)
                .into_iter()
                .take_while(|r| {
                    !r.iter().any(|c| {
                        let c = c.trim();
                        c.eq_ignore_ascii_case("Betrag") || c.eq_ignore_ascii_case("Amount")
                    })
                })
                .filter_map(|r| {
                    let mut cells = r.iter().map(|c| c.trim());
                    (cells.next()? == "IBAN").then(|| normalize_iban(cells.next().unwrap_or("")))
                })
                .collect::<Vec<String>>()
        })
        .find(|v| !v.is_empty())
        .unwrap_or_default();
    if let Some(first) = csv.first() {
        if csv.iter().any(|i| i != first) {
            return None;
        }
        return validate_iban(first).then(|| (first.clone(), String::new()));
    }
    let mut it = FIELD_25.captures_iter(text);
    let first = normalize_iban(it.next()?.get(1)?.as_str().trim());
    if it.any(|c| normalize_iban(c[1].trim()) != first) {
        return None;
    }
    validate_iban(&first).then(|| (first, String::new()))
}

/// The existing account an export most likely belongs to, so the assistant
/// can preselect it instead of creating a second archive account:
/// 1. the statement's own IBAN (+ currency when several accounts share it),
/// 2. the account already holding most of the bookings (date + amount; at
///    least half the rows and clearly ahead of the next one),
/// 3. an account named like the file ("Girokonto.csv" → "Girokonto").
pub(crate) fn suggest_account(
    conn: &Connection,
    text: &str,
    rows: &[MmRow],
    file_name: &str,
) -> CoreResult<Option<i64>> {
    let mut accounts: Vec<(i64, String, String, String)> = Vec::new();
    {
        let mut q = conn.prepare(
            "SELECT id, iban, currency, name FROM accounts WHERE deleted_ms IS NULL ORDER BY id",
        )?;
        for a in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
            accounts.push(a?);
        }
    }
    if let Some((iban, ccy)) = statement_account(text) {
        let same: Vec<_> = accounts
            .iter()
            .filter(|a| normalize_iban(&a.1) == iban)
            .collect();
        let pick: Vec<_> = if same.len() > 1 && !ccy.is_empty() {
            same.iter()
                .filter(|a| a.2.eq_ignore_ascii_case(&ccy))
                .collect()
        } else {
            same.iter().collect()
        };
        if pick.len() == 1 {
            return Ok(Some(pick[0].0));
        }
    }
    let dates = rows.iter().map(|r| r.booking_date.as_str());
    if let (Some(from), Some(to)) = (dates.clone().min(), dates.max()) {
        let mut have: HashMap<i64, HashMap<(String, i64), u32>> = HashMap::new();
        let mut q = conn.prepare(
            "SELECT t.account_id, t.booking_date, t.amount_cents FROM transactions t
               JOIN accounts a ON a.id = t.account_id
              WHERE a.deleted_ms IS NULL AND t.booking_date BETWEEN ?1 AND ?2",
        )?;
        for r in q.query_map(params![from, to], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (a, d, c) = r?;
            *have.entry(a).or_default().entry((d, c)).or_default() += 1;
        }
        let mut score: Vec<(u32, i64)> = have
            .into_iter()
            .map(|(a, mut m)| {
                let hits = rows
                    .iter()
                    .filter(|r| {
                        m.get_mut(&(r.booking_date.clone(), r.amount_cents))
                            .filter(|n| **n > 0)
                            .map(|n| *n -= 1)
                            .is_some()
                    })
                    .count() as u32;
                (hits, a)
            })
            .collect();
        score.sort_by(|x, y| y.cmp(x));
        if let Some(&(best, a)) = score.first() {
            let next = score.get(1).map_or(0, |s| s.0);
            if best as usize * 2 >= rows.len() && best > next.saturating_mul(2) {
                return Ok(Some(a));
            }
        }
    }
    let stem = account_name_from_file(file_name);
    let stem = stem
        .strip_suffix(" (Import)")
        .or_else(|| stem.strip_suffix(" (MoneyMoney)")) // suffix of earlier versions
        .unwrap_or(&stem)
        .trim()
        .to_lowercase();
    let named: Vec<_> = accounts
        .iter()
        .filter(|a| a.3.trim().to_lowercase() == stem)
        .collect();
    Ok((named.len() == 1).then(|| named[0].0))
}

/// The bank name older versions gave the offline account of an import: a
/// software name, shown in the sidebar (#1467).
const OLD_IMPORT_BANK_NAME: &str = "MoneyMoney-Import";

/// Clears that bank name on offline accounts; run on every open.
pub(crate) fn clear_old_import_bank_name(conn: &Connection) -> CoreResult<()> {
    conn.execute(
        "UPDATE accounts SET bank_name = '' WHERE connection_id IS NULL AND bank_name = ?1",
        [OLD_IMPORT_BANK_NAME],
    )?;
    Ok(())
}

pub(super) fn account_name_from_file(file_name: &str) -> String {
    let stem = file_name
        .rsplit('/')
        .next()
        .unwrap_or(file_name)
        .rsplit_once('.')
        .map(|x| x.0)
        .unwrap_or(file_name)
        .trim();
    if stem.is_empty() {
        "Datenimport".into()
    } else {
        format!("{stem} (Import)")
    }
}

fn run(
    conn: &Connection,
    rows: &[MmRow],
    file_name: &str,
    target: Option<i64>,
    preserve_categories: bool,
    preserve_notes: bool,
) -> CoreResult<Stats> {
    // categories created from here on may start as income (#931)
    let last_category = Vault::last_category_id(conn)?;
    let mut st = Stats {
        total: rows.len() as u32,
        ..Default::default()
    };
    let account_currency;
    match target {
        Some(id) => {
            account_currency = conn
                .query_row(
                    "SELECT currency FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
                    [id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .ok_or_else(|| CoreError::NotFound {
                    what: trf("Konto {0}", &[&id]),
                })?;
            st.account_id = id;
        }
        None => {
            account_currency = rows
                .first()
                .map(|r| r.currency.clone())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| "EUR".into());
            let gid = Vault::ensure_group(conn, ARCHIVE_GROUP, "archivebox", 90)?;
            conn.execute(
                "INSERT INTO accounts(connection_id, group_id, external_ref, name, bank_name, currency, kind,
                                      balance_cents, balance_date, sf_symbol, sort_order, created_ms)
                 VALUES (NULL, ?1, ?2, ?3, '', ?4, 'checking', 0, '', 'archivebox',
                         (SELECT IFNULL(MAX(sort_order),0)+1 FROM accounts), ?5)",
                params![
                    gid,
                    format!("moneymoney-{}", uuid::Uuid::new_v4()),
                    account_name_from_file(file_name),
                    account_currency,
                    now_ms()
                ],
            )?;
            st.account_id = conn.last_insert_rowid();
            st.account_created = true;
        }
    }

    let mut cat_cache = HashMap::new();
    merge_rows(
        conn,
        rows,
        &account_currency,
        preserve_categories,
        preserve_notes,
        &mut cat_cache,
        &mut st,
    )?;
    if st.account_created {
        let last = rows
            .iter()
            .map(|r| r.booking_date.as_str())
            .max()
            .unwrap_or("");
        conn.execute(
            "UPDATE accounts SET balance_cents = ?1, balance_date = ?2 WHERE id = ?3",
            params![st.balance_cents, last, st.account_id],
        )?;
    }
    // Rows without a MoneyMoney category get the regular rule treatment.
    Vault::apply_rules_inner(conn, true)?;
    // a category of the export next to an existing split (#1662)
    crate::planning::enforce_split_rules(conn)?;
    Vault::seed_income_roles(conn, Some(last_category))?;
    Ok(st)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ImportedSourceBooking {
    booking: i64,
    purpose: String,
    booking_text: String,
}

pub(super) struct SourceTextChange {
    row: ImportedSourceBooking,
    purpose: Option<String>,
    booking_text: Option<String>,
}

impl SourceTextChange {
    fn changed(&self) -> bool {
        self.purpose.is_some() || self.booking_text.is_some()
    }
}

fn source_setting(account: i64, row: &MmRow) -> Option<String> {
    row.source_key
        .as_ref()
        .map(|key| format!("mm_db_booking:{account}:{key}"))
}

fn imported_source(
    conn: &Connection,
    account: i64,
    row: &MmRow,
) -> CoreResult<Option<SourceTextChange>> {
    let Some(key) = source_setting(account, row) else {
        return Ok(None);
    };
    let Some(previous) = Vault::setting_inner(conn, &key)?
        .and_then(|value| serde_json::from_str::<ImportedSourceBooking>(&value).ok())
    else {
        return Ok(None);
    };
    let local = conn
        .prepare_cached(
            "SELECT purpose, booking_text, deleted_ms IS NULL AND external_id LIKE 'mm-%'
           FROM transactions WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![account, previous.booking], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })
        .optional()?;
    let Some((purpose, booking_text, editable)) = local else {
        return Ok(None);
    };
    let source_purpose = row.stored_purpose();
    Ok(Some(SourceTextChange {
        purpose: (editable && purpose == previous.purpose && source_purpose != purpose)
            .then_some(source_purpose),
        booking_text: (editable
            && booking_text == previous.booking_text
            && row.booking_text != booking_text)
            .then(|| row.booking_text.clone()),
        row: previous,
    }))
}

fn remember_source(conn: &Connection, account: i64, row: &MmRow, booking: i64) -> CoreResult<()> {
    let Some(key) = source_setting(account, row) else {
        return Ok(());
    };
    let value = serde_json::to_string(&ImportedSourceBooking {
        booking,
        purpose: row.stored_purpose(),
        booking_text: row.booking_text.clone(),
    })
    .map_err(|e| CoreError::invalid(e.to_string()))?;
    conn.prepare_cached(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value <> excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}

pub(super) fn source_matches<R: Borrow<MmRow>>(
    conn: &Connection,
    account: i64,
    rows: &[R],
    existing: &[Existing],
    used: &mut [bool],
) -> CoreResult<Vec<Option<(usize, SourceTextChange)>>> {
    if rows.iter().all(|r| r.borrow().source_key.is_none()) {
        return Ok(rows.iter().map(|_| None).collect());
    }
    let ids: HashMap<_, _> = existing
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id, i))
        .collect();
    rows.iter()
        .map(|row| {
            let Some(change) = imported_source(conn, account, row.borrow())? else {
                return Ok(None);
            };
            let Some(&index) = ids.get(&change.row.booking).filter(|&&i| !used[i]) else {
                return Ok(None);
            };
            used[index] = true;
            Ok(Some((index, change)))
        })
        .collect()
}

struct ImportPlan<'a> {
    rows: Cow<'a, [MmRow]>,
    fold_ids: Vec<Option<(usize, Vec<i64>)>>,
    match_of: Vec<Option<usize>>,
    sources: Vec<Option<(usize, SourceTextChange)>>,
    issues: Vec<MoneyMoneyDbBookingIssue>,
}

fn plan_import<'a>(
    conn: &Connection,
    account: i64,
    rows: &'a [MmRow],
    existing: &[Existing],
    held_ids: &[i64],
) -> CoreResult<ImportPlan<'a>> {
    // #877: split bookings whose parts an earlier import left as bookings of their own are
    // imported whole and the parts folded into them; the other rows as before
    let (mut plan, mut kept) = fold_plan(conn, rows, existing)?;
    let original = rows;
    let (rows, fold_ids, match_of, cut, sources) = loop {
        let (all, fold_ids, cut) = with_folds(original, &plan, existing);
        let mut used = vec![false; existing.len()];
        used.iter_mut()
            .zip(existing)
            .for_each(|(u, e)| *u = held_ids.contains(&e.id));
        let sources = source_matches(conn, account, &all, existing, &mut used)?;
        let remaining: Vec<_> = all
            .iter()
            .zip(&sources)
            .filter_map(|(r, s)| s.is_none().then_some(r))
            .collect::<Vec<&MmRow>>();
        let fallback = match_unused(&remaining, existing, &mut used);
        let mut fallback = fallback.into_iter();
        let match_of: Vec<_> = sources
            .iter()
            .map(|s| {
                s.as_ref().map(|(i, _)| *i).or_else(|| {
                    if s.is_none() {
                        fallback.next().flatten()
                    } else {
                        None
                    }
                })
            })
            .collect();
        // A fold row stays with the old path when its booking here is deleted, split or
        // one of its parts, or when another row matches one of its parts (that part is
        // the other row's booking).
        let mut bad = Vec::new();
        for (i, f) in fold_ids.iter().enumerate() {
            let Some((orig, ids)) = f else { continue };
            let own = match_of[i].map(|j| &existing[j]);
            let taken = match_of
                .iter()
                .enumerate()
                .any(|(k, m)| k != i && m.is_some_and(|j| ids.contains(&existing[j].id)));
            let kind = if taken || own.is_some_and(|e| ids.contains(&e.id)) {
                MoneyMoneyDbIssueKind::OldPartsTaken
            } else if own.is_some_and(|e| e.deleted || e.split_set) {
                MoneyMoneyDbIssueKind::BookingChanged
            } else {
                continue;
            };
            bad.push((*orig, kind));
        }
        if bad.is_empty() {
            break (all, fold_ids, match_of, cut, sources);
        }
        for (i, kind) in bad {
            plan.remove(&i);
            kept.insert(i, kind);
        }
    };
    // parts left out of a row taken apart, for no reason given above
    for i in cut {
        kept.entry(i)
            .or_insert(MoneyMoneyDbIssueKind::OldPartsIncomplete);
    }
    let mut kept: Vec<_> = kept.into_iter().collect();
    kept.sort_unstable_by_key(|(i, _)| *i);
    let issues = kept
        .into_iter()
        .map(|(i, kind)| row_issue(&original[i], Some(original[i].amount_cents), kind))
        .collect();

    Ok(ImportPlan {
        rows,
        fold_ids,
        match_of,
        sources,
        issues,
    })
}

pub(super) fn preview_db_changes(
    conn: &Connection,
    account: i64,
    rows: &[MmRow],
) -> CoreResult<(u32, u32)> {
    let existing = load_existing(conn, account)?;
    let (rows, _, held_ids) = without_held_parts(rows, &existing);
    let plan = plan_import(conn, account, &rows, &existing, &held_ids)?;
    let changed = plan
        .sources
        .iter()
        .flatten()
        .filter(|(_, s)| s.changed())
        .count();
    let new = plan.match_of.iter().filter(|m| m.is_none()).count();
    Ok((changed as u32, new as u32))
}

/// Merges normalised rows into the account `st.account_id`: new rows are
/// inserted, rows already present (same fingerprint, counted as a multiset) are
/// only enriched with category / note. Rules are *not* run here.
pub(crate) fn merge_rows(
    conn: &Connection,
    rows: &[MmRow],
    account_currency: &str,
    preserve_categories: bool,
    preserve_notes: bool,
    cat_cache: &mut HashMap<String, i64>,
    st: &mut Stats,
) -> CoreResult<()> {
    let existing = load_existing(conn, st.account_id)?;
    let (rows, held, held_ids) = without_held_parts(rows, &existing);
    st.held.extend(held);
    st.held_ids.extend(held_ids);
    let rows = &*rows;
    let ImportPlan {
        rows,
        fold_ids,
        match_of,
        sources,
        issues,
    } = plan_import(conn, st.account_id, rows, &existing, &st.held_ids)?;
    st.issues.extend(issues);

    let mut source_counts = HashMap::new();
    let mut existing_counts = HashMap::new();
    if rows.iter().any(|r| r.source_key.is_some()) {
        for r in rows.iter() {
            *source_counts.entry(r.fp()).or_insert(0_u32) += 1;
        }
        for e in &existing {
            *existing_counts.entry(e.fp.as_str()).or_insert(0_u32) += 1;
        }
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        let fold = fold_ids[i].as_ref().map(|(_, ids)| ids.as_slice());
        let fp = r.fp();
        let k = {
            let n = seen.entry(fp.clone()).or_insert(0);
            let k = *n;
            *n += 1;
            k
        };
        let cat_id = if preserve_categories {
            let path = r.category_path();
            if path.is_empty() {
                None
            } else {
                Some(find_or_create_category(
                    conn,
                    &path,
                    cat_cache,
                    &mut st.categories_created,
                )?)
            }
        } else {
            None
        };
        // #877: without categories a split booking has no splits; it takes the
        // parts' notes. `notes`: how many MoneyMoney notes `note` carries.
        let (note_text, notes): (Cow<str>, u32) = if !preserve_notes {
            (Cow::Borrowed(""), 0)
        } else if preserve_categories || r.splits.is_empty() || fold.is_some() {
            // folded parts keep their own notes
            (Cow::Borrowed(&r.note), u32::from(!r.note.is_empty()))
        } else {
            let own = std::iter::once(&r.note).chain(r.splits.iter().map(|s| &s.note));
            let lines = std::iter::once(r.note.trim().to_string())
                .chain(r.splits.iter().map(|s| split_note(s, true)));
            (
                Cow::Owned(join_notes(lines)),
                own.filter(|n| !n.trim().is_empty()).count() as u32,
            )
        };
        let note: &str = &note_text;
        if let Some(e) = match_of[i].map(|j| &existing[j]) {
            st.duplicates += 1;
            if e.deleted {
                continue;
            }
            let mut changed = false;
            if let Some((_, change)) = &sources[i] {
                if change.changed() {
                    conn.execute(
                        "UPDATE transactions SET purpose = COALESCE(?2, purpose),
                         booking_text = COALESCE(?3, booking_text),
                         text_ms = CASE WHEN ?2 IS NULL THEN text_ms ELSE ?5 END,
                         import_fp = CASE WHEN ?2 IS NULL THEN import_fp ELSE ?4 END
                         WHERE id = ?1",
                        params![e.id, change.purpose, change.booking_text, fp, now_ms()],
                    )?;
                    changed = true;
                }
                remember_source(conn, st.account_id, r, e.id)?;
            } else if e.fp == fp
                && source_counts.get(&fp) == Some(&1)
                && existing_counts.get(fp.as_str()) == Some(&1)
            {
                remember_source(conn, st.account_id, r, e.id)?;
            }
            if let Some(c) = cat_id.filter(|_| e.category_source != "manual") {
                conn.execute(
                    "UPDATE transactions SET category_id = ?1, rule_id = NULL, category_source = 'manual', category_ms = ?3 WHERE id = ?2",
                    params![c, e.id, now_ms()],
                )?;
                changed = true;
            }
            // #877: a booking already here (e.g. from the bank) becomes the split
            // booking, unless the user categorised or split it.
            if preserve_categories
                && fold.is_none()
                && !r.splits.is_empty()
                && !e.split_set
                && e.category_source != "manual"
            {
                write_splits(conn, e.id, &r.splits, preserve_notes, cat_cache, st)?;
                crate::planning::clear_split_category(conn, e.id)?;
                changed = true;
            }
            if !note.is_empty() && e.note.trim().is_empty() {
                conn.execute(
                    "UPDATE transactions SET note = ?1, note_ms = ?3 WHERE id = ?2",
                    params![note, e.id, now_ms()],
                )?;
                st.notes += notes;
                changed = true;
            }
            if let Some(ids) = fold {
                fold_old_parts(conn, e.id, r, ids)?;
                // the next import finds the split booking itself
                conn.execute(
                    "UPDATE transactions SET import_fp = ?2 WHERE id = ?1 AND import_fp = ''",
                    params![e.id, fp],
                )?;
                changed = true;
            }
            if changed {
                st.enriched += 1;
            }
            continue;
        }
        // A row kept apart by its end-to-end reference shares the fingerprint of
        // the booking already here: take the next free id ((account, external_id)
        // is unique, soft-deleted rows included).
        let mut k = k;
        while conn
            .prepare_cached(
                "SELECT 1 FROM transactions WHERE account_id = ?1 AND external_id = ?2",
            )?
            .exists(params![st.account_id, format!("mm-{fp}-{k}")])?
        {
            k += 1;
        }
        conn.prepare_cached(
            "INSERT INTO transactions(account_id, external_id, booking_date, value_date, amount_cents, currency,
                    counterparty, counterparty_iban, purpose, booking_text, category_id, category_source, checked, note, import_fp, category_ms, note_ms,
                    end_to_end_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15, ?16, ?17)",
        )?
        .execute(params![
            st.account_id,
            format!("mm-{fp}-{k}"),
            r.booking_date,
            r.value_date,
            r.amount_cents,
            if r.currency.is_empty() { account_currency } else { &r.currency },
            r.name,
            r.iban,
            r.stored_purpose(),
            r.booking_text,
            cat_id,
            if cat_id.is_some() { "manual" } else { "none" },
            note,
            fp,
            if cat_id.is_some() { now_ms() } else { 0 },
            if note.is_empty() { 0 } else { now_ms() },
            // Stored directly: `stored_purpose` skips an EREF already in the text,
            // so the next import could not recover it from the purpose (#1995).
            // The column is NOT NULL, "" = unknown (`e2e_ref` reads it as none).
            r.stored_e2e()
        ])?;
        let id = conn.last_insert_rowid();
        remember_source(conn, st.account_id, r, id)?;
        if let Some(ids) = fold {
            // checked only when every part was, as on the bank's booking
            conn.execute("UPDATE transactions SET checked = 0 WHERE id = ?1", [id])?;
            // the parts were counted already and go now
            fold_old_parts(conn, id, r, ids)?;
            st.new += 1;
            st.notes += notes;
            continue;
        }
        if preserve_categories && !r.splits.is_empty() {
            write_splits(conn, id, &r.splits, preserve_notes, cat_cache, st)?;
        }
        st.new += 1;
        st.balance_cents = st.balance_cents.saturating_add(r.amount_cents);
        st.notes += notes;
    }
    Ok(())
}

/// Scalable's direct feed (`… <ISIN> × <qty>`) and MoneyMoney (`<security> <qty> Stk`)
/// describe the same trade differently: equal quantity and the ISIN (or the full
/// security name) make them twins.
fn scalable_trade_twin(bank: &str, imported: &str, bank_name: &str) -> bool {
    let Some((prefix, quantity)) = bank.rsplit_once(" × ") else {
        return false;
    };
    let Some(isin) = prefix.split_whitespace().last() else {
        return false;
    };
    if isin.len() != 12
        || !isin
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    let imported = imported.trim();
    let Some((prefix, unit)) = imported.rsplit_once(char::is_whitespace) else {
        return false;
    };
    if !unit.eq_ignore_ascii_case("Stk") && !unit.eq_ignore_ascii_case("Stk.") {
        return false;
    }
    let Some((security, imported_quantity)) = prefix.trim_end().rsplit_once(char::is_whitespace)
    else {
        return false;
    };
    let parse = |s: &str| s.replace(',', ".").parse::<f64>().ok();
    let (Some(a), Some(b)) = (parse(quantity), parse(imported_quantity)) else {
        return false;
    };
    if !a.is_finite() || !b.is_finite() || a <= 0.0 || b <= 0.0 || (a - b).abs() > 0.0000005 {
        return false;
    }
    let security = fold(security);
    let bank_name = fold(bank_name);
    security.contains(&fold(isin)) || (bank_name.len() >= 12 && security == bank_name)
}

#[test]
fn scalable_trade_description_matching() {
    let bank = "Sparplan · IE00B8GKDB10 × 0.931214";
    let name = "Vanguard FTSE All-World High Dividend Yield (Dist)";
    assert!(scalable_trade_twin(
        bank,
        "Vanguard FTSE All-World High Dividend Yield (Dist) 0.931214 Stk",
        name
    ));
    assert!(!scalable_trade_twin(
        bank,
        "Vanguard FTSE All-World High Dividend Yield (Dist) 0.931215 Stk",
        name
    ));
    assert!(!scalable_trade_twin(
        bank,
        "Vanguard Other Fund 0.931214 Stk",
        "Vanguard"
    ));
}

/// Finds the one not-yet-adopted MoneyMoney row (`mm-*`) that is the twin of a bank
/// booking: same amount, booking date within ±2 days and a matching counterparty
/// (IBAN, name, or the MoneyMoney name appearing in the bank's name/purpose).
///
/// Several candidates (#830, e.g. two equal card payments at comdirect, where the
/// bank names itself as counterparty) are resolved only when that is safe:
/// the one closest in date wins; among equally close ones that the bank cannot tell
/// apart either (see [`same_twin`]), the first is taken – the second bank booking then
/// finds the other. Otherwise the one with the bank's own text wins (see [`pick_twin`]).
/// Anything else stays ambiguous and yields `None`.
fn find_twin(
    conn: &Connection,
    account_id: i64,
    exclude_id: Option<i64>,
    date: &str,
    cents: i64,
    currency: &str,
    iban: &str,
    name: &str,
    purpose: &str,
    e2e: &str,
) -> CoreResult<TwinSearch> {
    let mut stmt = conn.prepare_cached(TWIN_CANDIDATES_SQL)?;
    let rows = stmt.query_map(
        params![account_id, cents, exclude_id.unwrap_or(-1), date, currency],
        |r| {
            Ok(Twin {
                id: r.get(0)?,
                name: r.get(1)?,
                iban: r.get(2)?,
                purpose: r.get(3)?,
                date: r.get(4)?,
                category: r.get(5)?,
                note: r.get(6)?,
                days: r.get::<_, f64>(7)?.round() as i64,
                e2e: r.get(8)?,
            })
        },
    )?;
    // names and purposes without accents: MoneyMoney writes "Muller" where the
    // bank sends "Müller"; the tax lines keep their own normalisation
    let (n_iban, n_name, n_purpose) = (norm(iban), fold(name), fold(purpose));
    let (tax_name, tax_purpose) = (norm(name), norm(purpose));
    let scalable: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1 AND external_ref LIKE 'sc:cash:%')",
        [account_id],
        |r| r.get(0),
    )?;
    let mut hits = Vec::new();
    for row in rows {
        let t = row?;
        let (m_iban, m_name) = (norm(&t.iban), fold(&t.name));
        let ok = if !n_iban.is_empty() && !m_iban.is_empty() {
            n_iban == m_iban
        } else {
            let long = n_name.len() >= 3 && m_name.len() >= 3;
            (long && (n_name.contains(&m_name) || m_name.contains(&n_name)))
                || (m_name.len() >= 3 && (n_purpose.contains(&m_name) || n_name.contains(&m_name)))
                // the bank sends no counterparty (comdirect REST, some debits): the
                // purposes still start the same (reference numbers, invoice text)
                || purposes_alike(&n_purpose, &fold(&t.purpose))
                || (tax_name.is_empty()
                    && same_tax_line(&tax_purpose, &norm(&t.name), &norm(&t.purpose)))
        };
        if ok || (scalable && t.days == 0 && scalable_trade_twin(purpose, &t.purpose, name)) {
            hits.push(t);
        }
    }
    let found = pick_twin(&hits, &n_purpose, e2e);
    // A twin on another day is a guess. When the bank has another booking of this amount
    // closer to that day (daily interest: 1,23 € on the 14th, 16th and 17th, the imported
    // row on the 14th), the row is that booking's twin: taking it here would move a
    // booking to the wrong day.
    if let TwinSearch::Found(id) = found
        && let Some(twin) = hits.iter().find(|t| t.id == id && t.days > 0)
        && bank_booking_closer(
            conn, account_id, exclude_id, &twin.date, twin.days, cents, currency,
        )?
    {
        return Ok(TwinSearch::NoCandidate);
    }
    Ok(found)
}

/// Another live bank booking (no imported row, adopted or not, and no hold) of amount
/// `cents` and `currency` in the account, `exclude_id` aside, less than `days` days away
/// from `twin_date`.
fn bank_booking_closer(
    conn: &Connection,
    account_id: i64,
    exclude_id: Option<i64>,
    twin_date: &str,
    days: i64,
    cents: i64,
    currency: &str,
) -> CoreResult<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM transactions
              WHERE account_id = ?1 AND amount_cents = ?2 AND id != ?3 AND deleted_ms IS NULL
                AND external_id NOT LIKE 'mm-%' AND external_id NOT LIKE 'pending-%'
                AND external_id NOT LIKE 'advanzia-hold-%'
                AND import_fp = ''
                AND booking_date BETWEEN date(?4, '-2 days') AND date(?4, '+2 days')
                AND abs(julianday(booking_date) - julianday(?4)) < ?5
                AND (?6 = '' OR currency = '' OR upper(currency) = upper(?6))",
        )?
        .exists(params![
            account_id,
            cents,
            exclude_id.unwrap_or(-1),
            twin_date,
            days,
            currency
        ])?)
}

/// Imported rows of amount `?2` within two days of `?4`. The BETWEEN bounds, a
/// day wider than the window, let `tx_amount_date` find the candidates; the
/// julianday test still decides. Card holds an older „Abrufweg umstellen“
/// marked (`mm-switch-pending-hold-…`) are never twins: the booking taking one over
/// would keep the hold's date and text (#1134). Nor is a row in another currency
/// than `?5`: the same number is another amount there ([`IMPORTED_BY_FP_SQL`] too,
/// the fingerprint leaves the currency out). An empty currency does not decide.
const TWIN_CANDIDATES_SQL: &str =
    "SELECT id, counterparty, counterparty_iban, purpose, booking_date,
        IFNULL(category_id, 0), trim(IFNULL(note, '')),
        abs(julianday(booking_date) - julianday(?4)), end_to_end_id
   FROM transactions
  WHERE account_id = ?1 AND external_id LIKE 'mm-%' AND amount_cents = ?2
    AND external_id NOT LIKE 'mm-switch-pending-hold-%'
    AND deleted_ms IS NULL AND id != ?3
    AND booking_date BETWEEN date(?4, '-3 days') AND date(?4, '+3 days')
    AND abs(julianday(booking_date) - julianday(?4)) <= 2
    AND (?5 = '' OR currency = '' OR upper(currency) = upper(?5))
  ORDER BY id";

/// A MoneyMoney row that may be the twin of a bank booking.
struct Twin {
    id: i64,
    name: String,
    iban: String,
    purpose: String,
    date: String,
    category: i64,
    note: String,
    /// distance of the booking dates in days
    days: i64,
    /// end-to-end reference ("" = none)
    e2e: String,
}

/// The candidate to adopt: the only one, else the unique closest in date, else the
/// first of equally close candidates that are interchangeable ([`same_twin`]).
/// Candidates that differ, e.g. two payments of the same amount to one party on
/// one day, are told apart by the bank booking's own text (`purpose`, folded, #3155),
/// also without the references the MoneyMoney import appends to theirs. Before
/// all that, the bank booking's end-to-end reference `e2e` decides when candidates
/// name it (#3571), also between interchangeable ones: the adopted row keeps its
/// reference, and the next fetch compares it. Only the first word counts, as older
/// imports kept no more.
/// Candidates come ordered by id.
fn pick_twin(hits: &[Twin], purpose: &str, e2e: &str) -> TwinSearch {
    let Some(closest) = hits.iter().map(|t| t.days).min() else {
        return TwinSearch::NoCandidate;
    };
    let mut best: Vec<&Twin> = hits.iter().filter(|t| t.days == closest).collect();
    let interchangeable = |set: &[&Twin]| set.iter().all(|t| same_twin(set[0], t));
    // several candidates of which only some without a reference are left: being the last one
    // proves nothing, its text has to agree (Codex 22.12.2026)
    let mut only_unnamed = false;
    if let Some(e2e) = e2e_ref(e2e) {
        let all = best.len();
        // a candidate naming another reference is another payment, even when it is the only one
        best.retain(|t| e2e_ref(&t.e2e).is_none_or(|r| refs_same(r, e2e)));
        if best.iter().any(|t| e2e_ref(&t.e2e).is_some()) {
            best.retain(|t| e2e_ref(&t.e2e).is_some());
        } else {
            only_unnamed = best.len() < all;
        }
        if best.is_empty() {
            return TwinSearch::NoCandidate;
        }
    }
    if only_unnamed && purpose.is_empty() {
        return TwinSearch::Ambiguous;
    }
    if only_unnamed || (!interchangeable(&best) && !purpose.is_empty()) {
        best.retain(|t| {
            fold(&t.purpose) == purpose || fold(purpose_before_refs(&t.purpose)) == purpose
        });
    }
    match best.first() {
        Some(first) if interchangeable(&best) => TwinSearch::Found(first.id),
        _ => TwinSearch::Ambiguous,
    }
}

/// Result of looking for the imported twin of a bank booking. `Ambiguous` (several
/// candidates the bank cannot tell apart) differs from `NoCandidate`: a search on
/// another date must not be tried after it, it could pick a wrong row.
enum TwinSearch {
    Found(i64),
    NoCandidate,
    Ambiguous,
}

/// Outcome of adopting an imported row or merging a synced twin, see [`TwinSearch`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TwinOutcome {
    Done,
    NoCandidate,
    Ambiguous,
}

/// Two MoneyMoney rows the bank booking cannot tell apart: same date, counterparty,
/// IBAN, category and note, and the same purpose apart from the SEPA references
/// MoneyMoney appends (`EREF: …`, `MREF: …`, `CRED: …`), which the bank may not send
/// for card payments. Rows that differ in content (e.g. "Brötchen" / "Kuchen") are not
/// twins: guessing would put the bank's id on the wrong one.
fn same_twin(a: &Twin, b: &Twin) -> bool {
    a.date == b.date
        && norm(&a.name) == norm(&b.name)
        && norm(&a.iban) == norm(&b.iban)
        && a.category == b.category
        && a.note == b.note
        && norm(&purpose_without_refs(&a.purpose)) == norm(&purpose_without_refs(&b.purpose))
}

/// Purpose without the `EREF: …` / `MREF: …` / `CRED: …` parts that
/// [`MmRow::stored_purpose`] appends.
fn purpose_without_refs(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut words = p.split_whitespace();
    while let Some(w) = words.next() {
        if matches!(w, "EREF:" | "MREF:" | "CRED:") {
            words.next();
        } else {
            out.push(w);
        }
    }
    out.join(" ")
}

/// `short` is the bank's `full` text cut off by the exporting app (Outbank keeps
/// only the start of long texts): at least 24 characters, and all of them the
/// start of `full`. Stricter than [`purposes_alike`], which also accepts two
/// texts that only begin alike ("… Filiale A" / "… Filiale B", #1995).
fn cut_off_start(full: &str, short: &str) -> bool {
    const MIN: usize = 24;
    short.chars().count() >= MIN && full.len() > short.len() && full.starts_with(short)
}

/// Purpose up to the first `EREF:` / `MREF:` / `CRED:` that [`MmRow::stored_purpose`]
/// appends: they come last, and a value may have several words (a mandate).
fn purpose_before_refs(p: &str) -> &str {
    let end = ["EREF:", "MREF:", "CRED:"]
        .iter()
        .filter_map(|label| {
            p.match_indices(label)
                .map(|(i, _)| i)
                .find(|&i| i == 0 || p[..i].ends_with(char::is_whitespace))
        })
        .min()
        .unwrap_or(p.len());
    p[..end].trim_end()
}

/// Two normalised purposes that share a long common start (≥ 24 characters).
fn purposes_alike(a: &str, b: &str) -> bool {
    const MIN: usize = 24;
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count() >= MIN
}

/// [`purposes_alike`] for the passes that match without any name on the row: one
/// purpose is the other cut off, at least as long as the shared start there; differing
/// ends ("… Filiale Berlin" / "… Filiale Hamburg") keep them apart.
fn purpose_cut_off(a: &str, b: &str) -> bool {
    const MIN: usize = 24;
    let (short, long) = if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    short.chars().count() >= MIN && long.starts_with(short)
}

/// Two names that cannot be one counterparty: both present and neither contains the
/// other nor do they share a word of three letters or more ("REWE" and "ALDI"; not
/// "Apple" and "APPLE.COM/BILL").
fn names_compatible(row_name: &str, e: &Existing) -> bool {
    let a = fold(row_name);
    let b = &e.name_fold;
    if a.is_empty() || b.is_empty() || a.contains(b.as_str()) || b.contains(a.as_str()) {
        return true;
    }
    // words many names share say nothing about the counterparty (Codex 22.12.2026)
    const COMMON: &[&str] = &[
        "gmbh",
        "ohg",
        "mbh",
        "ltd",
        "inc",
        "llc",
        "und",
        "der",
        "die",
        "das",
        "the",
        "and",
        "www",
        "com",
        "deutschland",
        "germany",
        "europe",
    ];
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .map(fold)
            .filter(|w| w.chars().count() >= 3 && !COMMON.contains(&w.as_str()))
            .collect()
    };
    let theirs = words(&e.name_words);
    words(row_name).iter().any(|w| theirs.contains(w))
}

/// Row and booking purposes both present and saying different things: neither is the
/// other cut off ("Rechnung 17" and "Rechnung 18").
fn purposes_contradict(row_purpose: &str, e: &Existing) -> bool {
    let a = fold(&purpose_without_refs(row_purpose));
    let b = e.purpose_fold.as_str();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (short, long) = if a.len() <= b.len() {
        (a.as_str(), b)
    } else {
        (b, a.as_str())
    };
    let Some(rest) = long.strip_prefix(short) else {
        return true;
    };
    // "Rechnung 17" is not "Rechnung 178" cut off; a long text may be cut within a number
    short.chars().count() < 24
        && short.ends_with(|c: char| c.is_ascii_digit())
        && rest.starts_with(|c: char| c.is_ascii_digit())
}

/// Tax lines of the first account holder: the bank's short text and the full
/// names MoneyMoney shows for it (all normalised). The second holder's lines
/// (`Kap.ertr.st2`, `SoliZuschl.2`) keep their text there and match exactly.
const TAX_LINES: [(&str, &[&str]); 2] = [
    (
        "kapertrst1",
        &["kapitalertragsteuer", "kapitalertragssteuer"],
    ),
    ("solizuschl1", &["solidaritätszuschlag"]),
];

/// The bank's short tax text and a MoneyMoney row carrying the full name.
fn same_tax_line(bank_purpose: &str, mm_name: &str, mm_purpose: &str) -> bool {
    TAX_LINES.iter().any(|(short, full)| {
        bank_purpose == *short && (full.contains(&mm_name) || full.contains(&mm_purpose))
    })
}

/// An imported row with fingerprint `?2`. `import_fp != ''` is always true for a
/// fingerprint, but SQLite uses the partial index `tx_import_fp` only when the query
/// repeats its condition: a bound `import_fp = ?2` does not imply it.
/// The fingerprint leaves the end-to-end reference out: with one in `?4` (its first
/// word, as older imports kept no more), a row naming another is no match, and one
/// naming it goes first (#3571).
const IMPORTED_BY_FP_SQL: &str = "SELECT id FROM transactions
     WHERE account_id = ?1 AND import_fp = ?2 AND import_fp != ''
       AND external_id LIKE 'mm-%' AND external_id NOT LIKE 'mm-switch-pending-hold-%'
       AND (?3 = '' OR currency = '' OR upper(currency) = upper(?3))
       AND deleted_ms IS NULL
       AND (?4 = '' OR trim(end_to_end_id) IN ('', ?4)
            OR (instr(?4, ' ') = 0 AND substr(trim(end_to_end_id), 1, length(?4) + 1) = ?4 || ' ')
            OR (instr(trim(end_to_end_id), ' ') = 0
                AND substr(?4, 1, length(trim(end_to_end_id)) + 1) = trim(end_to_end_id) || ' '))
     ORDER BY ?4 != '' AND trim(end_to_end_id) = '', id LIMIT 1";

/// A FinTS/API booking arrives that was already imported from MoneyMoney:
/// take over the row (category + note stay) instead of inserting a duplicate.
/// Exact fingerprint first, then a unique fuzzy twin (see [`find_twin`]).
/// Returns true when an imported row was adopted.
#[cfg(test)]
pub(crate) fn adopt_import(
    conn: &Connection,
    account_id: i64,
    external_id: &str,
    date: &str,
    cents: i64,
    iban: &str,
    name: &str,
    purpose: &str,
    booking_text: &str,
) -> CoreResult<bool> {
    Ok(adopt_import_outcome(
        conn,
        account_id,
        external_id,
        date,
        cents,
        "",
        iban,
        name,
        purpose,
        booking_text,
        "",
    )? == TwinOutcome::Done)
}

/// [`adopt_import`] that tells "no candidate" from an ambiguous set.
fn adopt_import_outcome(
    conn: &Connection,
    account_id: i64,
    external_id: &str,
    date: &str,
    cents: i64,
    currency: &str,
    iban: &str,
    name: &str,
    purpose: &str,
    booking_text: &str,
    e2e: &str,
) -> CoreResult<TwinOutcome> {
    // store_fetch has checked this already; other callers rely on it here:
    // taking over another row would break the unique key.
    let taken = conn
        .prepare_cached(
            // includes soft-deleted rows: (account, external_id) is unique
            "SELECT 1 FROM transactions WHERE account_id = ?1 AND external_id = ?2",
        )?
        .exists(params![account_id, external_id])?;
    if taken {
        return Ok(TwinOutcome::NoCandidate);
    }
    let fp = fingerprint(date, cents, iban, name, purpose);
    let by_fp: Option<i64> = conn
        .prepare_cached(IMPORTED_BY_FP_SQL)?
        .query_row(
            params![account_id, fp, currency, e2e_ref(e2e).unwrap_or_default()],
            |r| r.get(0),
        )
        .optional()?;
    let id = match by_fp {
        Some(id) => id,
        None => match find_twin(
            conn, account_id, None, date, cents, currency, iban, name, purpose, e2e,
        )? {
            TwinSearch::Found(id) => id,
            TwinSearch::NoCandidate => return Ok(TwinOutcome::NoCandidate),
            TwinSearch::Ambiguous => return Ok(TwinOutcome::Ambiguous),
        },
    };
    take_over(conn, id, external_id, iban, booking_text)?;
    Ok(TwinOutcome::Done)
}

/// The names a bank booking can match an imported row by: the displayed one,
/// then the ordinary counterparty when the bank names an ultimate party (#1721).
fn names_to_match<'a>(name: &'a str, original: &'a str) -> impl Iterator<Item = &'a str> {
    let original = original.trim();
    std::iter::once(name)
        .chain((!original.is_empty() && original != name.trim()).then_some(original))
}

/// [`adopt_import`] for a booking that names an ultimate party: the MoneyMoney
/// row may still carry the ordinary counterparty `original`. Without an IBAN
/// only the name finds it, so that name is tried when the displayed one misses.
#[allow(clippy::too_many_arguments)]
pub(crate) fn adopt_import_or_original(
    conn: &Connection,
    account_id: i64,
    external_id: &str,
    date: &str,
    cents: i64,
    currency: &str,
    iban: &str,
    name: &str,
    original: &str,
    purpose: &str,
    booking_text: &str,
    e2e: &str,
) -> CoreResult<TwinOutcome> {
    let mut result = TwinOutcome::NoCandidate;
    for n in names_to_match(name, original) {
        match adopt_import_outcome(
            conn,
            account_id,
            external_id,
            date,
            cents,
            currency,
            iban,
            n,
            purpose,
            booking_text,
            e2e,
        )? {
            TwinOutcome::Done => return Ok(TwinOutcome::Done),
            TwinOutcome::Ambiguous => result = TwinOutcome::Ambiguous,
            TwinOutcome::NoCandidate => {}
        }
    }
    Ok(result)
}

/// [`merge_synced_twin`] that also tries the ordinary counterparty `original`
/// (see [`adopt_import_or_original`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_synced_twin_or_original(
    conn: &Connection,
    bank_id: i64,
    date: &str,
    cents: i64,
    iban: &str,
    name: &str,
    original: &str,
    purpose: &str,
) -> CoreResult<TwinOutcome> {
    let mut result = TwinOutcome::NoCandidate;
    for n in names_to_match(name, original) {
        match merge_synced_twin_outcome(conn, bank_id, date, cents, iban, n, purpose)? {
            TwinOutcome::Done => return Ok(TwinOutcome::Done),
            TwinOutcome::Ambiguous => result = TwinOutcome::Ambiguous,
            TwinOutcome::NoCandidate => {}
        }
    }
    Ok(result)
}

/// Gives the MoneyMoney row the bank's external id and fills missing bank metadata;
/// the MoneyMoney counterparty name (cleaner) is kept.
fn take_over(
    conn: &Connection,
    id: i64,
    external_id: &str,
    iban: &str,
    booking_text: &str,
) -> CoreResult<()> {
    conn.prepare_cached(
        "UPDATE transactions SET external_id = ?1,
                counterparty_iban = CASE WHEN counterparty_iban = '' THEN ?3 ELSE counterparty_iban END,
                booking_text = CASE WHEN booking_text = '' THEN ?4 ELSE booking_text END
          WHERE id = ?2",
    )?
    .execute(params![external_id, id, iban, booking_text])?;
    Ok(())
}

/// The bank row `?1` if it is live and untouched by the user: no manual category, note,
/// check mark, splits, loan assignment, documents or linked receipts. Only such a row may
/// give way to the MoneyMoney row it duplicates. Its tags do not count: rules stamp
/// them like an edit (`tag_by_rules`), so they go over to the row that stays. A loan link the loan's match
/// rule made is no edit; the user's own (`manual`, `excluded`) is.
const UNTOUCHED_BANK_ROW_SQL: &str =
    "SELECT account_id, external_id, counterparty_iban, booking_text, currency FROM transactions
      WHERE id = ?1
        AND deleted_ms IS NULL AND category_source != 'manual' AND checked = 0 AND trim(note) = ''
        AND NOT EXISTS (SELECT 1 FROM loan_links k
                         WHERE k.transaction_id = transactions.id AND k.source != 'rule')
        AND NOT EXISTS (SELECT 1 FROM transaction_splits s WHERE s.transaction_id = transactions.id)
        AND NOT EXISTS (SELECT 1 FROM booking_documents d WHERE d.booking_id = transactions.id)
        AND NOT EXISTS (SELECT 1 FROM document_links l
                         WHERE l.booking_id = transactions.id AND l.deleted_ms IS NULL)";

/// Re-sync repair: the bank booking `bank_id` is stored (old duplicate) while its
/// MoneyMoney twin is still un-adopted. If the bank row is untouched
/// ([`UNTOUCHED_BANK_ROW_SQL`]) it is removed and the rich MoneyMoney row takes over its
/// external id. Returns true when merged.
pub(crate) fn merge_synced_twin(
    conn: &Connection,
    bank_id: i64,
    date: &str,
    cents: i64,
    iban: &str,
    name: &str,
    purpose: &str,
) -> CoreResult<bool> {
    Ok(
        merge_synced_twin_outcome(conn, bank_id, date, cents, iban, name, purpose)?
            == TwinOutcome::Done,
    )
}

/// [`merge_synced_twin`] that tells "no candidate" from an ambiguous set.
fn merge_synced_twin_outcome(
    conn: &Connection,
    bank_id: i64,
    date: &str,
    cents: i64,
    iban: &str,
    name: &str,
    purpose: &str,
) -> CoreResult<TwinOutcome> {
    let bank: Option<(i64, String, String, String, String)> = conn
        .prepare_cached(UNTOUCHED_BANK_ROW_SQL)?
        .query_row([bank_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((account_id, external_id, bank_iban, bank_text, currency)) = bank else {
        return Ok(TwinOutcome::NoCandidate);
    };
    // the bank booking's own end-to-end reference keeps a row with another one apart
    let bank_e2e: String = conn
        .query_row(
            "SELECT end_to_end_id FROM transactions WHERE id = ?1",
            [bank_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let mm_id = match find_twin(
        conn,
        account_id,
        Some(bank_id),
        date,
        cents,
        &currency,
        iban,
        name,
        purpose,
        &bank_e2e,
    )? {
        TwinSearch::Found(id) => id,
        TwinSearch::NoCandidate => return Ok(TwinOutcome::NoCandidate),
        TwinSearch::Ambiguous => return Ok(TwinOutcome::Ambiguous),
    };
    if !loan_link_kept(conn, bank_id, mm_id)? {
        return Ok(TwinOutcome::NoCandidate);
    }
    // The twin continues under the bank's external id; the deleted copy
    // keeps the twin's old MoneyMoney id as a tombstone, so another device
    // still holding that row deletes it on merge. (account, external_id) is
    // unique: the copy's id is moved aside while the two swap.
    let mm_ext: String = conn.query_row(
        "SELECT external_id FROM transactions WHERE id = ?1",
        [mm_id],
        |r| r.get(0),
    )?;
    let source_had_splits = crate::planning::is_split(conn, bank_id)?;
    crate::refunds::fold_booking(conn, bank_id, mm_id, true, source_had_splits)?;
    conn.execute(
        "UPDATE transactions SET external_id = external_id || '#merged-' || id WHERE id = ?1",
        [bank_id],
    )?;
    take_over(conn, mm_id, &external_id, &bank_iban, &bank_text)?;
    conn.execute(
        "UPDATE transactions SET external_id = ?2 WHERE id = ?1",
        params![bank_id, mm_ext],
    )?;
    crate::document_links::hand_over(conn, bank_id, mm_id)?;
    crate::tags::hand_over_tags(conn, bank_id, mm_id)?;
    crate::sync_merge::soft_delete_booking(conn, bank_id)?;
    Ok(TwinOutcome::Done)
}

/// A loan link of the bank row `dup` survives its removal only when `keep` is linked to
/// the same loan: a loan rule may match the bank's text of `dup` alone (the MoneyMoney
/// row keeps its own purpose), and the payment would drop out of the loan balance.
/// An `excluded` link of `keep` to that loan does not count: it takes the payment out
/// of the balance. Links the user set already keep `dup` ([`UNTOUCHED_BANK_ROW_SQL`]).
fn loan_link_kept(conn: &Connection, dup: i64, keep: i64) -> CoreResult<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT NOT EXISTS (SELECT 1 FROM loan_links d
                                 WHERE d.transaction_id = ?1
                                   AND NOT EXISTS (SELECT 1 FROM loan_links k
                                                    WHERE k.transaction_id = ?2
                                                      AND k.loan_account_id = d.loan_account_id
                                                      AND k.source != 'excluded'))",
        )?
        .query_row([dup, keep], |r| r.get(0))?)
}

/// Repair of a bank booking `dup_id` that a fetch stored a second time beside the
/// adopted MoneyMoney row `keep_id`, which already holds the bank's id. An untouched copy
/// ([`UNTOUCHED_BANK_ROW_SQL`]) hands its refund pairing, receipt links and tags to `keep_id` and
/// is soft-deleted under its own id, so a fetch that computes that id again finds it
/// deleted. A loan link the loan's match rule made goes with it; one the user set keeps
/// the copy ([`UNTOUCHED_BANK_ROW_SQL`]), as does a refund pairing that has no part of the
/// same amount on `keep_id` to go to ([`crate::refunds::fold_keeps_pairings`]). Returns
/// true when the copy was removed.
pub(crate) fn drop_untouched_duplicate(
    conn: &Connection,
    dup_id: i64,
    keep_id: i64,
) -> CoreResult<bool> {
    if !conn
        .prepare_cached(UNTOUCHED_BANK_ROW_SQL)?
        .exists([dup_id])?
        || !loan_link_kept(conn, dup_id, keep_id)?
        || !crate::refunds::fold_keeps_pairings(conn, dup_id, keep_id)?
    {
        return Ok(false);
    }
    // untouched: the copy has no splits
    crate::refunds::fold_booking(conn, dup_id, keep_id, true, false)?;
    crate::document_links::hand_over(conn, dup_id, keep_id)?;
    crate::tags::hand_over_tags(conn, dup_id, keep_id)?;
    crate::sync_merge::soft_delete_booking(conn, dup_id)?;
    Ok(true)
}

/// Removes tax bookings that an earlier sync stored beside their MoneyMoney row
/// because the texts differ ([`TAX_LINES`]). They can be older than the sync
/// window, so the fetched bookings alone would not reach them.
pub(crate) fn merge_synced_tax_twins(conn: &Connection, account_id: i64) -> CoreResult<()> {
    let rows = conn
        .prepare_cached(
            "SELECT id, booking_date, amount_cents, counterparty_iban, counterparty, purpose
               FROM transactions
              WHERE account_id = ?1 AND deleted_ms IS NULL AND external_id NOT LIKE 'mm-%'
                AND purpose IN ('Kap.ertr.st1', 'SoliZuschl.1')",
        )?
        .query_map([account_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, date, cents, iban, name, purpose) in rows {
        merge_synced_twin(conn, id, &date, cents, &iban, &name, &purpose)?;
    }
    Ok(())
}

fn sample(r: &MmRow, i: i64, account_id: i64, merchants: &MerchantRules) -> Booking {
    let mut b = Booking {
        id: -(i + 1),
        account_id,
        account_name: String::new(),
        booking_date: r.booking_date.clone(),
        value_date: r.value_date.clone(),
        amount_cents: r.amount_cents,
        currency: r.currency.clone(),
        counterparty: r.name.clone(),
        counterparty_iban: r.iban.clone(),
        purpose: r.stored_purpose(),
        booking_text: r.booking_text.clone(),
        category_id: None,
        category_name: r.category_path().last().cloned().unwrap_or_default(),
        category_path: r.category_path().join(" › "),
        category_color_hex: String::new(),
        category_symbol: String::new(),
        category_source: if r.category_path().is_empty() {
            CategorySource::None
        } else {
            CategorySource::Manual
        },
        rule_id: None,
        checked: true,
        merchant: MerchantResolver::placeholder(),
        merchant_name: String::new(),
        merchant_domain: None,
        merchant_svg_path: None,
        merchant_hex_color: String::new(),
        payment_method: String::new(),
        flow: FlowKind::Consumption,
        transfer_reason: None,
        clean_purpose: String::new(),
        account_kind: AccountKind::Checking,
        document_count: 0,
        note: r.note.clone(),
        purpose_code: String::new(),
        gvc: String::new(),
        salary_flag: None,
        is_salary: false,
        recurrence_key: String::new(),
        is_pending: false,
        item_refs: String::new(),
        end_to_end_id: r.end_to_end.clone(),
        mandate_id: r.mandate_ref.clone(),
        creditor_id: r.creditor_id.clone(),
        external_id: String::new(),
        tags: Vec::new(),
        refund_marker: "none".into(),
        refund_cents: 0,
        refunded_cents: 0,
        split_count: 0,
        shown_cents: None,
        parts: Vec::new(),
    };
    // preview of an import: no connection yet, a payment service reads as before
    let paypal = b.account_kind == AccountKind::PaymentService;
    // Preview names are imported user text, never built-in category roles.
    enrich(&mut b, merchants, paypal, None);
    b.is_salary = crate::salary::salary_signal(&b);
    b
}

/// Refuses a file whose rows name an own IBAN other than the target account's
/// (an Outbank export of another account). Unknown on either side: no check.
fn check_own_iban(conn: &Connection, rows: &[MmRow], target: Option<i64>) -> CoreResult<()> {
    let Some(id) = target else { return Ok(()) };
    // every own IBAN the file names, not only the first (a file of two accounts)
    let mut owns: Vec<&str> = rows
        .iter()
        .map(|r| r.own_iban.as_str())
        .filter(|i| !i.is_empty())
        .collect();
    owns.sort_unstable();
    owns.dedup();
    if owns.is_empty() {
        return Ok(());
    }
    let account: String = conn
        .query_row(
            "SELECT iban FROM accounts WHERE id = ?1 AND deleted_ms IS NULL",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let account = normalize_iban(&account);
    let Some(own) = owns.iter().find(|o| **o != account) else {
        return Ok(());
    };
    if account.is_empty() {
        return Ok(());
    }
    // by characters: a damaged IBAN may hold more than ASCII
    let chars: Vec<char> = own.chars().collect();
    let tail: String = chars[chars.len().saturating_sub(4)..].iter().collect();
    Err(CoreError::invalid(trf(
        "Die Datei gehört zu einem anderen Konto (IBAN endet auf {0}). Es wurde nichts importiert.",
        &[&tail],
    )))
}

#[uniffi::export]
impl Vault {
    /// Dry run: parses a MoneyMoney CSV/XML export and reports what an import
    /// into `target_account_id` (`None` = new archive account) would do.
    /// Nothing is stored.
    pub fn preview_moneymoney_import(
        &self,
        data: Vec<u8>,
        file_name: String,
        target_account_id: Option<i64>,
    ) -> Result<MoneyMoneyImportPreview, CoreError> {
        let rows = parse_export(&data)?;
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        let rows = super::moneystats::select_account(&tx, rows, &file_name, target_account_id)?;
        check_own_iban(&tx, &rows, target_account_id)?;
        // before the dry run, which may add a provisional archive account
        let suggested_account_id = suggest_account(&tx, &decode(&data), &rows, &file_name)?;
        // the samples look like the booking list: with the user's merchant changes (#1373)
        let merchants = self.merchant_rules(&tx)?;
        // Preview counts rows and duplicates without resolving categories so
        // ambiguous category paths do not block imports with categories off.
        let st = run(&tx, &rows, &file_name, target_account_id, false, false)?;
        let currency: String = tx.query_row(
            "SELECT currency FROM accounts WHERE id = ?1",
            [st.account_id],
            |r| r.get(0),
        )?;
        let mut cats: Vec<String> = rows
            .iter()
            .map(|r| r.category_path().join(" › "))
            .filter(|c| !c.is_empty())
            .collect();
        cats.sort();
        cats.dedup();
        let preview = MoneyMoneyImportPreview {
            total_rows: st.total,
            new_bookings: st.new,
            duplicates_skipped_or_enriched: st.duplicates,
            notes_count: rows.iter().filter(|r| !r.note.is_empty()).count() as u32,
            date_range_start: rows.iter().map(|r| r.booking_date.clone()).min(),
            date_range_end: rows.iter().map(|r| r.booking_date.clone()).max(),
            detected_categories: cats,
            sample_bookings: rows
                .iter()
                .take(6)
                .enumerate()
                .map(|(i, r)| {
                    let mut b = sample(r, i as i64, target_account_id.unwrap_or(0), &merchants);
                    if b.currency.is_empty() {
                        b.currency.clone_from(&currency);
                    }
                    b
                })
                .collect(),
            suggested_account_name: account_name_from_file(&file_name),
            suggested_account_id,
        };
        drop(tx); // rollback: this was only a dry run
        Ok(preview)
    }

    /// Imports a MoneyMoney export. Idempotent (see module docs).
    pub fn import_moneymoney_data(
        &self,
        data: Vec<u8>,
        file_name: String,
        target_account_id: Option<i64>,
        preserve_categories: bool,
        preserve_notes: bool,
    ) -> Result<MoneyMoneyImportResult, CoreError> {
        let rows = {
            let db = self.db()?;
            let rows = super::moneystats::select_account(
                &db,
                parse_export(&data)?,
                &file_name,
                target_account_id,
            )?;
            check_own_iban(&db, &rows, target_account_id)?;
            rows
        };
        if preserve_categories {
            let variants = case_variant_paths(&rows);
            if !variants.is_empty() {
                return Err(CoreError::invalid(trf(
                    "Nicht eindeutige Kategorien: {0}. In der Datei unterscheiden sie sich nur in der Groß- und Kleinschreibung und kämen in dieselbe Kategorie. Benennen Sie sie in dem Programm, aus dem die Datei stammt, eindeutig um, oder übernehmen Sie die Kategorien nicht. Es wurde nichts importiert.",
                    &[&variants.join(", ")],
                )));
            }
        }
        let db = self.db()?;
        let tx = db.unchecked_transaction()?;
        let st = run(
            &tx,
            &rows,
            &file_name,
            target_account_id,
            preserve_categories,
            preserve_notes,
        )?;
        tx.commit()?;
        // Fold the import into the main file; best effort, it is committed.
        let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(MoneyMoneyImportResult {
            account_id: st.account_id,
            account_created: st.account_created,
            total_rows: st.total,
            imported: st.new,
            duplicates: st.duplicates,
            enriched: st.enriched,
            notes_imported: st.notes,
            categories_created: st.categories_created,
            balance_cents: st.balance_cents,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fingerprint_never_changes() {
        // Stored import keys are built from it.
        assert_eq!(
            super::fingerprint("2026-11-01", -350, "", "Bäckerei Müller", "Einkauf"),
            "79b1d135e9d7e169"
        );
    }

    use super::*;
    use std::sync::Arc;

    /// Keep the returned guard alive for the whole test (`let (_dir, v) = vault();`).
    fn vault() -> (crate::test_support::TempDir, Arc<Vault>) {
        let dir = crate::test_support::TempDir::new("mm");
        let path = dir.join("v.db");
        let v = Vault::open(path.to_string_lossy().to_string(), vec![5u8; 32]).unwrap();
        (dir, v)
    }

    const CSV: &str = "\"Datum\";\"Wertstellung\";\"Kategorie\";\"Name\";\"Verwendungszweck\";\"Konto\";\"Bank\";\"Betrag\";\"Währung\";\"Notiz\"\n\
\"15.03.2012\";\"15.03.2012\";\"Haushalt\\Supermarkt\";\"REWE Markt\";\"Einkauf Kartenzahlung\";\"DE02120300000000202051\";\"BYLADEM1001\";\"-1.234,56\";\"EUR\";\"Wocheneinkauf\"\n\
\"01.04.2026\";\"01.04.2026\";\"Steuern / Büro\";\"Finanzamt\";\"Erstattung\";\"\";\"\";\"2.000,00\";\"EUR\";\"\"\n";

    // Synthetic booking rows using the headers supplied in #705. The attached
    // category-only sample has no actual dates/amounts and must not create bookings.
    const C24: &str = "Transaktionstyp;Buchungsdatum;Karteneinsatz;Betrag;Zahlungsempfänger;IBAN;BIC;Verwendungszweck;Beschreibung;Kontonummer;Kontoname;Kategorie;Unterkategorie;Bargeldabhebung\n\
Kartenzahlung;01.01.2030;;-5,00;Bäcker;;;Brötchen;Kartenzahlung;123456;Pocket;Essen;Backwaren;Nein\n\
Überweisung;02.01.2030;;100,00;Alice;DE02120300000000202051;;Erstattung;;123456;Pocket;Freizeit & Unterhaltung;Streaming & Pay TV;Nein\n";

    // Made-up rows in the column order of an Outbank export.
    const OUTBANK: &str = "#;Konto;Datum;Valuta;Betrag;Währung;Name;Nummer;Bank;Zweck;Hauptkategorie;Kategorie;Kategoriepfad;Tags;Notiz;Abweichender Zahlungsempfänger;Buchungsschlüssel;Buchungstext;Art der Zahlung;SEPA Referenz;Mandatsreferenz;Gläubiger ID\n\
1;DE89370400440532013000;02.01.2026;02.01.2026;-850,00;EUR;Kreissparkasse Musterstadt;DE02120300000000202051;BYLADEM1001;Darlehen 123;Wohnen;Kredit;Wohnen/Kredit;;;;005;;;E2E-1;;\n\
2;DE89370400440532013000;01.01.2099;01.01.2099;-1,00;EUR;Vorgemerkt;;;Vormerkung;;;;;;;005;;;;;\n";

    #[test]
    fn outbank_columns_are_mapped_and_future_rows_left_out() {
        let rows = parse_export(OUTBANK.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1, "the row dated after today is a hold");
        let r = &rows[0];
        assert_eq!(
            r.iban, "DE02120300000000202051",
            "„Nummer“ is the counterparty"
        );
        assert_eq!(
            r.own_iban, "DE89370400440532013000",
            "„Konto“ is the own IBAN"
        );
        assert_eq!(r.end_to_end, "E2E-1");
        assert_eq!(r.amount_cents, -85_000);
    }

    #[test]
    fn an_outbank_export_with_a_second_account_further_down_is_refused() {
        let (_dir, v) = vault();
        let id = v
            .create_offline_account("Giro".into(), AccountKind::Checking, "EUR".into(), 0)
            .unwrap();
        v.set_account_iban(id, "DE89370400440532013000".into())
            .unwrap();
        let two = format!(
            "{OUTBANK}3;DE02120300000000202051;03.01.2026;03.01.2026;-5,00;EUR;Laden;;;Einkauf;;;;;;;005;;;;;\n"
        );
        let got = v.preview_moneymoney_import(two.into_bytes(), "x.csv".into(), Some(id));
        assert!(
            matches!(got, Err(CoreError::InvalidInput { .. })),
            "got {got:?}"
        );
        // a damaged own IBAN with a non-ASCII letter: refused, not a panic
        let bad = format!(
            "{OUTBANK}3;DE02ä120;03.01.2026;03.01.2026;-5,00;EUR;Laden;;;Einkauf;;;;;;;005;;;;;\n"
        );
        let got = v.preview_moneymoney_import(bad.into_bytes(), "x.csv".into(), Some(id));
        assert!(
            matches!(got, Err(CoreError::InvalidInput { .. })),
            "got {got:?}"
        );
    }

    #[test]
    fn an_outbank_export_of_another_account_is_refused() {
        let (_dir, v) = vault();
        let id = v
            .create_offline_account("Giro".into(), AccountKind::Checking, "EUR".into(), 0)
            .unwrap();
        v.set_account_iban(id, "DE02120300000000202051".into())
            .unwrap();
        let got =
            v.preview_moneymoney_import(OUTBANK.as_bytes().to_vec(), "x.csv".into(), Some(id));
        assert!(
            matches!(got, Err(CoreError::InvalidInput { .. })),
            "got {got:?}"
        );
        let got = v.import_moneymoney_data(
            OUTBANK.as_bytes().to_vec(),
            "x.csv".into(),
            Some(id),
            false,
            false,
        );
        assert!(
            matches!(got, Err(CoreError::InvalidInput { .. })),
            "got {got:?}"
        );
        v.set_account_iban(id, "DE89370400440532013000".into())
            .unwrap();
        let ok = v
            .import_moneymoney_data(
                OUTBANK.as_bytes().to_vec(),
                "x.csv".into(),
                Some(id),
                false,
                false,
            )
            .unwrap();
        assert_eq!(ok.imported, 1);
    }

    #[test]
    fn c24_reporter_fixture_preserves_all_category_pairs() {
        let data = include_bytes!("../../tests/fixtures/c24_categories.csv");
        // Category-only rows must never create zero-value / phantom bookings.
        assert!(parse_export(data).is_err());
        let text = decode(data);
        let mut records = split_csv(&text, ',');
        assert_eq!(records.len(), 66);
        for (i, record) in records.iter_mut().skip(1).enumerate() {
            record[1] = "17.11.2026".into();
            record[3] = format!("-{},00", i + 1);
            record[4] = "Testzahlung".into();
        }
        let csv = records
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| format!("\"{}\"", cell.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let rows = parse_export(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 65);
        for (row, record) in rows.iter().zip(records.iter().skip(1)) {
            assert_eq!(
                row.category_path(),
                vec![record[11].clone(), record[12].clone()]
            );
        }
        let (_dir, v) = vault();
        let result = v
            .import_moneymoney_data(csv.as_bytes().to_vec(), "c24.csv".into(), None, true, true)
            .unwrap();
        assert_eq!(result.imported, 65);
        let again = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "c24.csv".into(),
                Some(result.account_id),
                true,
                true,
            )
            .unwrap();
        assert_eq!((again.imported, again.duplicates), (0, 65));
        let without_categories = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "plain.csv".into(),
                None,
                false,
                false,
            )
            .unwrap();
        assert_eq!(without_categories.categories_created, 0);
        let page = v
            .list_transactions(BookingFilter {
                account_ids: vec![without_categories.account_id],
                ..Default::default()
            })
            .unwrap();
        assert!(page.transactions.iter().all(|b| b.category_id.is_none()));
    }

    #[test]
    fn c24_columns_preserve_category_components_and_counterparty_iban() {
        let rows = parse_export(C24.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].category_path(), vec!["Essen", "Backwaren"]);
        assert_eq!(rows[0].iban, "");
        assert_eq!(rows[0].amount_cents, -500);
        assert_eq!(rows[0].booking_text, "Kartenzahlung");
        assert_eq!(rows[1].iban, "DE02120300000000202051");
        assert_eq!(rows[1].amount_cents, 10000);
        let without_child = C24.replace("Essen;Backwaren", "Essen;");
        assert_eq!(
            parse_export(without_child.as_bytes()).unwrap()[0].category_path(),
            vec!["Essen"]
        );
        assert_eq!(
            rows[1].category_path(),
            vec!["Freizeit & Unterhaltung", "Streaming & Pay TV"]
        );
        let literal = C24.replace("Essen;Backwaren", "Essen / Trinken;Backwaren / Café");
        assert_eq!(
            parse_export(literal.as_bytes()).unwrap()[0].category_path(),
            vec!["Essen / Trinken", "Backwaren / Café"]
        );
        let only_categories = "Transaktionstyp;Buchungsdatum;Betrag;Kategorie;Unterkategorie\n;;;Freizeit;Streaming\n";
        assert!(parse_export(only_categories.as_bytes()).is_err());
    }

    #[test]
    fn c24_header_mapping_handles_column_order_and_short_rows() {
        // Source account comes before the (empty) counterparty IBAN. A short
        // row has no description and must fall back to the transaction type.
        let csv = "Kontonummer;IBAN;Transaktionstyp;Betrag;Buchungsdatum;Kategorie;Unterkategorie;Beschreibung\n\
123456;;Kartenzahlung;-5,00;01.01.2030;Essen;Backwaren;Beim Bäcker\n\
123456;;Überweisung;10,00;02.01.2030;Einkommen;Erstattung\n";
        let rows = parse_export(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.iban.is_empty()));
        assert_eq!(rows[0].booking_text, "Beim Bäcker");
        assert_eq!(rows[1].booking_text, "Überweisung");
        assert_eq!(rows[1].category_path(), vec!["Einkommen", "Erstattung"]);
    }

    #[test]
    fn c24_enriches_api_booking_and_reimport_keeps_manual_category() {
        let (_dir, v) = vault();
        let account = v
            .import_moneymoney_data(
                CSV.as_bytes().to_vec(),
                "account.csv".into(),
                None,
                true,
                true,
            )
            .unwrap()
            .account_id;
        {
            let db = v.db().unwrap();
            db.execute("INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                VALUES (?1, 'enable-banking-1', '2030-01-01', -500, 'Bäcker', 'Brötchen')", [account]).unwrap();
        }
        let preview = v
            .preview_moneymoney_import(C24.as_bytes().to_vec(), "c24.csv".into(), Some(account))
            .unwrap();
        assert_eq!(
            (preview.new_bookings, preview.duplicates_skipped_or_enriched),
            (1, 1)
        );
        assert!(
            preview
                .detected_categories
                .contains(&"Essen › Backwaren".into())
        );
        assert_eq!(
            preview.sample_bookings[0].category_path,
            "Essen › Backwaren"
        );
        let result = v
            .import_moneymoney_data(
                C24.as_bytes().to_vec(),
                "c24.csv".into(),
                Some(account),
                true,
                true,
            )
            .unwrap();
        assert_eq!(
            (result.imported, result.duplicates, result.enriched),
            (1, 1, 1)
        );
        let changed = C24.replace("Essen;Backwaren", "Andere;Kategorie");
        let result = v
            .import_moneymoney_data(
                changed.as_bytes().to_vec(),
                "c24.csv".into(),
                Some(account),
                true,
                true,
            )
            .unwrap();
        assert_eq!(
            (result.imported, result.duplicates, result.enriched),
            (0, 2, 0)
        );
        let page = v
            .list_transactions(BookingFilter {
                account_ids: vec![account],
                search: Some("Bäcker".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.transactions[0].category_path, "Essen › Backwaren");
    }

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<transactions>
  <transaction>
    <bookingDate>2020-05-04</bookingDate><valueDate>2020-05-05</valueDate>
    <amount>-1234.56</amount><currency>EUR</currency>
    <name>Strom &amp; Gas AG</name><purpose>Abschlag Mai</purpose>
    <accountNumber>DE02120300000000202051</accountNumber><bankCode>BYLADEM1001</bankCode>
    <category>Wohnen\Energie</category><comment>Jahresabrechnung prüfen</comment>
    <bookingText>LASTSCHRIFT</bookingText><endToEndReference>E2E1</endToEndReference>
    <mandateReference>M1</mandateReference><creditorId>DE98ZZZ09999999999</creditorId>
    <checkmark>1</checkmark>
  </transaction>
</transactions>"#;

    #[test]
    fn csv_german_headers_amounts_categories_notes() {
        let rows = parse_export(CSV.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].amount_cents, -123_456);
        assert_eq!(rows[0].booking_date, "2012-03-15");
        assert_eq!(rows[0].note, "Wocheneinkauf");
        assert_eq!(
            split_category(&rows[0].category),
            vec!["Haushalt", "Supermarkt"]
        );
        assert_eq!(split_category(&rows[1].category), vec!["Steuern", "Büro"]);
        assert_eq!(rows[1].amount_cents, 200_000);
        // other delimiters / English headers
        let en = "Date,Value date,Category,Name,Purpose,Account,Amount,Currency,Note\n2024-01-02,2024-01-02,Food,Shop,Milk,,-1234.56,EUR,hi\n";
        let r = parse_export(en.as_bytes()).unwrap();
        assert_eq!((r[0].amount_cents, r[0].note.as_str()), (-123_456, "hi"));
        let tab = "Buchungstag\tBetrag\tName\n03.02.2023\t-5,00\tX\n";
        assert_eq!(parse_export(tab.as_bytes()).unwrap()[0].amount_cents, -500);
    }

    #[test]
    fn statement_account_from_csv_preamble() {
        let one = "Umsatzanzeige;Datei erstellt am: 11.12.2026\n\
            IBAN;DE89 3704 0044 0532 0130 00\n\
            Kontoname;Girokonto\n\
            \n\
            Buchung;Betrag\n\
            10.12.2026;-1,00\n";
        assert_eq!(
            statement_account(one),
            Some(("DE89370400440532013000".to_string(), String::new()))
        );
        // zwei verschiedene IBANs im Kopf: keine Vorauswahl
        let two =
            "IBAN;DE89 3704 0044 0532 0130 00\nIBAN;GB82 WEST 1234 5698 7654 32\nBuchung;Betrag\n";
        assert_eq!(statement_account(two), None);
        // falsche Prüfziffer: keine Vorauswahl
        let bad = "IBAN;DE89 3704 0044 0532 0130 01\nBuchung;Betrag\n";
        assert_eq!(statement_account(bad), None);
        // CSV ohne IBAN im Kopf
        assert_eq!(
            statement_account("Buchung;Betrag\n10.12.2026;-1,00\n"),
            None
        );
        // IBAN-Zeile in einem mehrzeiligen Verwendungszweck: keine Vorauswahl
        let purpose = "Datum;Betrag;Verwendungszweck\n\
            10.12.2026;-1,00;\"Rechnung\nIBAN;DE89370400440532013000\n\"\n";
        assert_eq!(statement_account(purpose), None);
        // auch im Kopfblock zählt ein Feld in Anführungszeichen als ein Feld
        let quoted = "Hinweis;\"Text\nIBAN;DE89370400440532013000\"\nBuchung;Betrag\n";
        assert_eq!(statement_account(quoted), None);
        // nach der Kopfzeile der Buchungen wird nicht mehr gesucht
        let after = "Buchung;Betrag\nIBAN;DE89370400440532013000\n";
        assert_eq!(statement_account(after), None);
    }

    #[test]
    fn csv_ing_export_finds_header_after_preamble() {
        // Aufbau des ING-Exports (Latin-1): Kopfblock, dann „Buchung“ als
        // Datumsspalte und „Auftraggeber/Empfänger“ als Gegenpartei.
        let text = "Umsatzanzeige;Datei erstellt am: 11.12.2026 10:12\n\
            ;Letztes Update: aktuell\n\
            \n\
            IBAN;DE89 3704 0044 0532 0130 00\n\
            Kontoname;Girokonto\n\
            Bank;ING\n\
            Kunde;Erika Mustermann\n\
            Zeitraum;01.12.2026 - 11.12.2026\n\
            Saldo;1.234,56;EUR\n\
            \n\
            Sortierung;Datum absteigend\n\
            \n\
            In der CSV-Datei finden Sie alle bereits gebuchten Umsätze.\n\
            \n\
            Buchung;Wertstellungsdatum;Auftraggeber/Empfänger;Buchungstext;Verwendungszweck;Referenz;Saldo;Währung;Betrag;Währung\n\
            10.12.2026;10.12.2026;Beispiel Markt GmbH;Lastschrift;Einkauf 123;;1.234,56;EUR;-23,45;EUR\n\
            09.12.2026;08.12.2026;Max Mustermann;Gutschrift;Miete Dezember;;1.258,01;EUR;1.500,00;EUR\n";
        let latin1: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        let rows = parse_export(&latin1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].booking_date, "2026-12-10");
        assert_eq!(rows[0].amount_cents, -2345);
        assert_eq!(rows[0].name, "Beispiel Markt GmbH");
        assert_eq!(rows[0].purpose, "Einkauf 123");
        assert_eq!(rows[0].booking_text, "Lastschrift");
        assert_eq!(rows[1].booking_date, "2026-12-09");
        assert_eq!(rows[1].value_date, "2026-12-08");
        assert_eq!(rows[1].amount_cents, 150_000);
        assert_eq!(rows[1].name, "Max Mustermann");
        assert_eq!(rows[1].currency, "EUR");
    }

    #[test]
    fn csv_buchung_column_yields_to_explicit_date() {
        // „Buchung“ vor „Datum“ darf das Datum nicht übernehmen.
        let text = "Buchung;Datum;Betrag\nLastschrift;03.02.2023;-5,00\n";
        let rows = parse_export(text.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].booking_date, "2023-02-03");
    }

    #[test]
    fn csv_vimpay_export_keeps_counterparty_and_iban() {
        // Latin-1 wie die App ihn exportiert; Kartenzahlungen ohne Gegenpartei.
        let text = "Datum;Kontoinhaber;Verwendungszweck;Absender / Empfänger;IBAN des Absenders / Empfängers;Betrag;Währung\n\
            01.12.2026;Erika Mustermann;Umbuchung;Erika Mustermann;DE89 3704 0044 0532 0130 00;1.500,00;EUR\n\
            30.11.2026;Erika Mustermann;ALDI SUED - Groebenzell, DEU;;;-139,07;EUR\n";
        let latin1: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        let rows = parse_export(&latin1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "Erika Mustermann");
        assert_eq!(rows[0].iban, "DE89370400440532013000");
        assert_eq!(rows[0].amount_cents, 150_000);
        assert_eq!(rows[1].name, "");
        assert_eq!(rows[1].purpose, "ALDI SUED - Groebenzell, DEU");
        assert_eq!(rows[1].booking_date, "2026-11-30");
    }

    #[test]
    fn split_category_handles_all_separators() {
        for raw in [
            "Haushalt\\Lebensmittel",
            "Haushalt/Lebensmittel",
            "Haushalt › Lebensmittel",
            "Haushalt : Lebensmittel",
            "Haushalt -> Lebensmittel",
        ] {
            assert_eq!(
                split_category(raw),
                vec!["Haushalt", "Lebensmittel"],
                "{raw}"
            );
        }
        assert_eq!(
            split_category("Finanzen\\Investments\\Kauf"),
            vec!["Finanzen", "Investments", "Kauf"]
        );
    }

    #[test]
    fn subcategories_get_parent_ids() {
        let (_dir, v) = vault();
        let conn = v.db().unwrap();
        let (mut cache, mut created) = (HashMap::new(), 0u32);
        let leaf = find_or_create_category(
            &conn,
            &split_category("Finanzen\\Investments\\Kauf"),
            &mut cache,
            &mut created,
        )
        .unwrap();
        let again = find_or_create_category(
            &conn,
            &split_category("Haushalt\\Lebensmittel"),
            &mut cache,
            &mut created,
        )
        .unwrap();
        let parent_name = |id: i64| -> (String, Option<i64>) {
            conn.query_row(
                "SELECT name, parent_id FROM categories WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let (n, p) = parent_name(leaf);
        assert_eq!(n, "Kauf");
        let (n, p) = parent_name(p.unwrap());
        assert_eq!(n, "Investments");
        let (n, p) = parent_name(p.unwrap());
        assert_eq!((n.as_str(), p), ("Finanzen", None));
        let (n, p) = parent_name(again);
        assert_eq!(n, "Lebensmittel");
        assert_eq!(parent_name(p.unwrap()).0, "Haushalt");
    }

    #[test]
    fn xml_export_parses_all_fields() {
        let rows = parse_export(XML.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.amount_cents, -123_456);
        assert_eq!(r.name, "Strom & Gas AG");
        assert_eq!(r.category, "Wohnen\\Energie");
        assert_eq!(r.note, "Jahresabrechnung prüfen");
        assert!(r.checkmark);
        assert_eq!(r.end_to_end, "E2E1");
        assert!(r.stored_purpose().contains("MREF: M1"));
    }

    #[test]
    fn import_creates_archive_account_categories_and_notes() {
        let (_dir, v) = vault();
        let res = v
            .import_moneymoney_data(
                CSV.as_bytes().to_vec(),
                "Giro alt.csv".into(),
                None,
                true,
                true,
            )
            .unwrap();
        assert!(res.account_created);
        assert_eq!(
            (res.imported, res.duplicates, res.notes_imported),
            (2, 0, 1)
        );
        assert_eq!(res.balance_cents, -123_456 + 200_000);
        let page = v
            .list_transactions(BookingFilter {
                account_ids: vec![res.account_id],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total_count, 2);
        let b = page
            .transactions
            .iter()
            .find(|b| b.counterparty == "REWE Markt")
            .unwrap();
        assert_eq!(b.category_path, "Haushalt › Supermarkt");
        assert_eq!(b.note, "Wocheneinkauf");
        let acc = v
            .list_accounts()
            .unwrap()
            .into_iter()
            .find(|a| a.id == res.account_id)
            .unwrap();
        assert_eq!(acc.balance_cents, 76_544);
        // no software name as the bank (#1467)
        assert_eq!(acc.bank_name, "");
    }

    /// Offline accounts older versions created carry a software name as
    /// their bank; opening clears it, a bank name of its own stays (#1467).
    #[test]
    fn opening_clears_the_old_import_bank_name() {
        let (_dir, v) = vault();
        let res = v
            .import_moneymoney_data(
                CSV.as_bytes().to_vec(),
                "Giro alt.csv".into(),
                None,
                true,
                true,
            )
            .unwrap();
        let db = v.db().unwrap();
        db.execute(
            "UPDATE accounts SET bank_name = ?1 WHERE id = ?2",
            params![OLD_IMPORT_BANK_NAME, res.account_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO accounts(group_id, external_ref, name, bank_name)
             VALUES ((SELECT group_id FROM accounts WHERE id = ?1), 'other', 'Sparbuch', 'Sparkasse')",
            [res.account_id],
        )
        .unwrap();
        clear_old_import_bank_name(&db).unwrap();
        let bank = |filter: &str| -> String {
            db.query_row(
                &format!("SELECT bank_name FROM accounts WHERE {filter}"),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(bank(&format!("id = {}", res.account_id)), "");
        assert_eq!(bank("name = 'Sparbuch'"), "Sparkasse");
    }

    /// MoneyMoney's exports append the SEPA references to the purpose, the
    /// database keeps them apart: an export over a database import must not
    /// duplicate (seen with a real 1,522-booking account). Still a multiset.
    #[test]
    fn export_with_sepa_references_matches_bookings_without_them() {
        let (_dir, v) = vault();
        let head = "\"Datum\";\"Wertstellung\";\"Kategorie\";\"Name\";\"Verwendungszweck\";\"Konto\";\"Bank\";\"Betrag\";\"Währung\"\n";
        let row = |purpose: &str| {
            format!(
                "\"02.01.2026\";\"\";\"\";\"Stadtwerke\";\"{purpose}\";\"DE02120300000000202051\";\"\";\"-50,00\";\"EUR\"\n"
            )
        };
        // as from the database: two payments, references not in the purpose
        let db = format!(
            "{head}{}{}",
            row("Abschlag Januar"),
            row("Abschlag Nachzahlung")
        );
        let a = v
            .import_moneymoney_data(db.into_bytes(), "Giro.csv".into(), None, true, true)
            .unwrap();
        assert_eq!(a.imported, 2);
        // the export: references appended, plus one booking more
        let export = format!(
            "{head}{}{}{}",
            row("Abschlag Januar, Mandatsref: M-1, Gläubiger: DE98ZZZ09999999999"),
            row("Abschlag Nachzahlung, Mandatsref: M-1, Gläubiger: DE98ZZZ09999999999"),
            row("Abschlag Februar, Mandatsref: M-1, Gläubiger: DE98ZZZ09999999999"),
        );
        let p = v
            .preview_moneymoney_import(export.into_bytes(), "Giro.csv".into(), Some(a.account_id))
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (1, 2));

        // own transfer: the database import filled in the IBAN, the export has none
        let own = |iban: &str| {
            format!(
                "{head}\"05.01.2026\";\"\";\"\";\"Tagesgeld\";\"Umbuchung\";\"{iban}\";\"\";\"-100,00\";\"EUR\"\n"
            )
        };
        v.import_moneymoney_data(
            own("DE89370400440532013000").into_bytes(),
            "Giro.csv".into(),
            Some(a.account_id),
            true,
            true,
        )
        .unwrap();
        let p = v
            .preview_moneymoney_import(own("").into_bytes(), "Giro.csv".into(), Some(a.account_id))
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (0, 1));
    }

    /// A bank's end-to-end reference can hold a space: it is stored whole (#3571),
    /// and the same row imported again is still a duplicate.
    #[test]
    fn end_to_end_reference_with_a_space_is_stored_whole() {
        let (_dir, v) = vault();
        let csv = "Datum;Name;Verwendungszweck;Konto;Betrag;Notiz;EREF\n\
                   16.12.2026;Finanzamt;Erstattung;;723,00;;123/456/78901 EINKG2025\n";
        let a = v
            .import_moneymoney_data(csv.into(), "a.csv".into(), None, true, true)
            .unwrap();
        let stored: String = v
            .db()
            .unwrap()
            .query_row("SELECT end_to_end_id FROM transactions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, "123/456/78901 EINKG2025");
        let p = v
            .preview_moneymoney_import(csv.into(), "b.csv".into(), Some(a.account_id))
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (0, 1));
    }

    /// Without name and IBAN the purpose (minus references) still tells rows
    /// apart; an end-to-end reference on both sides decides first (#1995).
    #[test]
    fn nameless_rows_and_end_to_end_references_match_by_content() {
        let (_dir, v) = vault();
        let csv = |rows: &[&str]| {
            let head = "Datum;Name;Verwendungszweck;Konto;Betrag;Notiz;EREF\n";
            format!("{head}{}\n", rows.join("\n")).into_bytes()
        };
        let iban = "DE02120300000000202051";
        let a = v
            .import_moneymoney_data(
                csv(&[
                    "02.01.2026;;Parking;;-10,00;;",
                    "03.01.2026;;Parkhaus;;-5,00;;",
                    "04.01.2026;;Parking;;-7,00;;",
                    "05.01.2026;;Kiosk;;-3,00;;NOTPROVIDED",
                    "06.01.2026;;Fahrkarte;;-4,00;;E-1",
                    &format!("07.01.2026;Stadtwerke;Abschlag;{iban};-50,00;;E-2"),
                ]),
                "a.csv".into(),
                None,
                true,
                true,
            )
            .unwrap();
        assert_eq!(a.imported, 6);
        let acc = Some(a.account_id);
        let counts = |row: &str| {
            let p = v
                .preview_moneymoney_import(csv(&[row]), "b.csv".into(), acc)
                .unwrap();
            (p.new_bookings, p.duplicates_skipped_or_enriched)
        };
        assert_eq!(
            counts("02.01.2026;;Postage;;-10,00;Postage receipt;"),
            (1, 0)
        );
        let mandate = "Parkhaus, Mandatsref: M-1, Gläubiger: DE98ZZZ09999999999";
        assert_eq!(counts(&format!("03.01.2026;;{mandate};;-5,00;;")), (0, 1));
        assert_eq!(counts("04.01.2026;;Parking Garage;;-7,00;;"), (1, 0));
        assert_eq!(
            counts("05.01.2026;;Kiosk, Mandatsref: M-9;;-3,00;;NOTPROVIDED"),
            (0, 1)
        );
        assert_eq!(counts("06.01.2026;;Fahrkarte Zone A;;-4,00;;E-1"), (0, 1));
        let other_ref = format!("07.01.2026;Stadtwerke;Abschlag;{iban};-50,00;;E-3");
        assert_eq!(counts(&other_ref), (1, 0));

        // the reported case: two bookings, each with its own purpose and note
        let b = v
            .import_moneymoney_data(
                csv(&["02.01.2026;;Postage;;-10,00;Postage receipt;"]),
                "b.csv".into(),
                acc,
                true,
                true,
            )
            .unwrap();
        assert_eq!((b.imported, b.duplicates), (1, 0));
        let db = v.db().unwrap();
        let mut q = db
            .prepare("SELECT purpose, note FROM transactions WHERE booking_date = '2026-01-02' ORDER BY id")
            .unwrap();
        let day: Vec<(String, String)> = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert_eq!(
            day,
            vec![
                ("Parking".to_string(), String::new()),
                ("Postage".to_string(), "Postage receipt".to_string())
            ]
        );
    }

    #[test]
    fn reimport_creates_no_duplicates_and_keeps_identical_rows() {
        let (_dir, v) = vault();
        let twin = format!(
            "{CSV}\"15.03.2012\";\"\";\"Haushalt\\Supermarkt\";\"REWE Markt\";\"Einkauf Kartenzahlung\";\"DE02120300000000202051\";\"\";\"-1.234,56\";\"EUR\";\"\"\n"
        );
        let a = v
            .import_moneymoney_data(twin.as_bytes().to_vec(), "x.csv".into(), None, true, true)
            .unwrap();
        assert_eq!(a.imported, 3); // two genuinely identical bookings both kept
        let b = v
            .import_moneymoney_data(
                twin.as_bytes().to_vec(),
                "x.csv".into(),
                Some(a.account_id),
                true,
                true,
            )
            .unwrap();
        assert_eq!((b.imported, b.duplicates), (0, 3));
        let p = v
            .preview_moneymoney_import(twin.as_bytes().to_vec(), "x.csv".into(), Some(a.account_id))
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (0, 3));
        assert_eq!(p.date_range_start.as_deref(), Some("2012-03-15"));
        assert_eq!(p.date_range_end.as_deref(), Some("2026-04-01"));
    }

    /// A dropped card hold carries date, amount and text of the payment: the
    /// posted booking from an export must still be imported. A booking the
    /// user deleted is still not imported again (#1134).
    #[test]
    fn dropped_holds_do_not_hide_the_posted_booking() {
        let (_dir, v) = vault();
        let a = v
            .import_moneymoney_data(CSV.as_bytes().to_vec(), "a.csv".into(), None, true, true)
            .unwrap();
        {
            let db = v.db().unwrap();
            for (ext, date, cents, name, purpose) in [
                // settled hold
                (
                    "pending-hold-fints-h1",
                    "2030-01-01",
                    -500,
                    "Bäcker",
                    "Brötchen",
                ),
                // dropped by „Abrufweg umstellen“
                (
                    "switch-stale-7:pending-hold-comdirect-h2",
                    "2030-01-03",
                    -700,
                    "Laden",
                    "Einkauf",
                ),
                // marked by an older switch, dropped on open
                (
                    "mm-switch-pending-hold-fints-h3",
                    "2030-01-04",
                    -900,
                    "Kino",
                    "Karte",
                ),
                // deleted by the user
                ("fints-9", "2030-01-02", -300, "Kiosk", "Zeitung"),
            ] {
                db.execute(
                    "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty,
                                              counterparty_iban, purpose, deleted_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, 1)",
                    params![a.account_id, ext, date, cents, name, purpose],
                )
                .unwrap();
            }
        }
        let csv = "Datum;Name;Verwendungszweck;Betrag\n\
                   01.01.2030;Bäcker;Brötchen;-5,00\n\
                   02.01.2030;Kiosk;Zeitung;-3,00\n\
                   03.01.2030;Laden;Einkauf;-7,00\n\
                   04.01.2030;Kino;Karte;-9,00\n";
        let r = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "b.csv".into(),
                Some(a.account_id),
                true,
                true,
            )
            .unwrap();
        assert_eq!((r.imported, r.duplicates), (3, 1));
    }

    #[test]
    fn overlap_with_fints_booking_enriches_and_fints_adopts_import() {
        let (_dir, v) = vault();
        let a = v
            .import_moneymoney_data(CSV.as_bytes().to_vec(), "a.csv".into(), None, true, true)
            .unwrap();
        // Existing FinTS booking (same content, no category / note).
        {
            let db = v.db().unwrap();
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, counterparty_iban, purpose)
                 VALUES (?1, 'fints-1', '2030-01-01', -500, 'Bäcker', '', 'Brötchen')",
                [a.account_id],
            )
            .unwrap();
        }
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n01.01.2030;Bäcker;Brötchen;-5,00;Essen\\Backwaren;lecker\n";
        let r = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "b.csv".into(),
                Some(a.account_id),
                true,
                true,
            )
            .unwrap();
        assert_eq!(
            (r.imported, r.duplicates, r.enriched, r.notes_imported),
            (0, 1, 1, 1)
        );
        let page = v
            .list_transactions(BookingFilter {
                account_ids: vec![a.account_id],
                search: Some("Bäcker".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.transactions[0].category_path, "Essen › Backwaren");
        assert_eq!(page.transactions[0].note, "lecker");

        // A later FinTS sync delivers the REWE booking (new external id): adopted, not duplicated.
        let db = v.db().unwrap();
        let adopted = adopt_import(
            &db,
            a.account_id,
            "fints-2",
            "2012-03-15",
            -123_456,
            "DE02120300000000202051",
            "REWE Markt",
            "Einkauf Kartenzahlung",
            "",
        )
        .unwrap();
        assert!(adopted);
        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM transactions WHERE account_id = ?1",
                [a.account_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
    }

    fn mm_acct(v: &Vault, rows: &str) -> i64 {
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{rows}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), None, true, true)
            .unwrap()
            .account_id
    }

    #[test]
    fn scalable_trade_adoption_and_duplicate_repair_preserve_category() {
        for repair in [false, true] {
            let (_dir, v) = vault();
            let acc = mm_acct(
                &v,
                "23.11.2026;Vanguard;Vanguard FTSE All-World High Dividend Yield (Dist) 0,931214 Stk;-75,00;ETF-Sparpläne;Originalnotiz\n",
            );
            let db = v.db().unwrap();
            db.execute(
                "UPDATE accounts SET external_ref = 'sc:cash:test' WHERE id = ?1",
                [acc],
            )
            .unwrap();
            let original: (i64, i64, String) = db
                .query_row(
                    "SELECT id, category_id, note FROM transactions WHERE account_id = ?1",
                    [acc],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            let name = "Vanguard FTSE All-World High Dividend Yield (Dist)";
            let purpose = "Sparplan · IE00B8GKDB10 × 0.931214";
            // Force the new fallback: the generic name matcher must not match.
            db.execute(
                "UPDATE transactions SET counterparty = 'Brokerabrechnung' WHERE id = ?1",
                [original.0],
            )
            .unwrap();
            if repair {
                db.execute(
                    "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                     VALUES (?1, 'sc:trade', '2026-11-23', -7500, ?2, ?3)",
                    params![acc, name, purpose],
                )
                .unwrap();
                assert!(
                    merge_synced_twin(
                        &db,
                        db.last_insert_rowid(),
                        "2026-11-23",
                        -7500,
                        "",
                        name,
                        purpose,
                    )
                    .unwrap()
                );
            } else {
                assert!(
                    adopt_import(
                        &db,
                        acc,
                        "sc:trade",
                        "2026-11-23",
                        -7500,
                        "",
                        name,
                        purpose,
                        "Sparplan ausgeführt",
                    )
                    .unwrap()
                );
            }
            let live: (i64, i64, String, String) = db
                .query_row(
                    "SELECT id, category_id, note, external_id FROM transactions
                     WHERE account_id = ?1 AND deleted_ms IS NULL",
                    [acc],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(
                live,
                (original.0, original.1, original.2, "sc:trade".into())
            );
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM transactions WHERE account_id = ?1 AND deleted_ms IS NULL",
                    [acc],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            assert!(
                !adopt_import(
                    &db,
                    acc,
                    "sc:trade",
                    "2026-11-23",
                    -7500,
                    "",
                    name,
                    purpose,
                    "",
                )
                .unwrap()
            );
        }
    }

    fn ext_ids(db: &Connection, acc: i64) -> Vec<String> {
        let mut st = db
            .prepare("SELECT external_id FROM transactions WHERE account_id = ?1 ORDER BY id")
            .unwrap();
        st.query_map([acc], |r| r.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    }

    #[test]
    fn adopt_fallback_on_differing_purpose_and_comdirect_name_in_purpose() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "10.05.2026;REWE Markt;Einkauf;-12,50;Essen;n1\n11.05.2026;Stadtwerke Köln;Strom;-80,00;Wohnen;n2\n",
        );
        let db = v.db().unwrap();
        // purpose differs (SEPA tags), date off by one day, name matches
        assert!(
            adopt_import(
                &db,
                acc,
                "f1",
                "2026-05-11",
                -1250,
                "",
                "REWE",
                "EREF+123 Einkauf",
                ""
            )
            .unwrap()
        );
        // comdirect: partner field holds booking text, MM name sits in the purpose
        assert!(
            adopt_import(
                &db,
                acc,
                "f2",
                "2026-05-10",
                -8000,
                "",
                "Lastschrift",
                "Stadtwerke Köln MREF+9 Strom",
                "LASTSCHRIFT"
            )
            .unwrap()
        );
        assert_eq!(ext_ids(&db, acc), vec!["f1", "f2"]);
        let cp: String = db
            .query_row(
                "SELECT counterparty FROM transactions WHERE external_id='f2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cp, "Stadtwerke Köln");
        // out of the ±2 day window: no adoption
        assert!(!adopt_import(&db, acc, "f3", "2026-06-01", -1250, "", "REWE", "x", "").unwrap());
    }

    #[test]
    fn fingerprint_lookup_uses_the_partial_index() {
        let (_dir, v) = vault();
        let p = crate::test_support::query_plan(
            &v.db().unwrap(),
            IMPORTED_BY_FP_SQL,
            params![1, "x", "EUR", "E-1"],
        );
        assert!(
            p.contains("INDEX tx_import_fp (account_id=? AND import_fp=?)"),
            "{p}"
        );
    }

    #[test]
    fn twin_search_uses_the_amount_date_index() {
        let (_dir, v) = vault();
        let p = crate::test_support::query_plan(
            &v.db().unwrap(),
            TWIN_CANDIDATES_SQL,
            params![1, -1250, -1, "2026-05-10", "EUR"],
        );
        assert!(
            p.contains(
                "INDEX tx_amount_date (amount_cents=? AND booking_date>? AND booking_date<?)"
            ),
            "{p}"
        );
    }

    #[test]
    fn adopt_import_matches_by_purpose_when_bank_sends_no_counterparty() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "10.11.2026;Easybell GmbH;easybell.de Kundennummer 4077068 Rechnungsnummer R2026003619640 MREF: MND-2841562-1 CRED: DE74ZZZ00000150248;-1,80;Telekom;n1\n",
        );
        let db = v.db().unwrap();
        // comdirect REST: no creditor name, the purpose carries the text
        assert!(adopt_import(
            &db,
            acc,
            "c1",
            "2026-11-10",
            -180,
            "",
            "",
            "easybell.de Kundennummer 4077068 Rechnungsnummer R2026003619640 End-to-End-Ref.: R2026003619640 CORE / Mandatsref.: MND-2841562-1",
            "Buchung"
        )
        .unwrap());
        assert_eq!(ext_ids(&db, acc), vec!["c1"]);
        // a different short purpose with the same amount is not adopted
        assert!(
            !adopt_import(
                &db,
                acc,
                "c2",
                "2026-11-10",
                -180,
                "",
                "",
                "Kartenzahlung",
                "Buchung"
            )
            .unwrap()
        );
    }

    /// comdirect's interest statement as FinTS delivers it: no counterparty,
    /// the first line at the start of the purpose.
    const BANK_INTEREST: &str = "Abschluss Zinsen Kto 1234567EUR von 30.06.2026 bis 30.09.2026 Habenzinsen 1,000% ab 30.06.     12,34  EUR Abschlussrechnung     45,67  EUR";
    /// The same booking in MoneyMoney: first line as name, EREF appended.
    const MM_INTEREST: &str = "30.09.2026;Abschluss Zinsen Kto 1234567EUR;von 30.06.2026 bis 30.09.2026 Habenzinsen 1,000% ab 30.06. 12,34 EUR Abschlussrechnung 45,67 EUR EREF: ABC123TEST/0001;45,67;Zinsen;\n";

    fn bank_row(db: &Connection, acc: i64, ext: &str, date: &str, cents: i64, purpose: &str) {
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
             VALUES (?1, ?2, ?3, ?4, '', ?5)",
            params![acc, ext, date, cents, purpose],
        )
        .unwrap();
    }

    fn live(db: &Connection, acc: i64) -> Vec<(String, Option<i64>)> {
        let mut st = db
            .prepare("SELECT external_id, category_id FROM transactions WHERE account_id = ?1 AND deleted_ms IS NULL ORDER BY id")
            .unwrap();
        st.query_map([acc], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    }

    fn import_rows(v: &Vault, acc: i64, rows: &str) -> Vec<(String, Option<i64>)> {
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{rows}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        live(&v.db().unwrap(), acc)
    }

    /// Codex review 21.12.2026: the passes for rows without IBAN must not merge two
    /// different bookings that only share date, amount and a similar text.
    #[test]
    fn same_purpose_with_other_merchant_stays_a_booking_of_its_own() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "b-1",
            "2026-12-10",
            -2000,
            "REWE",
            "Kartenzahlung",
        );
        let rows = import_rows(&v, acc, "10.12.2026;ALDI;Kartenzahlung;-20,00;;\n");
        assert_eq!(rows.len(), 3, "{rows:?}");
        // the same merchant shortened still matches
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "b-1",
            "2026-12-10",
            -999,
            "APPLE.COM/BILL",
            "APPLE.COM/BILL ITUNES.COM",
        );
        let rows = import_rows(
            &v,
            acc,
            "10.12.2026;Apple;Apple.Com/Bill Itunes.Com;-9,99;;\n",
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
    }

    #[test]
    fn a_named_refund_is_not_the_banks_nameless_booking() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_row(
            &v.db().unwrap(),
            acc,
            "b-1",
            "2026-12-10",
            2500,
            "Zinsgutschrift",
        );
        let rows = import_rows(&v, acc, "10.12.2026;Musterladen;;25,00;;\n");
        assert_eq!(rows.len(), 3, "{rows:?}");
    }

    #[test]
    fn a_reordered_name_with_another_invoice_is_another_payment() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "b-1",
            "2026-12-10",
            -5000,
            "Max Müller",
            "Rechnung 17",
        );
        let rows = import_rows(&v, acc, "10.12.2026;Müller Max;Rechnung 18;-50,00;;\n");
        assert_eq!(rows.len(), 3, "{rows:?}");
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "b-1",
            "2026-12-10",
            -5000,
            "Max Müller",
            "Rechnung 17",
        );
        let rows = import_rows(&v, acc, "10.12.2026;Müller Max;Rechnung 17;-50,00;;\n");
        assert_eq!(rows.len(), 2, "{rows:?}");
    }

    #[test]
    fn purposes_with_different_ends_are_not_cut_off() {
        assert!(!super::purpose_cut_off(
            "musterladenkartenzahlungfilialeberlin",
            "musterladenkartenzahlungfilialehamburg"
        ));
        assert!(super::purpose_cut_off(
            "musterladenkartenzahlungfiliale",
            "musterladenkartenzahlungfilialehamburg"
        ));
    }

    /// apoBank sends the text of a loan instalment as booking text, the purpose
    /// empty; Outbank's export keeps only the start of that text.
    #[test]
    fn a_booking_text_cut_off_by_the_export_is_the_same_booking() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        let full = |n: &str| {
            format!(
                "Darlehensrate zu Kto {n} 250,00 EUR (Tilgung 120,00 EUR) Zinsen: 130,00 EUR Zinssatz: 1,50% Rate: 250,00 EUR"
            )
        };
        let db = v.db().unwrap();
        for (ext, n, cents) in [
            ("fints-a", "1111111", -25000),
            ("fints-b", "2222222", -25000),
        ] {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose, booking_text)
                 VALUES (?1, ?2, '2026-09-30', ?3, '', '', ?4)",
                params![acc, ext, cents, full(n)],
            )
            .unwrap();
        }
        drop(db);
        let csv = |rows: &[&str]| {
            format!(
                "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{}\n",
                rows.join("\n")
            )
            .into_bytes()
        };
        let cut = |n: &str| {
            format!(
                "30.09.2026;;Darlehensrate zu Kto {n} 250,00 EUR (Tilgung 120,00 EUR) Zinsen;-250,00;;"
            )
        };
        let p = v
            .preview_moneymoney_import(
                csv(&[&cut("2222222"), &cut("1111111")]),
                "t.csv".into(),
                Some(acc),
            )
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (0, 2));
        // too short a start, or another loan's number: no match
        let p = v
            .preview_moneymoney_import(
                csv(&["30.09.2026;;Darlehensrate;-250,00;;", &cut("3333333")]),
                "t.csv".into(),
                Some(acc),
            )
            .unwrap();
        assert_eq!((p.new_bookings, p.duplicates_skipped_or_enriched), (2, 0));
    }

    #[test]
    fn import_takes_a_fetched_booking_without_counterparty_as_the_same() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_row(
            &v.db().unwrap(),
            acc,
            "fints-1",
            "2026-09-30",
            4567,
            BANK_INTEREST,
        );
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{MM_INTEREST}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        let db = v.db().unwrap();
        let rows = live(&db, acc);
        assert_eq!(rows.len(), 2, "{rows:?}");
        // the bank's booking stays and gets MoneyMoney's category
        assert_eq!(rows[1].0, "fints-1");
        assert!(rows[1].1.is_some(), "{rows:?}");
    }

    fn named_bank_row(
        db: &Connection,
        acc: i64,
        ext: &str,
        date: &str,
        cents: i64,
        name: &str,
        purpose: &str,
    ) {
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![acc, ext, date, cents, name, purpose],
        )
        .unwrap();
    }

    const CARD_BANK: &str =
        "CCV*DE BEISPIEL, MUSTERDAM  NL Karte Nr. 1234 56XX XXXX 1234 Kartenzahlung";
    const CARD_ROW: &str = "23.10.2026;;CCV*DE BEISPIEL, MUSTERDAM NL Karte Nr. 1234 56XX XXXX 1234 Kartenzahlung;-41,71;;\n";

    #[test]
    fn a_row_without_name_is_the_bank_booking_whose_name_starts_its_purpose() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "fints-1",
            "2026-10-23",
            -4171,
            "CCV*DE BEISPIEL",
            CARD_BANK,
        );
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{CARD_ROW}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        let rows = live(&v.db().unwrap(), acc);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].0, "fints-1");
    }

    #[test]
    fn a_shortened_merchant_with_the_same_purpose_is_the_bank_booking() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        {
            let db = v.db().unwrap();
            named_bank_row(
                &db,
                acc,
                "fints-1",
                "2026-11-26",
                -999,
                "APPLE.COM/BILL",
                "APPLE.COM/BILL ITUNES.COM",
            );
            named_bank_row(
                &db,
                acc,
                "fints-2",
                "2026-11-26",
                -999,
                "APPLE.COM/BILL",
                "APPLE.COM/BILL ITUNES.COM",
            );
        }
        // two identical rows take the two bookings, a third stays new
        let row = "26.11.2026;Apple;Apple.Com/Bill Itunes.Com;-9,99;;\n";
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{row}{row}{row}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 4);
    }

    #[test]
    fn a_long_name_cut_off_is_the_same() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "fints-1",
            "2026-02-25",
            33050,
            "SATO HANAKO BEISPIELCHO 1-22-33 MUSTERHAUS TEIL",
            "AUSL.ZAHL. ORDER 4711 BIC:XXXXJPJTXXX",
        );
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n25.02.2026;Sato Hanako Beispielcho1-22-33 Musterhaus Tei;Ausl.Zahl. Order 4711;330,50;;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 2);
    }

    #[test]
    fn a_longer_invoice_number_or_a_shared_legal_form_is_another_payment() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        {
            let db = v.db().unwrap();
            named_bank_row(
                &db,
                acc,
                "b-1",
                "2026-12-10",
                -5000,
                "Max Müller",
                "Rechnung 17",
            );
            named_bank_row(
                &db,
                acc,
                "b-2",
                "2026-12-11",
                -2000,
                "Bäckerei Müller GmbH",
                "Kartenzahlung",
            );
        }
        let before = live(&v.db().unwrap(), acc).len();
        import_rows(&v, acc, "10.12.2026;Müller Max;Rechnung 178;-50,00;;\n");
        import_rows(
            &v,
            acc,
            "11.12.2026;Autohaus Schmidt GmbH;Kartenzahlung;-20,00;;\n",
        );
        assert_eq!(live(&v.db().unwrap(), acc).len(), before + 2);
        // the merchant itself is still found
        import_rows(
            &v,
            acc,
            "11.12.2026;Bäckerei Müller;Kartenzahlung;-20,00;;\n",
        );
        assert_eq!(live(&v.db().unwrap(), acc).len(), before + 2);
    }

    #[test]
    fn a_name_in_another_word_order_is_the_same() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        named_bank_row(
            &v.db().unwrap(),
            acc,
            "pp-1",
            "2026-10-31",
            7291,
            "Erika Beispiel",
            "Gebühr -4,60 EUR",
        );
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n31.10.2026;Beispiel Erika;;72,91;;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 2);
    }

    #[test]
    fn a_top_up_without_purpose_is_the_bare_bank_booking() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_row(
            &v.db().unwrap(),
            acc,
            "eb-1",
            "2026-12-13",
            2570,
            "Muster* Membership",
        );
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n13.12.2026;Bank Account (direct debit);;25,70;;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        let rows = live(&v.db().unwrap(), acc);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].0, "eb-1");
    }

    #[test]
    fn two_equal_top_ups_on_one_day_are_the_two_bare_bank_bookings() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        {
            let db = v.db().unwrap();
            bank_row(&db, acc, "eb-1", "2026-12-07", 249, "Film Abo");
            bank_row(&db, acc, "eb-2", "2026-12-07", 249, "Musik Abo");
        }
        let row = "07.12.2026;Bank Account (direct debit);;2,49;;\n";
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{row}{row}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 3);
    }

    #[test]
    fn a_target_account_takes_only_the_rows_of_its_currency() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        let csv = "Datum;Name;Verwendungszweck;Betrag;Währung;Kategorie;Notiz\n\
                   02.09.2026;Laden;Einkauf eins;-5,00;EUR;;\n\
                   03.09.2026;Shop;Purchase two;-7,00;USD;;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 2);
        let only_usd = "Datum;Name;Verwendungszweck;Betrag;Währung;Kategorie;Notiz\n03.09.2026;Shop;Purchase two;-7,00;USD;;\n";
        // a file with no row in the account's currency is imported as it is (#2884)
        v.import_moneymoney_data(
            only_usd.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 3);
        // a row without a currency does not make the named foreign ones fall out (Codex 21.12.2026)
        let mixed = "Datum;Name;Verwendungszweck;Betrag;Währung;Kategorie;Notiz\n\
                     04.09.2026;Shop;Purchase three;-8,00;USD;;\n\
                     05.09.2026;Store;Purchase four;-9,00;GBP;;\n\
                     06.09.2026;Kiosk;Ohne Währung;-1,00;;;\n";
        v.import_moneymoney_data(
            mixed.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 6);
    }

    #[test]
    fn a_row_without_name_takes_one_of_two_identical_bank_bookings() {
        // the purposes are the same: one row is one of the two bookings, the other stays
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        {
            let db = v.db().unwrap();
            named_bank_row(
                &db,
                acc,
                "fints-1",
                "2026-10-23",
                -4171,
                "CCV*DE BEISPIEL",
                CARD_BANK,
            );
            named_bank_row(
                &db,
                acc,
                "fints-2",
                "2026-10-23",
                -4171,
                "CCV*DE BEISPIEL",
                CARD_BANK,
            );
        }
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{CARD_ROW}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 3);
    }

    #[test]
    fn import_does_not_guess_between_two_bank_bookings_without_counterparty() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        {
            let db = v.db().unwrap();
            bank_row(&db, acc, "fints-1", "2026-09-30", 4567, BANK_INTEREST);
            bank_row(&db, acc, "fints-2", "2026-10-01", 4567, BANK_INTEREST);
        }
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{MM_INTEREST}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 4);
    }

    #[test]
    fn import_keeps_a_different_booking_of_the_same_amount() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.09.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_row(
            &v.db().unwrap(),
            acc,
            "fints-1",
            "2026-09-30",
            4567,
            "Kartenzahlung Elektromarkt",
        );
        let csv = format!("Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n{MM_INTEREST}");
        v.import_moneymoney_data(csv.into_bytes(), "t.csv".into(), Some(acc), true, true)
            .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 3);
    }

    /// Daily interest: the same amount on several days, the import ends on the 14th.
    #[test]
    fn recurring_amount_is_merged_with_its_own_day_only() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "13.11.2026;Sparkonto;Zinsen;1,23;;\n14.11.2026;Sparkonto;Zinsen;1,23;;\n",
        );
        let db = v.db().unwrap();
        let bank = |day: u32, cents: i64| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, ?2, ?3, ?4, 'Sparkonto', 'Zinsen')",
                params![acc, format!("b{day}"), format!("2026-11-{day}"), cents],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let ids: Vec<(u32, i64)> = [(13, 123), (14, 123), (15, 124), (16, 123), (17, 123)]
            .into_iter()
            .map(|(day, cents)| (day, bank(day, cents)))
            .collect();
        // newest first, as a bank may list them: the 16th must not take the row of the 14th
        let mut merged = Vec::new();
        for (day, id) in ids.iter().rev() {
            let cents = if *day == 15 { 124 } else { 123 };
            let date = format!("2026-11-{day}");
            if merge_synced_twin(&db, *id, &date, cents, "", "Sparkonto", "Zinsen").unwrap() {
                merged.push(*day);
            }
        }
        assert_eq!(merged, [14, 13]);
        let rows: Vec<(String, String)> = db
            .prepare("SELECT booking_date, external_id FROM transactions WHERE account_id = ?1 AND deleted_ms IS NULL ORDER BY booking_date")
            .unwrap()
            .query_map([acc], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected: Vec<(String, String)> = (13..=17)
            .map(|d| (format!("2026-11-{d}"), format!("b{d}")))
            .collect();
        assert_eq!(
            rows, expected,
            "one booking a day, each under the bank's id"
        );
    }

    /// A card hold is no booking of its day: the booking that follows two days
    /// later still takes over the imported row, also a hold with the older Advanzia id.
    #[test]
    fn an_open_hold_of_the_same_amount_does_not_keep_the_booking_from_its_twin() {
        for hold_id in ["pending-hold-portal-1", "advanzia-hold-1"] {
            let (_dir, v) = vault();
            let acc = mm_acct(&v, "14.11.2026;Laden;Einkauf;-12,34;;\n");
            let db = v.db().unwrap();
            let insert = |external_id: &str, date: &str| {
                db.execute(
                    "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                     VALUES (?1, ?2, ?3, -1234, 'Laden', 'Einkauf')",
                    params![acc, external_id, date],
                )
                .unwrap();
                db.last_insert_rowid()
            };
            insert(hold_id, "2026-11-14");
            let booked = insert("b16", "2026-11-16");
            let merged =
                merge_synced_twin(&db, booked, "2026-11-16", -1234, "", "Laden", "Einkauf")
                    .unwrap();
            assert!(
                merged,
                "the hold {hold_id} of the 14th kept the booking of the 16th from the imported row"
            );
        }
    }

    /// Two imported rents of one day, told apart only by their text, each with the
    /// end-to-end reference the import appends. The bank sends the text without it
    /// and writes the landlord a little differently: each booking takes its own row
    /// (#3252). Both used to stay ambiguous, and the full fetch added both again.
    #[test]
    fn imported_twins_of_one_day_are_told_apart_without_their_references() {
        let (_dir, v) = vault();
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz;End-to-End-Referenz\n\
                   05.11.2026;Hausverwaltung Muster;Miete Wohnung A;-900,00;;Wohnung A;R-1\n\
                   05.11.2026;Hausverwaltung Muster;Miete Wohnung B;-900,00;;Wohnung B;R-2\n";
        let acc = v
            .import_moneymoney_data(csv.as_bytes().to_vec(), "t.csv".into(), None, true, true)
            .unwrap()
            .account_id;
        let db = v.db().unwrap();
        let imported: String = db
            .query_row(
                "SELECT purpose FROM transactions WHERE account_id = ?1 AND note = 'Wohnung A'",
                [acc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(imported, "Miete Wohnung A EREF: R-1");
        let bank = |ext: &str, purpose: &str| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, ?2, '2026-11-05', -90000, 'HAUSVERWALTUNG MUSTER GMBH', ?3)",
                params![acc, ext, purpose],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let (b, a) = (bank("b2", "Miete Wohnung B"), bank("b1", "Miete Wohnung A"));
        for (id, purpose) in [(b, "Miete Wohnung B"), (a, "Miete Wohnung A")] {
            let merged = merge_synced_twin(
                &db,
                id,
                "2026-11-05",
                -90000,
                "",
                "HAUSVERWALTUNG MUSTER GMBH",
                purpose,
            )
            .unwrap();
            assert!(merged, "{purpose} found no imported row");
        }
        let rows: Vec<(String, String)> = db
            .prepare("SELECT external_id, note FROM transactions WHERE account_id = ?1 AND deleted_ms IS NULL ORDER BY external_id")
            .unwrap()
            .query_map([acc], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("b1".to_string(), "Wohnung A".to_string()),
                ("b2".to_string(), "Wohnung B".to_string())
            ]
        );
    }

    #[test]
    fn pick_twin_tells_no_candidate_from_ambiguous() {
        let twin = |id: i64, purpose: &str| Twin {
            id,
            name: "REWE".into(),
            iban: String::new(),
            purpose: purpose.into(),
            date: "2026-05-10".into(),
            category: 0,
            note: String::new(),
            days: 0,
            e2e: String::new(),
        };
        let bakery = [twin(1, "Brötchen"), twin(2, "Kuchen")];
        assert!(matches!(pick_twin(&[], "", ""), TwinSearch::NoCandidate));
        assert!(matches!(pick_twin(&bakery, "", ""), TwinSearch::Ambiguous));
        assert!(matches!(
            pick_twin(&[twin(1, "Brötchen"), twin(2, "Brötchen")], "", ""),
            TwinSearch::Found(1)
        ));
        // the bank's own text tells different candidates apart (#3155)
        assert!(matches!(
            pick_twin(&bakery, &fold("Kuchen"), ""),
            TwinSearch::Found(2)
        ));
        assert!(matches!(
            pick_twin(&bakery, &fold("Torte"), ""),
            TwinSearch::Ambiguous
        ));
        // the references the import appends do not count (#3252)
        let imported = [twin(1, "Brötchen EREF: R-1"), twin(2, "Kuchen EREF: R-2")];
        assert!(matches!(
            pick_twin(&imported, &fold("Kuchen"), ""),
            TwinSearch::Found(2)
        ));
        // a mandate of several words: the row whose own text is the bank's
        let mandates = [
            twin(1, "Miete Wohnung MREF: Mandat A"),
            twin(2, "Miete Wohnung A MREF: Mandat B"),
        ];
        assert!(matches!(
            pick_twin(&mandates, &fold("Miete Wohnung A"), ""),
            TwinSearch::Found(2)
        ));
        // the bank's end-to-end reference names one of them, also among rows that
        // are otherwise interchangeable; an older import kept only its first word (#3571)
        let named = |id: i64, text: &str, e2e: &str| Twin {
            e2e: e2e.into(),
            ..twin(id, &format!("{text} EREF: {e2e}"))
        };
        let months = [named(1, "Januar", "E-1"), named(2, "Februar", "E-2")];
        assert!(matches!(
            pick_twin(&months, &fold("EREF+E-2 SVWZ+Februar"), "E-2"),
            TwinSearch::Found(2)
        ));
        // rows that each name another reference are other payments (Codex 21.12.2026)
        assert!(matches!(
            pick_twin(&months, "", "E-3"),
            TwinSearch::NoCandidate
        ));
        let one = [named(1, "Vereinsbeitrag", "E-100")];
        assert!(matches!(
            pick_twin(&one, "", "E-101"),
            TwinSearch::NoCandidate
        ));
        let invoices = [named(1, "Zahlung", "Rechnung 101")];
        assert!(matches!(
            pick_twin(&invoices, "", "Rechnung 102"),
            TwinSearch::NoCandidate
        ));
        // an older import kept the first word only
        let old = [named(1, "Zahlung", "Rechnung")];
        assert!(matches!(
            pick_twin(&old, "", "Rechnung 102"),
            TwinSearch::Found(1)
        ));
        // the only row left without a reference must agree by its text (Codex 22.12.2026)
        let mixed = [named(1, "Mitgliedsbeitrag", "A"), twin(2, "Kaution")];
        assert!(matches!(
            pick_twin(&mixed, &fold("Rechnung"), "B"),
            TwinSearch::Ambiguous | TwinSearch::NoCandidate
        ));
        assert!(matches!(pick_twin(&mixed, "", "B"), TwinSearch::Ambiguous));
        assert!(matches!(
            pick_twin(&mixed, &fold("Kaution"), "B"),
            TwinSearch::Found(2)
        ));
        let same = [named(1, "Beitrag", "E-1"), named(2, "Beitrag", "E-2")];
        assert!(matches!(pick_twin(&same, "", "E-2"), TwinSearch::Found(2)));
        let cut = [
            named(1, "Beitrag", "123/1"),
            named(2, "Erstattung", "123/2"),
        ];
        assert!(matches!(
            pick_twin(&cut, "", "123/2 EINKG2025"),
            TwinSearch::Found(2)
        ));
    }

    #[test]
    fn fold_drops_accents_only() {
        assert_eq!(fold("Hannah Müller"), fold("Hannah Muller"));
        assert_eq!(fold("Weiß-Straße"), "weissstrasse");
        assert_eq!(fold("Café Noël"), "cafenoel");
        assert_eq!(fold("Dvořák"), fold("Dvorak"));
        assert_ne!(fold("Müller"), fold("Maier"));
        // fingerprints keep the accents: stored import keys stay valid
        assert_ne!(
            fingerprint("2026-03-23", 100, "", "Müller", ""),
            fingerprint("2026-03-23", 100, "", "Muller", "")
        );
    }

    /// The bank's credit as FinTS delivers it: accented name, long purpose.
    fn bank_credit(db: &Connection, acc: i64, iban: &str, name: &str) {
        db.execute(
            "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, counterparty_iban, purpose)
             VALUES (?1, 'fints-1', '2026-03-23', 120000, ?2, ?3,
                     'Fahrrad X3 Hannah Müller Fahrrad X3 End-to-End-Ref.: NOTPROVIDED Kundenreferenz: TEST0001')",
            params![acc, name, iban],
        )
        .unwrap();
    }

    #[test]
    fn import_matches_a_fetched_booking_whose_name_differs_by_accents() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.03.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_credit(
            &v.db().unwrap(),
            acc,
            "DE02120300000000202051",
            "Hannah Müller",
        );
        // MoneyMoney's export: name without accents, no IBAN column
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n23.03.2026;Hannah Muller;Fahrrad X3;1200,00;Einzahlung;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        let rows = live(&v.db().unwrap(), acc);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].0, "fints-1");
        assert!(rows[1].1.is_some(), "category carried over: {rows:?}");
    }

    /// A bank account with `bookings` as (date, cents, currency, name, purpose).
    fn fetched(v: &Vault, currency: &str, bookings: &[(&str, i64, &str, &str)]) -> i64 {
        use crate::connectors::{FetchResult, RemoteAccount, RemoteTransaction, store_fetch};
        use crate::models::{AccountKind, ConnectorKind};
        let conn = v
            .add_bank_connection(ConnectorKind::Comdirect, String::new(), "login".into())
            .unwrap();
        let fetch = FetchResult {
            accounts: vec![RemoteAccount {
                external_ref: "ACC".into(),
                name: "Giro".into(),
                owner: String::new(),
                iban: String::new(),
                account_number: String::new(),
                currency: currency.into(),
                kind: AccountKind::Checking,
                balance_cents: 0,
                balance_date: "2026-11-10".into(),
            }],
            transactions: bookings
                .iter()
                .map(|&(date, cents, name, purpose)| RemoteTransaction {
                    account_ref: "ACC".into(),
                    external_id: format!("{date}-{cents}"),
                    booking_date: date.into(),
                    value_date: date.into(),
                    amount_cents: cents,
                    currency: currency.into(),
                    counterparty: name.into(),
                    purpose: purpose.into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        store_fetch(v, ConnectorKind::Comdirect, conn, fetch).unwrap();
        v.db()
            .unwrap()
            .query_row("SELECT id FROM accounts", [], |r| r.get(0))
            .unwrap()
    }

    /// Imports `csv` into `acc`; returns the number of new bookings.
    fn import_into(v: &Vault, acc: i64, csv: &str) -> u32 {
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            false,
            false,
        )
        .unwrap()
        .imported
    }

    fn currencies(v: &Vault) -> Vec<String> {
        let db = v.db().unwrap();
        let mut st = db
            .prepare("SELECT currency FROM transactions WHERE deleted_ms IS NULL ORDER BY id")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The same number in another currency is another amount (#2884). The first row is
    /// alike in every text, the second only by date, amount and name, the third names
    /// a counterparty the bank does not.
    #[test]
    fn file_import_keeps_a_booking_in_another_currency_than_the_bank_booking() {
        let (_dir, v) = vault();
        let acc = fetched(
            &v,
            "EUR",
            &[
                ("2026-11-05", -350, "Café", "Einkauf"),
                ("2026-11-08", -1_200, "Kiosk", "Einkauf"),
                ("2026-11-09", 500, "", "Abschluss Zinsen Konto"),
            ],
        );
        let csv = "Datum;Name;Verwendungszweck;Betrag;Währung\n\
                   05.11.2026;Café;Einkauf;-3,50;USD\n\
                   08.11.2026;Kiosk;Zeitung;-12,00;USD\n\
                   09.11.2026;Abschluss Zinsen;Konto;5,00;USD\n";

        assert_eq!(import_into(&v, acc, csv), 3);
        // and the next import finds them again
        assert_eq!(import_into(&v, acc, csv), 0);
        assert_eq!(currencies(&v), ["EUR", "EUR", "EUR", "USD", "USD", "USD"]);
    }

    /// A file without a currency column names no currency: it does not decide.
    #[test]
    fn file_import_without_currency_finds_the_bank_booking_in_another_currency() {
        let (_dir, v) = vault();
        let acc = fetched(&v, "USD", &[("2026-11-05", -350, "Café", "Einkauf")]);
        let csv = "Datum;Name;Verwendungszweck;Betrag\n\
                   05.11.2026;Café;Einkauf;-3,50\n\
                   06.11.2026;Kiosk;Zeitung;-12,00\n";

        assert_eq!(import_into(&v, acc, csv), 1);
        // a new row takes the currency of the account
        assert_eq!(currencies(&v), ["USD", "USD"]);
    }

    /// A row without a currency matches any, so it must not take the booking the row
    /// naming one needs, though it comes first in the file (#2884). One booking per
    /// pass: every text, date, amount and name, the name apart from accents.
    #[test]
    fn row_without_currency_leaves_the_booking_of_the_named_currency() {
        let (_dir, v) = vault();
        let acc = fetched(&v, "EUR", &[]);
        let head = "Datum;Name;Verwendungszweck;Betrag;Währung\n";
        for currency in ["USD", "EUR"] {
            let csv = format!(
                "{head}05.11.2026;Café;Einkauf;-3,50;{currency}\n\
                 08.11.2026;Kiosk;Einkauf;-12,00;{currency}\n\
                 09.11.2026;Müller;Einkauf;-7,00;{currency}\n"
            );
            assert_eq!(import_into(&v, acc, &csv), 3);
        }
        let csv = format!(
            "{head}05.11.2026;Café;Einkauf;-3,50;\n\
             05.11.2026;Café;Einkauf;-3,50;USD\n\
             08.11.2026;Kiosk;Zeitung;-12,00;\n\
             08.11.2026;Kiosk;Zeitung;-12,00;USD\n\
             09.11.2026;Muller;Einkauf;-7,00;\n\
             09.11.2026;Muller;Einkauf;-7,00;USD\n"
        );

        assert_eq!(import_into(&v, acc, &csv), 0);
    }

    #[test]
    fn import_keeps_a_different_name_apart() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "01.03.2026;Arbeitgeber;Gehalt;100,00;;\n");
        bank_credit(&v.db().unwrap(), acc, "", "Hannah Maier");
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie;Notiz\n23.03.2026;Hannah Muller;Fahrrad X3;1200,00;Einzahlung;\n";
        v.import_moneymoney_data(
            csv.as_bytes().to_vec(),
            "t.csv".into(),
            Some(acc),
            true,
            true,
        )
        .unwrap();
        assert_eq!(live(&v.db().unwrap(), acc).len(), 3);
    }

    #[test]
    fn fetch_adopts_an_imported_row_whose_name_differs_by_accents() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "23.03.2026;Hannah Muller;Fahrrad X3;1200,00;Einzahlung;\n",
        );
        let db = v.db().unwrap();
        assert!(
            adopt_import(
                &db,
                acc,
                "fints-1",
                "2026-03-23",
                120000,
                "",
                "Hannah Müller",
                "Fahrrad X3 Hannah Müller Fahrrad X3 End-to-End-Ref.: NOTPROVIDED",
                "Gutschrift"
            )
            .unwrap()
        );
        assert_eq!(ext_ids(&db, acc), vec!["fints-1"]);
    }

    #[test]
    fn adopt_fallback_is_skipped_when_ambiguous() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "10.05.2026;Bäckerei Müller;Brötchen;-3,00;;\n10.05.2026;Bäckerei Müller;Kuchen;-3,00;;\n",
        );
        let db = v.db().unwrap();
        assert!(
            !adopt_import(
                &db,
                acc,
                "f1",
                "2026-05-10",
                -300,
                "",
                "Bäckerei Müller",
                "EREF+1",
                ""
            )
            .unwrap()
        );
        assert!(ext_ids(&db, acc).iter().all(|e| e.starts_with("mm-")));
    }

    /// Active rows of an account as (booking date, external id), by date then id.
    fn date_ids(db: &Connection, acc: i64) -> Vec<(String, String)> {
        let mut st = db
            .prepare(
                "SELECT booking_date, external_id FROM transactions
                  WHERE account_id = ?1 AND deleted_ms IS NULL ORDER BY booking_date, id",
            )
            .unwrap();
        st.query_map([acc], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    }

    // #830: comdirect card payments via FinTS name the bank as counterparty and put the
    // merchant into the purpose; MoneyMoney has the merchant as counterparty and an
    // EREF the bank does not send. Invented data.

    #[test]
    fn identical_card_payments_on_one_day_are_both_adopted() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 1111;-4,20;Essen;\n17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 2222;-4,20;Essen;\n",
        );
        let db = v.db().unwrap();
        for ext in ["f1", "f2"] {
            assert!(
                adopt_import(
                    &db,
                    acc,
                    ext,
                    "2026-09-17",
                    -420,
                    "",
                    "comdirect",
                    "Bäckerei Sonne Berlin Kartenzahlung",
                    "",
                )
                .unwrap(),
                "{ext} adopted"
            );
        }
        assert_eq!(ext_ids(&db, acc), vec!["f1", "f2"]);
        // a third bank booking finds nothing left: no wrong adoption
        assert!(
            !adopt_import(
                &db,
                acc,
                "f3",
                "2026-09-17",
                -420,
                "",
                "comdirect",
                "Bäckerei Sonne Berlin Kartenzahlung",
                ""
            )
            .unwrap()
        );
    }

    #[test]
    fn equal_payments_two_days_apart_go_to_the_closest_date() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "07.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 1111;-4,20;;\n09.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 2222;-4,20;;\n",
        );
        let db = v.db().unwrap();
        // the later one first: it must not take the 7.9. row
        for (ext, date) in [("f9", "2026-09-09"), ("f7", "2026-09-07")] {
            assert!(
                adopt_import(
                    &db,
                    acc,
                    ext,
                    date,
                    -420,
                    "",
                    "comdirect",
                    "Bäckerei Sonne Berlin Kartenzahlung",
                    "",
                )
                .unwrap()
            );
        }
        assert_eq!(
            date_ids(&db, acc),
            vec![
                ("2026-09-07".to_string(), "f7".to_string()),
                ("2026-09-09".to_string(), "f9".to_string())
            ]
        );
    }

    #[test]
    fn twins_with_different_category_stay_ambiguous() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 1111;-4,20;Essen;\n17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 2222;-4,20;Geschenke;\n",
        );
        let db = v.db().unwrap();
        assert!(
            !adopt_import(
                &db,
                acc,
                "f1",
                "2026-09-17",
                -420,
                "",
                "comdirect",
                "Bäckerei Sonne Berlin Kartenzahlung",
                ""
            )
            .unwrap()
        );
        assert!(ext_ids(&db, acc).iter().all(|e| e.starts_with("mm-")));
    }

    #[test]
    fn existing_twin_duplicates_are_repaired_on_resync() {
        // a vault synced before #830: both bank rows exist next to the MoneyMoney twins
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 1111;-4,20;Essen;\n17.09.2026;Bäckerei Sonne;Kartenzahlung EREF: 2222;-4,20;Essen;\n",
        );
        let db = v.db().unwrap();
        let mut bank_ids = Vec::new();
        for ext in ["f1", "f2"] {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, ?2, '2026-09-17', -420, 'comdirect', 'Bäckerei Sonne Berlin Kartenzahlung')",
                params![acc, ext],
            )
            .unwrap();
            bank_ids.push(db.last_insert_rowid());
        }
        for bank_id in bank_ids {
            assert!(
                merge_synced_twin(
                    &db,
                    bank_id,
                    "2026-09-17",
                    -420,
                    "",
                    "comdirect",
                    "Bäckerei Sonne Berlin Kartenzahlung"
                )
                .unwrap()
            );
        }
        let active: Vec<String> = date_ids(&db, acc).into_iter().map(|(_, e)| e).collect();
        assert_eq!(
            active,
            vec!["f1", "f2"],
            "two rows left, both under the bank ids"
        );
    }

    #[test]
    fn purpose_without_refs_drops_only_moneymoney_references() {
        assert_eq!(
            purpose_without_refs("Kartenzahlung EREF: 1111 MREF: M-1 CRED: DE98ZZZ09999999999"),
            "Kartenzahlung"
        );
        assert_eq!(purpose_without_refs("EREF+123 Einkauf"), "EREF+123 Einkauf");
        assert_eq!(purpose_text("EREF+1 MREF+M-1 SVWZ+Parking"), "Parking");
        assert_eq!(
            purpose_text("Parkhaus, Mandatsref: M-1, Gläubiger: X"),
            "Parkhaus"
        );
        assert_eq!(purpose_text("Kartenzahlung EREF: 1111"), "Kartenzahlung");
        assert_eq!(e2e_in_purpose("Kartenzahlung EREF: 1111"), Some("1111"));
        assert_eq!(e2e_in_purpose("EREF+NOTPROVIDED SVWZ+Kiosk"), None);
    }

    /// A bank row that carries a linked receipt (#590) counts as edited:
    /// removing it would leave the reference on a deleted booking.
    #[test]
    fn merge_synced_twin_spares_a_booking_with_a_linked_receipt() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "10.05.2026;REWE Markt;Einkauf;-12,50;Essen;wichtig\n");
        let bank_row = {
            let db = v.db().unwrap();
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, 'f1', '2026-05-10', -1250, 'REWE', 'EREF+1')",
                params![acc],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        v.attach_document_link(bank_row, "https://archiv.example/1".into(), String::new())
            .unwrap();
        let db = v.db().unwrap();
        assert!(
            !merge_synced_twin(&db, bank_row, "2026-05-10", -1250, "", "REWE", "EREF+1").unwrap()
        );
        // without the reference the repair goes through
        db.execute("UPDATE document_links SET deleted_ms = 1", [])
            .unwrap();
        assert!(
            merge_synced_twin(&db, bank_row, "2026-05-10", -1250, "", "REWE", "EREF+1").unwrap()
        );
    }

    /// The row that takes over the bank's key also takes over what a twin
    /// fold paired with the removed one (#590).
    #[test]
    fn merge_synced_twin_hands_the_pairing_to_the_row_that_stays() {
        let (_dir, v) = vault();
        let acc = mm_acct(&v, "10.05.2026;REWE Markt;Einkauf;-12,50;Essen;wichtig\n");
        let db = v.db().unwrap();
        let add = |ext: &str, date: &str, cents: i64| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, ?2, ?3, ?4, 'REWE', 'EREF+1')",
                params![acc, ext, date, cents],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let bank = add("f1", "2026-05-10", -1250);
        let twin = add("of-a-twin", "2020-01-01", -1);
        db.execute(
            "INSERT INTO folded_bookings(booking_id, copy_id) VALUES (?1, ?2)",
            params![twin, bank],
        )
        .unwrap();
        assert!(merge_synced_twin(&db, bank, "2026-05-10", -1250, "", "REWE", "EREF+1").unwrap());
        let live: bool = db
            .query_row(
                "SELECT t.deleted_ms IS NULL FROM folded_bookings f
                   JOIN transactions t ON t.id = f.copy_id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(live);
    }

    /// The known limit of bookings without an id of their own: a receipt
    /// another device linked to the row before this repair swapped the keys
    /// reaches the deleted row. It is not lost: it is listed without a
    /// booking, on its account, and can be linked again (#590).
    #[test]
    fn a_receipt_from_before_a_key_swap_stays_visible() {
        let (dir, v) = vault();
        let acc = mm_acct(&v, "10.05.2026;REWE Markt;Einkauf;-12,50;Essen;wichtig\n");
        let (bank, imported) = {
            let db = v.db().unwrap();
            let imported: i64 = db
                .query_row("SELECT id FROM transactions", [], |r| r.get(0))
                .unwrap();
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, 'f1', '2026-05-10', -1250, 'REWE', 'EREF+1')",
                params![acc],
            )
            .unwrap();
            (db.last_insert_rowid(), imported)
        };
        let copy = dir.join("other.db").to_string_lossy().to_string();
        v.write_snapshot(copy.clone()).unwrap();
        let key = vec![5u8; 32];
        let other = Vault::open(copy.clone(), key.clone()).unwrap();
        other
            .attach_document_link(imported, "https://archiv.example/1".into(), "Bon".into())
            .unwrap();
        assert!(
            merge_synced_twin(
                &v.db().unwrap(),
                bank,
                "2026-05-10",
                -1250,
                "",
                "REWE",
                "EREF+1"
            )
            .unwrap()
        );
        v.merge_other_vault(copy, key).unwrap();

        let docs = v
            .list_all_documents(crate::documents::DocumentFilter {
                unlinked_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].account_id, Some(acc));
        v.link_document(docs[0].id, Some(imported)).unwrap();
        assert_eq!(v.list_documents_for_booking(imported).unwrap().len(), 1);
    }

    #[test]
    fn merge_synced_twin_repairs_untouched_duplicate_and_spares_edited() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "10.05.2026;REWE Markt;Einkauf;-12,50;Essen;wichtig\n12.05.2026;Aldi;Einkauf;-7,00;Essen;\n",
        );
        let db = v.db().unwrap();
        let ins = |ext: &str, date: &str, cents: i64, name: &str| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, counterparty, purpose)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'EREF+1')",
                params![acc, ext, date, cents, name],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let f1 = ins("f1", "2026-05-10", -1250, "REWE");
        let f2 = ins("f2", "2026-05-12", -700, "ALDI");
        db.execute(
            "UPDATE transactions SET note = 'meins' WHERE external_id = 'f2'",
            [],
        )
        .unwrap();

        assert!(merge_synced_twin(&db, f1, "2026-05-10", -1250, "", "REWE", "EREF+1").unwrap());
        assert!(!merge_synced_twin(&db, f2, "2026-05-12", -700, "", "ALDI", "EREF+1").unwrap());

        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM transactions WHERE account_id = ?1 AND deleted_ms IS NULL",
                [acc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3); // REWE merged (2 rows -> 1), Aldi pair kept (edited) -> 1 + 2
        let note: String = db
            .query_row(
                "SELECT note FROM transactions WHERE external_id = 'f1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "wichtig");
    }

    #[test]
    fn short_tax_texts_adopt_the_full_names_of_the_first_holder_only() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "15.03.2026;Kapitalertragsteuer;;-21,37;Zins-Kosten;\n\
             15.03.2026;;Solidaritätszuschlag;-1,17;Zins-Kosten;\n\
             15.03.2026;;Kap.ertr.st2;-21,37;Zins-Kosten;\n",
        );
        let db = v.db().unwrap();
        let adopt = |id: &str, cents: i64, text: &str| {
            adopt_import(&db, acc, id, "2026-03-15", cents, "", "", text, text).unwrap()
        };
        assert!(adopt("c2", -2137, "Kap.ertr.st2"));
        assert!(adopt("c1", -2137, "Kap.ertr.st1"));
        assert!(adopt("s1", -117, "SoliZuschl.1"));
        let name: String = db
            .query_row(
                "SELECT counterparty FROM transactions WHERE external_id = 'c1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name, "Kapitalertragsteuer");

        let (_dir2, v2) = vault();
        let other = mm_acct(&v2, "15.03.2026;Kapitalertragsteuer;;-21,37;;\n");
        let db2 = v2.db().unwrap();
        assert!(
            !adopt_import(
                &db2,
                other,
                "c2",
                "2026-03-15",
                -2137,
                "",
                "",
                "Kap.ertr.st2",
                "Kap.ertr.st2"
            )
            .unwrap(),
            "the second holder's tax is another booking"
        );
    }

    #[test]
    fn old_tax_duplicates_are_merged_unless_edited() {
        let (_dir, v) = vault();
        let acc = mm_acct(
            &v,
            "17.02.2025;Kapitalertragsteuer;;-34,56;Zins-Kosten;wichtig\n\
             17.02.2025;Solidaritätszuschlag;;-1,90;Zins-Kosten;\n",
        );
        let db = v.db().unwrap();
        let ins = |ext: &str, cents: i64, purpose: &str, note: &str| {
            db.execute(
                "INSERT INTO transactions(account_id, external_id, booking_date, amount_cents, purpose, booking_text, note)
                 VALUES (?1, ?2, '2025-02-17', ?3, ?4, ?4, ?5)",
                params![acc, ext, cents, purpose, note],
            )
            .unwrap();
        };
        ins("c1", -3456, "Kap.ertr.st1", "");
        ins("s1", -190, "SoliZuschl.1", "meins");

        merge_synced_tax_twins(&db, acc).unwrap();

        let rows: Vec<(String, String)> = db
            .prepare(
                "SELECT external_id, note FROM transactions
                  WHERE account_id = ?1 AND deleted_ms IS NULL ORDER BY amount_cents",
            )
            .unwrap()
            .query_map([acc], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], ("c1".to_string(), "wichtig".to_string()));
        assert!(rows[1].0.starts_with("mm-") || rows[2].0.starts_with("mm-"));
        assert!(rows.iter().any(|r| r == &("s1".into(), "meins".into())));
    }

    #[test]
    fn xml_import_into_existing_account() {
        let (_dir, v) = vault();
        let first = v
            .import_moneymoney_data(CSV.as_bytes().to_vec(), "a.csv".into(), None, true, true)
            .unwrap();
        let r = v
            .import_moneymoney_data(
                XML.as_bytes().to_vec(),
                "b.xml".into(),
                Some(first.account_id),
                true,
                false,
            )
            .unwrap();
        assert_eq!(
            (r.imported, r.notes_imported, r.categories_created),
            (1, 0, 2)
        );
        assert!(!r.account_created);
    }

    const CAMT053: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Document xmlns="urn:iso:std:iso:20022:tech:xsd:camt.053.001.02">
 <BkToCstmrStmt><Stmt>
  <Acct><Id><IBAN>DE44520900000012345601</IBAN></Id></Acct>
  <Ntry>
   <Amt Ccy="EUR">31.96</Amt><CdtDbtInd>DBIT</CdtDbtInd><Sts>BOOK</Sts>
   <BookgDt><Dt>2026-11-07</Dt></BookgDt><ValDt><Dt>2026-11-07</Dt></ValDt>
   <NtryDtls><TxDtls>
     <RltdPties><Cdtr><Nm>Beispiel Markt GmbH</Nm></Cdtr><CdtrAcct><Id><IBAN>DE12300700100123456700</IBAN></Id></CdtrAcct></RltdPties>
     <RmtInf><Ustrd>Einkauf 42</Ustrd></RmtInf>
   </TxDtls></NtryDtls>
  </Ntry>
  <Ntry>
   <Amt Ccy="EUR">100.00</Amt><CdtDbtInd>CRDT</CdtDbtInd><Sts>BOOK</Sts>
   <BookgDt><Dt>2026-11-08</Dt></BookgDt>
   <NtryDtls><TxDtls>
     <RltdPties><Dbtr><Nm>Erika Muster</Nm></Dbtr></RltdPties>
     <RmtInf><Ustrd>Rueckzahlung</Ustrd></RmtInf>
   </TxDtls></NtryDtls>
  </Ntry>
 </Stmt></BkToCstmrStmt>
</Document>"#;

    /// The assistant preselects the account a file belongs to.
    #[test]
    fn preview_suggests_the_matching_account() {
        let (_dir, v) = vault();
        let set = |id: i64, name: &str, iban: &str| {
            v.db()
                .unwrap()
                .execute(
                    "UPDATE accounts SET name = ?2, iban = ?3 WHERE id = ?1",
                    params![id, name, iban],
                )
                .unwrap();
        };
        // 1. bookings already in an account
        let a = v
            .import_moneymoney_data(CSV.as_bytes().to_vec(), "a.csv".into(), None, true, true)
            .unwrap();
        let p = v
            .preview_moneymoney_import(CSV.as_bytes().to_vec(), "Export.csv".into(), None)
            .unwrap();
        assert_eq!(p.suggested_account_id, Some(a.account_id));

        // 2. camt: the statement IBAN wins, even without matching bookings
        let camt = CAMT053.replace("DE44520900000012345601", "DE89370400440532013000");
        let b = v
            .import_moneymoney_data(CSV.as_bytes().to_vec(), "b.csv".into(), None, true, true)
            .unwrap();
        set(b.account_id, "Tagesgeld", "DE89 3704 0044 0532 0130 00");
        let p = v
            .preview_moneymoney_import(camt.clone().into_bytes(), "x.xml".into(), None)
            .unwrap();
        assert_eq!(p.suggested_account_id, Some(b.account_id));

        // 3. nothing in common: the file name names the account
        set(a.account_id, "Girokonto", "");
        let other = "\"Datum\";\"Betrag\"\n\"01.01.2001\";\"1,00\"\n";
        let p = v
            .preview_moneymoney_import(other.as_bytes().to_vec(), "Girokonto.csv".into(), None)
            .unwrap();
        assert_eq!(p.suggested_account_id, Some(a.account_id));
        let p = v
            .preview_moneymoney_import(other.as_bytes().to_vec(), "Unbekannt.csv".into(), None)
            .unwrap();
        assert_eq!(p.suggested_account_id, None);
    }

    #[test]
    fn export_detection_camt053() {
        let rows = parse_export(CAMT053.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].amount_cents, -3196);
        assert_eq!(rows[0].booking_date, "2026-11-07");
        assert_eq!(rows[0].name, "Beispiel Markt GmbH");
        assert_eq!(rows[0].iban, "DE12300700100123456700");
        assert_eq!(rows[0].purpose, "Einkauf 42");
        assert_eq!(rows[1].amount_cents, 10000);
        assert_eq!(rows[1].name, "Erika Muster");
    }

    #[test]
    fn export_detection_mt940() {
        let mt = ":20:STARTUMS\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n\
:61:2501020102DR23,45NDDTNONREF\r\n:86:105?00FOLGELASTSCHRIFT?20SVWZ+Einkauf Markt?32Markt GmbH\r\n\
:61:2501030103CR2500,00NTRFNONREF\r\n:86:166?00GUTSCHRIFT?20SVWZ+Gehalt?32Muster GmbH\r\n:62F:C250103EUR3476,55\r\n-\r\n";
        let rows = parse_export(mt.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].amount_cents, -2345);
        assert_eq!(rows[0].booking_date, "2025-01-02");
        assert_eq!(rows[0].name, "Markt GmbH");
        assert_eq!(rows[1].amount_cents, 250000);
    }

    #[test]
    fn xml_values_unescape_entities_and_cdata() {
        assert_eq!(
            xml_unescape(" Strom &amp; Gas &#65;&#x47; "),
            "Strom & Gas AG"
        );
        assert_eq!(
            xml_unescape("&lt;b&gt; &quot;x&quot; &apos;y&apos;"),
            "<b> \"x\" 'y'"
        );
        assert_eq!(xml_unescape("<![CDATA[ a &amp; b ]]>"), "a &amp; b");
        // an invalid code point is dropped
        assert_eq!(xml_unescape("a&#xD800;b"), "ab");
        // no double decoding
        assert_eq!(xml_unescape("&amp;#38;lt;"), "&#38;lt;");
        assert_eq!(xml_unescape("&#38;lt;"), "&lt;");
        assert_eq!(xml_unescape("&amp;lt;"), "&lt;");
    }

    #[test]
    fn amounts_with_german_grouping_and_no_cents() {
        assert_eq!(amount("1.234"), Some(123_400));
        assert_eq!(amount("-1.234.567"), Some(-123_456_700));
        assert_eq!(amount("EUR"), None);
    }

    #[test]
    fn statement_account_from_camt_and_mt940() {
        let camt = CAMT053
            .replace("DE44520900000012345601", "DE89370400440532013000")
            .replace("</Id></Acct>", "</Id><Ccy>eur</Ccy></Acct>");
        assert_eq!(
            statement_account(&camt),
            Some(("DE89370400440532013000".into(), "EUR".into()))
        );
        let two = camt.replace("</Stmt>", "</Stmt><Stmt></Stmt>");
        assert_eq!(statement_account(&two), None);
        for (open, close) in [("Rpt", "Rpt"), ("Ntfctn", "Ntfctn")] {
            let other = camt
                .replace("<Stmt>", &format!("<{open}>"))
                .replace("</Stmt>", &format!("</{close}>"));
            assert_eq!(
                statement_account(&other),
                Some(("DE89370400440532013000".into(), "EUR".into())),
                "{open}"
            );
        }

        let mt = |accounts: &[&str]| -> String {
            accounts
                .iter()
                .map(|a| {
                    format!(":20:STARTUMS\r\n:25:{a}\r\n:61:2501020102DR23,45NDDTNONREF\r\n-\r\n")
                })
                .collect()
        };
        let iban = "DE89 3704 0044 0532 0130 00";
        assert_eq!(
            statement_account(&mt(&[iban, iban])),
            Some(("DE89370400440532013000".into(), String::new()))
        );
        assert_eq!(statement_account(&mt(&["52090000/0012345678"])), None);
        assert_eq!(
            statement_account(&mt(&[iban, "DE02120300000000202051"])),
            None
        );
    }

    #[test]
    fn import_refuses_an_ambiguous_category_path() {
        let (_dir, v) = vault();
        for name in ["Überweisung", "überweisung"] {
            v.create_category(name.into(), None, "tag".into(), String::new())
                .unwrap();
        }
        let conn = v.db().unwrap();
        let mut created = 0;
        assert!(
            find_or_create_category(
                &conn,
                &["Überweisung".into(), "Kind".into()],
                &mut HashMap::new(),
                &mut created,
            )
            .is_err()
        );
        drop(conn);
        assert_eq!(created, 0);
        assert_eq!(v.list_categories(None, None).unwrap().len(), 2);
    }

    #[test]
    fn ambiguous_category_path_does_not_block_preview_or_categoryless_import() {
        let (_dir, v) = vault();
        for name in ["Haushalt", "haushalt"] {
            v.create_category(name.into(), None, "tag".into(), String::new())
                .unwrap();
        }
        let preview = v
            .preview_moneymoney_import(CSV.as_bytes().to_vec(), "Export.csv".into(), None)
            .unwrap();
        assert_eq!(preview.total_rows, 2);
        assert_eq!(preview.new_bookings, 2);
        assert!(
            preview
                .detected_categories
                .iter()
                .any(|c| c == "Haushalt › Supermarkt")
        );

        let err = v
            .import_moneymoney_data(
                CSV.as_bytes().to_vec(),
                "Export.csv".into(),
                None,
                true,
                true,
            )
            .unwrap_err();
        assert!(matches!(err, CoreError::InvalidInput { .. }), "{err:?}");

        let imported = v
            .import_moneymoney_data(
                CSV.as_bytes().to_vec(),
                "Export.csv".into(),
                None,
                false,
                true,
            )
            .unwrap();
        assert_eq!(imported.imported, 2);
        assert_eq!(imported.categories_created, 0);
        assert_eq!(v.list_categories(None, None).unwrap().len(), 2);
    }

    /// Categories of the file that differ only in case would land in one
    /// category: with categories the import refuses them before the first
    /// write and lists the first level that differs; without them it goes
    /// through (#2133).
    #[test]
    fn case_variants_in_the_file_stop_the_import_with_categories() {
        let (_dir, v) = vault();
        let row = |date: &str, category: &str, cents: &str| {
            format!(
                "\"{date}\";\"{date}\";\"{category}\";\"Markt\";\"Einkauf\";\"\";\"\";\"{cents}\";\"EUR\";\"\"\n"
            )
        };
        let header = CSV.lines().next().unwrap();
        let csv = format!(
            "{header}\n{}{}{}{}",
            row("01.03.2026", "Haushalt\\Supermarkt", "-10,00"),
            row("02.03.2026", "Haushalt\\Supermarkt", "-11,00"),
            row("03.03.2026", "haushalt\\Supermarkt", "-12,00"),
            row("04.03.2026", "Freizeit\\Sport", "-13,00"),
        );
        let err = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "Export.csv".into(),
                None,
                true,
                true,
            )
            .unwrap_err();
        assert!(matches!(err, CoreError::InvalidInput { .. }), "{err:?}");
        assert!(
            err.to_string().contains("Kategorien: Haushalt, haushalt. "),
            "{err}"
        );
        assert!(v.list_categories(None, None).unwrap().is_empty());
        assert!(v.list_accounts().unwrap().is_empty());

        let imported = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "Export.csv".into(),
                None,
                false,
                true,
            )
            .unwrap();
        assert_eq!(imported.imported, 4);
        assert_eq!(imported.categories_created, 0);
    }

    /// A difference further down names the path up to that level; below a level
    /// that already differs, nothing more is listed (#2133).
    #[test]
    fn case_variants_name_the_first_level_that_differs() {
        let (_dir, v) = vault();
        let row = |date: &str, category: &str| {
            format!(
                "\"{date}\";\"{date}\";\"{category}\";\"Markt\";\"Einkauf\";\"\";\"\";\"-1,00\";\"EUR\";\"\"\n"
            )
        };
        let header = CSV.lines().next().unwrap();
        let csv = format!(
            "{header}\n{}{}{}{}",
            row("01.03.2026", "Haushalt\\Supermarkt"),
            row("02.03.2026", "Haushalt\\supermarkt"),
            row("03.03.2026", "Freizeit\\Sport"),
            row("04.03.2026", "freizeit\\sport"),
        );
        let err = v
            .import_moneymoney_data(
                csv.as_bytes().to_vec(),
                "Export.csv".into(),
                None,
                true,
                true,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "Kategorien: Haushalt › Supermarkt, Haushalt › supermarkt, Freizeit, freizeit. "
            ),
            "{err}"
        );
        assert!(v.list_categories(None, None).unwrap().is_empty());
    }

    #[test]
    fn find_or_create_category_respects_explicit_reset_to_inherit() {
        let dir = crate::test_support::TempDir::new("mm-import-role-reset");
        let v = Vault::open(dir.join("v.db").to_string_lossy().into(), vec![7; 32]).unwrap();
        let mut cache = HashMap::new();
        let mut created = 0;
        let id = {
            let db = v.db().unwrap();
            find_or_create_category(&db, &["Umbuchungen".into()], &mut cache, &mut created).unwrap()
        };
        let role_of = || {
            v.list_categories(None, None)
                .unwrap()
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
                .role
        };
        assert_eq!(role_of(), Some(CategoryRole::Neutral));

        // Explicitly clear to inherit (`role = NULL, role_ms > 0`): a later CSV
        // import of the same category must not restore `Neutral`.
        v.set_category_role(id, None).unwrap();
        assert_eq!(role_of(), None);
        cache.clear();
        {
            let db = v.db().unwrap();
            let again =
                find_or_create_category(&db, &["Umbuchungen".into()], &mut cache, &mut created)
                    .unwrap();
            assert_eq!(again, id);
        }
        assert_eq!(role_of(), None);
    }

    /// #931: an earning category the export creates starts as income (stamp 0), a spending
    /// one and a category that existed before the import keep theirs.
    #[test]
    fn created_earning_categories_start_as_income() {
        let (_dir, v) = vault();
        let old = v
            .create_category("Erstattungen".into(), None, "tag".into(), "".into())
            .unwrap();
        let csv = "Datum;Name;Verwendungszweck;Betrag;Kategorie\n\
                   01.01.2030;Kunde;Rechnung 1;400,00;Nebenjob\n\
                   02.01.2030;Laden;Material;-50,00;Nebenjob\n\
                   03.01.2030;Bäcker;Brötchen;-5,00;Essen\n\
                   04.01.2030;Versand;Rücksendung;20,00;Erstattungen\n";
        v.import_moneymoney_data(csv.as_bytes().to_vec(), "n.csv".into(), None, true, true)
            .unwrap();
        let cats = v.list_categories(None, None).unwrap();
        let find = |name: &str| cats.iter().find(|c| c.name == name).unwrap();
        assert_eq!(find("Nebenjob").role, Some(CategoryRole::Income));
        assert_eq!(find("Essen").role, None);
        assert_eq!(find("Erstattungen").id, old);
        assert_eq!(find("Erstattungen").role, None);
    }
}
