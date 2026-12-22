//! Scheduled transfers (Terminüberweisungen): fetched with HKCSB and read from HICSB (v1).
//! Field layout after the public DK specification (as mirrored in hbci4java): header, KTI,
//! SEPA descriptor, pain.001 (binary), order id, "may delete", "may change". The execution
//! date is the `ReqdExctnDt` of the pain.001. The two flags are optional: empty means the bank
//! does not forbid it (the Berliner Sparkasse leaves them empty on standing orders, too).

use super::standing::{pain_payment, refused_job, tag_start, tag_text};
use super::syntax::{Segment, SegmentBuilder};
use super::{FinTsConnector, SepaAccount, sepa};
use crate::connectors::{ConnectContext, RemoteScheduledTransfer};
use crate::error::{CoreError, CoreResult};
use crate::i18n::tr;

/// One HICSB segment; `None` when the pain.001 holds no single readable payment with a date.
fn parse_hicsb(seg: &Segment, account_ref: &str) -> Option<RemoteScheduledTransfer> {
    let xml = crate::text::decode_xml_bytes(seg.binary(3)?);
    let pay = pain_payment(&xml)?;
    let tx = tag_start(&xml, "CdtTrfTxInf", 0)?;
    // one payment per order: a collective order cannot be shown or changed as one line
    if tag_start(&xml, "CdtTrfTxInf", tx).is_some() {
        return None;
    }
    let end_to_end_id = tag_text(&xml, "EndToEndId", tx)
        .filter(|id| !id.eq_ignore_ascii_case("NOTPROVIDED"))
        .unwrap_or_default();
    let not_forbidden = |e: usize| seg.get(e, 0) != "N";
    Some(RemoteScheduledTransfer {
        account_ref: account_ref.to_string(),
        order_id: seg.get(4, 0).to_string(),
        end_to_end_id,
        recipient_name: pay.name,
        recipient_iban: pay.iban,
        amount_cents: pay.cents,
        purpose: pay.purpose,
        execution_date: execution_date(&xml)?,
        can_delete: not_forbidden(5),
        can_change: not_forbidden(6),
    })
}

/// `ReqdExctnDt` of a pain.001: the date itself (`.03`) or, in `.09`, in a `Dt` below it.
fn execution_date(xml: &str) -> Option<String> {
    let at = tag_start(xml, "ReqdExctnDt", 0)?;
    let text = tag_text(xml, "ReqdExctnDt", 0)
        .filter(|t| !t.is_empty())
        .or_else(|| tag_text(xml, "Dt", at))?;
    let day = text.get(..10)?;
    crate::dates::parse_iso(day)?;
    Some(day.to_string())
}

/// How a HKCSB answer ends the list.
#[derive(Debug, PartialEq)]
enum Paging {
    /// no 3040: the list is complete
    Done,
    /// 3040 with a touchdown point: ask for the next page
    Next(String),
    /// 3040 without a usable touchdown point: more orders exist, but they cannot be asked for
    Cut,
}

/// `code3040`: the parameters of a 3040 in the answer, if there is one; `answered`: it holds any
/// return code. Without one it is no FinTS answer and proves no empty list.
fn paging(code3040: Option<&[String]>, answered: bool) -> Paging {
    match code3040 {
        None if !answered => Paging::Cut,
        None => Paging::Done,
        Some(p) => match p.first().map(|t| t.trim()).filter(|t| !t.is_empty()) {
            Some(t) => Paging::Next(t.to_string()),
            None => Paging::Cut,
        },
    }
}

impl FinTsConnector {
    /// HKCSB: the scheduled transfers of an account (all pages), how many HICSB the client
    /// could not read, and whether the list ended (false: a 3040 without a touchdown point).
    pub(super) async fn scheduled_transfers(
        &mut self,
        ctx: &ConnectContext,
        acc: &SepaAccount,
        label: &str,
    ) -> CoreResult<(Vec<RemoteScheduledTransfer>, usize, bool)> {
        let v = self.version("HKCSB");
        let descriptor = self
            .pain_version("HKCSB")
            .unwrap_or(sepa::PainVersion::V03)
            .descriptor();
        let mut out = Vec::new();
        let mut unreadable = 0;
        let mut touchdown: Option<String> = None;
        for _ in 0..20 {
            let mut seg = SegmentBuilder::new("HKCSB", 3, v)
                .raw(&Self::kti(acc))
                .de(&[descriptor]);
            if let Some(t) = &touchdown {
                // start date, end date and max. entries empty, then the touchdown
                seg = seg.raw("").raw("").raw("").de(&[t]);
            }
            let r = self.request(ctx, "HKCSB", seg.build()).await?;
            for s in r.all("HICSB") {
                match parse_hicsb(s, label) {
                    Some(o) => out.push(o),
                    None => unreadable += 1,
                }
            }
            match paging(r.code("3040").map(|c| c.3.as_slice()), !r.codes.is_empty()) {
                Paging::Done => return Ok((out, unreadable, true)),
                Paging::Next(t) => touchdown = Some(t),
                Paging::Cut => return Ok((out, unreadable, false)),
            }
        }
        Err(CoreError::Bank {
            code: "HKCSB".into(),
            message: tr(
                "Die Bank lieferte die Terminüberweisungen nicht vollständig (zu viele Seiten).",
            )
            .into(),
        })
    }
}

