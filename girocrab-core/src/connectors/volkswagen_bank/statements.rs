//! PDF account statements from the online archive of the portal.
//!
//! * `GET MailboxService/archivedocumentinfos` lists the statements of a date
//!   range (at most one year per request). Request and field names come from
//!   the portal's JavaScript; a browser capture of the answer is still missing.
//! * `POST MailboxService/archivedocuments` answers with a ZIP holding one PDF
//!   per requested id (captured). One id is requested at a time, so every PDF
//!   belongs to a known list entry.
use std::collections::HashMap;

use async_trait::async_trait;
use jiff::civil::Date;
use serde_json::Value;

use super::{bad_response, portal_date, text};
use crate::{
    connectors::{CancelFlag, KnownDocuments, MAX_DOC_BYTES},
    documents::RemoteDocument,
    error::{CoreError, CoreResult},
    i18n::{tr, trf},
    secret::SecretJson,
};

/// `source_url` of a stored statement: this prefix and the archive id.
pub(crate) const SOURCE_PREFIX: &str = "volkswagenbank:archive:";

/// How far "Kontoauszüge abrufen" goes back, in one-year requests.
pub(super) const ALL_YEARS: u32 = 10;

/// One-year requests of an automatic sync: the latest year, or back to the day
/// document retrieval was switched off (`catchup_since`), at most [`ALL_YEARS`].
pub(super) fn sync_years(catchup_since: Option<&str>, today: Date) -> u32 {
    let Some(day) = catchup_since.and_then(crate::dates::parse_iso) else {
        return 1;
    };
    let mut years = 1;
    let mut from = today.saturating_sub(jiff::Span::new().years(1));
    while from > day && years < ALL_YEARS {
        // the next request ends the day before (`fetch`)
        from = from
            .saturating_sub(crate::dates::days(1))
            .saturating_sub(jiff::Span::new().years(1));
        years += 1;
    }
    years
}

#[async_trait]
pub(super) trait Archive: Send {
    /// The raw `archivedocumentinfos` answer for the days `from..=to`.
    async fn list(&mut self, from: Date, to: Date) -> CoreResult<Value>;
    /// The raw download of one document (ZIP).
    async fn download(&mut self, id: &str) -> CoreResult<Vec<u8>>;
}

#[derive(Debug, PartialEq)]
struct Entry {
    id: String,
    /// As the archive names the account: possibly only the last ten digits.
    account_number: String,
    account_ref: String,
    date: Date,
}

#[derive(Default)]
pub(super) struct Statements {
    pub documents: Vec<RemoteDocument>,
    /// Something could not be listed or downloaded.
    pub incomplete: bool,
    pub warnings: Vec<String>,
    /// Why nothing new came, where that is no failure.
    pub hints: Vec<String>,
}

/// External ref of the wanted account a document belongs to. As in the
/// portal's own JavaScript, the archive may name an account by the last ten
/// characters of the number in the account list.
fn account_ref<'a>(wanted: &'a HashMap<String, String>, related: &str) -> Option<&'a String> {
    wanted.get(related).or_else(|| {
        let mut hits = wanted.iter().filter(|(number, _)| {
            related.len() == 10 && number.len() > 10 && number.ends_with(related)
        });
        let hit = hits.next()?;
        hits.next().is_none().then_some(hit.1)
    })
}

/// Entries of the accounts in `wanted` (account number → external ref),
/// whether the answer listed anything at all, and how many entries of those
/// accounts were unreadable (no id or date): they are left out, the others stay usable.
fn parse_list(
    v: &Value,
    wanted: &HashMap<String, String>,
) -> CoreResult<(Vec<Entry>, bool, usize)> {
    let list = v
        .get("ArchiveDocumentInfos")
        .and_then(Value::as_array)
        .ok_or_else(bad_response)?;
    let mut out = Vec::new();
    let mut unreadable = 0;
    for item in list {
        let account_number = text(item, "RelatedAccountNumber").trim();
        let Some(account_ref) = account_ref(wanted, account_number) else {
            continue;
        };
        let id = match item.get("Id") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let created = text(item, "CreationDate");
        let date = portal_date(created).or_else(|| created.get(..10)?.parse().ok());
        let Some(date) = date.filter(|_| !id.is_empty()) else {
            unreadable += 1;
            continue;
        };
        out.push(Entry {
            id,
            account_number: account_number.to_string(),
            account_ref: account_ref.clone(),
            date,
        });
    }
    Ok((out, !list.is_empty(), unreadable))
}