/// The bank refused HKCSB for this dialog and nothing else went wrong (see
/// `standing::refused_for_this_dialog`).
pub(super) fn refused_for_this_dialog(e: &CoreError) -> bool {
    refused_job(e, "HKCSB")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::fints::syntax::parse_response;

    const PAIN: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Document xmlns="urn:iso:std:iso:20022:tech:xsd:pain.001.001.03"><CstmrCdtTrfInitn><GrpHdr><MsgId>X</MsgId></GrpHdr><PmtInf><ReqdExctnDt>2027-01-15</ReqdExctnDt><Dbtr><Nm>Ich</Nm></Dbtr><DbtrAcct><Id><IBAN>DE02120300000000202051</IBAN></Id></DbtrAcct><CdtTrfTxInf><PmtId><EndToEndId>GC123</EndToEndId></PmtId><Amt><InstdAmt Ccy="EUR">850.00</InstdAmt></Amt><Cdtr><Nm>Hausverwaltung &amp; Co</Nm></Cdtr><CdtrAcct><Id><IBAN>DE89370400440532013000</IBAN></Id></CdtrAcct><RmtInf><Ustrd>Miete Januar</Ustrd></RmtInf></CdtTrfTxInf></PmtInf></CstmrCdtTrfInitn></Document>"#;

    fn hicsb(pain: &str, tail: &str) -> Segment {
        let mut raw = format!(
            "HICSB:5:1:3+DE02120300000000202051:BYLADEM1001:::280:12030000+urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.03+@{}@",
            pain.len()
        )
        .into_bytes();
        raw.extend_from_slice(pain.as_bytes());
        raw.extend_from_slice(format!("+{tail}'").as_bytes());
        parse_response(&raw).unwrap().remove(0)
    }

    #[test]
    fn reads_a_scheduled_transfer() {
        let o = parse_hicsb(&hicsb(PAIN, "AB12CD+J+J"), "acc").unwrap();
        assert_eq!(o.order_id, "AB12CD");
        assert_eq!(o.end_to_end_id, "GC123");
        assert_eq!(o.execution_date, "2027-01-15");
        assert_eq!(
            (o.recipient_name.as_str(), o.recipient_iban.as_str()),
            ("Hausverwaltung & Co", "DE89370400440532013000")
        );
        assert_eq!(
            (o.amount_cents, o.purpose.as_str()),
            (85_000, "Miete Januar")
        );
        assert!(o.can_delete && o.can_change);
    }

    #[test]
    fn empty_flags_do_not_forbid_and_n_does_in_the_documented_order() {
        // order id, then "may delete", then "may change"
        let o = parse_hicsb(&hicsb(PAIN, "AB12CD++"), "acc").unwrap();
        assert!(o.can_delete && o.can_change);
        let o = parse_hicsb(&hicsb(PAIN, "AB12CD+N+J"), "acc").unwrap();
        assert!(!o.can_delete && o.can_change);
        let o = parse_hicsb(&hicsb(PAIN, "AB12CD+J+N"), "acc").unwrap();
        assert!(o.can_delete && !o.can_change);
    }

    #[test]
    fn execution_date_is_read_from_pain_001_09_too() {
        let xml = PAIN.replace(
            "<ReqdExctnDt>2027-01-15</ReqdExctnDt>",
            "<ReqdExctnDt><Dt>2027-02-01</Dt></ReqdExctnDt>",
        );
        let o = parse_hicsb(&hicsb(&xml, "AB12CD++"), "acc").unwrap();
        assert_eq!(o.execution_date, "2027-02-01");
    }

    #[test]
    fn notprovided_end_to_end_id_is_none_and_a_missing_date_is_unreadable() {
        let xml = PAIN.replace("GC123", "NOTPROVIDED");
        assert_eq!(
            parse_hicsb(&hicsb(&xml, "AB12CD++"), "acc")
                .unwrap()
                .end_to_end_id,
            ""
        );
        let no_date = PAIN.replace("<ReqdExctnDt>2027-01-15</ReqdExctnDt>", "");
        assert!(parse_hicsb(&hicsb(&no_date, "AB12CD++"), "acc").is_none());
    }

    #[test]
    fn a_collective_order_is_unreadable() {
        let tx_start = PAIN.find("<CdtTrfTxInf>").unwrap();
        let tx_end = PAIN.find("</CdtTrfTxInf>").unwrap() + "</CdtTrfTxInf>".len();
        let second = &PAIN[tx_start..tx_end];
        let xml = PAIN.replace(second, &format!("{second}{second}"));
        assert!(parse_hicsb(&hicsb(&xml, "AB12CD++"), "acc").is_none());
    }

    #[test]
    fn a_3040_without_a_touchdown_point_cuts_the_list() {
        assert_eq!(paging(None, true), Paging::Done);
        // an empty body has no return code either
        assert_eq!(paging(None, false), Paging::Cut);
        assert_eq!(
            paging(Some(&["T42".to_string()]), true),
            Paging::Next("T42".into())
        );
        assert_eq!(paging(Some(&[]), true), Paging::Cut);
        assert_eq!(paging(Some(&[" ".to_string()]), true), Paging::Cut);
    }

    #[test]
    fn a_hkcsb_refusal_alone_is_recognised() {
        let e = CoreError::Bank {
            code: "9050".into(),
            message: "9050 [Nachricht] Teilweise liegen Fehler vor. / 9040 [HKCSB #3] Fehlende Berechtigung".into(),
        };
        assert!(refused_for_this_dialog(&e));
        let other = CoreError::Bank {
            code: "9040".into(),
            message: "9040 [HKCDB #3] Fehlende Berechtigung".into(),
        };
        assert!(!refused_for_this_dialog(&other));
    }
}