/// CRC-32 (ZIP, polynomial 0xEDB88320) of `data`.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    let s = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes(s.try_into().ok()?).into())
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    let s = b.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_le_bytes(s.try_into().ok()?)).ok()
}

/// The single PDF of a downloaded ZIP (stored or deflated, read through the
/// central directory, checksum checked). `None`: not a ZIP, damaged, too
/// large, or not exactly one PDF in it.
fn single_pdf(zip: &[u8]) -> Option<Vec<u8>> {
    // End of central directory: 22 bytes plus a comment of at most 64 KiB.
    let last = zip.len().checked_sub(22)?;
    let end = (last.saturating_sub(0xFFFF)..=last)
        .rev()
        .find(|&i| zip[i..].starts_with(b"PK\x05\x06"))?;
    let mut at = u32_at(zip, end + 16)?;
    let mut found = None;
    for _ in 0..u16_at(zip, end + 10)? {
        if !zip.get(at..)?.starts_with(b"PK\x01\x02") {
            return None;
        }
        let method = u16_at(zip, at + 10)?;
        let checksum = u32_at(zip, at + 16)?;
        let packed = u32_at(zip, at + 20)?;
        let name_len = u16_at(zip, at + 28)?;
        let local = u32_at(zip, at + 42)?;
        let name = zip.get(at + 46..at + 46 + name_len)?;
        at += 46 + name_len + u16_at(zip, at + 30)? + u16_at(zip, at + 32)?;
        if !name.to_ascii_lowercase().ends_with(b".pdf") {
            continue;
        }
        if found.is_some() || !zip.get(local..)?.starts_with(b"PK\x03\x04") {
            return None;
        }
        let start = local + 30 + u16_at(zip, local + 26)? + u16_at(zip, local + 28)?;
        let data = zip.get(start..start.checked_add(packed)?)?;
        let pdf = match method {
            0 => data.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(data, MAX_DOC_BYTES).ok()?,
            _ => return None,
        };
        if usize::try_from(crc32(&pdf)).ok()? != checksum {
            return None;
        }
        found = Some(pdf);
    }
    found.filter(|pdf| pdf.starts_with(b"%PDF"))
}

/// Ids look like `<account number>-<year>-<number>`; the title shows the part
/// behind the account number, otherwise the date.
fn title(e: &Entry) -> String {
    let period =
        e.id.strip_prefix(&e.account_number)
            .map(|rest| rest.trim_start_matches('-'))
            .filter(|rest| !rest.is_empty());
    match period {
        Some(p) => format!("Kontoauszug {p}"),
        None => format!("Kontoauszug {}", e.date),
    }
}

fn document(e: &Entry, bytes: Vec<u8>) -> RemoteDocument {
    let safe: String =
        e.id.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
    RemoteDocument {
        delivered: String::new(),
        account_ref: e.account_ref.clone(),
        booking_external_id: None,
        title: title(e),
        doc_type: "kontoauszug".into(),
        mime_type: "application/pdf".into(),
        file_name: format!("Kontoauszug-{safe}.pdf"),
        bytes,
        source_url: format!("{SOURCE_PREFIX}{}", e.id),
        date: e.date.to_string(),
    }
}

/// Archive id of a remembered key (`"{account number}:{id}"`, see [`fetch`]).
fn archive_id(key: &str) -> &str {
    key.split_once(':').map_or(key, |(_, id)| id)
}

/// `state` without the remembered statements that have no document in the vault (the user
/// deleted it): the list of [`fetch`] must match the archive, or a deleted statement is
/// never fetched again. `None` when nothing had to go. Other keys of the state stay.
pub(crate) fn forget_missing(
    db: &rusqlite::Connection,
    state: &SecretJson,
) -> CoreResult<Option<SecretJson>> {
    state.with_value(|v| {
        let Some(known) = v.get_mut("documents").and_then(Value::as_array_mut) else {
            return Ok(None);
        };
        let before = known.len();
        let mut kept = Vec::with_capacity(before);
        for key in known.drain(..) {
            let stored = match key.as_str() {
                Some(k) => crate::documents::source_known(
                    db,
                    &format!("{SOURCE_PREFIX}{}", archive_id(k)),
                )?,
                None => true,
            };
            if stored {
                kept.push(key);
            }
        }
        let changed = kept.len() != before;
        *known = kept;
        Ok(if changed {
            Some(SecretJson::encode(v)?)
        } else {
            None
        })
    })
}

/// [`forget_missing`] for every Volkswagen Bank login, stored: after a statement was deleted.
pub(crate) fn forget_missing_for_logins(db: &rusqlite::Connection) -> CoreResult<()> {
    let logins: Vec<(i64, SecretJson)> = db
        .prepare("SELECT id, state_json FROM bank_connections WHERE connector = ?1 AND deleted_ms IS NULL")?
        .query_map([crate::models::ConnectorKind::VolkswagenBank.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    for (id, state) in logins {
        if let Some(pruned) = forget_missing(db, &state)? {
            crate::vault::connections::store_state(db, id, &pruned)?;
        }
    }
    Ok(())
}

/// Statements of the accounts in `wanted` that are not in `known`, going back
/// up to `years` years. An older year the bank refuses or a single failed
/// download leaves the rest usable; a lost sign-in or a failing newest year
/// is an error. Once `cancelled` is set no further request goes out (#1730).
pub(super) async fn fetch(
    archive: &mut dyn Archive,
    wanted: &HashMap<String, String>,
    known: &mut KnownDocuments,
    today: Date,
    years: u32,
    cancelled: &CancelFlag,
) -> CoreResult<Statements> {
    let mut out = Statements::default();
    if wanted.is_empty() {
        out.hints.push(
            tr("Volkswagen Bank: Das gewählte Konto fehlt in der Kontoliste der Bank.").into(),
        );
        return Ok(out);
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut to = today;
    let mut listed_any = false;
    let mut unreadable = 0;
    for year in 0..years {
        if cancelled.is_set() {
            return Err(CoreError::SessionClosed);
        }
        let from = to.saturating_sub(jiff::Span::new().years(1));
        let listed = match archive.list(from, to).await {
            Ok(v) => parse_list(&v, wanted),
            Err(e) => Err(e),
        };
        match listed {
            Ok((found, any, skipped)) => {
                listed_any |= any;
                unreadable += skipped;
                entries.extend(found);
                // an empty older year: the archive ends here
                if !any && year > 0 {
                    break;
                }
            }
            Err(e @ CoreError::Authentication { .. }) => return Err(e),
            Err(e) if year == 0 => return Err(e),
            Err(e) => {
                out.incomplete = true;
                out.warnings.push(e.to_string());
                break;
            }
        }
        to = from.saturating_sub(crate::dates::days(1));
    }
    if unreadable > 0 {
        out.incomplete = true;
        out.warnings.push(trf(
            "Volkswagen Bank: {0} Einträge der Kontoauszugsliste waren unlesbar und wurden übersprungen.",
            &[&unreadable],
        ));
    }
    // never end without a word when the archive has documents but none fits
    if listed_any && entries.is_empty() && unreadable == 0 {
        out.warnings.push(
            tr("Volkswagen Bank: Das Archiv enthält Dokumente, aber keines ließ sich dem gewählten Konto zuordnen.")
                .into(),
        );
    }
    if !listed_any {
        out.hints.push(
            tr("Volkswagen Bank: Das Online-Archiv der Bank hat für den angefragten Zeitraum keine Kontoauszüge gemeldet.")
                .into(),
        );
    } else if !entries.is_empty()
        && entries
            .iter()
            .all(|e| known.contains(&format!("{}:{}", e.account_number, e.id)))
    {
        out.hints.push(trf(
            "Volkswagen Bank: Keine neuen Kontoauszüge; bereits früher geladen: {0}.",
            &[&entries.len()],
        ));
    }
    let mut failed = 0;
    let mut first_error = None;
    for e in entries {
        let key = format!("{}:{}", e.account_number, e.id);
        if known.contains(&key) {
            continue;
        }
        if cancelled.is_set() {
            return Err(CoreError::SessionClosed);
        }
        let pdf = match archive.download(&e.id).await {
            Ok(zip) => single_pdf(&zip).ok_or_else(bad_response),
            Err(err @ CoreError::Authentication { .. }) => return Err(err),
            Err(err) => Err(err),
        };
        match pdf {
            Ok(bytes) => {
                out.documents.push(document(&e, bytes));
                known.insert(key);
            }
            Err(err) => {
                failed += 1;
                first_error.get_or_insert(err);
            }
        }
    }
    if let Some(err) = first_error {
        if out.documents.is_empty() {
            return Err(err);
        }
        out.incomplete = true;
        out.warnings.push(trf(
            "Volkswagen Bank: Nicht alle Kontoauszüge konnten geladen werden (fehlgeschlagen: {0}). Bitte später erneut abrufen.",
            &[&failed],
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;

/// Direct unit test of [`forget_missing`]; the delete-driven end-to-end proof lives in
/// `tests.rs` over the pre-fix interface (`Vault::delete_document`).
#[cfg(test)]
mod forget_direct;
