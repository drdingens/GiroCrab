use super::accounts::*;
use super::bpd::*;
use super::debit::*;
use super::statements::*;
use super::transfer::*;
use super::*;
use crate::secret::SecretString;

#[tokio::test]
async fn rah10_without_keyfile_never_falls_back_to_pin_tan() {
    let mut connector = FinTsConnector::for_key("fints:12345678:rah10");
    let mut ctx = test_ctx();
    // Even a valid-looking PIN/TAN URL must not enable a downgrade.
    ctx.settings.insert(
        "fints.url.12345678".into(),
        SecretString::new("https://example.invalid/fints".into()),
    );
    assert!(matches!(
        connector.begin(&ctx).await,
        Err(CoreError::MissingSetting { .. })
    ));
    assert!(connector.client.is_none());
    assert!(connector.rah_stream.is_none());
    assert_eq!(
        crate::models::ConnectorKind::fints_blz("fints:12345678:rah10"),
        Some("12345678")
    );
    assert_eq!(
        crate::models::ConnectorKind::fints_blz("fints:12345678:unknown"),
        None
    );
}

/// A login at a bank that shut down FinTS says so instead of asking for a server
/// address nobody can enter or calling the dead one it stored (#2020); an address
/// set by hand is still used.
#[tokio::test]
async fn bank_without_fints_says_so_unless_an_address_is_set() {
    let with_url = |url: &str| {
        let mut ctx = test_ctx();
        ctx.settings
            .insert("fints.url.60420000".into(), SecretString::new(url.into()));
        ctx
    };
    for ctx in [test_ctx(), with_url("https://fints.wuestenrot.de")] {
        let mut connector = FinTsConnector::for_key("fints:60420000");
        match connector.begin(&ctx).await {
            Err(CoreError::InvalidInput { message }) => assert_eq!(
                message,
                crate::i18n::tr(
                    "Diese Bank bietet kein FinTS mehr an. Über diesen Zugang lassen sich keine Konten abrufen."
                )
            ),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(connector.client.is_none());
    }

    let ctx = with_url("https://example.invalid/fints");
    let mut connector = FinTsConnector::for_key("fints:60420000");
    assert!(matches!(
        connector.begin(&ctx).await,
        Err(CoreError::MissingSetting { key }) if key == "fints.product_id"
    ));

    // any other bank without an address still asks for it
    let mut connector = FinTsConnector::for_key("fints:12345678");
    assert!(matches!(
        connector.begin(&test_ctx()).await,
        Err(CoreError::MissingSetting { key }) if key == "fints.url.12345678"
    ));
}

fn test_ctx() -> ConnectContext {
    ConnectContext {
        connection_id: 1,
        login_name: "user:1".into(),
        secret: SecretString::new("12345".into()),
        state: serde_json::json!({}).into(),
        since: "2025-01-01".into(),
        ..Default::default()
    }
}

/// Mock FinTS endpoint: answers the n-th request with `replies[n]` (last one repeats)
/// and records which segment ids each request contained.
fn mock_bank(
    replies: Vec<&'static str>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
    mock_bank_with(replies, |x| x.id().to_string())
}

/// `mock_bank` that records each segment as `label` names it (e.g. with its version).
fn mock_bank_with(
    replies: Vec<&'static str>,
    label: fn(&syntax::Segment) -> String,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/fints",
        listener.local_addr().unwrap().port()
    );
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut s) = stream else { break };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let body = loop {
                let k = s.read(&mut chunk).unwrap_or(0);
                buf.extend_from_slice(&chunk[..k]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(i) = text.find("\r\n\r\n") {
                    let len = text[..i]
                        .to_ascii_lowercase()
                        .split("content-length:")
                        .nth(1)
                        .and_then(|v| v.lines().next()?.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= i + 4 + len || k == 0 {
                        break text[i + 4..].to_string();
                    }
                } else if k == 0 {
                    break String::new();
                }
            };
            let raw = base64::engine::general_purpose::STANDARD
                .decode(body.trim())
                .unwrap_or_default();
            let ids = syntax::parse_response(&raw)
                .map(|v| v.iter().map(label).collect())
                .unwrap_or_default();
            seen2.lock().unwrap().push(ids);
            let reply = replies[n.min(replies.len() - 1)];
            let b64 = base64::engine::general_purpose::STANDARD.encode(reply);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b64}",
                b64.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });
    (url, seen)
}

const REJECT_9010: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9800::Der Dialog wurde abgebrochen.'HIRMS:3:2:3+9010::Ungültiger Signaturaufbau: Fehler im Segmentaufbau.'";
/// Sparkasse's answer to the login's HKTAN (#1641): the segment is named in the parameters.
const REJECT_9110: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Die Nachricht enthält Fehler.+9800::Dialog abgebrochen+9110::Falsche Segmentzusammenstellung:HKTAN:segvers=7:option=913'";
const ACCEPT: &str =
    "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'";
/// Booked balance 1234,56 EUR (HKSAL).
const BALANCE: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISAL:3:7:3+X+Girokonto+EUR+C:1234,56:EUR:20250102'";
const STALE_SYSTEM_ID: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9800::abgebrochen.'HIRMS:3:2:3+9931::Anmeldename falsch.'HIRMS:4:2:3+9010::Fehler.'";

fn two_step_connector(url: &str, state: serde_json::Value) -> FinTsConnector {
    let mut c = FinTsConnector::new("50010517");
    c.url = url.into();
    c.product_id = "TESTPRODUCT".into();
    c.product_version = "0.1".into();
    c.st = serde_json::from_value(state).unwrap();
    c
}

fn has_hktan(ids: &[String]) -> bool {
    ids.iter().any(|i| i == "HKTAN")
}

/// comdirect's answer when the bank code does not belong to the login.
const WRONG_BLZ: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Die Nachricht enthaelt Fehler.+9800::Dialog abgebrochen'HIRMS:3:2:3+9210::Bankleitzahl passt nicht zum Benutzer.+9340::Ungueltige Auftragsnachricht: Ungueltige Signatur.'";

fn comdirect_connector(key_blz: &str, url: &str, state: serde_json::Value) -> FinTsConnector {
    let mut c = two_step_connector(url, state);
    c.blz = key_blz.into();
    c
}

/// Synchronised one-step state: the dialog init is the first request.
fn synced() -> serde_json::Value {
    serde_json::json!({"system_id": "123", "sec_func": "999", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}})
}

#[test]
fn wrong_bank_code_is_told_apart_from_other_9210() {
    let r = |raw: &str| reply(raw.as_bytes());
    assert!(super::dialog::blz_mismatch(&r(WRONG_BLZ)));
    for other in [
        "HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9210::Auftrag abgelehnt.'",
        "HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9340::Bankleitzahl ungueltig.'",
    ] {
        assert!(!super::dialog::blz_mismatch(&r(other)), "{other}");
    }
}

#[tokio::test]
async fn comdirect_login_tries_its_other_bank_codes_and_keeps_the_one_that_works() {
    // IBAN code 20041177, the login is known under 20041111 (the first one tried)
    let (url, seen) = mock_bank(vec![WRONG_BLZ, ACCEPT]);
    let mut c = comdirect_connector("20041177", &url, synced());
    assert!(matches!(c.login(&test_ctx()).await.unwrap(), Phase::Ready));
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(c.blz, "20041111");
    let persisted = serde_json::to_value(&c.st).unwrap();
    assert_eq!(persisted["login_blz"], "20041111");

    // the next sync logs in under the found code straight away
    let (url2, seen2) = mock_bank(vec![ACCEPT]);
    let mut c2 = FinTsConnector::for_key("fints:20041177");
    let mut ctx = test_ctx();
    for (k, v) in [
        ("fints.url.20041177", url2.as_str()),
        ("fints.product_id", "TESTPRODUCT"),
    ] {
        ctx.settings.insert(k.into(), SecretString::new(v.into()));
    }
    ctx.state = persisted.into();
    assert!(matches!(c2.begin(&ctx).await.unwrap(), Phase::Ready));
    assert_eq!(c2.blz, "20041111");
    assert_eq!(seen2.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn comdirect_login_gives_up_with_the_first_error_when_no_code_fits() {
    let (url, seen) = mock_bank(vec![WRONG_BLZ]);
    let mut c = comdirect_connector("20041177", &url, synced());
    let err = c.login(&test_ctx()).await.unwrap_err();
    assert!(
        err.to_string().contains("Bankleitzahl passt nicht"),
        "{err}"
    );
    // every comdirect code once, then back to the connector's
    assert_eq!(
        seen.lock().unwrap().len(),
        crate::connectors::fints_directory::COMDIRECT_BLZ.len()
    );
    assert_eq!(c.blz, "20041177");
    assert!(c.st.login_blz.is_empty());
}

#[tokio::test]
async fn comdirect_login_with_a_locked_access_tries_no_other_bank_code() {
    // the lock (3938) holds under every bank code: no other one is tried, and the lock is
    // what the user is told, for a new login (sync dialog) as for a saved one (dialog init)
    let locked: &'static str = format!("{WRONG_BLZ}HIRMS:4:2:3{LOCKED_3938}'").leak();
    let new_login = serde_json::json!({"system_id": "", "sec_func": "", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    for state in [new_login, synced()] {
        let (url, seen) = mock_bank(vec![locked, ACCEPT, ACCEPT]);
        let mut c = comdirect_connector("20041177", &url, state);
        assert_access_locked(c.login(&test_ctx()).await);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(c.blz, "20041177");
    }
}

#[tokio::test]
async fn other_banks_and_other_errors_are_not_retried() {
    // not comdirect: the bank code is the bank's, nothing to try
    let (url, seen) = mock_bank(vec![WRONG_BLZ, ACCEPT]);
    let mut c = comdirect_connector("50010517", &url, synced());
    assert!(c.login(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    // comdirect, but a wrong PIN: trying other codes would only repeat it
    let (url, seen) = mock_bank(vec![STALE_SYSTEM_ID, ACCEPT]);
    let mut c = comdirect_connector("20041177", &url, synced());
    assert!(c.login(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(c.blz, "20041177");
}

#[tokio::test]
async fn dialog_init_9010_falls_back_to_single_step_and_persists() {
    let (url, seen) = mock_bank(vec![REJECT_9010, ACCEPT]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    let phase = c.open_dialog(&test_ctx()).await.unwrap();
    assert!(matches!(phase, Phase::Ready));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(has_hktan(&seen[0]), "first try is two-step: {:?}", seen[0]);
        assert!(!has_hktan(&seen[1]), "retry is one-step: {:?}", seen[1]);
    }
    assert!(c.st.single_step);
    let persisted = serde_json::to_value(&c.st).unwrap();
    assert_eq!(persisted["single_step"], true);

    // Next sync starts directly one-step.
    let (url2, seen2) = mock_bank(vec![ACCEPT]);
    let mut c2 = two_step_connector(&url2, persisted);
    assert_eq!(c2.sec(), "999");
    c2.open_dialog(&test_ctx()).await.unwrap();
    let seen2 = seen2.lock().unwrap();
    assert_eq!(seen2.len(), 1);
    assert!(!has_hktan(&seen2[0]), "{:?}", seen2[0]);
}

#[tokio::test]
async fn pending_receipts_are_sent_once_and_rejected_ones_dropped() {
    let state = serde_json::json!({"system_id": "123", "sec_func": "999", "tan_method_name": "", "tan_medium": "", "versions": {"HKQTG": [1]}, "tan_required": {}, "pending_receipts": ["0102", "0304"]});
    const REJECT: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9210::Quittung unbekannt.'";
    let (url, seen) = mock_bank(vec![ACCEPT, REJECT]);
    let mut c = two_step_connector(&url, state);
    c.send_pending_receipts(&test_ctx()).await;
    assert!(
        c.st.pending_receipts.is_empty(),
        "{:?}",
        c.st.pending_receipts
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter().all(|ids| ids.iter().any(|i| i == "HKQTG")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn receipts_wait_when_the_bank_offers_no_hkqtg() {
    let state = serde_json::json!({"system_id": "123", "sec_func": "999", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}, "pending_receipts": ["0102"]});
    let (url, seen) = mock_bank(vec![ACCEPT]);
    let mut c = two_step_connector(&url, state);
    c.send_pending_receipts(&test_ctx()).await;
    assert_eq!(c.st.pending_receipts, vec!["0102".to_string()]);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dialog_init_9010_with_stale_system_id_does_not_fall_back() {
    let (url, seen) = mock_bank(vec![STALE_SYSTEM_ID]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(!c.st.single_step);
    assert!(c.st.system_id.is_empty());
}

/// The bank's answer to a refused login; `extra` adds codes of the same reply. It
/// carries a dialog ID: nothing may end that dialog with an HKEND (it carries the PIN).
fn login_refused_reply(extra: &str) -> String {
    format!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9800::Dialoginitialisierung abgebrochen.'HIRMS:3:2:2+9040::Anmeldung fehlgeschlagen.{extra}'"
    )
}

fn assert_login_refused(result: CoreResult<impl std::fmt::Debug>) {
    let Err(CoreError::Bank { code, message }) = result else {
        panic!("expected a bank error, got {result:?}");
    };
    assert_eq!(code, "9040");
    assert!(
        message.contains("PIN") && message.contains("sperrt"),
        "{message}"
    );
    assert!(message.contains("Anmeldung fehlgeschlagen"), "{message}");
}

#[tokio::test]
async fn dialog_init_9040_explains_the_refused_login_and_is_not_retried() {
    // alone, with a "malformed" 9010 (one-step retry) and with 9110 (other TAN
    // functions): a refused login must not be sent again, every attempt counts
    // towards the lock
    for extra in [
        "",
        "+9010::Fehler.",
        "+9110::Falsche Segmentzusammenstellung (HKTAN)",
    ] {
        let reply: &'static str = login_refused_reply(extra).leak();
        let (url, seen) = mock_bank(vec![reply, ACCEPT]);
        let state =
            state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
        let mut c = two_step_connector(&url, state);
        assert_login_refused(c.open_dialog(&test_ctx()).await);
        // the sync session calls `finish` after every failed login
        c.finish(&test_ctx()).await;
        assert_eq!(seen.lock().unwrap().len(), 1, "{extra}");
    }
}

#[tokio::test]
async fn dialog_init_9040_in_a_fallback_answer_ends_the_login() {
    // the bank refuses the login only in the answer to a fallback: no further
    // request (no HKEND either, it carries the PIN)
    const REFUSED_IN_DIALOG: &str =
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMS:3:2:2+9040::Anmeldung fehlgeschlagen.'";
    let refused: &'static str = login_refused_reply("").leak();
    let medium_refused = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9210::TAN-Medium unbekannt.'";
    let functions = [("913", "chipTAN QR"), ("911", "chipTAN optisch")];
    for (first, then, medium) in [
        (REJECT_9010, refused, ""),              // one-step retry
        (REJECT_9110, REFUSED_IN_DIALOG, ""),    // another TAN function
        (medium_refused, refused, "Mein Gerät"), // TAN medium as "SO:<name>"
    ] {
        let (url, seen) = mock_bank(vec![first, then, ACCEPT, ACCEPT]);
        let mut state = state_with_functions("913", &functions);
        state["tan_medium"] = medium.into();
        let mut c = two_step_connector(&url, state);
        assert_login_refused(c.open_dialog(&test_ctx()).await);
        c.finish(&test_ctx()).await;
        assert_eq!(seen.lock().unwrap().len(), 2, "{first}");
        assert!(!has_so_prefix(&c.st.tan_medium), "{}", c.st.tan_medium);
    }
}

#[tokio::test]
async fn sync_dialog_9040_explains_the_refused_login() {
    // a new login has no system ID yet: the sync dialog is the bank's first contact
    let reply: &'static str = login_refused_reply("").leak();
    let (url, seen) = mock_bank(vec![reply, ACCEPT]);
    let state = serde_json::json!({"system_id": "", "sec_func": "", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    assert_login_refused(c.sync_dialog(&test_ctx()).await);
    c.finish(&test_ctx()).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// BW-Bank's warning on a locked access (#2084): no error code, the dialog stays open.
const LOCKED_3938: &str = "+3938::Ihr Zugang ist vorläufig gesperrt - Bitte PIN-Sperre aufheben.";

fn assert_access_locked(result: CoreResult<impl std::fmt::Debug>) {
    let Err(CoreError::Bank { code, message }) = result else {
        panic!("expected a bank error, got {result:?}");
    };
    assert_eq!(code, "3938");
    assert!(
        message.contains("PIN-Sperre im Online-Banking"),
        "{message}"
    );
    assert!(
        message.contains("Ihr Zugang ist vorläufig gesperrt"),
        "{message}"
    );
}

#[tokio::test]
async fn sync_dialog_3938_reports_the_locked_access_and_sends_nothing_more() {
    // BW-Bank's answer to a new login (#2084): HKSYN done, chipTAN allowed, access locked.
    // Neither HKTAB nor HKEND may follow (both carry the PIN), nor the two-step init.
    let reply: &'static str = format!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:5+0020::Auftrag ausgeführt.'HIRMS:4:2:4+3920::Zugelassene Zwei-Schritt-Verfahren für den Benutzer.:913:912:911:910{LOCKED_3938}'HISYN:5:4:5+NEWSYS'HITABS:6:4:4+1+1+0+N'"
    )
    .leak();
    let (url, seen) = mock_bank(vec![reply, ACCEPT, ACCEPT]);
    let state = serde_json::json!({"system_id": "", "sec_func": "", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    assert_access_locked(c.login(&test_ctx()).await);
    c.finish(&test_ctx()).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dialog_init_3938_reports_the_locked_access_and_is_not_retried() {
    // a saved login skips the sync: the init answer carries the warning, alone or with a 9110
    // for the HKTAN, or only the answer to the first HKTAN fallback does
    let warned: &'static str = format!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:4+0020::Auftrag ausgeführt.{LOCKED_3938}'"
    )
    .leak();
    let refused_and_locked: &'static str = format!("{REJECT_9110}HIRMS:3:2:4{LOCKED_3938}'").leak();
    for (replies, sent) in [
        (vec![warned, ACCEPT, ACCEPT], 1),
        (vec![refused_and_locked, ACCEPT, ACCEPT], 1),
        (vec![REJECT_9110, warned, ACCEPT, ACCEPT], 2),
    ] {
        let (url, seen) = mock_bank(replies);
        let state =
            state_with_functions("913", &[("913", "chipTAN-QR"), ("911", "chipTAN optisch")]);
        let mut c = two_step_connector(&url, state);
        assert_access_locked(c.open_dialog(&test_ctx()).await);
        c.finish(&test_ctx()).await;
        assert_eq!(seen.lock().unwrap().len(), sent, "{sent}");
        // the function the bank answered with the lock is not taken over
        assert_eq!(c.st.sec_func, "913");
        assert!(!c.st.init_without_hktan);
    }
}

/// Answer to HKSYN: a dialog, a new system ID and HKTAB in the BPD (offered, but not sent).
const SYNCED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISYN:3:4:5+NEWSYS'HITABS:4:4:4+1+1+0+N'";

/// Records the system ID in HNVSK and HNSHK ("1::<id>"), other segments by name.
fn system_id_label(s: &syntax::Segment) -> String {
    match s.id() {
        "HNVSK" => format!("HNVSK {}", s.get(4, 2)),
        "HNSHK" => format!("HNSHK {}", s.get(6, 2)),
        id => id.to_string(),
    }
}

#[tokio::test]
async fn sync_dialog_ends_with_the_new_system_id_and_sends_no_hktab() {
    // a new login, and a login re-synchronised because its TAN function is not known (#2048);
    // the Deutsche Bank refuses HKTAB and HKEND under the ID the dialog was opened with (#3412)
    for (opened_with, sent) in [("", "0"), ("OLDSYS", "OLDSYS")] {
        let (url, seen) = mock_bank_with(vec![SYNCED, ACCEPT, ACCEPT], system_id_label);
        let state = serde_json::json!({"system_id": opened_with, "sec_func": "", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
        let mut c = two_step_connector(&url, state);
        c.sync_dialog(&test_ctx()).await.unwrap();
        let seen = seen.lock().unwrap();
        let orders: Vec<_> = seen
            .iter()
            .map(|ids| ids.iter().find(|i| i.starts_with("HK")).cloned())
            .collect();
        assert_eq!(
            orders,
            [Some("HKIDN"), Some("HKEND")].map(|o| o.map(String::from))
        );
        for (ids, id) in seen.iter().zip([sent, "NEWSYS"]) {
            let headers = [format!("HNVSK {id}"), format!("HNSHK {id}")];
            assert!(
                headers.iter().all(|h| ids.contains(h)),
                "{opened_with}: {ids:?}"
            );
        }
        assert_eq!(c.st.system_id, "NEWSYS");
        let next_init = String::from_utf8_lossy(&c.hkidn(&test_ctx(), 3)).to_string();
        assert!(next_init.contains("NEWSYS"), "{next_init}");
    }
}

#[test]
fn step_trace_names_the_dialog_id_state_but_never_the_id() {
    assert_eq!(dialog::dialog_trace("0", "DIALOG1"), "new");
    assert_eq!(dialog::dialog_trace("DIALOG1", "DIALOG1"), "same");
    assert_eq!(dialog::dialog_trace("DIALOG1", "DIALOG2"), "new");
    assert_eq!(dialog::dialog_trace("DIALOG1", "0"), "none");
    assert_eq!(dialog::dialog_trace("0", ""), "none");
}

#[tokio::test]
async fn failed_single_step_retry_is_not_remembered() {
    let (url, seen) = mock_bank(vec![REJECT_9010]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(!c.st.single_step);
}

fn state_with_functions(sec_func: &str, functions: &[(&str, &str)]) -> serde_json::Value {
    serde_json::json!({"system_id": "123", "sec_func": sec_func, "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}, "tan_functions": functions})
}

#[tokio::test]
async fn dialog_init_9110_falls_back_to_another_tan_function_and_persists() {
    let (url, seen) = mock_bank(vec![REJECT_9110, ACCEPT]);
    let state = state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
    let mut c = two_step_connector(&url, state);
    let phase = c.open_dialog(&test_ctx()).await.unwrap();
    assert!(matches!(phase, Phase::Ready));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(has_hktan(&seen[0]) && has_hktan(&seen[1]), "{seen:?}");
    }
    assert_eq!(c.st.sec_func, "911");
    assert_eq!(c.st.tan_method_name, "chipTAN optisch");
    assert!(!c.st.init_without_hktan);

    // The next login starts with the function that worked.
    let persisted = serde_json::to_value(&c.st).unwrap();
    let (url2, seen2) = mock_bank(vec![ACCEPT]);
    let mut c2 = two_step_connector(&url2, persisted);
    assert_eq!(c2.sec(), "911");
    c2.open_dialog(&test_ctx()).await.unwrap();
    assert_eq!(seen2.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dialog_init_9110_falls_back_to_init_without_hktan_and_persists() {
    let (url, seen) = mock_bank(vec![REJECT_9110, ACCEPT]);
    let state = state_with_functions("913", &[("913", "chipTAN QR")]);
    let mut c = two_step_connector(&url, state);
    let phase = c.open_dialog(&test_ctx()).await.unwrap();
    assert!(matches!(phase, Phase::Ready));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            has_hktan(&seen[0]),
            "first try carries HKTAN: {:?}",
            seen[0]
        );
        assert!(!has_hktan(&seen[1]), "retry has none: {:?}", seen[1]);
    }
    // Still two-step: the orders keep their HKTAN.
    assert_eq!(c.sec(), "913");
    assert!(c.st.init_without_hktan && !c.st.single_step);

    let persisted = serde_json::to_value(&c.st).unwrap();
    let (url2, seen2) = mock_bank(vec![ACCEPT]);
    let mut c2 = two_step_connector(&url2, persisted);
    c2.open_dialog(&test_ctx()).await.unwrap();
    let seen2 = seen2.lock().unwrap();
    assert_eq!(seen2.len(), 1);
    assert!(!has_hktan(&seen2[0]), "{:?}", seen2[0]);
}

#[tokio::test]
async fn dialog_init_9110_reply_with_a_function_list_supplies_the_alternatives() {
    const WITH_LIST: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Die Nachricht enthält Fehler.+9800::Dialog abgebrochen+9110::Falsche Segmentzusammenstellung (HKTAN, segvers=7, option=913)'HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:913:911'";
    let (url, seen) = mock_bank(vec![WITH_LIST, ACCEPT]);
    // an older saved state: no function list yet
    let mut c = two_step_connector(&url, state_with_functions("913", &[]));
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(has_hktan(&seen[1]), "the other function, with HKTAN");
    }
    assert_eq!(c.sec(), "911");
    assert!(!c.st.init_without_hktan);
}

#[tokio::test]
async fn dialog_init_9110_without_hktan_after_failed_alternative_keeps_the_refused_function() {
    let (url, seen) = mock_bank(vec![REJECT_9110, REJECT_9110, ACCEPT]);
    let mut state =
        state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
    state["tan_method_name"] = "chipTAN QR".into();
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    assert_eq!(seen.lock().unwrap().len(), 3);
    assert_eq!(c.sec(), "913");
    assert_eq!(c.st.tan_method_name, "chipTAN QR");
    assert!(c.st.init_without_hktan);
}

#[tokio::test]
async fn dialog_init_9110_failure_restores_a_saved_init_without_hktan() {
    let (url, _) = mock_bank(vec![REJECT_9110]);
    let mut state = state_with_functions("913", &[("913", "a"), ("911", "b")]);
    state["init_without_hktan"] = true.into();
    let mut c = two_step_connector(&url, state);
    // the saved flag omits HKTAN, so the bank's 9110 names something else: force the retry
    // by calling it directly
    assert!(
        !c.retry_init_without_refused_hktan(&test_ctx())
            .await
            .unwrap()
            .1
    );
    assert_eq!(c.st.sec_func, "913");
    assert!(c.st.init_without_hktan);
}

#[tokio::test]
async fn dialog_init_9110_then_stale_system_id_clears_it_and_reports_that_error() {
    let (url, seen) = mock_bank(vec![REJECT_9110, STALE_SYSTEM_ID]);
    let state = state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
    let mut c = two_step_connector(&url, state);
    let err = c.open_dialog(&test_ctx()).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Bank { message, .. } if message.contains("9931")),
        "the terminal bank error is reported: {err:?}"
    );
    assert!(c.st.system_id.is_empty(), "next login synchronises again");
    // the stale answer to the first alternative ends the retry
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(c.st.sec_func, "913");
}

#[tokio::test]
async fn dialog_init_9110_with_no_working_variant_keeps_the_state() {
    let (url, seen) = mock_bank(vec![REJECT_9110]);
    let state = state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
    let mut c = two_step_connector(&url, state);
    let err = c.open_dialog(&test_ctx()).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Bank { message, .. } if message.contains("9110")),
        "the bank's own answer is reported: {err:?}"
    );
    // original, the other function, the init without HKTAN
    assert_eq!(seen.lock().unwrap().len(), 3);
    assert_eq!(c.st.sec_func, "913");
    assert!(c.st.tan_method_name.is_empty());
    assert!(!c.st.init_without_hktan);
}

#[tokio::test]
async fn dialog_init_9110_stops_at_a_9931_reply() {
    let (url, seen) = mock_bank(vec![REJECT_9110, STALE_SYSTEM_ID]);
    let state = state_with_functions("913", &[("913", "chipTAN QR"), ("911", "chipTAN optisch")]);
    let mut c = two_step_connector(&url, state);
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    // the original and the other function; the init without HKTAN is not tried
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(c.st.sec_func, "913");
    assert!(c.st.tan_method_name.is_empty());
    assert!(!c.st.init_without_hktan);
}

#[tokio::test]
async fn dialog_init_9110_with_a_locked_access_or_stale_system_id_is_not_retried() {
    const LOCKED: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Die Nachricht enthält Fehler.+9800::Dialog abgebrochen+9110::Falsche Segmentzusammenstellung:HKTAN:segvers=7:option=913'HIRMS:3:2:3+9930::Zugang gesperrt.'";
    const STALE: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Die Nachricht enthält Fehler.+9800::Dialog abgebrochen+9110::Falsche Segmentzusammenstellung:HKTAN:segvers=7:option=913'HIRMS:3:2:3+9931::Kundensystem-ID ungültig.'";
    for (refusal, stale) in [(LOCKED, false), (STALE, true)] {
        let (url, seen) = mock_bank(vec![refusal, ACCEPT]);
        let mut state =
            state_with_functions("913", &[("913", "chipTAN-QR"), ("911", "chipTAN optisch")]);
        state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
        let mut c = two_step_connector(&url, state);
        assert!(c.open_dialog(&test_ctx()).await.is_err());
        // the PIN went out once: no other version, function or init without HKTAN
        assert_eq!(seen.lock().unwrap().len(), 1, "{refusal}");
        assert_eq!(c.st.sec_func, "913");
        assert!(c.st.tan_function_versions.is_empty() && !c.st.init_without_hktan);
        // a stale system ID is forgotten, so the next login syncs again
        assert_eq!(c.st.system_id.is_empty(), stale, "{refusal}");
    }
}

#[tokio::test]
async fn dialog_init_9110_about_another_segment_is_not_retried() {
    const OTHER: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9800::Dialog abgebrochen+9110::Falsche Segmentzusammenstellung (HKVVB)'";
    let (url, seen) = mock_bank(vec![OTHER]);
    let state = state_with_functions("913", &[("913", "a"), ("911", "b")]);
    let mut c = two_step_connector(&url, state);
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dialog_init_9110_in_one_step_is_not_retried() {
    let (url, seen) = mock_bank(vec![REJECT_9110]);
    let mut c = two_step_connector(&url, synced());
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn tan_functions_are_learned_and_fallbacks_follow_the_preference_order() {
    let mut c = FinTsConnector::new("52090000");
    let r = reply(b"HITANS:9:6:3+1+1+0+J:N:0:946:2:SECUREGO:Decoupled::SecureGo plus:6:1:x'HIRMS:12:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:910:946:913'");
    c.learn_bpd(&r);
    assert_eq!(
        c.st.tan_functions,
        [
            ("910".to_string(), String::new()),
            ("946".to_string(), "SecureGo plus".to_string()),
            ("913".to_string(), String::new()),
        ]
    );
    // An init reply without HITANS keeps the names.
    c.learn_bpd(&reply(
        b"HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:910:946:913'",
    ));
    assert_eq!(c.st.tan_functions[1].1, "SecureGo plus");

    let codes = |refused: &str| -> Vec<String> {
        c.tan_function_fallbacks(refused)
            .into_iter()
            .map(|(code, _)| code)
            .collect()
    };
    assert_eq!(codes("946"), ["913", "910"]);
    assert_eq!(codes("913"), ["946", "910"], "app-based first, then 91x");
    assert!(
        FinTsConnector::new("52090000")
            .tan_function_fallbacks("913")
            .is_empty()
    );
}

/// An app with a typed code is no app approval (#2188): the DK method field in HITANS decides,
/// the name only where the bank leaves that field empty.
#[test]
fn tan_function_with_app_in_its_name_but_no_decoupled_method_is_not_preferred() {
    let mut c = FinTsConnector::new("12345678");
    c.learn_bpd(&reply(b"HITANS:9:7:4+1+1+1+N:N:0:903:2:APPTAN:HHD::TAN-App manuell:6:1:TAN:3:J:2:N:0:0:N:N:00:0:N:1:0:0:0:N:N:946:2:SECUREGO:Decoupled::SecureGo plus:::Freigabe:2048:J:2:N:0:0:N:N:00:0:N:1:60:2:2:J:J'HIRMS:12:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:903:946'"));
    assert_eq!(c.st.sec_func, "946");
    // left empty, the name still marks an app approval
    let mut c = FinTsConnector::new("12345678");
    c.learn_bpd(&reply(b"HITANS:9:6:4+1+1+1+J:N:0:910:2:HHD1.3.0:::chipTAN manuell:6:1:x:921:2:PUSH:::pushTAN:6:1:x'HIRMS:12:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:910:921'"));
    assert_eq!(c.st.sec_func, "921");
}

/// The bank's app-approval polling from HITANS v7 replaces the fixed 3 s (#2188).
#[test]
fn decoupled_polling_follows_the_hitans_v7_parameters() {
    const APPROVAL: &str = "HIRMS:3:2:4+3955::Sicherheitsfreigabe erfolgt ueber anderen Kanal.'HITAN:4:6:4+4++TASK1+Bitte in der App freigeben.'";
    let interval = |hitans: &str| {
        let mut c = FinTsConnector::new("12345678");
        c.learn_bpd(&reply(
            format!("{hitans}HIRMS:12:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:946'")
                .as_bytes(),
        ));
        match c.challenge_from(&reply(APPROVAL.as_bytes())).unwrap() {
            Some(Phase::Challenge(ch) | Phase::Pending(ch)) => ch.poll_interval_seconds,
            _ => panic!("no approval"),
        }
    };
    assert_eq!(
        interval(
            "HITANS:9:7:4+1+1+1+N:N:0:946:2:SECUREGO:Decoupled::SecureGo plus:::Freigabe:2048:J:2:N:0:0:N:N:00:0:N:1:40:5:5:J:J'"
        ),
        5
    );
    // v6 carries no polling: the fixed 3 s stay
    assert_eq!(
        interval("HITANS:9:6:4+1+1+1+J:N:0:946:2:SECUREGO:Decoupled::SecureGo plus:6:1:x'"),
        3
    );
}

/// Sparkasse's list for a chipTAN user (#1641): QR first, then the manual method, whose code
/// can be typed, before the optical and USB ones.
#[test]
fn chiptan_functions_prefer_qr_then_manual() {
    let mut c = FinTsConnector::new("52090000");
    c.learn_bpd(&reply(
        b"HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:913:912:911:910'",
    ));
    assert_eq!(c.st.sec_func, "913");
    let codes: Vec<String> = c
        .tan_function_fallbacks("913")
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    assert_eq!(codes, ["910", "911", "912"]);
}

/// Records the security function of each message (HNSHK), other segments by name.
fn sec_func_label(s: &syntax::Segment) -> String {
    match s.id() {
        "HNSHK" => format!("HNSHK {}", s.get(2, 0)),
        id => id.to_string(),
    }
}

/// A synchronised chipTAN login at a Sparkasse (#1641) with its last TAN method.
fn chiptan_login(sec_func: &str, chosen: bool) -> serde_json::Value {
    let mut state = state_with_functions(
        sec_func,
        &[
            ("913", "chipTAN-QR"),
            ("912", "chipTAN-USB"),
            ("911", "chipTAN optisch"),
            ("910", "chipTAN manuell"),
        ],
    );
    state["tan_function_chosen"] = chosen.into();
    state
}

/// `begin` with the TAN method chosen in the login's settings (`""` = automatic); returns the
/// connector and the security function of each message sent.
async fn begin_with_choice(
    state: serde_json::Value,
    choice: &str,
    replies: Vec<&'static str>,
) -> (FinTsConnector, Vec<String>) {
    let (url, seen) = mock_bank_with(replies, sec_func_label);
    let mut ctx = test_ctx();
    ctx.state = state.into();
    for (key, value) in [
        ("fints.url.50010517", url.as_str()),
        ("fints.product_id", "TESTPRODUCT"),
        ("fints.tan_function.1", choice),
    ] {
        ctx.settings
            .insert(key.into(), SecretString::new(value.into()));
    }
    let mut c = FinTsConnector::new("50010517");
    assert!(matches!(c.begin(&ctx).await.unwrap(), Phase::Ready));
    let sent = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ids| ids.iter().find_map(|i| i.strip_prefix("HNSHK ")))
        .map(String::from)
        .collect();
    (c, sent)
}

/// The TAN generator reads no QR code (#2047): the method chosen for the login goes before the
/// automatic order, and "Automatisch" (or a method the bank no longer offers) gives it back.
#[tokio::test]
async fn chosen_tan_method_goes_first_until_automatic_is_chosen_again() {
    let (c, sent) = begin_with_choice(chiptan_login("913", false), "910", vec![ACCEPT]).await;
    assert_eq!(sent, ["910"]);
    assert_eq!(
        (c.st.sec_func.as_str(), c.st.tan_method_name.as_str()),
        ("910", "chipTAN manuell")
    );
    let chosen = serde_json::to_value(&c.st).unwrap();

    let (c, sent) = begin_with_choice(chosen.clone(), "", vec![ACCEPT]).await;
    assert_eq!(sent, ["913"]);
    assert!(!c.st.tan_function_chosen);
    let (_, sent) = begin_with_choice(chosen, "920", vec![ACCEPT]).await;
    assert_eq!(sent, ["913"], "920 is not offered: automatic");

    // without a choice, a method the 9110 retry settled on stays (#1692)
    let (_, sent) = begin_with_choice(chiptan_login("910", false), "", vec![ACCEPT]).await;
    assert_eq!(sent, ["910"]);
}

/// The 9110 retry stays (#1641): the chosen method is its first try, and again at the next login.
#[tokio::test]
async fn refused_chosen_tan_method_falls_back_and_is_tried_first_next_time() {
    let (c, sent) = begin_with_choice(
        chiptan_login("913", false),
        "910",
        vec![REJECT_9110, ACCEPT],
    )
    .await;
    assert_eq!(sent, ["910", "913"]);
    assert_eq!(c.st.sec_func, "913");

    let persisted = serde_json::to_value(&c.st).unwrap();
    let (c, sent) = begin_with_choice(persisted, "910", vec![ACCEPT]).await;
    assert_eq!(sent, ["910"]);
    assert_eq!(c.st.sec_func, "910");
}

/// A one-step fallback the bank forced on the previous method (9010) does not swallow a new
/// choice: it is tried in two steps; the same method again keeps the fallback (#2047).
#[tokio::test]
async fn chosen_tan_method_leaves_a_one_step_fallback_of_the_previous_one() {
    let mut one_step = chiptan_login("913", false);
    one_step["single_step"] = true.into();
    let (c, sent) = begin_with_choice(one_step.clone(), "910", vec![ACCEPT]).await;
    assert_eq!(sent, ["910"]);
    assert!(!c.st.single_step);

    one_step["sec_func"] = "910".into();
    one_step["tan_function_chosen"] = true.into();
    let (c, sent) = begin_with_choice(one_step, "910", vec![ACCEPT]).await;
    assert_eq!(sent, ["999"]);
    assert!(c.st.single_step);
}

/// The first sync of a login takes the chosen method from the bank's list (#2047).
#[test]
fn first_sync_takes_the_chosen_tan_method() {
    let mut c = FinTsConnector::new("52090000");
    c.tan_function_override = "910".into();
    c.learn_bpd(&reply(
        b"HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:913:912:911:910'",
    ));
    assert_eq!(c.st.sec_func, "910");
    assert!(c.st.tan_function_chosen);
}

/// The choice lists the bank's methods in its order, without the optical and USB ones GiroCrab
/// cannot show (#2047); a method without a name is named by its code.
#[test]
fn offered_tan_methods_leave_out_what_cannot_be_shown() {
    let mut state = chiptan_login("913", false);
    state["tan_functions"][0][1] = "".into();
    assert_eq!(
        offered_tan_functions(&state.into()),
        [
            (
                "913".to_string(),
                crate::i18n::trf("TAN-Verfahren {0}", &[&"913"])
            ),
            ("910".to_string(), "chipTAN manuell".to_string()),
        ]
    );
    assert!(offered_tan_functions(&serde_json::json!({}).into()).is_empty());
}

/// Sparkasse Münsterland Ost's TAN parameters (#1641): the chipTAN functions only in HITANS v6,
/// v7 describes nothing but pushTAN 2.0 (923), which this user is not allowed.
const SPARKASSE_HITANS: &str = "HITANS:20:6:4+1+1+1+J:N:0:910:2:HHD1.3.0:::chipTAN manuell:6:1:TAN-Nummer:3:J:2:N:0:0:N:N:00:0:N:1:911:2:HHD1.3.2OPT:HHDOPT1:1.3.2:chipTAN optisch:6:1:TAN-Nummer:3:J:2:N:0:0:N:N:00:0:N:1:912:2:HHD1.3.2USB:HHDUSB1:1.3.2:chipTAN-USB:6:1:TAN-Nummer:3:J:2:N:0:0:N:N:00:0:N:1:913:2:Q1S:Secoder_UC:1.2.0:chipTAN-QR:6:1:TAN-Nummer:3:J:2:N:0:0:N:N:00:0:N:1'HITANS:21:7:4+1+1+1+N:N:0:923:2:pushTAN-cas:Decoupled::pushTAN 2.0:::Aufforderung:2048:J:2:N:0:0:N:N:00:2:N:5:180:1:1:J:J'HIRMS:22:2:4+3920::Zugelassene Zwei-Schritt-Verfahren:913:912:911:910'";

#[test]
fn hktan_goes_out_in_the_hitans_version_that_describes_the_function() {
    let mut c = FinTsConnector::new("40050150");
    c.learn_bpd(&reply(SPARKASSE_HITANS.as_bytes()));
    assert_eq!(c.st.sec_func, "913");
    assert_eq!(c.version("HKTAN"), 7, "the bank's highest version");
    // login, TAN and app approval alike: v7 with 913 is refused with 9110
    for seg in [
        c.hktan_process4(5, "HKIDN"),
        c.hktan_with_tan(3, "task"),
        c.hktan_status(3, "task"),
    ] {
        let text = String::from_utf8_lossy(&seg);
        let head: Vec<&str> = text.split('+').next().unwrap().split(':').collect();
        assert_eq!((head[0], head[2]), ("HKTAN", "6"), "{text}");
    }
}

#[test]
fn hitans_versions_are_kept_within_a_bpd_version_and_replaced_by_a_new_one() {
    let mut c = FinTsConnector::new("40050150");
    let bpa = |v: &str| format!("HIBPA:5:3:3+{v}+280:40050150+Sparkasse+1'");
    c.learn_bpd(&reply(format!("{}{SPARKASSE_HITANS}", bpa("6")).as_bytes()));
    assert_eq!(c.st.tan_function_versions.get("913"), Some(&6));
    // a further reply of the same BPD version with only part of the HITANS removes nothing
    c.learn_bpd(&reply(
        format!(
            "{}HITANS:21:7:4+1+1+1+N:N:0:923:2:pushTAN-cas:Decoupled::pushTAN 2.0:::Aufforderung:2048:J:2:N:0:0:N:N:00:2:N:5:180:1:1:J:J'",
            bpa("6")
        )
        .as_bytes(),
    ));
    assert_eq!(c.st.tan_function_versions.get("913"), Some(&6));
    assert_eq!(c.st.tan_function_versions.get("923"), Some(&7));
    // a new BPD version replaces them
    c.learn_bpd(&reply(
        format!(
            "{}HITANS:21:7:4+1+1+1+N:N:0:913:2:Q1S:Secoder_UC:1.2.0:chipTAN-QR:6:1:TAN-Nummer:3:J:2:N:0:0:N:N:00:0:N:1:N:5:180:1:1:J:J'",
            bpa("7")
        )
        .as_bytes(),
    ));
    assert_eq!(c.st.tan_function_versions.get("913"), Some(&7));
    assert_eq!(c.st.tan_function_versions.get("910"), None);
}

#[test]
fn hitans_versions_of_one_bpd_version_keep_the_highest_in_either_order() {
    let v6 = "HIBPA:5:3:3+6+280:40050150+Sparkasse+1'HITANS:20:6:4+1+1+1+J:N:0:923:2:pushTAN-cas:Decoupled::pushTAN 2.0:6:1:x'";
    let v7 = "HIBPA:5:3:3+6+280:40050150+Sparkasse+1'HITANS:21:7:4+1+1+1+N:N:0:923:2:pushTAN-cas:Decoupled::pushTAN 2.0:::x'";
    for order in [[v7, v6], [v6, v7]] {
        let mut c = FinTsConnector::new("40050150");
        for raw in order {
            c.learn_bpd(&reply(raw.as_bytes()));
        }
        assert_eq!(c.st.tan_function_versions.get("923"), Some(&7), "{order:?}");
    }
}

/// `mock_bank` label: segment with its version.
fn id_and_version(s: &syntax::Segment) -> String {
    format!("{}:{}", s.id(), s.version())
}

#[tokio::test]
async fn dialog_init_9110_retries_the_function_with_the_other_hktan_version_and_persists() {
    let (url, seen) = mock_bank_with(vec![REJECT_9110, ACCEPT], id_and_version);
    // saved before the HITANS versions were kept: HKTAN went out in the bank's highest one
    let mut state =
        state_with_functions("913", &[("913", "chipTAN-QR"), ("911", "chipTAN optisch")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].contains(&"HKTAN:7".to_string()), "{seen:?}");
        assert!(seen[1].contains(&"HKTAN:6".to_string()), "{seen:?}");
    }
    assert_eq!(c.sec(), "913", "the same function");
    assert!(!c.st.init_without_hktan);

    let persisted = serde_json::to_value(&c.st).unwrap();
    let (url2, seen2) = mock_bank_with(vec![ACCEPT], id_and_version);
    let mut c2 = two_step_connector(&url2, persisted);
    c2.open_dialog(&test_ctx()).await.unwrap();
    let seen2 = seen2.lock().unwrap();
    assert_eq!(seen2.len(), 1);
    assert!(seen2[0].contains(&"HKTAN:6".to_string()), "{seen2:?}");
}

#[tokio::test]
async fn dialog_init_9110_with_a_known_hktan_version_goes_on_to_another_function() {
    let (url, seen) = mock_bank_with(vec![REJECT_9110, ACCEPT], id_and_version);
    let mut state =
        state_with_functions("913", &[("913", "chipTAN-QR"), ("911", "chipTAN optisch")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    state["tan_function_versions"] = serde_json::json!({"913": 6, "911": 6});
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter().all(|s| s.contains(&"HKTAN:6".to_string())),
        "{seen:?}"
    );
    assert_eq!(c.sec(), "911");
}

#[tokio::test]
async fn hktan_version_retry_sends_hktan_after_a_saved_init_without_it() {
    let (url, seen) = mock_bank_with(vec![REJECT_9110, ACCEPT], id_and_version);
    let mut state = state_with_functions("913", &[("913", "chipTAN-QR")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    state["init_without_hktan"] = true.into();
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].contains(&"HKTAN:6".to_string()), "{seen:?}");
    }
    assert!(!c.st.init_without_hktan);
    assert_eq!(c.st.tan_function_versions.get("913"), Some(&6));
}

#[tokio::test]
async fn failed_hktan_version_retry_is_not_remembered() {
    let (url, seen) = mock_bank(vec![REJECT_9110]);
    let mut state = state_with_functions("913", &[("913", "chipTAN-QR")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    let mut c = two_step_connector(&url, state);
    assert!(c.open_dialog(&test_ctx()).await.is_err());
    // v7, v6, then without HKTAN
    assert_eq!(seen.lock().unwrap().len(), 3);
    assert!(c.st.tan_function_versions.is_empty());
    assert!(!c.st.init_without_hktan);
}

/// Baader Bank (#2276): smsTAN (930) only in HITANS v6, SealOne (940) only in v7. The init
/// reply carries the BPD (3076: no SCA needed for the login).
const BAADER_INIT: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:4+3920::Zugelassene Zwei-Schritt-Verfahren:930:940'HIRMS:4:2:5+3076::Starke Kundenauthentifizierung nicht notwendig.'HIBPA:5:3:3+12+280:70033100+Baader Bank+1'HITANS:6:6:4+1+1+1+N:N:0:930:2:smsTAN:mobileTAN::smsTAN-Verfahren:6:1:mobileTAN:999:N:1:N:0:2:N:J:00:0:N'HITANS:7:7:4+1+1+1+N:N:0:940:2:SealOne:Decoupled::SealOne:::SealOne:999:N:1:N:0:2:N:J:00:0:N::999:0:0'";

#[tokio::test]
async fn hktan_keeps_the_version_of_the_dialog_init_until_the_dialog_ends() {
    let (url, seen) = mock_bank_with(vec![BAADER_INIT, ACCEPT], id_and_version);
    // saved before the HITANS versions were kept: the init goes out in the bank's highest one
    let mut state = state_with_functions("930", &[("930", "smsTAN"), ("940", "SealOne")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    state["tan_required"] = serde_json::json!({"HKSPA": true});
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    assert_eq!(c.st.tan_function_versions.get("930"), Some(&6), "learned");
    c.request(
        &test_ctx(),
        "HKSPA",
        syntax::SegmentBuilder::new("HKSPA", 3, 1).build(),
    )
    .await
    .unwrap();
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].contains(&"HKTAN:7".to_string()), "{seen:?}");
        // the bank answers a dialog that changes the HKTAN version with HTTP 400
        assert!(seen[1].contains(&"HKTAN:7".to_string()), "{seen:?}");
    }

    // the learned version applies from the next dialog on
    let persisted = serde_json::to_value(&c.st).unwrap();
    let (url2, seen2) = mock_bank_with(vec![ACCEPT], id_and_version);
    let mut c2 = two_step_connector(&url2, persisted);
    c2.open_dialog(&test_ctx()).await.unwrap();
    c2.request(
        &test_ctx(),
        "HKSPA",
        syntax::SegmentBuilder::new("HKSPA", 3, 1).build(),
    )
    .await
    .unwrap();
    let seen2 = seen2.lock().unwrap();
    assert_eq!(seen2.len(), 2);
    assert!(
        seen2.iter().all(|s| s.contains(&"HKTAN:6".to_string())),
        "{seen2:?}"
    );
}

#[tokio::test]
async fn init_without_hktan_leaves_the_version_to_what_its_reply_teaches() {
    let (url, seen) = mock_bank_with(vec![BAADER_INIT, ACCEPT], id_and_version);
    let mut state = state_with_functions("930", &[("930", "smsTAN"), ("940", "SealOne")]);
    state["versions"] = serde_json::json!({"HKTAN": [6, 7]});
    state["tan_required"] = serde_json::json!({"HKSPA": true});
    state["init_without_hktan"] = true.into();
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    c.request(
        &test_ctx(),
        "HKSPA",
        syntax::SegmentBuilder::new("HKSPA", 3, 1).build(),
    )
    .await
    .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!has_hktan_segment(&seen[0]), "{seen:?}");
    // the dialog sent no HKTAN before: the first one goes out in the version just learned
    assert!(seen[1].contains(&"HKTAN:6".to_string()), "{seen:?}");
}

fn has_hktan_segment(labels: &[String]) -> bool {
    labels.iter().any(|l| l.starts_with("HKTAN:"))
}

/// biw Bank (#1876): 906 iTAN-Card has process variant 1 (no HKTAN process 4), 907 variant 2.
const BIW_HITANS: &str = "HITANS:15:6:4+1+1+1+N:N:1:906:1:CR#3:::iTAN-Card:15:2:TAN:256:N:4:N:0:0:N:N:00:0:N:1:907:2:PPTAN:::flateXSecure:6:2:PPTAN:999:N:1:N:0:0:N:N:00:1:N:9'";
const BIW_3920: &str = "HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:906:907'";

#[test]
fn process_variant_one_method_is_not_chosen_while_another_exists() {
    let mut c = FinTsConnector::new("10130800");
    c.learn_bpd(&reply(format!("{BIW_HITANS}{BIW_3920}").as_bytes()));
    assert_eq!(c.st.sec_func, "907");
    assert_eq!(c.st.tan_method_name, "flateXSecure");
    // alone, variant 1 is still used
    let mut only = FinTsConnector::new("10130800");
    only.learn_bpd(&reply(
        format!("{BIW_HITANS}HIRMS:3:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:906'").as_bytes(),
    ));
    assert_eq!(only.st.sec_func, "906");
}

/// Back to "Automatisch" after choosing the process-variant-1 method (#2047): the automatic pick
/// passes it over as on the first sync, also from the saved state.
#[test]
fn automatic_after_a_chosen_process_variant_one_method_picks_another() {
    let mut c = FinTsConnector::new("10130800");
    c.tan_function_override = "906".into();
    c.learn_bpd(&reply(format!("{BIW_HITANS}{BIW_3920}").as_bytes()));
    assert_eq!(c.st.sec_func, "906");
    let mut next = two_step_connector("", serde_json::to_value(&c.st).unwrap());
    next.apply_tan_function_choice();
    assert_eq!(next.st.sec_func, "907");
}

/// Deutsche Bank Miles & More at the bank's general address (#1023): the init replies carry no
/// 3920, only 3075 and HITANS with 902/903 photoTAN and 920/921 BestSign; only BestSign takes the
/// name of a TAN medium.
const MM_INIT: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0020::Auftrag ausgeführt.+3075::Starke Authentifizierung erforderlich.'HITANS:3:6:4+1+1+1+N:N:0:902:2:MS1.0.0:::photoTAN-Verfahren:7:1:Freigabe durch photoTAN:999:N:1:N:0:2:N:J:00:0:N:8:920:2:BestSign:BestSign::BestSign:6:2:BestSign:999:N:1:N:0:2:N:J:00:2:N:9'HITANS:4:7:4+1+1+1+N:N:0:903:2:photoTAN-Push:Decoupled::photoTAN-Push:::photoTAN-Push:999:N:1:N:0:2:N:J:00:0:N:8:60:5:5:N:J:921:2:BestSign-Push:Decoupled::BestSign-Push:::BestSign-Push:999:N:1:N:0:2:N:J:00:2:N:9:60:5:5:N:J'";

/// HITANS lists the bank's TAN methods, not the ones it allows this user (3920): without 3920 the
/// login takes none of them, even when the bank asks for strong authentication (3075). The missing
/// 3920 of #1023 came from the wrong address.
#[test]
fn without_3920_hitans_offers_no_tan_method() {
    let mut c = FinTsConnector::new("50070439");
    c.st.tan_medium = "Telefon".into();
    c.learn_bpd(&reply(MM_INIT.as_bytes()));
    assert_eq!(c.sec(), "999");
    assert!(c.st.tan_functions.is_empty());
}

#[test]
fn a_function_from_3920_is_kept_by_a_later_reply_without_it() {
    let mut c = FinTsConnector::new("50070439");
    c.learn_bpd(&reply(
        format!("{MM_INIT}HIRMS:5:2:4+3920::Zugelassene Zwei-Schritt-Verfahren:920'").as_bytes(),
    ));
    assert_eq!(c.sec(), "920");
    c.learn_bpd(&reply(MM_INIT.as_bytes()));
    assert_eq!(c.sec(), "920");
    assert_eq!(
        c.st.tan_functions,
        [("920".to_string(), "BestSign".to_string())]
    );
}

/// #1023: the login learned the bank's TAN methods, then the fetch failed. The methods stay, so
/// the user can choose another one in the connection settings (#2047).
#[test]
fn a_failed_fetch_keeps_the_tan_methods_the_login_learned() {
    let mut c = FinTsConnector::new("50070439");
    c.st.tan_medium = "Telefon".into();
    c.learn_bpd(&reply(
        format!("{MM_INIT}HIRMS:5:2:4+3920::Zugelassene Zwei-Schritt-Verfahren:920:921'")
            .as_bytes(),
    ));
    let state = c.state_after_failed_fetch().expect("TAN methods learned");
    let offered: Vec<String> = offered_tan_functions(&state)
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    assert_eq!(offered, ["920", "921"]);
    // the next fetch starts from that state, with BestSign (920) chosen in the settings
    let kept: FinTsState = state.decode().unwrap();
    let mut next = FinTsConnector::new("50070439");
    next.stored = kept.clone();
    next.st = kept;
    next.tan_function_override = "920".into();
    next.apply_tan_function_choice();
    assert_eq!(next.sec(), "920");
    // nothing new learned: a failure then stores nothing
    assert!(next.state_after_failed_fetch().is_none());
}

#[tokio::test]
async fn dialog_init_9200_on_hktan_tries_the_other_function() {
    const REJECT_9200: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:5+9200::[HKTAN #5] Gewähltes Zwei-Schritt-Verfahren nicht unterstüzt.'";
    let (url, seen) = mock_bank(vec![REJECT_9200, ACCEPT]);
    let state = state_with_functions("906", &[("906", "iTAN-Card"), ("907", "flateXSecure")]);
    let mut c = two_step_connector(&url, state);
    assert!(matches!(
        c.open_dialog(&test_ctx()).await.unwrap(),
        Phase::Ready
    ));
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(c.sec(), "907");
}

#[test]
fn secure_url_check_rejects_plain_http() {
    assert!(crate::connectors::ensure_secure_fints_url("https://bank.example/fints").is_ok());
    assert!(crate::connectors::ensure_secure_fints_url("http://bank.example/fints").is_err());
    assert!(crate::connectors::ensure_secure_fints_url("ftp://bank.example").is_err());
    assert!(crate::connectors::ensure_secure_fints_url("").is_err());
}

#[tokio::test]
async fn send_rejects_http_url() {
    let mut c = FinTsConnector::new("52090000");
    c.url = "http://bank.example/fints".into();
    let r = c.send(&test_ctx(), vec![], "999", None).await;
    assert!(matches!(r, Err(CoreError::Protocol { .. })));
}

#[tokio::test]
async fn send_does_not_follow_redirects() {
    use std::io::{Read, Write};
    for code in [301, 302, 307, 308] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {code} Moved\r\nLocation: http://127.0.0.1:{port}/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let mut c = FinTsConnector::new("52090000");
        c.url = format!("http://127.0.0.1:{port}/fints");
        let r = c.send(&test_ctx(), vec![], "999", None).await;
        assert!(
            matches!(r, Err(CoreError::Network { .. })),
            "code {code}: {r:?}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "code {code}"
        );
    }
}

#[test]
fn message_has_correct_length_and_structure() {
    let mut c = FinTsConnector::new("52090000");
    c.product_id = "TESTPRODUCT".into();
    c.product_version = "0.1".into();
    let ctx = ConnectContext {
        connection_id: 1,
        login_name: "user:1".into(),
        secret: SecretString::new("12345".into()),
        state: serde_json::json!({}).into(),
        since: "2025-01-01".into(),
        ..Default::default()
    };
    let payload = vec![c.hkidn(&ctx, 3), c.hkvvb(4), c.hktan_process4(5, "HKIDN")];
    let msg = c.build_message(&ctx, &payload, "946", None);
    let header_len: usize = std::str::from_utf8(&msg[10..22]).unwrap().parse().unwrap();
    assert_eq!(header_len, msg.len());
    let segs = syntax::parse_response(&msg).unwrap();
    let ids: Vec<&str> = segs.iter().map(|s| s.id()).collect();
    assert_eq!(
        ids,
        vec![
            "HNHBK", "HNVSK", "HNSHK", "HKIDN", "HKVVB", "HKTAN", "HNSHA", "HNHBS"
        ]
    );
    assert_eq!(segs[3].get(2, 0), "user:1", "login is escaped and restored");
    assert_eq!(segs[6].get(3, 0), "12345");
    assert_eq!(segs[7].number(), 7);
    // Two-step method: security profile version 2 in HNVSK and HNSHK.
    assert_eq!((segs[1].get(1, 0), segs[1].get(1, 1)), ("PIN", "2"));
    assert_eq!((segs[2].get(1, 0), segs[2].get(1, 1)), ("PIN", "2"));

    // One-step (999, synchronisation dialog): profile version 1. Consorsbank
    // answers PIN:2 here with "9010 Ungültiger Signaturaufbau".
    let sync = vec![c.hkidn(&ctx, 3), c.hkvvb(4)];
    let msg = c.build_message(&ctx, &sync, "999", None);
    let segs = syntax::parse_response(&msg).unwrap();
    assert_eq!((segs[1].id(), segs[1].get(1, 1)), ("HNVSK", "1"));
    assert_eq!((segs[2].id(), segs[2].get(1, 1)), ("HNSHK", "1"));
    assert_eq!(segs[2].get(2, 0), "999");
}

#[test]
fn request_starts_within_the_storage_period() {
    // 775 days kept: two years back is fine, three years is cut to the limit
    assert_eq!(stored_since("2024-11-15", "2026-11-15", 775), "2024-11-15");
    assert_eq!(stored_since("2023-11-15", "2026-11-15", 775), "2024-10-01");
    // unknown storage period: unchanged
    assert_eq!(stored_since("2020-01-01", "2026-11-15", 0), "2020-01-01");
    // a hostile HIKKUS value must not panic
    assert_eq!(
        stored_since("2020-01-01", "2026-11-15", i64::MAX),
        "2020-01-01"
    );
}

#[test]
fn decoupled_poll_recognises_a_pending_approval() {
    // standard: 3956
    assert!(approval_pending(&reply(
        b"HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen.'HIRMS:3:2:3+3956::Starke Kundenauthentifizierung noch ausstehend.'"
    )));
    // 3045: SEPA-Instant handover after approval is no longer pending (#1121)
    assert!(!approval_pending(&reply(
        b"HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen.'HIRMS:3:2:3+3045::SEPA-Instant Payment Statusabfrage HKIPS veranlassen.'"
    )));
    // warnings only, no success code (Deutsche Bank)
    assert!(approval_pending(&reply(
        b"HIRMG:2:2+3060::Teilweise liegen Warnungen vor.'HIRMS:3:2:3+3060::Hinweis.'"
    )));
    // approved: success code
    assert!(!approval_pending(&reply(
        b"HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+0020::Auftrag ausgef\xfchrt.'"
    )));
    // rejected: an error ends the wait
    assert!(!approval_pending(&reply(
        b"HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9210::Keine Daten.'"
    )));
}

#[test]
fn so_prefix_of_a_tan_medium_is_recognised() {
    assert!(has_so_prefix("SO:Mein Gerät") && has_so_prefix("so:x"));
    assert!(!has_so_prefix("MH AIR") && !has_so_prefix("SO") && !has_so_prefix("Ää"));
}

#[test]
fn consorsbank_statements_always_carry_hktan() {
    let mut c = FinTsConnector::new("76030080");
    c.st.tan_required.insert("HKKAZ".into(), false);
    assert!(c.needs_hktan("HKKAZ") && c.needs_hktan("HKSAL"));
    assert!(!c.needs_hktan("HKSPA"));
    // Other banks: HIPINS decides.
    let mut c = FinTsConnector::new("52090000");
    c.st.tan_required.insert("HKKAZ".into(), false);
    c.st.tan_required.insert("HKSAL".into(), true);
    assert!(!c.needs_hktan("HKKAZ") && c.needs_hktan("HKSAL"));
}

#[test]
fn dkb_statements_go_through_hkekp_when_hkeka_is_missing() {
    // DKB (#449): the BPD offer HKEKP v1/v2 (PDF statement) but no HKEKA.
    let mut c = FinTsConnector::new("12030000");
    assert_eq!(c.statement_tx(), None);
    c.learn_bpd(&reply(
        b"HIEKPS:30:1:3+1+1+0+J:J:N'HIEKPS:31:2:3+1+1+0+J:J:N'",
    ));
    assert_eq!(c.statement_tx(), Some("HKEKP"));
    assert_eq!(c.version("HKEKP"), 2);
    // A bank offering both keeps the format-based HKEKA.
    c.learn_bpd(&reply(b"HIEKAS:32:5:3+1+1+0+J:J:N:3'"));
    assert_eq!(c.statement_tx(), Some("HKEKA"));
}

/// Kreissparkasse BPD (#2575): HKEKA v2/v3 only as MT940 (format 1), PDF through HKEKP v1.
const SPARKASSE_STATEMENT_BPD: &str =
    "HIEKAS:30:2:4+1+1+0+J:J:N:1'HIEKAS:31:3:4+1+1+0+J:J:N:1'HIEKPS:32:1:4+1+1+0+J:J:N'";

#[test]
fn pdf_statements_skip_hkeka_when_it_offers_no_pdf() {
    // #2575: the Sparkasse refuses HKEKA format 3 (9010 "Unerlaubter Wert für das
    // Auszugsformat"): its PDF statements come through HKEKP
    let mut c = FinTsConnector::new("40351060");
    let bpa = |v: &str| format!("HIBPA:5:3:3+{v}+280:40351060+Sparkasse+1'");
    c.learn_bpd(&reply(
        format!("{}{SPARKASSE_STATEMENT_BPD}", bpa("6")).as_bytes(),
    ));
    assert_eq!(c.statement_tx(), Some("HKEKP"));
    // a new BPD version without HIEKAS parameters drops the old formats: HKEKA as before
    c.learn_bpd(&reply(bpa("7").as_bytes()));
    assert_eq!(c.statement_tx(), Some("HKEKA"));
    // without HKEKP the bank offers no PDF statements at all
    let mut c = FinTsConnector::new("40351060");
    c.learn_bpd(&reply(b"HIEKAS:30:3:4+1+1+0+J:J:N:1'"));
    assert_eq!(c.statement_tx(), None);
    // PDF among several formats keeps HKEKA
    c.learn_bpd(&reply(b"HIEKAS:30:3:4+1+1+0+J:J:N:1:3'"));
    assert_eq!(c.statement_tx(), Some("HKEKA"));
}

#[test]
fn dkkku_is_learned_from_dikkus_and_hipins() {
    // comdirect (#807): card bookings only as the bank-specific DKKKU v2.
    let mut c = FinTsConnector::new("20041155");
    assert!(!c.bank_supports("DKKKU"));
    c.learn_bpd(&reply(
        b"DIKKUS:40:2:3+1+1+0+400:J:J:J'HIPINS:41:1:3+1+1+0+:::::HKSAL:N:DKKKU:J:HKKKU:N'",
    ));
    assert!(c.bank_supports("DKKKU"));
    assert_eq!(c.version("DKKKU"), 2);
    assert!(!c.bank_supports("HKKKU"), "only the DK variant is offered");
    assert!(c.needs_hktan("DKKKU"));
    assert!(!c.needs_hktan("HKKKU"));
    // DIKKUS is read like HIKKUS when the values fit
    assert_eq!(c.st.kku_storage_days, 400);
    assert!(!c.st.kku_no_date_range && !c.st.kku_no_account);
}

#[test]
fn card_tx_prefers_hkkku_and_needs_bank_and_account() {
    let mut c = FinTsConnector::new("20041155");
    let card = upd_acc("5232000011112222", "", "", "Visa", &["DKKKU", "DKKKS"]);
    assert_eq!(c.card_tx(Some(&card)), None, "bank offers nothing yet");
    c.learn_bpd(&reply(b"DIKKUS:40:2:3+1+1+0+400:J:J:J'"));
    assert_eq!(c.card_tx(Some(&card)), Some("DKKKU"));
    let giro = upd_acc("1234567", "", IBAN_A, "Girokonto", &["HKSAL", "HKCAZ"]);
    assert_eq!(c.card_tx(Some(&giro)), None, "not allowed for this account");
    assert_eq!(c.card_tx(None), None);
    c.learn_bpd(&reply(b"HIKKUS:42:1:3+1+1+0+775:N:J:J'"));
    let both = upd_acc("5232000011112222", "", "", "Visa", &["DKKKU", "HKKKU"]);
    assert_eq!(c.card_tx(Some(&both)), Some("HKKKU"));
}

#[test]
fn card_account_kind_keeps_debit_cards_as_checking() {
    use super::{AccountKind, accounts::card_account_kind};
    let checking = || AccountKind::Checking;
    // #807: comdirect credit card with Kontoart 1 stays a credit card
    assert_eq!(
        card_account_kind(checking(), &["Visa", "Max Muster"]),
        AccountKind::CreditCard
    );
    // #967: debit cards (product or account name) are no credit cards
    for name in [
        "Mastercard direkt",
        "Mastercard Debit",
        "Visa Debit",
        "Debitkarte",
    ] {
        assert_eq!(
            card_account_kind(checking(), &[name, "Max Muster"]),
            AccountKind::Checking,
            "{name}"
        );
        assert_eq!(
            card_account_kind(checking(), &["", name]),
            AccountKind::Checking,
            "label {name}"
        );
    }
    // a bank name containing "direkt" alone marks no debit card
    assert_eq!(
        card_account_kind(checking(), &["Visa", "1822direkt Visa"]),
        AccountKind::CreditCard
    );
    // Kontoart 50–59 stays a credit card whatever the name says
    assert_eq!(
        card_account_kind(AccountKind::CreditCard, &["Visa Debit", ""]),
        AccountKind::CreditCard
    );
}

#[test]
fn card_balance_of_a_debit_card_is_zero() {
    use super::{
        AccountKind,
        accounts::{card_account_kind, card_balance},
    };
    // #967: the bank's amount for "Mastercard direkt" stays out of overview and totals
    let debit = card_account_kind(AccountKind::Checking, &["Mastercard direkt", ""]);
    assert_eq!(card_balance(debit, Some(-12500)), Some(0));
    // nothing read: 0 replaces a balance stored while it was led as a credit card
    assert_eq!(card_balance(debit, None), Some(0));
    // credit cards keep what the bank says, or none (then derived when storing)
    let credit = card_account_kind(AccountKind::Checking, &["Visa", ""]);
    assert_eq!(credit, AccountKind::CreditCard);
    assert_eq!(card_balance(credit, Some(-12500)), Some(-12500));
    assert_eq!(card_balance(credit, None), None);
    assert_eq!(
        card_balance(AccountKind::CreditCard, Some(-4200)),
        Some(-4200)
    );
}

#[test]
fn builds_dkkku_with_ktv_and_hkkku_with_kti() {
    let acc = sepa_acc("", "5232000011112222");
    assert_eq!(
        FinTsConnector::card_request("DKKKU", 2, &acc, true, "20260901", "20261117", None),
        b"DKKKU:3:2+5232000011112222::280:20041155+5232000011112222++20260901+20261117'".to_vec()
    );
    assert_eq!(
        FinTsConnector::card_request("HKKKU", 1, &acc, true, "", "", Some("A:1")),
        b"HKKKU:3:1+::5232000011112222::280:20041155+5232000011112222+++++A?:1'".to_vec()
    );
    assert_eq!(
        FinTsConnector::card_request("DKKKU", 2, &acc, false, "", "", None),
        b"DKKKU:3:2++5232000011112222'".to_vec()
    );
}

#[test]
fn card_account_with_dkkku_only_is_usable() {
    // comdirect: Kontoart 1, no IBAN, only DKKKU/DKKKS/DKKAU besides admin ones.
    let upd = [upd_acc(
        "5232000011112222",
        "",
        "",
        "Visa",
        &["DKKAU", "DKKKS", "DKKKU", "HKSPA", "HKTAN"],
    )];
    let out = merge_upd_with_sepa(&upd, Vec::new(), "20041155");
    assert_eq!(out.len(), 1);
    assert_eq!(account_label(&out[0].0), "5232000011112222");
}

#[test]
fn hiekp_file_name_is_taken_from_the_bank() {
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261031+Kontoauszug_10_2026.pdf+7'");
    let s = r.all("HIEKP").next().unwrap();
    assert_eq!(
        statement_file_name(s).as_deref(),
        Some("Kontoauszug_10_2026.pdf")
    );
    assert_eq!(
        statement_title("Kontoauszug_10_2026_vom_05.10.2026_zu_Konto_1234.pdf"),
        "Kontoauszug 10 2026 vom 05.10.2026 zu Konto 1234"
    );
    // the debug layout shows kinds and lengths only, no content
    assert_eq!(segment_layout(s), "bin(8) date8 pdfname(23) num1");
    let none = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261031'");
    assert_eq!(statement_file_name(none.all("HIEKP").next().unwrap()), None);
    let path = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+x/y/Auszug.PDF'");
    assert_eq!(
        statement_file_name(path.all("HIEKP").next().unwrap()).as_deref(),
        Some("Auszug.PDF")
    );
}

#[test]
fn receipt_code_is_the_non_pdf_binary_field() {
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261105:20261105+20261105+2026+11+DE02+BIC++++Auszug.pdf+@4@\x01\xab\x00Z'");
    let s = r.all("HIEKP").next().unwrap();
    let code = receipt_code(s).unwrap();
    assert_eq!(code, "01ab005a");
    assert_eq!(hex_decode(&code).unwrap(), vec![0x01, 0xab, 0x00, 0x5a]);
    // no receipt field: nothing to acknowledge
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261105:20261105'");
    assert_eq!(receipt_code(r.all("HIEKP").next().unwrap()), None);
    assert_eq!(hex_decode("abc"), None);
    // state saved by an older version (no field) still loads
    let st: FinTsState = serde_json::from_value(serde_json::json!({"system_id": "1", "sec_func": "999", "tan_method_name": "", "tan_medium": "", "versions": {}, "tan_required": {}})).unwrap();
    assert!(st.pending_receipts.is_empty());
}

#[test]
fn hiekp_details_follow_the_dkb_layout() {
    // DKB HIEKP v2: PDF, period, creation date, year, number, IBAN, BIC, …, name, receipt
    let r = reply(
        b"HIEKP:5:2:4+@8@%PDF-1.7+20261001:20261031+20261103+2026+10+DE02120300000000202051+BYLADEM1001++++Kontoauszug_10_2026.pdf+@4@abcd'",
    );
    let s = r.all("HIEKP").next().unwrap();
    assert_eq!(
        hiekp_details(s),
        (
            "10/2026 (2026-10-01–2026-10-31)".to_string(),
            "2026-10-01–2026-10-31".to_string(),
            "2026-10-31".to_string()
        )
    );
    // the same date twice (DKB) is shown once
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261105:20261105+20261105+2026+11'");
    assert_eq!(
        hiekp_details(r.all("HIEKP").next().unwrap()).0,
        "11/2026 (2026-11-05)"
    );
    // a leading zero in the number is dropped, the creation date never widens the period
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20260101:20260131+20260203+2026+01'");
    assert_eq!(
        hiekp_details(r.all("HIEKP").next().unwrap()).0,
        "1/2026 (2026-01-01–2026-01-31)"
    );
}

#[test]
fn hiekp_period_comes_from_its_dates() {
    let r = reply(b"HIEKP:5:2:4+@8@%PDF-1.7+20261001:20261031+20261102'");
    let s = r.all("HIEKP").next().unwrap();
    assert_eq!(
        statement_period(s),
        (
            "2026-10-01–2026-11-02".to_string(),
            "2026-11-02".to_string()
        )
    );
}

fn reply(raw: &[u8]) -> BankReply {
    let segments = syntax::parse_response(raw).unwrap();
    let mut codes = Vec::new();
    for s in &segments {
        if s.id() == "HIRMG" || s.id() == "HIRMS" {
            for el in s.elements.iter().skip(1) {
                let t = |i: usize| el.get(i).map(|v| v.text().to_string()).unwrap_or_default();
                codes.push((
                    t(0),
                    s.reference(),
                    t(2),
                    el.iter().skip(3).map(|v| v.text().to_string()).collect(),
                ));
            }
        }
    }
    BankReply {
        segments,
        codes,
        sent: HashMap::from([(3, "HKKAZ".to_string())]),
    }
}

#[test]
fn negotiates_versions_from_bpd() {
    let mut c = FinTsConnector::new("52090000");
    let r = reply(b"HISALS:5:5:3+1+1+0'HISALS:6:7:3+1+1+0'HISALS:7:8:3+1+1+0'HICAZS:8:1:3+1+1+0+450:N:N:urn?:iso?:std?:iso?:20022?:tech?:xsd?:camt.052.001.02:urn?:iso?:std?:iso?:20022?:tech?:xsd?:camt.052.001.08'HITANS:9:6:3+1+1+0+J:N:0:946:2:SECUREGO:Decoupled::SecureGo plus:6:1:x'HITANS:10:7:3+1+1+0+J:N:0'HIKAZS:11:7:3+1+1+0+90:N:N'HIRMS:12:2:3+3920::Zugelassene Zwei-Schritt-Verfahren:942:946'");
    c.learn_bpd(&r);
    assert_eq!(c.version("HKSAL"), 8);
    assert_eq!(c.version("HKCAZ"), 1);
    assert_eq!(c.version("HKTAN"), 7);
    assert_eq!(c.version("HKKAZ"), 7);
    // storage periods: how far back a statement request may start (#1043)
    assert_eq!((c.st.caz_storage_days, c.st.kaz_storage_days), (450, 90));
    // a reply with only another version keeps what the version in use said
    c.learn_bpd(&reply(b"HIKAZS:3:5:3+1+1+0+30:N:N'"));
    assert_eq!(c.st.kaz_storage_days, 90);
    assert!(!c.bank_supports("HKSPA"));
    assert_eq!(
        c.st.camt_formats[0],
        "urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"
    );
    assert_eq!(
        c.st.sec_func, "946",
        "decoupled SecureGo plus preferred over 942"
    );
    assert_eq!(c.st.tan_method_name, "SecureGo plus");
}

/// UPD account for the merge tests (invented numbers, public example IBANs).
fn upd_acc(number: &str, sub: &str, iban: &str, product: &str, allowed: &[&str]) -> UpdAccount {
    UpdAccount {
        iban: iban.into(),
        account_number: number.into(),
        sub_account: sub.into(),
        blz: "20041155".into(),
        kind_code: 1,
        currency: "EUR".into(),
        owner: "Max Mustermann".into(),
        product: product.into(),
        allowed: allowed.iter().map(|s| s.to_string()).collect(),
    }
}

fn sepa_acc(iban: &str, number: &str) -> SepaAccount {
    SepaAccount {
        iban: iban.into(),
        bic: "COBADEHDXXX".into(),
        account_number: number.into(),
        sub_account: String::new(),
        blz: "20041155".into(),
        full_kti: false,
    }
}

const IBAN_A: &str = "DE89370400440532013000";
const IBAN_B: &str = "DE02120300000000202051";

#[test]
fn depot_without_iban_keeps_own_key_next_to_girokonto_with_same_number() {
    // comdirect (#805): every account has Kontoart 1, the depot has no IBAN and
    // the Girokonto's account number; HISPA lists only the two cash accounts.
    let upd = [
        upd_acc("1234567", "", IBAN_A, "Girokonto", &["HKSAL", "HKCAZ"]),
        upd_acc(
            "7654321",
            "",
            IBAN_B,
            "Verrechnungskonto",
            &["HKSAL", "HKCAZ"],
        ),
        upd_acc("1234567", "", "", "Depot", &["HKWPD"]),
    ];
    let sepa = vec![sepa_acc(IBAN_A, "1234567"), sepa_acc(IBAN_B, "7654321")];
    let out = merge_upd_with_sepa(&upd, sepa, "20041155");
    let labels: Vec<String> = out.iter().map(|(a, _)| account_label(a)).collect();
    assert_eq!(labels, [IBAN_A, IBAN_B, "1234567"]);
    let depot = &out[2];
    assert!(depot.0.iban.is_empty() && depot.0.bic.is_empty());
    assert_eq!(depot.1.as_ref().map(|u| u.product.as_str()), Some("Depot"));
}

#[tokio::test]
async fn an_upd_entry_without_an_account_is_no_account() {
    // HypoVereinsbank (#2997): next to the real account HIUPD lists an entry without number
    // and IBAN, for orders not tied to an account (FinTS 3.0 Formals E.3). Asking for its
    // balance was answered with 9160 "Nicht belegt", and it was stored as an empty account.
    let (url, seen) = mock_bank(vec![
        SAL_A,
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9160::Nicht belegt.'",
    ]);
    let mut c = depot_connector(&url, false);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd.clear();
    c.learn_bpd(&reply(b"HIUPD:5:6:4+0532013000::280:70020270+DE89370400440532013000+KUNDE+3+EUR+Muster+Alex+Konto++HKSAL:1'HIUPD:6:6:4+++KUNDE+++Muster++++HKIDN:1+HKSAL:1+HKVVB:1'"));
    let r = c.fetch(&test_ctx()).await.unwrap();
    let refs: Vec<&str> = r.accounts.iter().map(|a| a.external_ref.as_str()).collect();
    assert_eq!(refs, [IBAN_A]);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKSAL"]);
}

#[test]
fn account_without_iban_still_takes_unclaimed_iban_by_account_number() {
    // Unchanged behaviour: the IBAN of a HISPA entry no UPD account carries
    // goes to the UPD account with that number, and is not listed twice.
    let upd = [upd_acc("1234567", "", "", "Girokonto", &["HKSAL"])];
    let out = merge_upd_with_sepa(&upd, vec![sepa_acc(IBAN_A, "1234567")], "20041155");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.iban, IBAN_A);
    assert_eq!(out[0].0.bic, "COBADEHDXXX");
}

#[test]
fn unclaimed_iban_goes_to_one_account_only() {
    // Two UPD accounts without IBAN share a number: only the first one may take
    // the HISPA IBAN, the second keeps a key of its own.
    let upd = [
        upd_acc("1234567", "", "", "Girokonto", &["HKSAL"]),
        upd_acc("1234567", "01", "", "Darlehen", &["HKSAL"]),
    ];
    let out = merge_upd_with_sepa(&upd, vec![sepa_acc(IBAN_A, "1234567")], "20041155");
    let labels: Vec<String> = out.iter().map(|(a, _)| account_label(a)).collect();
    assert_eq!(labels, [IBAN_A, "1234567-01"]);
}

#[test]
fn own_iban_wins_over_account_number_match() {
    // HISPA lists another account with the same number first: the UPD account
    // keeps its own IBAN instead of taking the first number match.
    let upd = [upd_acc("1234567", "", IBAN_B, "Girokonto", &["HKSAL"])];
    let sepa = vec![sepa_acc(IBAN_A, "1234567"), sepa_acc(IBAN_B, "1234567")];
    let out = merge_upd_with_sepa(&upd, sepa, "20041155");
    assert_eq!(out[0].0.iban, IBAN_B);
    // the other HISPA account is listed on its own
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].0.iban, IBAN_A);
    assert!(out[1].1.is_none());
}

/// FinTS Kontoart 70-79 is a Bausparvertrag (#1630), not a savings account.
#[test]
fn kind_codes_tell_building_savings_from_savings() {
    assert_eq!(kind_from_code(10), AccountKind::Savings);
    assert_eq!(kind_from_code(29), AccountKind::Savings);
    assert_eq!(kind_from_code(70), AccountKind::BuildingSavings);
    assert_eq!(kind_from_code(79), AccountKind::BuildingSavings);
    assert_eq!(kind_from_code(80), AccountKind::Checking);
}

#[test]
fn parses_upd_with_allowed_transactions_and_loans() {
    let r = reply(b"HIUPD:5:6:3+0012345601::280:52090000+DE44520900000012345601+KUNDE+1+EUR+Muster+Alex+Girokonto++HKSAL:1+HKCAZ:1+HKKAZ:1'HIUPD:6:6:3+0098765400::280:52090000++KUNDE+40+EUR+Muster+Alex+Baudarlehen++HKSAL:1'");
    let upds: Vec<UpdAccount> = r.all("HIUPD").map(parse_upd).collect();
    assert_eq!(upds.len(), 2);
    assert_eq!(upds[0].iban, "DE44520900000012345601");
    assert!(upds[0].allowed.contains("HKCAZ"));
    assert_eq!(kind_from_code(upds[1].kind_code), AccountKind::Loan);
    assert!(
        upds[1].allowed.contains("HKSAL") && !upds[1].allowed.contains("HKCAZ"),
        "loan: balance only"
    );
    let kti = FinTsConnector::kti(&SepaAccount {
        iban: String::new(),
        bic: String::new(),
        account_number: "0098765400".into(),
        sub_account: String::new(),
        blz: "52090000".into(),
        full_kti: false,
    });
    assert_eq!(kti, "::0098765400::280:52090000");
    // IBAN known: IBAN:BIC – except Consorsbank, which wants the full form.
    let acc = |blz: &str| SepaAccount {
        iban: "DE00".into(),
        bic: "BICXDEXX".into(),
        account_number: "0123456789".into(),
        sub_account: String::new(),
        blz: blz.into(),
        full_kti: false,
    };
    assert_eq!(FinTsConnector::kti(&acc("52090000")), "DE00:BICXDEXX");
    assert_eq!(
        FinTsConnector::kti(&acc("76030080")),
        "DE00:BICXDEXX:0123456789::280:76030080"
    );
}

#[test]
fn error_names_offending_segment() {
    let r = reply(b"HIRMG:2:2+9050::Die Nachricht enth\xe4lt Fehler.'HIRMS:3:2:3+9010::Auftragsart wird nicht unterst\xfctzt.'");
    let err = r.check().unwrap_err().to_string();
    assert!(err.contains("9050 [Nachricht]"), "{err}");
    assert!(err.contains("9010 [HKKAZ #3]"), "{err}");
}

#[test]
fn submit_reply_declines_instant_only_when_order_was_refused() {
    // Order refused before any approval -> instant declined, with the
    // specific code rather than the generic 9050.
    let r = reply(b"HIRMG:2:2+9050::Die Nachricht enth\xe4lt Fehler.'HIRMS:3:2:3+9210::Empf\xe4ngerbank nimmt nicht an SEPA Instant teil.'");
    let OrderReply::InstantDeclined(why) = classify_submit_reply(&r, true, 3) else {
        panic!()
    };
    assert!(why.starts_with("9210 "), "{why}");
    assert!(!why.contains("9050"), "{why}");
    // Only message-level codes: refused as a message, a regular transfer is not offered.
    let r = reply(
        b"HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9010::TAN-Ger\xe4t nicht bekannt.'",
    );
    assert_eq!(classify_submit_reply(&r, true, 3), OrderReply::Rejected);
    // Same reply for a regular order -> plain error.
    assert_eq!(classify_submit_reply(&r, false, 3), OrderReply::Rejected);
    // Accepted, TAN required.
    let r = reply(b"HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+0030::Auftrag empfangen - TAN erforderlich.'");
    assert_eq!(classify_submit_reply(&r, true, 3), OrderReply::Accepted);
    // Wrong PIN -> not executed, no instant decline either.
    let r = reply(b"HIRMG:2:2+9942::PIN falsch.'");
    assert_eq!(classify_submit_reply(&r, true, 3), OrderReply::Rejected);
    // Dialog abort on an instant order: may have been executed.
    let r = reply(b"HIRMG:2:2+9800::Dialog abgebrochen.'");
    assert!(matches!(
        classify_submit_reply(&r, true, 3),
        OrderReply::Unknown(_)
    ));
    // Contradictory: order segment confirmed but errors present -> unknown.
    let r = reply(b"HIRMG:2:2+9800::Dialog abgebrochen.'HIRMS:3:2:3+0020::Auftrag ausgef\xfchrt.'");
    assert!(matches!(
        classify_submit_reply(&r, true, 3),
        OrderReply::Unknown(_)
    ));
}

#[test]
fn submit_reply_reads_the_order_segment_behind_the_name_check() {
    // With HKVPP in front, the order is segment 4: its confirmation plus
    // an error elsewhere is contradictory (unknown), not a plain decline.
    let r = reply(b"HIRMG:2:2+9800::Dialog abgebrochen.'HIRMS:4:2:4+0020::Auftrag ausgef\xfchrt.'");
    assert!(matches!(
        classify_submit_reply(&r, true, 4),
        OrderReply::Unknown(_)
    ));
    // A success code for the name-check segment (3) says nothing about the order.
    let r = reply(b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+0020::ok.'HIRMS:4:2:4+9210::Abgelehnt.'");
    assert!(matches!(
        classify_submit_reply(&r, true, 4),
        OrderReply::InstantDeclined(_)
    ));
}

#[test]
fn approval_reply_never_treats_ambiguous_codes_as_not_executed() {
    // Executed.
    let r = reply(
        b"HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+0020::Auftrag ausgef\xfchrt.'",
    );
    assert_eq!(classify_approval_reply(&r, true), OrderReply::Accepted);
    // Generic codes, dialog abort, unknown order codes, transient errors:
    // the instant payment may have been executed -> unknown, both for
    // instant and regular orders.
    for raw in [
        &b"HIRMG:2:2+9050::Die Nachricht enth\xe4lt Fehler.'"[..],
        &b"HIRMG:2:2+9010::Verarbeitung nicht m\xf6glich.'"[..],
        &b"HIRMG:2:2+9800::Dialog abgebrochen.'"[..],
        &b"HIRMG:2:2+9800::Dialog abgebrochen.'HIRMS:3:2:3+9210::Auftrag abgelehnt.'"[..],
        &b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9110::Verarbeitung abgebrochen.'"[..],
        &b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9210::Abgelehnt.'HIRMS:4:2:4+9160::Unbekannt.'"[..],
    ] {
        for instant in [true, false] {
            let got = classify_approval_reply(&reply(raw), instant);
            assert!(
                matches!(got, OrderReply::Unknown(_)),
                "{:?} -> {got:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }
    // Clear order-specific rejection (9210, limit 9380) without 9800:
    // instant -> declined (user may resend as regular), regular -> error.
    for raw in [
        &b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9210::Empf\xe4ngerbank nicht erreichbar.'"[..],
        &b"HIRMG:2:2+3060::Warnungen.'HIRMS:3:2:3+9380::Betrag \xfcbersteigt Limit.'"[..],
    ] {
        let r = reply(raw);
        assert!(matches!(
            classify_approval_reply(&r, true),
            OrderReply::InstantDeclined(_)
        ));
        assert_eq!(classify_approval_reply(&r, false), OrderReply::Rejected);
    }
    // Declined in the app, wrong TAN -> not executed.
    for raw in [
        &b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9955::Auftrag abgelehnt.'"[..],
        &b"HIRMG:2:2+9050::Fehler.'HIRMS:3:2:3+9941::TAN ung\xfcltig.'"[..],
    ] {
        assert_eq!(
            classify_approval_reply(&reply(raw), true),
            OrderReply::Rejected
        );
    }
}

#[test]
fn reads_instant_formats_and_negotiates_hkipz() {
    // HIIPZS as sent by Consorsbank (purpose codes empty) and comdirect.
    let raw = b"HIIPZS:11:1:3+1+1+0+:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.09:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.03'";
    let r = reply(raw);
    assert_eq!(
        pain_formats(&r, "HIIPZS"),
        vec![
            sepa::PAIN_09_DESCRIPTOR.to_string(),
            sepa::PAIN_DESCRIPTOR.to_string()
        ]
    );
    let raw = b"HIIPZS:20:1:3+999+1+0+BENE,BONU:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.09:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.09.xsd'";
    assert_eq!(
        pain_formats(&reply(raw), "HIIPZS"),
        vec![sepa::PAIN_09_DESCRIPTOR.to_string()]
    );

    let mut c = FinTsConnector::new("76030080");
    c.learn_bpd(&reply(raw));
    assert!(c.bank_supports("HKIPZ"));
    assert_eq!(c.version("HKIPZ"), 1);
    assert_eq!(
        c.st.pain_formats["HKIPZ"],
        vec![sepa::PAIN_09_DESCRIPTOR.to_string()]
    );
    // A second BPD message adds formats instead of replacing them.
    c.learn_bpd(&reply(
        b"HIIPZS:20:1:3+999+1+0+:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.03'",
    ));
    assert_eq!(
        c.st.pain_formats["HKIPZ"],
        vec![
            sepa::PAIN_09_DESCRIPTOR.to_string(),
            sepa::PAIN_DESCRIPTOR.to_string()
        ]
    );
}

fn order_for(c: &mut FinTsConnector) {
    c.order = Some(PreparedOrder {
        seg_id: "HKCCS",
        kti: String::new(),
        descriptor: sepa::PAIN_DESCRIPTOR,
        xml: String::new(),
        instant: false,
        recipient_name: "Erika Musterfrau".into(),
        recipient_iban: "DE89370400440532013000".into(),
        batch: None,
        debit_layout: None,
        standing: None,
    });
}

#[test]
fn reads_vop_parameters_from_bpd() {
    // HIVPPS as sent by comdirect, plus a DK code: the name check covers HK orders only.
    let raw =
        b"HIVPPS:7:1:3+1+1+0+20:J:S:N:N:sepade.pain.002.001.10.xsd:HKIPZ:HKCUI:HKCCS:HKCDE:DKKKU'";
    let mut c = FinTsConnector::new("20041111");
    c.learn_bpd(&reply(raw));
    assert_eq!(c.st.vop_format, "sepade.pain.002.001.10.xsd");
    assert_eq!(c.st.vop_orders, vec!["HKIPZ", "HKCUI", "HKCCS", "HKCDE"]);
    // Consorsbank sends no HIVPPS: no name check.
    let c = FinTsConnector::new("76030080");
    assert!(c.st.vop_format.is_empty());
}

#[test]
fn reads_batch_parameters_and_builds_hkccm() {
    let raw = b"HICCMS:12:1:3+1+1+0+500:J:J:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.09'";
    let mut c = FinTsConnector::new("20041111");
    c.learn_bpd(&reply(raw));
    assert_eq!(
        c.st.batch_params,
        Some(BatchParams {
            max_count: 500,
            sum_required: true,
            single_booking_allowed: true
        })
    );
    assert_eq!(
        c.st.pain_formats["HKCCM"],
        vec![sepa::PAIN_09_DESCRIPTOR.to_string()]
    );
    order_for(&mut c);
    if let Some(o) = c.order.as_mut() {
        o.seg_id = "HKCCM";
        o.batch = Some((123_450, true));
    }
    let text = String::from_utf8_lossy(&c.order_payload(Vop::None).unwrap().concat()).to_string();
    assert!(text.contains("HKCCM:3:"), "{text}");
    assert!(text.contains("+1234,50:EUR+J+"), "{text}");
    // Without the BPD flags neither optional field is sent.
    c.st.batch_params = Some(BatchParams::default());
    let text = String::from_utf8_lossy(&c.order_payload(Vop::None).unwrap().concat()).to_string();
    assert!(!text.contains("EUR+"), "{text}");
}

#[test]
fn standing_order_limits_come_from_the_stored_state() {
    use crate::models::StandingOrderAction as A;
    let raw = b"HICDES:12:1:3+1+1+0+1:2:90:010203:00:00:0'\
                HICDNS:13:1:3+1+1+0+1:2:90:J:J:J:J:J:J:J:J:J:010612:010515:00:135'";
    let mut c = FinTsConnector::new("20041111");
    c.learn_bpd(&reply(raw));
    let state = crate::secret::SecretJson::encode(&c.st).unwrap();
    let create = standing_limits_from_state(&state, A::Create).unwrap();
    assert_eq!((create.min_days_ahead, create.max_days_ahead), (2, 90));
    assert_eq!(create.months, [1, 2, 3]);
    assert!(create.days_of_month.is_empty() && create.weeks.is_empty());
    assert!(create.weekdays.is_empty(), "0 = every weekday");
    let change = standing_limits_from_state(&state, A::Change).unwrap();
    assert_eq!(change.months, [1, 6, 12]);
    assert_eq!(change.days_of_month, [1, 5, 15]);
    assert_eq!(change.weekdays, [1, 3, 5]);
    assert!(standing_limits_from_state(&state, A::Delete).is_none());
    // Not a FinTS state, or none of the parameters seen yet.
    assert!(standing_limits_from_state(&serde_json::json!({}).into(), A::Create).is_none());
}

#[test]
fn reads_standing_order_parameters_and_builds_the_three_orders() {
    let raw = b"HICDES:12:1:3+1+1+0+1:2:90:010203:00:00:0'\
                HICDNS:13:1:3+1+1+0+1:2:90:J:J:J:J:J:J:J:J:J:010203:00:00:0'\
                HICDLS:14:2:3+1+1+0+1:90:J:J'";
    let mut c = FinTsConnector::new("20041111");
    c.learn_bpd(&reply(raw));
    assert!(c.bank_supports("HKCDE") && c.bank_supports("HKCDN") && c.bank_supports("HKCDL"));
    assert_eq!(c.version("HKCDL"), 2);
    let create = c.st.standing_params.create.clone().unwrap();
    assert_eq!(
        create,
        standing_order::parse_create_rules(
            &syntax::parse_response(b"HICDES:12:1:3+1+1+0+1:2:90:010203:00:00:0'").unwrap()[0]
        )
    );
    let change = c.st.standing_params.change.clone().unwrap();
    assert!(format!("{change:?}").contains("010203"));

    let job = |action, order_id: &str, last: Option<&str>| crate::connectors::StandingOrderJob {
        action,
        source_iban: "DE02120300000000202051".into(),
        source_owner: "A".into(),
        order_id: order_id.into(),
        recipient_name: "Vermieter".into(),
        recipient_iban: "DE89370400440532013000".into(),
        recipient_bic: None,
        amount_cents: 85_000,
        purpose: "Miete".into(),
        first_date: "2026-12-01".into(),
        last_date: last.map(str::to_string),
        time_unit: "M".into(),
        interval: 1,
        exec_day: 1,
    };
    let payload = |c: &mut FinTsConnector,
                   seg: &'static str,
                   j: &crate::connectors::StandingOrderJob,
                   v: u32| {
        order_for(c);
        let with_time = seg == "HKCDL" && v >= 2;
        let o = c.order.as_mut().unwrap();
        o.seg_id = seg;
        o.xml = "<x/>".into();
        o.standing = Some(standing_order::StandingTail {
            order_id: (j.action != crate::models::StandingOrderAction::Create)
                .then(|| j.order_id.clone()),
            schedule: standing_order::schedule_components(j, with_time),
        });
        String::from_utf8_lossy(&c.order_payload(Vop::None).unwrap().concat()).to_string()
    };
    use crate::models::StandingOrderAction as A;
    let text = payload(&mut c, "HKCDE", &job(A::Create, "", None), 1);
    assert!(text.contains("+@4@<x/>+20261201:M:1:1'"), "{text}");
    let text = payload(
        &mut c,
        "HKCDN",
        &job(A::Change, "A1", Some("2027-11-01")),
        1,
    );
    assert!(
        text.contains("+@4@<x/>++A1+20261201:M:1:1:20271101'"),
        "{text}"
    );
    let text = payload(&mut c, "HKCDL", &job(A::Delete, "A1", None), 2);
    assert!(text.contains("+@4@<x/>++A1+20261201:M:1:1'"), "{text}");
    let text = payload(
        &mut c,
        "HKCDL",
        &job(A::Delete, "A1", Some("2027-11-01")),
        2,
    );
    assert!(text.contains("++A1+20261201:M:1:1::20271101'"), "{text}");
}

#[test]
fn reads_direct_debit_parameters_and_formats() {
    let raw = b"HIDMES:12:1:3+1+1+0+2:30:5:30:360:J:N:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.008.003.02'";
    let mut c = FinTsConnector::new("20041111");
    c.learn_bpd(&reply(raw));
    assert_eq!(
        c.st.debit_params["HKDME"],
        DebitParams {
            min_days_recurring: 2,
            max_days_recurring: 30,
            min_days_first: 5,
            max_days_first: 30,
            max_count: 360,
            sum_required: true,
            single_booking_allowed: false,
        }
    );
    assert_eq!(
        c.st.pain_formats["HKDME"],
        vec![pain008::PAIN008_02_DESCRIPTOR.to_string()]
    );
}

#[test]
fn debit_lead_time_is_checked_per_sequence() {
    use pain008::SequenceType::*;
    let p = DebitParams {
        min_days_recurring: 2,
        max_days_recurring: 30,
        min_days_first: 5,
        max_days_first: 30,
        ..Default::default()
    };
    let d = |s: &str| jiff::civil::Date::strptime("%Y-%m-%d", s).unwrap();
    let today = d("2026-11-02");
    assert!(check_debit_lead_time(&p, Recurring, today, d("2026-11-04")).is_ok());
    assert!(check_debit_lead_time(&p, First, today, d("2026-11-04")).is_err());
    let e = check_debit_lead_time(&p, First, today, d("2026-11-04")).unwrap_err();
    assert!(e.to_string().contains("07.11.2026"), "{e}");
    assert!(check_debit_lead_time(&p, OneOff, today, d("2027-03-01")).is_err());
    // 30 days may be TARGET days (about 42 calendar days): not rejected
    assert!(check_debit_lead_time(&p, OneOff, today, d("2026-12-10")).is_ok());
    // unusable parameters never block
    let junk = DebitParams::default();
    assert!(check_debit_lead_time(&junk, First, today, d("2026-11-02")).is_ok());
}

#[test]
fn builds_hkdme_with_the_banks_layout() {
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    if let Some(o) = c.order.as_mut() {
        o.seg_id = "HKDME";
        o.batch = Some((5_000, false));
        o.debit_layout = Some((true, false));
    }
    let text = String::from_utf8_lossy(&c.order_payload(Vop::None).unwrap().concat()).to_string();
    assert!(text.contains("HKDME:3:"), "{text}");
    assert!(text.contains("+50,00:EUR+"), "{text}");
    assert!(
        !text.contains(":EUR+J") && !text.contains(":EUR+N"),
        "{text}"
    );
}

#[test]
fn polling_sends_only_hkvpp_without_order_or_hktan() {
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    c.st.vop_format = "urn:iso:std:iso:20022:tech:xsd:pain.002.001.14".into();
    let text = |p: Vec<Vec<u8>>| String::from_utf8_lossy(&p.concat()).to_string();
    let first = text(c.order_payload(Vop::Check).unwrap());
    assert!(first.contains("HKVPP") && first.contains("HKCCS") && first.contains("HKTAN"));
    let poll = text(
        c.order_payload(Vop::Poll {
            polling_id: b"POLL-1".to_vec(),
            touchdown: Some("TD1".into()),
        })
        .unwrap(),
    );
    assert!(poll.contains("HKVPP") && poll.contains("@6@POLL-1") && poll.contains("TD1"));
    for seg in ["HKCCS", "HKIPZ", "HKCSE", "HKTAN"] {
        assert!(!poll.contains(seg), "{seg} in {poll}");
    }
}

#[test]
fn worst_vop_result_wins_and_bank_texts_are_cleaned() {
    assert_eq!(worst_vop_code(&["RCVC", "... RVNM ..."]), "RVNM");
    assert_eq!(worst_vop_code(&["", "RCVC RVMC"]), "RVMC");
    assert_eq!(worst_vop_code(&["RCVC", "PDNG"]), "PDNG");
    assert_eq!(worst_vop_code(&["RCVC"]), "RCVC");
    assert_eq!(worst_vop_code(&["", ""]), "");
    let dirty = format!("Max\u{0}\n  Muster\u{7}{}", "x".repeat(100));
    let clean = clean_bank_text(&dirty, VOP_NAME_MAX);
    assert_eq!(clean.chars().count(), VOP_NAME_MAX);
    assert!(clean.starts_with("Max Muster") && !clean.chars().any(|c| c.is_control()));
}

#[test]
fn bank_notice_loses_html_tags_but_keeps_plain_angle_brackets() {
    assert_eq!(
        clean_bank_text(
            "Name <b>stimmt nicht</b> überein.<br/>Bitte prüfen",
            VOP_NAME_MAX
        ),
        "Name stimmt nicht überein. Bitte prüfen"
    );
    assert_eq!(
        clean_bank_text("Betrag < 5 und > 3", VOP_NAME_MAX),
        "Betrag < 5 und > 3"
    );
}

/// Result code of a HIVPP whose only content is this status report.
fn code_of(report: &str) -> String {
    let seg = format!(
        "HIVPP:5:1:3+@4@ABCD+++urn+@{}@{}++Hinweis'",
        report.len(),
        report
    );
    vop_result_code(reply(seg.as_bytes()).first("HIVPP").unwrap())
}

#[test]
fn vop_report_statistics_and_legend_are_not_results() {
    // Shape of Postbank's report (December 2026): the transaction matched, but
    // the statistics list every status with its count and AddtlInf explains them.
    let report = "<Document xmlns=\"urn:iso:std:iso:20022:tech:xsd:pain.002.001.10\"><CstmrPmtStsRpt>\
<OrgnlGrpInfAndSts><NbOfTxsPerSts><DtldNbOfTxs>1</DtldNbOfTxs><DtldSts>RCVC</DtldSts></NbOfTxsPerSts>\
<NbOfTxsPerSts><DtldNbOfTxs>0</DtldNbOfTxs><DtldSts>RVMC</DtldSts></NbOfTxsPerSts>\
<NbOfTxsPerSts><DtldNbOfTxs>0</DtldNbOfTxs><DtldSts>RVNM</DtldSts></NbOfTxsPerSts>\
<NbOfTxsPerSts><DtldNbOfTxs>0</DtldNbOfTxs><DtldSts>RVNA</DtldSts></NbOfTxsPerSts>\
<StsRsnInf><AddtlInf>RVNM</AddtlInf><AddtlInf>Bei RVMC oder RVNA bitte pruefen</AddtlInf></StsRsnInf></OrgnlGrpInfAndSts>\
<OrgnlPmtInfAndSts><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts></OrgnlPmtInfAndSts></CstmrPmtStsRpt></Document>";
    let read = report_statuses(report).unwrap();
    assert_eq!(read.codes, vec!["RCVC".to_string()]);
    assert!(read.certain);
    let seg = format!(
        "HIVPP:5:1:3+@4@ABCD+++urn+@{}@{}++Hinweis'",
        report.len(),
        report
    );
    let r = reply(seg.as_bytes());
    assert_eq!(vop_result_code(r.first("HIVPP").unwrap()), "RCVC");
    // A mismatch among several transactions still wins, also with a namespace prefix.
    let read = report_statuses(
        "<p:TxSts xmlns:p=\"urn:x\">RCVC</p:TxSts><p:TxSts xmlns:p=\"urn:x\"> RVNM </p:TxSts>",
    )
    .unwrap();
    assert_eq!(read.codes, vec!["RCVC".to_string(), "RVNM".to_string()]);
    assert!(read.certain);
    // No transaction status: the group status counts.
    let read = report_statuses("<GrpSts>RVMC</GrpSts><DtldSts>RVNM</DtldSts>").unwrap();
    assert_eq!(read.codes, vec!["RVMC".to_string()]);
    // A group status that contradicts a transaction status counts as well.
    assert_eq!(code_of("<GrpSts>RVNM</GrpSts><TxSts>RCVC</TxSts>"), "RVNM");
    // Forms a plain search would miss must not turn into a match.
    assert_eq!(
        code_of("<TxSts>RCVC</TxSts><TxSts><![CDATA[RVNM]]></TxSts>"),
        "RVNM"
    );
    assert_eq!(
        code_of("<TxSts>RCVC</TxSts><TxSts xmlns=\"urn:x\">RVNM</TxSts>"),
        "RVNM"
    );
    assert_eq!(
        code_of("<TxSts>RCVC</TxSts><p_1:TxSts>RVNM</p_1:TxSts>"),
        "RVNM"
    );
    assert_eq!(code_of("<TxSts>RCVC</TxSts><TxSts >rvnm</TxSts >"), "RVNM");
    // A character reference is read as what it stands for.
    assert_eq!(
        code_of("<TxSts>RCVC</TxSts><TxSts>RV&#78;M</TxSts>"),
        "RVNM"
    );
    // Empty or unknown: not checked, never a match.
    assert_eq!(code_of("<TxSts>RCVC</TxSts><TxSts></TxSts>"), "RVNA");
    assert_eq!(code_of("<TxSts>RCVC</TxSts><TxSts/>"), "RVNA");
    assert_eq!(code_of("<TxSts>NOT_RCVC</TxSts>"), "RVNA");
    // A commented-out status is no status.
    assert_eq!(
        code_of("<GrpSts>RVNM</GrpSts><!-- <TxSts>RCVC</TxSts> -->"),
        "RVNM"
    );
    assert_eq!(code_of("<TxSts>RCVC</TxSts>"), "RCVC");
    // Nothing recognisable: a negative code anywhere counts, a match never.
    let seg = "HIVPP:5:1:3+@4@ABCD++++@13@xx RVNM RCVC '";
    assert_eq!(
        vop_result_code(reply(seg.as_bytes()).first("HIVPP").unwrap()),
        "RVNM"
    );
    let seg = "HIVPP:5:1:3+@4@ABCD++++@11@RCVC passt '";
    assert_eq!(
        vop_result_code(reply(seg.as_bytes()).first("HIVPP").unwrap()),
        "RVNA"
    );
}

#[test]
fn vop_report_is_parsed_not_searched() {
    // CDATA with "<!--" inside must not hide what follows.
    assert_eq!(
        code_of(
            "<GrpSts>RCVC</GrpSts><AddtlInf><![CDATA[Hinweis <!--]]></AddtlInf><TxSts>RVNM</TxSts>"
        ),
        "RVNM"
    );
    // Truncated report: never a match.
    assert_eq!(
        code_of(
            "<Document><CstmrPmtStsRpt><OrgnlPmtInfAndSts><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts><TxInfAndSts><TxSt"
        ),
        "RVNA"
    );
    // Character references are resolved: the group status really is RVNM.
    assert_eq!(
        code_of("<GrpSts>RV&#78;M</GrpSts><TxSts>RCVC</TxSts>"),
        "RVNM"
    );
    // An empty or unknown group status is not a match.
    assert_eq!(code_of("<GrpSts></GrpSts><TxSts>RCVC</TxSts>"), "RVNA");
    assert_eq!(code_of("<GrpSts>XYZW</GrpSts><TxSts>RCVC</TxSts>"), "RVNA");
    // Ordinary pain.002 vocabulary in the group status is no reason for doubt.
    assert_eq!(code_of("<GrpSts>ACCP</GrpSts><TxSts>RCVC</TxSts>"), "RCVC");
    // Free text, comments and zero-count statistics are not results.
    assert_eq!(
        code_of("<TxSts>RVNA</TxSts><AddtlInf>RCVC bedeutet Treffer</AddtlInf>"),
        "RVNA"
    );
    assert_eq!(
        code_of("<!-- <TxSts>RCVC</TxSts> --><GrpSts>PART</GrpSts>"),
        "RVNA"
    );
    // Statistics that count a mismatch: it wins over a single matched transaction.
    assert_eq!(
        code_of(
            "<OrgnlNbOfTxs>2</OrgnlNbOfTxs><NbOfTxsPerSts><DtldNbOfTxs>1</DtldNbOfTxs><DtldSts>RVNM</DtldSts></NbOfTxsPerSts><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts>"
        ),
        "RVNM"
    );
    // Two statuses in one transaction and none in the other: the count adds up,
    // the second transaction still has no result (Codex 21.12.2026).
    assert_eq!(
        code_of(
            "<OrgnlNbOfTxs>2</OrgnlNbOfTxs><TxInfAndSts><TxSts>RCVC</TxSts><TxSts>RCVC</TxSts></TxInfAndSts><TxInfAndSts></TxInfAndSts>"
        ),
        "RVNA"
    );
    // Fewer statuses than announced transactions: not certain.
    assert_eq!(
        code_of("<OrgnlNbOfTxs>2</OrgnlNbOfTxs><TxSts>RCVC</TxSts>"),
        "RVNA"
    );
    // A counted status that is unknown or empty leaves a result open.
    assert_eq!(
        code_of(
            "<TxSts>RCVC</TxSts><NbOfTxsPerSts><DtldNbOfTxs>1</DtldNbOfTxs><DtldSts>XYZW</DtldSts></NbOfTxsPerSts>"
        ),
        "RVNA"
    );
    assert_eq!(
        code_of(
            "<TxSts>RCVC</TxSts><NbOfTxsPerSts><DtldNbOfTxs>1</DtldNbOfTxs><DtldSts></DtldSts></NbOfTxsPerSts>"
        ),
        "RVNA"
    );
    // ... with count zero it says nothing.
    assert_eq!(
        code_of(
            "<TxSts>RCVC</TxSts><NbOfTxsPerSts><DtldNbOfTxs>0</DtldNbOfTxs><DtldSts>XYZW</DtldSts></NbOfTxsPerSts>"
        ),
        "RCVC"
    );
    // Each payment block is compared with its own count: a surplus in one
    // block does not hide a missing status in another.
    assert_eq!(
        code_of(
            "<OrgnlPmtInfAndSts><OrgnlNbOfTxs>2</OrgnlNbOfTxs><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts></OrgnlPmtInfAndSts>\
<OrgnlPmtInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts></OrgnlPmtInfAndSts>"
        ),
        "RVNA"
    );
    assert_eq!(
        code_of(
            "<OrgnlPmtInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts></OrgnlPmtInfAndSts>\
<OrgnlPmtInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs></OrgnlPmtInfAndSts>"
        ),
        "RVNA"
    );
    assert_eq!(
        code_of(
            "<OrgnlGrpInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs></OrgnlGrpInfAndSts><OrgnlPmtInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs><TxInfAndSts><TxSts>RCVC</TxSts></TxInfAndSts></OrgnlPmtInfAndSts>"
        ),
        "RCVC"
    );
    // Statistics with a neutral group status and no transaction status: aggregate
    // evidence only, never a match.
    assert_eq!(
        code_of(
            "<OrgnlGrpInfAndSts><OrgnlNbOfTxs>1</OrgnlNbOfTxs><GrpSts>ACCP</GrpSts><NbOfTxsPerSts><DtldNbOfTxs>1</DtldNbOfTxs><DtldSts>RCVC</DtldSts></NbOfTxsPerSts></OrgnlGrpInfAndSts>"
        ),
        "RVNA"
    );
    // EVPE counts only as an exact code.
    let seg = "HIVPP:5:1:3+@4@ABCD+++++DE89370400440532013000::::NOT_RCVC'";
    assert_eq!(
        vop_result_code(reply(seg.as_bytes()).first("HIVPP").unwrap()),
        "RVNA"
    );
}

#[test]
fn submit_reply_with_pending_approval_is_unknown() {
    // 9050 next to "please approve": the bank may have taken the order.
    let r = reply(b"HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:5+3955::Auftrag empfangen - Bitte freigeben.'");
    assert!(matches!(
        classify_submit_reply(&r, true, 4),
        OrderReply::Unknown(_)
    ));
    assert!(matches!(
        classify_submit_reply(&r, false, 4),
        OrderReply::Unknown(_)
    ));
    // A direct-debit group keeps the refusal: the collection run stops and
    // keeps its files to resume the unsent groups.
    assert_eq!(
        classify_submit_reply_for(&r, false, true, 4),
        OrderReply::Rejected
    );
}

#[test]
fn evaluates_vop_results() {
    // Close match: bank reports the holder's name and a notice.
    let r = reply(b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:4+3945::Freigabe ohne VOP-Best\xe4tigung nicht m\xf6glich.'HIVPP:5:1:3+@8@VOPID123+++++DE89370400440532013000::Erika Mustermann::RVMC+Trotzdem freigeben??'");
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    let check = c.evaluate_payee(&r).unwrap();
    assert_eq!(check.result, PayeeMatch::CloseMatch);
    assert_eq!(check.bank_name.as_deref(), Some("Erika Mustermann"));
    assert_eq!(check.entered_name, "Erika Musterfrau");
    assert_eq!(check.notice.as_deref(), Some("Trotzdem freigeben?"));
    assert_eq!(c.vop_id.as_deref(), Some(&b"VOPID123"[..]));
    assert!(!c.vop_with_tan);
    assert_eq!(c.hkvpa(3).unwrap(), b"HKVPA:3:1+@8@VOPID123'".to_vec());

    // Match without 3945: go on to the approval, HKVPA with the TAN.
    let r = reply(b"HIRMG:2:2+0010::OK.'HIVPP:5:1:3+@4@ABCD+++++DE89370400440532013000::::RCVC'");
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert!(c.evaluate_payee(&r).is_none());
    assert!(c.vop_with_tan);

    // Pending (polling ID, no result) is reported as "not possible".
    let r = reply(b"HIVPP:6:1:3+++@36@6b1a5ec1-9af5-4398-b0da-6526cbf210dd+++++2'");
    let h = r.first("HIVPP").unwrap();
    assert_eq!(vop_result_code(h), "");
    assert_eq!(h.binary(3).map(|b| b.len()), Some(36));
    assert_eq!(h.get(8, 0), "2");
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert_eq!(
        c.evaluate_payee(&r).unwrap().result,
        PayeeMatch::NotPossible
    );

    // No HIVPP at all: continue without a check.
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert!(c.evaluate_payee(&reply(b"HIRMG:2:2+0010::OK.'")).is_none());
}

#[test]
fn match_with_3091_needs_no_hkvpa() {
    // 3091 "VOP-Ausführungsauftrag nicht benötigt": the challenge is simply answered.
    let r = reply(
        b"HIRMG:2:2+0010::OK.'HIRMS:3:2:3+3091::VOP-Ausfuehrungsauftrag nicht benoetigt.'HIVPP:5:1:3+@4@ABCD+++++DE89370400440532013000::::RCVC'",
    );
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert!(c.evaluate_payee(&r).is_none());
    assert!(!c.vop_with_tan);
}

/// HKVPP + HKCCS + HKTAN answered with 3091 (no HKVPA needed) and 3955
/// (approval in the app); HIVPP carries only the VOP-ID (#1507).
const APP_APPROVAL_3091: &[u8] = b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3091::VOP-Ausfuehrungsauftrag nicht benoetigt.'HIRMS:4:2:5+3955::Auftrag empfangen - Bitte Auftrag in Ihrer App freigeben.'HIVPP:5:1:3+@8@VOPID123'";

#[test]
fn a_3091_without_result_reports_no_deviation() {
    // FinTS VOP 1.02, E.8.1: a deviation always comes with 3945 (and 3090), and
    // 3091 means no HKVPA is needed. HIVPP without a result is allowed
    // (C.10.7.1.1). So: no name-check dialog, the order's challenge is answered.
    let r = reply(APP_APPROVAL_3091);
    assert!(reports_no_deviation(&r));
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert!(c.evaluate_payee(&r).is_none());
    assert!(!c.vop_with_tan);
    assert_eq!(c.vop_id.as_deref(), Some(&b"VOPID123"[..]));
}

#[test]
fn a_missing_result_without_3091_still_asks_the_user() {
    // No 3091: the bank has not said that nothing is needed.
    let r = reply(b"HIRMG:2:2+3060::Hinweise.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'HIVPP:5:1:3+@8@VOPID123'");
    assert!(!reports_no_deviation(&r));
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    let check = c.evaluate_payee(&r).unwrap();
    assert_eq!(check.result, PayeeMatch::NotPossible);
}

#[test]
fn a_missing_result_with_3945_or_3090_still_asks_the_user() {
    // 3945: the bank wants the confirmation, whatever HIVPP says.
    let with_3945 = reply(
        b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3945::Freigabe ohne VOP-Bestaetigung nicht moeglich.+3091::nicht benoetigt.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'HIVPP:5:1:3+@8@VOPID123'",
    );
    assert!(!reports_no_deviation(&with_3945));
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    assert_eq!(
        c.evaluate_payee(&with_3945).unwrap().result,
        PayeeMatch::NotPossible
    );

    // 3090 ("check the result") with the explanatory text, which must be shown.
    let with_3090 = reply(
        b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3090::Ergebnis Namensabgleich pruefen.+3091::nicht benoetigt.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'HIVPP:5:1:3+@8@VOPID123++++++Bitte pruefen'",
    );
    assert!(!reports_no_deviation(&with_3090));
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    let check = c.evaluate_payee(&with_3090).unwrap();
    assert_eq!(check.result, PayeeMatch::NotPossible);
    assert_eq!(check.notice.as_deref(), Some("Bitte pruefen"));
}

#[test]
fn a_match_with_3090_still_asks_the_user() {
    // 3090 asks to check the result: the user sees it, also when the report
    // states a match (here written with a character reference).
    let report = "<TxSts>RC&#86;C</TxSts>";
    let raw = format!(
        "HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3090::Ergebnis Namensabgleich pruefen.'HIVPP:5:1:3+@8@VOPID123+++urn+@{}@{}++Bitte pruefen'",
        report.len(),
        report
    );
    let r = reply(raw.as_bytes());
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    let check = c.evaluate_payee(&r).unwrap();
    assert_eq!(check.result, PayeeMatch::Match);
    assert_eq!(check.notice.as_deref(), Some("Bitte pruefen"));
}

#[test]
fn a_pending_result_keeps_polling_even_if_the_report_is_incomplete() {
    // PDNG stated, one of two announced statuses missing: the result code is
    // RVNA (never a match), but the bank is still working on it.
    let report = "<OrgnlNbOfTxs>2</OrgnlNbOfTxs><TxSts>PDNG</TxSts>";
    let raw = format!(
        "HIVPP:5:1:3+@8@VOPID123++@4@POLL+urn+@{}@{}'",
        report.len(),
        report
    );
    let r = reply(raw.as_bytes());
    let h = r.first("HIVPP").unwrap();
    assert_eq!(vop_result_code(h), "RVNA");
    assert!(vop_pending(h));
    // A negative result ends the wait.
    let report = "<TxSts>PDNG</TxSts><TxSts>RVNM</TxSts>";
    let raw = format!(
        "HIVPP:5:1:3+@8@VOPID123++@4@POLL+urn+@{}@{}'",
        report.len(),
        report
    );
    let r = reply(raw.as_bytes());
    assert!(!vop_pending(r.first("HIVPP").unwrap()));
    // No PDNG: nothing to wait for.
    let r = reply(b"HIVPP:5:1:3+@8@VOPID123+++++DE89370400440532013000::::RCVC'");
    assert!(!vop_pending(r.first("HIVPP").unwrap()));
}

#[test]
fn a_reported_result_next_to_3091_still_asks_the_user() {
    // A result the bank does report is never skipped because of 3091.
    for code in ["RVNA", "RVMC", "RVNM", "PDNG"] {
        let raw = format!(
            "HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3091::nicht benoetigt.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'HIVPP:5:1:3+@8@VOPID123+++++DE89370400440532013000::::{code}'"
        );
        let r = reply(raw.as_bytes());
        let mut c = FinTsConnector::new("20041111");
        order_for(&mut c);
        assert!(c.evaluate_payee(&r).is_some(), "{code}");
    }
}

#[tokio::test]
async fn confirming_a_negative_result_after_3091_resends_nothing() {
    // The order is already with the bank (3091 + 3955): "send anyway" must
    // continue that challenge. HKVPA + HKCCS + HKTAN again was rejected with
    // 9010 on the order.
    let r = reply(
        b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3091::VOP-Ausfuehrungsauftrag nicht benoetigt.'HIRMS:4:2:5+3955::Auftrag empfangen - Bitte Auftrag in Ihrer App freigeben.'HIVPP:5:1:3+@8@VOPID123+++++DE89370400440532013000::::RVNA'",
    );
    let mut c = FinTsConnector::new("20041111");
    order_for(&mut c);
    let check = c.evaluate_payee(&r).unwrap();
    assert_eq!(check.result, PayeeMatch::NotPossible);
    c.keep_challenge_on_3091(&r, false).unwrap();
    assert!(!c.vop_with_tan);
    assert!(c.vop_resume.is_some());
    c.vop_pending = Some(check.result);

    // The connector has no URL: any message sent here would fail the call.
    let phase = c.confirm_payee(&test_ctx()).await.unwrap();
    assert!(matches!(phase, Phase::Challenge(_)), "{phase:?}");
    assert!(c.vop_resume.is_none());
    // A second confirmation is refused, as before.
    assert!(c.confirm_payee(&test_ctx()).await.is_err());
}

#[test]
fn the_3091_challenge_is_only_kept_when_the_reply_carries_it() {
    let with_3091 = reply(
        b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3091::nicht benoetigt.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'",
    );
    // After polling the last reply answers a bare HKVPP: nothing to keep.
    let mut c = FinTsConnector::new("20041111");
    c.keep_challenge_on_3091(&with_3091, true).unwrap();
    assert!(c.vop_resume.is_none());
    // 3945 (confirmation needed): HKVPA + order are sent again, nothing to keep.
    let confirm = reply(
        b"HIRMG:2:2+3060::Hinweise.'HIRMS:3:2:3+3945::Freigabe ohne VOP-Bestaetigung nicht moeglich.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'",
    );
    c.keep_challenge_on_3091(&confirm, false).unwrap();
    assert!(c.vop_resume.is_none());
    // No 3091: unchanged.
    let plain = reply(b"HIRMG:2:2+3060::Hinweise.'HIRMS:4:2:5+3955::Bitte in der App freigeben.'");
    c.keep_challenge_on_3091(&plain, false).unwrap();
    assert!(c.vop_resume.is_none());
    // A new order forgets what the previous one kept.
    c.keep_challenge_on_3091(&with_3091, false).unwrap();
    assert!(c.vop_resume.is_some());
    c.begin_order();
    assert!(c.vop_resume.is_none());
}

#[test]
fn transfer_errors_name_the_rejected_segment() {
    // Berliner Sparkasse, second message: HKVPA (#3) is fine, the order (#4) is not.
    let r = BankReply {
        segments: Vec::new(),
        codes: vec![
            (
                "9050".into(),
                None,
                "Die Nachricht enthält Fehler.".into(),
                vec![],
            ),
            ("0020".into(), Some(3), "In Ordnung.".into(), vec![]),
            ("9010".into(), Some(4), "Systemfehler".into(), vec![]),
        ],
        sent: HashMap::from([(3, "HKVPA".to_string()), (4, "HKCCS".to_string())]),
    };
    match r.check_transfer() {
        Err(CoreError::Bank { code, message }) => {
            assert_eq!(code, "9050");
            assert!(message.contains("9010"), "{message}");
            assert!(message.contains("[HKCCS #4]"), "{message}");
            assert!(!message.contains("HKVPA"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn builds_hkcaz_with_escaped_camt_urn() {
    let mut c = FinTsConnector::new("52090000");
    c.st.versions.insert("HKCAZ".into(), vec![1]);
    let acc = SepaAccount {
        iban: "DE44520900000012345601".into(),
        bic: "GENODE51KS1".into(),
        account_number: String::new(),
        sub_account: String::new(),
        blz: "52090000".into(),
        full_kti: false,
    };
    let seg = c.hkcaz(
        &acc,
        "urn:iso:std:iso:20022:tech:xsd:camt.052.001.08",
        "20260801",
        "20261109",
        None,
    );
    let text = String::from_utf8(seg.clone()).unwrap();
    assert!(text.starts_with("HKCAZ:3:1+DE44520900000012345601:GENODE51KS1+urn?:iso?:std?:iso?:20022?:tech?:xsd?:camt.052.001.08+N+20260801+20261109'"), "{text}");
    let parsed = syntax::parse(&seg).unwrap();
    assert_eq!(
        parsed[0].get(2, 0),
        "urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"
    );
}

#[test]
fn builds_hkwpd_for_depot_with_touchdown() {
    let acc = SepaAccount {
        iban: String::new(),
        bic: String::new(),
        account_number: "1234567".into(),
        sub_account: String::new(),
        blz: "12030000".into(),
        full_kti: false,
    };
    assert_eq!(
        FinTsConnector::hkwpd(6, &acc, None),
        b"HKWPD:3:6+1234567::280:12030000'".to_vec()
    );
    assert_eq!(
        FinTsConnector::hkwpd(5, &acc, Some("P:2")),
        b"HKWPD:3:5+1234567::280:12030000++++P?:2'".to_vec()
    );
}

#[test]
fn hktan_uses_negotiated_version() {
    let mut c = FinTsConnector::new("52090000");
    c.st.versions.insert("HKTAN".into(), vec![6]);
    let seg = String::from_utf8(c.hktan_process4(5, "HKIDN")).unwrap();
    assert!(seg.starts_with("HKTAN:5:6+4+HKIDN"), "{seg}");
}

#[test]
fn loan_sub_accounts_get_distinct_labels() {
    let mk = |sub: &str| SepaAccount {
        iban: String::new(),
        bic: String::new(),
        account_number: "0098765400".into(),
        sub_account: sub.into(),
        blz: "52090000".into(),
        full_kti: false,
    };
    assert_ne!(account_label(&mk("01")), account_label(&mk("02")));
    assert_eq!(account_label(&mk("")), "0098765400");
}

#[test]
fn transfers_use_the_dk_profile_when_the_bank_lists_only_that() {
    // #1792: comdirect lists only pain.001.003.03 for HKCCS; the .001.03 we sent is not among
    // its formats ("Sepa-Format nicht mehr gültig"), and .001.09 is answered with 9110.
    let mut c = FinTsConnector::new("20041111");
    c.st.pain_formats.insert(
        "HKCCS".into(),
        vec![sepa::PAIN_DK_03_DESCRIPTOR.to_string()],
    );
    let v = c.pain_version("HKCCS");
    assert_eq!(v, Some(sepa::PainVersion::V03Dk));
    assert!(v.unwrap().descriptor().ends_with("pain.001.003.03"));
}

#[test]
fn transfers_use_pain_09_whenever_the_bank_offers_it() {
    // comdirect offers both and rejects .03 ("Sepa-Format nicht mehr gültig").
    let mut c = FinTsConnector::new("20041111");
    let both = vec![
        sepa::PAIN_DESCRIPTOR.to_string(),
        sepa::PAIN_09_DESCRIPTOR.to_string(),
    ];
    c.st.pain_formats.insert("HKCCS".into(), both);
    assert_eq!(c.pain_version("HKCCS"), Some(sepa::PainVersion::V09));
    c.st.pain_formats
        .insert("HKCCS".into(), vec![sepa::PAIN_DESCRIPTOR.to_string()]);
    assert_eq!(c.pain_version("HKCCS"), Some(sepa::PainVersion::V03));
    c.st.pain_formats.remove("HKCCS");
    assert_eq!(c.pain_version("HKCCS"), Some(sepa::PainVersion::V03));
}

#[test]
fn a_clearly_rejected_order_is_not_left_as_submitted() {
    // comdirect's reply to HKVPP + HKCCS + HKTAN with an outdated format:
    // the order was refused before any approval, so the session must
    // report the error, not "status unclear".
    let mut c = FinTsConnector::new("20041111");
    c.order_submitted = true;
    let r = reply(
        b"HIRMG:2:2+9050::Die Nachricht enthaelt Fehler.'HIRMS:3:2:3+9210::VOP-Auftrag ungueltig.'HIRMS:4:2:4+9210::Sepa-Format nicht mehr g\xfcltig.'",
    );
    let err = c.reject_or_stop(&r).unwrap_err();
    assert!(matches!(err, CoreError::Bank { .. }));
    assert!(!c.order_submitted());
}

#[test]
fn fints_date_needs_eight_ascii_digits() {
    assert_eq!(fints_date("20261107").as_deref(), Some("2026-11-07"));
    assert_eq!(fints_date("202ä1107"), None); // 8 bytes, not 8 digits
    assert_eq!(fints_date("2026110"), None);
    assert_eq!(fints_date("20260230"), None);
    assert_eq!(fints_date(""), None);
}

#[test]
fn pain_header_is_well_formed_and_always_names_the_owner() {
    let h = sepa::PainHeader::new("  Max Mustermann ");
    assert_eq!(h.owner, "Max Mustermann");
    assert_eq!(sepa::PainHeader::new(" ").owner, "Kontoinhaber");
    assert!(
        jiff::civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S", &h.created).is_ok(),
        "{}",
        h.created
    );
    // GC + timestamp + 8 hex digits, within the 35 characters pain allows.
    assert!(h.message_id.starts_with("GC") && h.message_id.len() == 24);
}

#[test]
fn orders_need_a_two_step_tan_method() {
    let mut c = FinTsConnector::new("20041111");
    assert!(matches!(
        c.require_tan_method("refused"),
        Err(CoreError::Bank { code, message }) if code == "HKTAN" && message == "refused"
    ));
    c.st.sec_func = "946".into();
    assert!(c.require_tan_method("refused").is_ok());
}

fn order_connector(url: &str) -> FinTsConnector {
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSPA": [1]}, "tan_required": {}});
    two_step_connector(url, state)
}

#[tokio::test]
async fn order_source_account_honours_the_upd_and_says_why_it_is_missing() {
    // The bank offers HKSPA but rejects it: the UPD alone still lists the account.
    let (url, _) = mock_bank(vec![REJECT_9010]);
    let mut c = order_connector(&url);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Girokonto",
        &["HKSAL", "HKCCS"],
    )];
    let ctx = test_ctx();

    let acc = c
        .source_account(&ctx, "DE89 3704 0044 0532 0130 00", "HKCCS")
        .await
        .unwrap();
    assert_eq!(acc.map(|a| a.iban).as_deref(), Some(IBAN_A));
    assert!(
        c.source_account(&ctx, IBAN_A, "HKIPZ")
            .await
            .unwrap()
            .is_none()
    );
    // The HKSPA error explains the missing account.
    match c.source_account(&ctx, IBAN_B, "HKCCS").await {
        Err(CoreError::NotFound { what }) => assert!(what.contains("HKSPA"), "{what}"),
        other => panic!("{:?}", other.map(|a| a.map(|a| a.iban))),
    }
}

#[tokio::test]
async fn order_source_account_without_upd_restrictions_allows_every_order() {
    // IBAN_B is known only from HKSPA (no UPD entry); IBAN_A's UPD lists nothing.
    let (url, _) = mock_bank(vec![
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISPA:3:1:3+J:DE02120300000000202051:BYLADEM1001:202051::280:12030000'",
    ]);
    let mut c = order_connector(&url);
    c.upd = vec![upd_acc("0532013000", "", IBAN_A, "Girokonto", &[])];
    let ctx = test_ctx();

    for iban in [IBAN_A, IBAN_B] {
        let acc = c.source_account(&ctx, iban, "HKCCS").await.unwrap();
        assert_eq!(acc.map(|a| a.iban).as_deref(), Some(iban));
    }
}

/// One savings account that allows only HKSAL, against a bank answering `hksal`.
async fn fetch_savings(hksal: &'static str) -> FetchResult {
    let (url, _) = mock_bank(vec![hksal]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    let mut savings = upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL"]);
    savings.kind_code = 10;
    c.upd = vec![savings];
    c.fetch(&test_ctx()).await.unwrap()
}

#[tokio::test]
async fn a_balance_the_bank_did_not_send_is_unknown_not_zero() {
    // #998: no HISAL and no statement to take a closing balance from: the stored
    // balance must stay, the 0 in `balance_cents` is only a placeholder.
    let r = fetch_savings(ACCEPT).await;
    assert_eq!(r.accounts.len(), 1);
    assert_eq!(r.accounts[0].kind, AccountKind::Savings);
    assert_eq!(r.balances_unknown, vec![r.accounts[0].external_ref.clone()]);

    let r = fetch_savings(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISAL:3:7:3+DE89370400440532013000+Tagesgeld+EUR+C:1234,56:EUR:20261118'",
    )
    .await;
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(r.balances_unknown.is_empty());
}

#[tokio::test]
async fn unreadable_standing_orders_are_reported_not_left_out_silently() {
    // #1902: one HICDB with a schedule the client cannot read. The readable order is
    // kept, the other one is missing from the list and the sync says so – also when
    // the bank offers no balance or bookings (the warning must not fail the sync).
    let pain = r#"<Document><CstmrCdtTrfInitn><PmtInf><CdtTrfTxInf><Amt><InstdAmt Ccy="EUR">850.00</InstdAmt></Amt><Cdtr><Nm>Hausverwaltung</Nm></Cdtr><CdtrAcct><Id><IBAN>DE75512108001245126199</IBAN></Id></CdtrAcct></CdtTrfTxInf></PmtInf></CstmrCdtTrfInitn></Document>"#;
    let hicdb = |n: u32, details: &str| {
        format!(
            "HICDB:{n}:1:3+DE02120300000000202051:BYLADEM1001:::280:12030000+urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.001.001.03+@{}@{pain}+O{n}+{details}++J+N+J'",
            pain.len()
        )
    };
    let reply: &'static str = Box::leak(
        format!(
            "{ACCEPT}{}{}",
            hicdb(4, "20260101:M:1:1"),
            hicdb(5, "20260101:Q:1:1")
        )
        .into_boxed_str(),
    );
    let (url, seen) = mock_bank(vec![reply]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKCDB": [1]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    // HKSAL lists the account (`merge_upd_with_sepa`), but the BPD offers only HKCDB
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Girokonto",
        &["HKSAL", "HKCDB"],
    )];

    let r = c.fetch(&test_ctx()).await.unwrap();

    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|ids| ids.iter().any(|i| i == "HKCDB"))
    );
    assert_eq!(r.standing_orders.len(), 1);
    assert_eq!(r.standing_orders[0].order_id, "O4");
    assert_eq!(r.standing_orders_fetched, vec![IBAN_A.to_string()]);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_A), "{:?}", r.warnings);
    assert!(r.warnings[0].contains("1 von 2"), "{:?}", r.warnings);
    // a count, never the order's data
    assert!(
        !r.warnings[0].contains("Hausverwaltung"),
        "{:?}",
        r.warnings
    );
    assert!(!r.warnings[0].contains("DE75512108"), "{:?}", r.warnings);
}

#[tokio::test]
async fn standing_orders_refused_for_this_login_are_a_hint_not_a_warning() {
    // #3310: DKB answers the first HKCDB after an approval with 9040 "Fehlende Berechtigung"
    // for that segment (the login itself is fine). That is not a failed sync: the stored
    // standing orders stay as they are, the next fetch tries again, and the user is told so
    // in a note instead of a partial result. The rest of the sync is read as usual (the
    // balance below), only the standing orders are not.
    let reply: &'static str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Teilweise liegen Fehler vor.'HIRMS:3:2:3+9040::Fehlende Berechtigung (missing-permission)'";
    let balance = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISAL:3:7:3+DE89370400440532013000+Girokonto+EUR+C:1234,56:EUR:20261118'";
    let (url, _seen) = mock_bank(vec![balance, reply]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKCDB": [1]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Girokonto",
        &["HKSAL", "HKCDB"],
    )];

    let r = c.fetch(&test_ctx()).await.unwrap();

    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.hints.len(), 1, "{:?}", r.hints);
    assert!(r.hints[0].starts_with(IBAN_A), "{:?}", r.hints);
    assert!(r.hints[0].contains("Daueraufträge"), "{:?}", r.hints);
    // the bank's wording stays visible, for whoever has to find out why
    assert!(r.hints[0].contains("9040"), "{:?}", r.hints);
    // the rest of the fetch is not touched
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    // not fetched: the app keeps the stored list of this account
    assert!(r.standing_orders.is_empty());
    assert!(r.standing_orders_fetched.is_empty());
}

#[test]
fn own_account_transfer_from_savings_uses_hkcum() {
    // #1513: the savings account allows only SEPA-Umbuchung, the current account both.
    let mut c = FinTsConnector::new("37040044");
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL", "HKCUM"]),
        upd_acc(
            "0000202051",
            "",
            IBAN_B,
            "Girokonto",
            &["HKSAL", "HKCCS", "HKCUM"],
        ),
    ];
    // Savings → own current account: Umbuchung, also with spaces in the IBAN.
    assert!(c.is_upd_internal_transfer(IBAN_A, IBAN_B));
    assert!(c.is_upd_internal_transfer("DE89 3704 0044 0532 0130 00", IBAN_B));
    // A source that allows HKCCS keeps the regular transfer.
    assert!(!c.is_upd_internal_transfer(IBAN_B, IBAN_A));
    // A recipient outside this login is never an Umbuchung.
    assert!(!c.is_upd_internal_transfer(IBAN_A, "DE75512108001245126199"));
    // Without an explicit HKCUM in the UPD nothing changes.
    c.upd[0] = upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL"]);
    assert!(!c.is_upd_internal_transfer(IBAN_A, IBAN_B));
}

/// The bank wants a TAN for the request it just got (0030, #1083).
const TAN_DEMANDED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:4+0030::Auftrag empfangen - TAN erforderlich.'HITAN:4:6:4+4++TASK1+TAN eingeben'";

/// A login of two accounts, the second one's camt request answered with 0030 and
/// a TAN task (#1083), fetched from `since`; with the segments each request held.
async fn fetch_when_camt_wants_a_tan(
    since: &str,
) -> (
    FetchResult,
    std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
) {
    let (url, seen) = mock_bank(vec![BALANCE, TAN_DEMANDED]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKCAZ": [1], "HKKAZ": [7]}, "tan_required": {"HKCAZ": true, "HKKAZ": true}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKSAL"]),
        upd_acc(
            "0000202051",
            "",
            IBAN_B,
            "Verrechnungskonto",
            &["HKCAZ", "HKKAZ"],
        ),
    ];
    let ctx = ConnectContext {
        since: since.into(),
        ..test_ctx()
    };
    (c.fetch(&ctx).await.unwrap(), seen)
}

fn days_ago(n: i64) -> String {
    crate::dates::iso(crate::dates::today() - crate::dates::days(n))
}

#[tokio::test]
async fn bookings_that_need_a_tan_are_reported_and_not_requested_twice() {
    // #1083 (flatex): the camt request gets 0030, a TAN the running fetch cannot
    // ask for. MT940 would only send the next TAN to the app; the other
    // account's balance is stored and the failure reported with the sync.
    let (r, seen) = fetch_when_camt_wants_a_tan(&days_ago(30)).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[1].iter().any(|i| i == "HKCAZ"), "{seen:?}");
        assert!(!seen.iter().flatten().any(|i| i == "HKKAZ"), "{seen:?}");
    }
    // within the 90 days banks serve without a TAN, a shorter period would not help (#1627)
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_B), "{:?}", r.warnings);
    assert!(r.warnings[0].contains("HKCAZ"), "{:?}", r.warnings);
    assert!(r.hints.is_empty(), "{:?}", r.hints);
    // B's balance was not read: the stored one stays; A's was
    assert_eq!(r.balances_unknown, vec![IBAN_B.to_string()]);
    let a = r
        .accounts
        .iter()
        .find(|a| a.external_ref == IBAN_A)
        .unwrap();
    assert_eq!(a.balance_cents, 123_456);
}

#[tokio::test]
async fn a_tan_for_a_long_period_is_reported_with_one_hint_for_the_sync() {
    // #1627 (comdirect): two years back on a first fetch; every account that
    // fails says why, the way out is said once
    let (r, _) = fetch_when_camt_wants_a_tan(&days_ago(730)).await;
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_B), "{:?}", r.warnings);
    assert_eq!(r.hints, vec![dialog::period_hint().to_string()]);
}

#[tokio::test]
async fn a_sync_that_read_nothing_puts_the_period_hint_into_its_error() {
    // #1627: no account worked, so there is no sync result to carry the hint
    let (url, _) = mock_bank(vec![TAN_DEMANDED]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKCAZ": [1]}, "tan_required": {"HKCAZ": true}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "0000202051",
        "",
        IBAN_B,
        "Verrechnungskonto",
        &["HKCAZ"],
    )];
    let ctx = ConnectContext {
        since: days_ago(730),
        ..test_ctx()
    };
    let e = c.fetch(&ctx).await.unwrap_err().to_string();
    assert!(e.contains("HKCAZ"), "{e}");
    assert!(e.contains(dialog::period_hint()), "{e}");
}

#[test]
fn only_a_tan_demand_for_a_period_beyond_90_days_calls_for_the_period_hint() {
    let bank = |code: &str| CoreError::Bank {
        code: code.into(),
        message: "x".into(),
    };
    let ctx = |days: i64| ConnectContext {
        since: days_ago(days),
        ..test_ctx()
    };
    assert!(dialog::tan_beyond_free_period(&ctx(91), &bank("0030")));
    // what banks serve without a TAN: a shorter period would not help
    assert!(!dialog::tan_beyond_free_period(&ctx(90), &bank("0030")));
    // the hint looks at the login's start (its earliest account's), not at one account's
    let mut mixed = ctx(30);
    mixed.since_by_account.insert(IBAN_A.into(), days_ago(730));
    assert!(!dialog::tan_beyond_free_period(&mixed, &bank("0030")));
    // other answers are no TAN demand for a period
    assert!(!dialog::tan_beyond_free_period(&ctx(730), &bank("9050")));
    assert!(!dialog::tan_beyond_free_period(&ctx(730), &bank("3956")));
}

/// HKCAZ with its start date ("HKCAZ from=20250101"), any other segment by its id.
fn hkcaz_with_start(s: &syntax::Segment) -> String {
    if s.id() == "HKCAZ" {
        format!("HKCAZ from={}", s.get(4, 0))
    } else {
        s.id().to_string()
    }
}

#[tokio::test]
async fn each_account_asks_for_its_bookings_from_its_own_start() {
    // VR-Bank: a savings account without bookings for months must not pull the current
    // account's request back with it. Beyond 90 days the bank wants an app approval for a
    // payment account (3955) on every sync of the whole login, never for one account alone.
    let (url, seen) = mock_bank_with(vec![ACCEPT], hkcaz_with_start);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKCAZ": [1]}, "tan_required": {}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Sparkonto", &["HKCAZ"]),
        upd_acc("0000202051", "", IBAN_B, "Girokonto", &["HKCAZ"]),
    ];
    let (dormant, current) = (days_ago(400), days_ago(5));
    let ctx = ConnectContext {
        since: dormant.clone(),
        since_by_account: [
            (IBAN_A.to_string(), dormant.clone()),
            (IBAN_B.to_string(), current.clone()),
        ]
        .into(),
        ..test_ctx()
    };
    c.fetch(&ctx).await.unwrap();
    let requests: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .filter(|i| i.starts_with("HKCAZ"))
        .cloned()
        .collect();
    let from = |d: &str| format!("HKCAZ from={}", d.replace('-', ""));
    assert_eq!(requests, [from(&dormant), from(&current)]);
}

#[test]
fn the_period_hint_survives_the_log_scrubber_in_every_language() {
    // "TAN:" would be taken for a TAN value and blanked in the log row
    for lang in [crate::i18n::Lang::De, crate::i18n::Lang::En] {
        let hint = crate::i18n::with_language(lang, dialog::period_hint);
        assert_eq!(crate::sync_log::scrub(hint, ""), hint, "{lang:?}");
    }
}

#[test]
fn hispas_advertises_pain_001_09_for_hkccs() {
    let mut c = FinTsConnector::new("20041133");
    c.learn_bpd(&reply(
        b"HICCSS:10:1:3+1+1+0'HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.09.xsd:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.008.001.08'",
    ));
    assert_eq!(c.pain_version("HKCCS"), Some(super::sepa::PainVersion::V09));
}

#[test]
fn hispas_advertises_pain_001_09_for_standing_order_query() {
    // #1647: a bank that lists its SEPA schemas only in HISPAS (no HICDBS) must get
    // pain.001.001.09 for HKCDB too, not the .03 fallback ("SEPA-Deskriptor laut BPD nicht zugelassen").
    let mut c = FinTsConnector::new("50010517");
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V03));
    c.learn_bpd(&reply(
        b"HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.09.xsd:urn?:iso?:std?:iso?:20022?:tech?:xsd?:pain.008.001.08'",
    ));
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V09));
}

#[test]
fn a_new_bpd_version_drops_a_withdrawn_pain_format() {
    // The bank withdraws .001.09 from HISPAS with a new BPD version: HKCDB and HKCCS
    // must fall back to .03 instead of keeping the stored .09.
    let mut c = FinTsConnector::new("50010517");
    c.learn_bpd(&reply(
        b"HIBPA:5:3:3+6+280:50010517+Testbank+1'HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.09.xsd'",
    ));
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V09));
    c.learn_bpd(&reply(
        b"HIBPA:5:3:3+7+280:50010517+Testbank+1'HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.03.xsd'",
    ));
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V03));
    assert_eq!(c.pain_version("HKCCS"), Some(super::sepa::PainVersion::V03));
}

#[test]
fn partial_replies_and_the_same_bpd_version_keep_learned_pain_formats() {
    let mut c = FinTsConnector::new("50010517");
    c.learn_bpd(&reply(
        b"HIBPA:5:3:3+6+280:50010517+Testbank+1'HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.09.xsd'",
    ));
    // a reply without HIBPA/HISPAS (e.g. the TAN media list) removes nothing
    c.learn_bpd(&reply(b"HITAB:4:4:3+0'"));
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V09));
    // a second message of the same BPD version (other dialog) is merged, not replaced
    c.learn_bpd(&reply(
        b"HIBPA:5:3:3+6+280:50010517+Testbank+1'HISPAS:11:1:3+1+1+0+J:N:N:sepade.pain.001.001.03.xsd'",
    ));
    assert_eq!(c.pain_version("HKCDB"), Some(super::sepa::PainVersion::V09));
}

#[tokio::test]
async fn a_rejected_account_list_is_no_warning_when_the_upd_lists_the_accounts() {
    // #1083 (flatex): HKSPA is answered with 9380 on every sync; the UPD lists
    // every account, so the sync is complete and must not say otherwise.
    const NO_PERMISSION: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9380::Benutzer hat keine Auftragsberechtigung.'";
    let (url, _) = mock_bank(vec![NO_PERMISSION, BALANCE]);
    let mut c = order_connector(&url);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd = vec![upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKSAL"])];
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    // the sync went on after the rejection: the balance was read
    assert_eq!(r.accounts.len(), 1);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(r.account_inventory.is_none());

    // Without UPD accounts the rejection is the reason nothing came: still reported.
    let (url, _) = mock_bank(vec![NO_PERMISSION]);
    let e = order_connector(&url).fetch(&test_ctx()).await.unwrap_err();
    assert!(e.to_string().contains("HKSPA"), "{e}");
}

#[tokio::test]
async fn only_a_complete_account_reply_confirms_the_fints_inventory() {
    const HEADER: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::OK.'";
    const LIST: &str = concat!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::OK.'",
        "HISPA:3:1:3+J:DE89370400440532013000:COBADEFFXXX:0532013000::280:37040044'",
    );
    const PARTIAL: &str = concat!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::OK.'",
        "HISPA:3:1:3+J:DE89370400440532013000:COBADEFFXXX:0532013000::280:37040044'",
        "HIRMS:4:2:3+3040::Fortsetzung:next'",
    );
    for (response, complete, single) in [
        (LIST, true, false),
        (PARTIAL, false, false),
        (HEADER, false, false),
        (LIST, false, true),
    ] {
        let (url, _) = mock_bank(vec![response, BALANCE]);
        let mut c = order_connector(&url);
        c.st.versions.insert("HKSAL".into(), vec![7]);
        c.upd = vec![upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKSAL"])];
        let mut ctx = test_ctx();
        if single {
            ctx.only_account = Some(account_label(&SepaAccount {
                iban: IBAN_A.into(),
                bic: String::new(),
                account_number: "0532013000".into(),
                sub_account: String::new(),
                blz: "37040044".into(),
                full_kti: false,
            }));
        }
        let result = c.fetch(&ctx).await.unwrap();
        assert_eq!(result.accounts.len(), 1);
        assert_eq!(result.accounts[0].balance_cents, 123_456);
        let reference = &result.accounts[0].external_ref;
        assert_eq!(
            result.account_inventory,
            complete.then(|| [reference.clone()].into())
        );
    }
}

// ------------------------------------------------- TAN prompts during the fetch (#1730)

/// flatex's answer to `HKSAL` + `HKTAN` (#1083): a TAN to type for task TASK1.
const SAL_TAN_DEMANDED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:4+3060::Die bereits reservierte TAN wurde entwertet.+0030::Auftrag empfangen - TAN erforderlich.'HITAN:4:6:4+4++TASK1+Bitte geben Sie die TAN ein.'";
/// An app approval for task TASK1, and the status query's answer while it is open.
const SAL_APPROVAL_DEMANDED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:4+3955::Sicherheitsfreigabe erfolgt über anderen Kanal.'HITAN:4:6:4+4++TASK1+Bitte in der App freigeben.'";
const APPROVAL_OPEN: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:3+3956::Starke Kundenauthentifizierung noch ausstehend.'";
/// Account A's balance 1234,56 EUR, the reply to the TAN or the approved status query.
const SAL_A: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HISAL:3:7:3+DE89370400440532013000+Tagesgeld+EUR+C:1234,56:EUR:20261118'";

/// A prompt whose questions `answer` decides; the questions asked are returned
/// by the handle once the prompt is dropped.
fn answering_prompt(
    mut answer: impl FnMut(&Phase) -> Option<crate::connectors::PromptAnswer> + Send + 'static,
) -> (
    crate::connectors::FetchPrompt,
    tokio::task::JoinHandle<Vec<Phase>>,
) {
    let (prompt, mut questions) = crate::connectors::FetchPrompt::channel();
    let asked = tokio::spawn(async move {
        let mut asked = Vec::new();
        while let Some((q, reply)) = questions.recv().await {
            // `None`: no answer, as when the user cancels
            if let Some(a) = answer(&q) {
                let _ = reply.send(a);
            }
            asked.push(q);
        }
        asked
    });
    (prompt, asked)
}

fn challenge(phase: &Phase) -> &Challenge {
    match phase {
        Phase::Challenge(c) | Phase::Pending(c) => c,
        _ => panic!("no challenge"),
    }
}

/// One savings account that allows only HKSAL, which needs a TAN at the bank.
fn savings_needing_sca(url: &str) -> FinTsConnector {
    savings_needing_sca_seen(url, &[])
}

/// [`savings_needing_sca`] after syncs that found the bank wanting SCA for `sca_seen` (#1828).
fn savings_needing_sca_seen(url: &str, sca_seen: &[&str]) -> FinTsConnector {
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKTAN": [6]}, "tan_required": {"HKSAL": true}, "sca_seen": sca_seen});
    let mut c = two_step_connector(url, state);
    let mut savings = upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL"]);
    savings.kind_code = 10;
    c.upd = vec![savings];
    // a task left from the login must not be answered
    c.task_reference = Some("LOGINTASK".into());
    c
}

#[tokio::test]
async fn a_tan_the_bank_wants_during_the_fetch_is_asked_for_and_sent() {
    // #1083 (flatex): HKSAL gets 0030; the user types the TAN, the bank answers
    // the HKTAN process 2 with the balance
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED, SAL_A]);
    let mut c = savings_needing_sca(&url);
    let (prompt, asked) = answering_prompt(|_| {
        Some(crate::connectors::PromptAnswer::Code(SecretString::new(
            "123456".into(),
        )))
    });
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        !r.approval_skipped,
        "the TAN was given, nothing was skipped"
    );
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(r.balances_unknown.is_empty());
    let asked = asked.await.unwrap();
    assert_eq!(asked.len(), 1);
    let q = challenge(&asked[0]);
    assert!(matches!(asked[0], Phase::Challenge(_)));
    assert_eq!(q.kind, crate::connectors::ChallengeKind::Code);
    assert_eq!(q.title, trf("TAN für {0}", &[&tr("Saldo")]));
    assert_eq!(q.message, "Bitte geben Sie die TAN ein.");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    // the TAN goes with HKTAN alone, the order is not sent again
    assert!(
        has_hktan(&seen[1]) && !seen[1].iter().any(|i| i == "HKSAL"),
        "{seen:?}"
    );
    assert_eq!(c.task_reference.as_deref(), Some("TASK1"));
}

#[tokio::test]
async fn a_tan_asked_for_during_the_fetch_is_remembered_for_the_next_sync() {
    // #1828: the bank wanted a TAN for HKSAL; the next automatic sync leaves it out
    let (url, _seen) = mock_bank(vec![SAL_TAN_DEMANDED, SAL_A]);
    let mut c = savings_needing_sca(&url);
    assert!(c.st.sca_seen.is_empty());
    let (prompt, asked) = answering_prompt(|_| {
        Some(crate::connectors::PromptAnswer::Code(SecretString::new(
            "123456".into(),
        )))
    });
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert!(c.st.sca_seen.contains("HKSAL"), "{:?}", c.st.sca_seen);
    // the bank took the TAN: replies without SCA later in this dialog prove nothing
    assert!(c.sca_in_dialog);
    // part of the state that is stored with the login
    let stored = serde_json::to_value(&c.st).unwrap();
    assert_eq!(stored["sca_seen"], serde_json::json!(["HKSAL"]));
}

#[tokio::test]
async fn a_tan_demanded_in_an_automatic_fetch_is_remembered_and_not_sent_again() {
    // #1828: the first automatic sync learns it (nothing is known yet, the request goes out),
    // the next one, from the stored state, sends nothing for HKSAL
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    assert!(c.fetch(&test_ctx()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(c.st.sca_seen.contains("HKSAL"), "{:?}", c.st.sca_seen);

    let state = serde_json::to_value(&c.st).unwrap();
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut next = savings_needing_sca(&url);
    next.st = serde_json::from_value(state).unwrap();
    let e = next.fetch(&test_ctx()).await.unwrap_err().to_string();
    assert!(e.contains("HKSAL"), "{e}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[tokio::test]
async fn an_automatic_fetch_leaves_out_what_the_bank_wants_a_tan_for() {
    // #1828: A's balance (HKSAL) is known to need a TAN, B's bookings (MT940) do not:
    // no HKSAL goes out, the warning names it and A's stored balance stays
    let (url, seen) = mock_bank(vec![reply_with_binary(
        "HIKAZ:3:7:3+",
        MT940_CLOSING_347655,
    )]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKKAZ": [7], "HKTAN": [6]}, "tan_required": {"HKSAL": true}, "sca_seen": ["HKSAL"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL"]),
        upd_acc("0000202051", "", IBAN_B, "Girokonto", &["HKKAZ"]),
    ];
    let r = c.fetch(&test_ctx()).await.unwrap();
    {
        let seen = seen.lock().unwrap();
        assert!(!seen.iter().flatten().any(|i| i == "HKSAL"), "{seen:?}");
        assert!(seen.iter().flatten().any(|i| i == "HKKAZ"), "{seen:?}");
    }
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_A), "{:?}", r.warnings);
    assert!(r.warnings[0].contains("HKSAL"), "{:?}", r.warnings);
    // #1997: the sync says that an approval was demanded and the job left out,
    // so a scheduled sync that comes back as .finished keeps its back-off
    assert!(r.approval_skipped);
    assert_eq!(r.balances_unknown, vec![IBAN_A.to_string()]);
    let b = r
        .accounts
        .iter()
        .find(|a| a.external_ref == IBAN_B)
        .unwrap();
    assert_eq!(b.balance_cents, 347_655);
    // still known for the next sync
    assert!(c.st.sca_seen.contains("HKSAL"));
}

#[tokio::test]
async fn a_failed_fetch_names_the_approval_when_every_job_was_skipped() {
    // #1997: all jobs left out, nothing read: the aggregate error must carry a code
    // that names the approval ("SCA"), or the app records no back-off and the
    // scheduled sync logs in to the bank again at every interval
    let (url, seen) = mock_bank(vec![]);
    let mut c = savings_needing_sca_seen(&url, &["HKSAL"]);
    match c.fetch(&test_ctx()).await {
        Err(CoreError::Bank { code, message }) => {
            assert_eq!(code, "SCA");
            assert!(message.contains("HKSAL"), "{message:?}");
        }
        other => panic!("expected the SCA bank error, got {other:?}"),
    }
    assert!(seen.lock().unwrap().is_empty(), "no request went out");
}

#[tokio::test]
async fn a_failed_fetch_names_the_approval_when_the_bank_wants_a_tan_nobody_can_type() {
    // #1997: a quiet fetch gets 0030 for the job: the TAN cannot be typed, the
    // job was not read; the fetch must say that an approval was skipped, or the
    // app records no back-off and the scheduled sync logs in again every interval
    let (url, _seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    match c.fetch(&test_ctx()).await {
        Err(CoreError::Bank { code, .. }) => assert_eq!(code, "SCA"),
        other => panic!("expected the SCA bank error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_skipped_automatic_statement_does_not_report_a_skipped_approval() {
    // #2125: the bank wants a TAN for the PDF statement (HKEKP), the balance needs none:
    // the optional statement is only logged, the scheduled sync must not get the back-off
    let (url, seen) = mock_bank(vec![SAL_A]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKEKP": [2], "HKTAN": [6]}, "tan_required": {"HKEKP": true}, "sca_seen": ["HKEKP"]});
    let mut c = two_step_connector(&url, state);
    let mut savings = upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL", "HKEKP"]);
    savings.kind_code = 10;
    c.upd = vec![savings];
    let ctx = ConnectContext {
        documents: crate::connectors::Documents::On {
            statements: vec![IBAN_A.to_string()],
            catchup_since: None,
        },
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    assert!(
        !seen.lock().unwrap().iter().flatten().any(|i| i == "HKEKP"),
        "{:?}",
        seen.lock().unwrap()
    );
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(r.statements_fetched.is_empty());
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        !r.approval_skipped,
        "only the optional statement was left out"
    );
}

/// `mock_bank` label: a statement request with the first field of its account (IBAN or number).
fn statement_account(s: &syntax::Segment) -> String {
    match s.id() {
        id @ ("HKEKA" | "HKEKP") => format!("{id}:{} {}", s.version(), s.get(1, 0)),
        id => id.to_string(),
    }
}

#[tokio::test]
async fn statement_requests_address_the_account_by_iban_from_hkeka_v4_and_hkekp_v1() {
    // #2604: a bank offering HKEKA only up to v4 (or HKEKP only as v1) expects
    // IBAN:BIC:…, the national Konto:Unterkonto:280:BLZ would be read as the IBAN
    for (tx, version, first) in [
        ("HKEKA", 3, "0532013000"),
        ("HKEKA", 4, IBAN_A),
        ("HKEKA", 5, IBAN_A),
        ("HKEKP", 1, IBAN_A),
        ("HKEKP", 2, IBAN_A),
    ] {
        let (url, seen) = mock_bank_with(vec![ACCEPT], statement_account);
        let mut c = two_step_connector(&url, synced());
        c.st.versions.insert(tx.into(), vec![version]);
        c.statements_pdf(&test_ctx(), &sepa_acc(IBAN_A, "0532013000"), "Giro")
            .await
            .unwrap();
        let sent = format!("{tx}:{version} {first}");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().flatten().any(|i| *i == sent),
            "{sent}: {seen:?}"
        );
    }
}

#[tokio::test]
async fn statements_fetch_says_when_the_bank_offers_none() {
    // #2280: norisbank lists neither HKEKA nor HKEKP in its BPD: "Kontoauszüge abrufen"
    // must say so instead of reporting "no new statements"
    let (url, seen) = mock_bank(vec![SAL_A]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKCAZ": [1], "HKTAN": [6]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Girokonto",
        &["HKSAL", "HKCAZ"],
    )];
    let ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(IBAN_A.to_string()),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    assert!(r.documents.is_empty());
    assert_eq!(
        r.hints,
        ["Die Bank bietet für dieses Konto keine elektronischen Kontoauszüge per FinTS an."]
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(seen.lock().unwrap().is_empty(), "nothing asked of the bank");
}

#[tokio::test]
async fn sparkasse_statements_are_asked_for_as_hkekp() {
    // #2575: "Kontoauszüge abrufen" at a Sparkasse whose HKEKA offers only MT940 asks
    // for the PDF with HKEKP, and says there are none when the account lacks HKEKP
    for (allowed, hkekp) in [
        (&["HKSAL", "HKEKA", "HKEKP"][..], true),
        (&["HKSAL", "HKEKA"][..], false),
    ] {
        let (url, seen) = mock_bank_with(vec![ACCEPT], statement_account);
        let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKTAN": [6]}, "tan_required": {}});
        let mut c = two_step_connector(&url, state);
        c.learn_bpd(&reply(SPARKASSE_STATEMENT_BPD.as_bytes()));
        c.upd = vec![upd_acc("0532013000", "", IBAN_A, "Girokonto", allowed)];
        let ctx = ConnectContext {
            documents: crate::connectors::Documents::StatementsOnly(IBAN_A.to_string()),
            ..test_ctx()
        };
        let r = c.fetch(&ctx).await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            !seen.iter().flatten().any(|i| i.starts_with("HKEKA")),
            "{seen:?}"
        );
        if hkekp {
            assert!(
                seen.iter()
                    .flatten()
                    .any(|i| *i == format!("HKEKP:1 {IBAN_A}")),
                "{seen:?}"
            );
            assert!(r.hints.is_empty(), "{:?}", r.hints);
        } else {
            assert!(seen.is_empty(), "nothing asked of the bank: {seen:?}");
            assert_eq!(
                r.hints,
                [
                    "Die Bank bietet für dieses Konto keine elektronischen Kontoauszüge per FinTS an."
                ]
            );
        }
    }
}

/// The bank lists HKEKA but refuses the request: 9130 names a missing or invalid field.
const EKA_9130: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:3+9130::Pflichtfeld nicht gefunden.'";

#[tokio::test]
async fn a_refused_statements_request_is_reported() {
    // #2413: a refusal of "Kontoauszüge abrufen" must not look like "no new statements",
    // nor be called "the bank offers none": it says the request was refused
    let (url, seen) = mock_bank(vec![EKA_9130]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKEKA": [5], "HKTAN": [6]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Girokonto",
        &["HKSAL", "HKEKA"],
    )];
    let ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(IBAN_A.to_string()),
        ..test_ctx()
    };
    let err = c.fetch(&ctx).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Bank { code, message } if code == "9130" && message.contains("HKEKA")),
        "{err:?}"
    );
    assert!(
        seen.lock().unwrap().iter().flatten().any(|i| i == "HKEKA"),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[tokio::test]
async fn a_failed_fetch_hands_back_the_jobs_it_found_out_about() {
    // #1828: a bank that wants a TAN for every job: nothing is read, the sync fails, and the
    // state with `sca_seen` still has to reach the sync session, or the next sync asks again
    let (url, _seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    assert!(
        c.state_after_failed_fetch().is_none(),
        "nothing learned yet"
    );
    assert!(c.fetch(&test_ctx()).await.is_err());
    let kept: FinTsState = c.state_after_failed_fetch().unwrap().decode().unwrap();
    assert!(kept.sca_seen.contains("HKSAL"), "{:?}", kept.sca_seen);
    // the next sync, from that state, sends nothing for it
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut next = savings_needing_sca(&url);
    next.st = kept;
    assert!(next.fetch(&test_ctx()).await.is_err());
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
    // and had nothing new to tell
    assert!(next.state_after_failed_fetch().is_none());
}

#[tokio::test]
async fn forgetting_a_job_is_kept_too_when_the_fetch_fails() {
    // the bank answers the job without SCA now (so it is forgotten), another job then fails
    let (url, _seen) = mock_bank(vec![SAL_A]);
    let mut c = savings_needing_sca_seen(&url, &["HKSAL", "HKKAZ"]);
    let (prompt, asked) = answering_prompt(|_| None);
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(asked.await.unwrap().is_empty());
    let kept: FinTsState = c.state_after_failed_fetch().unwrap().decode().unwrap();
    assert_eq!(
        kept.sca_seen.iter().map(String::as_str).collect::<Vec<_>>(),
        ["HKKAZ"]
    );
}

#[tokio::test]
async fn a_job_answered_without_sca_is_sent_again_by_the_next_automatic_sync() {
    // #1828: the bank no longer wants a TAN (an exemption, a new login method): forgotten
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut c = savings_needing_sca_seen(&url, &["HKSAL"]);
    // a sync the user started sends it, whatever was seen
    let (prompt, asked) = answering_prompt(|_| None);
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(asked.await.unwrap().is_empty());
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(c.st.sca_seen.is_empty(), "{:?}", c.st.sca_seen);
    assert_eq!(seen.lock().unwrap().len(), 1);
    // an automatic one now asks for it again
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_reply_without_sca_after_an_approval_in_the_dialog_is_not_remembered() {
    // #1828: a bank that asked once per dialog answers the next job without SCA: that says
    // nothing about the next sync, the job stays on the list
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut c = savings_needing_sca_seen(&url, &["HKSAL"]);
    c.sca_in_dialog = true;
    let (prompt, asked) = answering_prompt(|_| None);
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(asked.await.unwrap().is_empty());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(c.st.sca_seen.contains("HKSAL"), "{:?}", c.st.sca_seen);
}

#[tokio::test]
async fn a_skipped_tan_does_not_protect_what_later_replies_say() {
    // #1828 (review): the user skips the TAN for HKSAL, nothing was approved in this dialog; the
    // SCA-free answer to HKKAZ of the next account still clears its entry that is out of date
    let (url, seen) = mock_bank(vec![
        SAL_TAN_DEMANDED,
        reply_with_binary("HIKAZ:3:7:3+", MT940_CLOSING_347655),
    ]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKKAZ": [7], "HKTAN": [6]}, "tan_required": {"HKSAL": true}, "sca_seen": ["HKKAZ"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Tagesgeld", &["HKSAL"]),
        upd_acc("0000202051", "", IBAN_B, "Girokonto", &["HKKAZ"]),
    ];
    let (prompt, asked) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Skip));
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(r.warnings[0].starts_with(IBAN_A), "{:?}", r.warnings);
    assert!(!c.sca_in_dialog);
    assert_eq!(
        c.st.sca_seen.iter().map(String::as_str).collect::<Vec<_>>(),
        ["HKSAL"]
    );
}

#[tokio::test]
async fn a_tan_the_bank_does_not_accept_is_no_approval() {
    // #1828 (review): the bank asks for the TAN again after the user typed one
    let (url, _seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    let (prompt, asked) = answering_prompt(|_| {
        Some(crate::connectors::PromptAnswer::Code(SecretString::new(
            "123456".into(),
        )))
    });
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    assert!(c.fetch(&ctx).await.is_err());
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert!(!c.sca_in_dialog);
    assert!(c.st.sca_seen.contains("HKSAL"), "{:?}", c.st.sca_seen);
}

#[tokio::test]
async fn a_skipped_tan_is_reported_and_the_rest_of_the_fetch_goes_on() {
    // #1730: "Überspringen" leaves out the camt request of account B; its MT940
    // is not tried either (it would only ask again), A's balance is stored
    let (url, seen) = mock_bank(vec![BALANCE, TAN_DEMANDED]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKCAZ": [1], "HKKAZ": [7]}, "tan_required": {"HKCAZ": true, "HKKAZ": true}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKSAL"]),
        upd_acc(
            "0000202051",
            "",
            IBAN_B,
            "Verrechnungskonto",
            &["HKCAZ", "HKKAZ"],
        ),
    ];
    let (prompt, asked) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Skip));
    let ctx = ConnectContext {
        prompt: Some(prompt),
        since: days_ago(30),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    let asked = asked.await.unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        challenge(&asked[0]).title,
        trf("TAN für {0}", &[&tr("Umsätze")])
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_B), "{:?}", r.warnings);
    assert!(r.warnings[0].contains("HKCAZ"), "{:?}", r.warnings);
    assert_eq!(r.balances_unknown, vec![IBAN_B.to_string()]);
}

#[tokio::test]
async fn an_app_approval_during_the_fetch_is_shown_and_polled_by_the_front_end() {
    // #1730: the approval is shown (no silent three-minute wait) and every poll
    // of the front end is one status query
    let (url, seen) = mock_bank(vec![SAL_APPROVAL_DEMANDED, APPROVAL_OPEN, SAL_A]);
    let mut c = savings_needing_sca(&url);
    let (prompt, asked) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Poll));
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    let asked = asked.await.unwrap();
    assert_eq!(asked.len(), 2);
    assert!(matches!(asked[0], Phase::Challenge(_)));
    assert!(matches!(asked[1], Phase::Pending(_)));
    let q = challenge(&asked[0]);
    assert_eq!(q.kind, crate::connectors::ChallengeKind::DecoupledPush);
    assert_eq!(
        q.title,
        trf("{0} in der Banking-App freigeben", &[&tr("Saldo")])
    );
    assert_eq!(seen.lock().unwrap().len(), 3);
    // #1828: the approval was given in this dialog
    assert!(c.sca_in_dialog);
}

/// The user's side of a cancel: sets the session's flag when the first
/// question comes, then answers it with `answer` (`None`: no answer).
fn cancelling_prompt(
    answer: Option<crate::connectors::PromptAnswer>,
) -> (
    crate::connectors::FetchPrompt,
    crate::connectors::CancelFlag,
    tokio::task::JoinHandle<()>,
) {
    let flag = crate::connectors::CancelFlag::default();
    let (prompt, mut questions) = crate::connectors::FetchPrompt::cancelled_by(flag.clone());
    let cancel = flag.clone();
    let user = tokio::spawn(async move {
        let (_, reply) = questions.recv().await.unwrap();
        cancel.set();
        if let Some(a) = answer {
            let _ = reply.send(a);
        }
    });
    (prompt, flag, user)
}

#[tokio::test]
async fn after_a_cancel_during_the_fetch_nothing_more_goes_to_the_bank() {
    // #1730: the first account's TAN is cancelled; the second account's
    // requests fail before they are sent
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    c.upd
        .push(upd_acc("0000202051", "", IBAN_B, "Tagesgeld", &["HKSAL"]));
    let (prompt, cancelled, user) = cancelling_prompt(None);
    let ctx = ConnectContext {
        prompt: Some(prompt),
        cancelled,
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await;
    user.await.unwrap();
    assert!(r.is_err(), "nothing was read");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cancel_right_after_the_answer_sends_no_tan() {
    // review of #1733: the TAN was typed, the cancel came before it was sent
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED, SAL_A]);
    let mut c = savings_needing_sca(&url);
    let (prompt, cancelled, user) = cancelling_prompt(Some(crate::connectors::PromptAnswer::Code(
        SecretString::new("123456".into()),
    )));
    let ctx = ConnectContext {
        prompt: Some(prompt),
        cancelled,
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await;
    user.await.unwrap();
    assert!(r.is_err(), "nothing was read");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cancelled_automatic_fetch_sends_nothing_more() {
    // review of #1733: an automatic sync has no prompt, the cancel reaches it anyway
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut c = savings_needing_sca(&url);
    let ctx = test_ctx();
    ctx.cancelled.set();
    assert!(c.fetch(&ctx).await.is_err());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_a_prompt_a_tan_during_the_fetch_still_fails_the_request() {
    // automatic syncs (`begin_quiet_sync`) ask nobody: as before #1730
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED]);
    let mut c = savings_needing_sca(&url);
    let e = c.fetch(&test_ctx()).await.unwrap_err().to_string();
    assert!(e.contains("HKSAL"), "{e}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// One MT940 statement closing with 3476,55 EUR.
const MT940_CLOSING_347655: &str = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n:61:2501030103CR2500,00NTRFNONREF\r\n:86:166?00GUTSCHRIFT?20SVWZ+Gehalt Januar?32Muster GmbH\r\n:62F:C250103EUR3476,55\r\n-\r\n";

/// A bank reply carrying `prefix` with `data` as binary element (FinTS `@len@`).
fn reply_with_binary(prefix: &str, data: &str) -> &'static str {
    Box::leak(
        format!(
            "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'{prefix}@{}@{data}'",
            data.len()
        )
        .into_boxed_str(),
    )
}

#[tokio::test]
async fn the_closing_balance_of_the_bookings_is_the_balance_with_its_date() {
    // #1828: an account without HKSAL (or one whose HKSAL the bank wants a TAN for)
    // takes the booked closing balance (:62F:) of its bookings, dated as the statement says
    let mt940 = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n\
        :61:2501020102DR23,45NDDTNONREF\r\n:86:105?00FOLGELASTSCHRIFT?20Einkauf REWE?32REWE Markt GmbH\r\n\
        :62F:C250103EUR3476,55\r\n";
    let (url, seen) = mock_bank(vec![reply_with_binary("HIKAZ:3:7:3+", mt940)]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKKAZ": [7]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Verrechnungskonto",
        &["HKKAZ"],
    )];
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        seen.lock().unwrap().iter().flatten().any(|i| i == "HKKAZ"),
        "{:?}",
        seen.lock().unwrap()
    );
    assert_eq!(r.accounts.len(), 1);
    assert_eq!(r.accounts[0].balance_cents, 347_655);
    assert_eq!(r.accounts[0].balance_date, "2025-01-03");
    assert!(r.balances_unknown.is_empty(), "{:?}", r.balances_unknown);
}

#[tokio::test]
async fn mt940_fallback_does_not_store_a_booking_the_camt_fetch_stored_again() {
    // #2549: camt first, MT940 later (fallback): the camt row stays the only one
    let mt940 = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n\
        :61:2501020102DR23,45NDDTNONREF\r\n:86:105?00FOLGELASTSCHRIFT?20OTHR Rechnung 42?32REWE Markt GmbH\r\n\
        :62F:C250103EUR976,55\r\n";
    let (url, _) = mock_bank(vec![reply_with_binary("HIKAZ:3:7:3+", mt940)]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKKAZ": [7]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKKAZ"])];
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.transactions.len(), 1);
    // the same booking as camt delivered it before
    let mut camt = r.clone();
    let t = &mut camt.transactions[0];
    t.external_id = "camt:REF1".into();
    t.purpose = "EREF+Beleg 7 SVWZ+Rechnung 42".into();
    t.purpose_code = "OTHR".into();
    let dir = crate::test_support::TempDir::new("girocrab-2549");
    let v = crate::vault::Vault::open(
        dir.join("v.db").to_string_lossy().to_string(),
        vec![5u8; 32],
    )
    .unwrap();
    let conn = v
        .add_bank_connection(
            crate::models::ConnectorKind::FinTsGeneric,
            String::new(),
            "login".into(),
        )
        .unwrap();
    let kind = crate::models::ConnectorKind::FinTsGeneric;
    crate::connectors::store_fetch(&v, kind, conn, camt).unwrap();
    let s = crate::connectors::store_fetch(&v, kind, conn, r).unwrap();
    assert_eq!(s.transactions_imported, 0);
    let ids: Vec<String> = v
        .db()
        .unwrap()
        .prepare("SELECT external_id FROM transactions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, ["camt:REF1"]);
}

/// An HKWPD answer that carries no holdings statement and no error (#1743).
const WPD_WITHOUT_DATA: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+3050::UPD nicht mehr aktuell.'";
const WPD_WITH_DATA: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+0020::Auftrag ausgefuehrt.'HIWPD:4:6:3+@10@:16R:GENL-'";
/// An HIWPD segment whose binary is empty: no statement, not an empty depot.
const WPD_WITH_EMPTY_BINARY: &str = "HNHBK:1:3+000000000000+300+0+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'HIRMS:3:2:3+0020::Auftrag ausgefuehrt.'HIWPD:4:6:3+@0@'";

#[tokio::test]
async fn holdings_answer_without_a_statement_is_an_error_not_an_empty_depot() {
    let (url, _) = mock_bank(vec![WPD_WITHOUT_DATA]);
    let mut c = two_step_connector(&url, synced());
    let e = c
        .holdings(&test_ctx(), &sepa_acc(IBAN_A, "1234567"))
        .await
        .unwrap_err()
        .to_string();
    // what the bank said instead is named; the routine 0010 is not
    assert!(e.contains("3050 UPD nicht mehr aktuell"), "{e}");
    assert!(!e.contains("0010"), "{e}");
}

#[tokio::test]
async fn holdings_answer_with_a_statement_is_read() {
    let (url, _) = mock_bank(vec![WPD_WITH_DATA]);
    let mut c = two_step_connector(&url, synced());
    let st = c
        .holdings(&test_ctx(), &sepa_acc(IBAN_A, "1234567"))
        .await
        .expect("a statement without positions is an empty depot");
    assert!(st.holdings.is_empty());
}

#[tokio::test]
async fn holdings_answer_with_an_empty_statement_is_an_error_not_an_empty_depot() {
    let (url, _) = mock_bank(vec![WPD_WITH_EMPTY_BINARY]);
    let mut c = two_step_connector(&url, synced());
    // the CRLF separator after an empty binary must not count as a statement (value 0)
    let r = c.holdings(&test_ctx(), &sepa_acc(IBAN_A, "1234567")).await;
    assert!(
        r.is_err(),
        "an empty HIWPD binary must not become an empty depot"
    );
}

#[test]
fn no_holdings_message_is_translated() {
    use crate::i18n::{Lang, with_language};
    let msg = with_language(Lang::En, || no_holdings_message(&["3050 x".into()]));
    assert_eq!(msg, "The bank did not deliver any holdings (3050 x).");
    let none = with_language(Lang::En, || no_holdings_message(&[]));
    assert_eq!(none, "The bank did not deliver any holdings.");
}

/// One depot (Kontoart 30) that allows only HKWPD; `supported` = the bank lists HKWPD in its BPD.
fn depot_connector(url: &str, supported: bool) -> FinTsConnector {
    let versions = if supported {
        serde_json::json!({"HKWPD": [6]})
    } else {
        serde_json::json!({})
    };
    let mut state = synced();
    state["versions"] = versions;
    let mut c = two_step_connector(url, state);
    let mut depot = upd_acc("0532013000", "", IBAN_A, "Direkt-Depot", &["HKWPD"]);
    depot.kind_code = 30;
    c.upd = vec![depot];
    c
}

#[tokio::test]
async fn a_depot_the_bank_does_not_answer_fails_the_fetch_with_the_banks_codes() {
    // #1743: no error code, no statement: not an empty depot worth 0 (alone it fails the sync)
    let (url, _) = mock_bank(vec![WPD_WITHOUT_DATA]);
    let r = depot_connector(&url, true)
        .fetch(&test_ctx())
        .await
        .unwrap_err();
    // nothing else worked either: the sync fails and says why
    assert!(r.to_string().contains("3050 UPD nicht mehr aktuell"), "{r}");
}

#[tokio::test]
async fn a_depot_without_hkwpd_at_the_bank_is_a_hint_not_a_failed_sync() {
    // the only account of the login: nothing to fix, so the sync still ends (#1743)
    let (url, seen) = mock_bank(vec![WPD_WITHOUT_DATA]);
    let r = depot_connector(&url, false)
        .fetch(&test_ctx())
        .await
        .expect("a depot the bank cannot serve is no failed sync");
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        r.hints
            .iter()
            .any(|h| h.contains("von der Bank nicht angeboten")),
        "{:?}",
        r.hints
    );
    // the value stays as it was instead of becoming 0
    assert_eq!(r.balances_unknown.len(), 1);
    assert!(seen.lock().unwrap().is_empty(), "HKWPD is not sent");
}

#[tokio::test]
async fn a_depot_without_hkwpd_keeps_its_value_even_when_hksal_answers() {
    // the HKSAL figure of a depot is not its value: the stored one stays (#1743)
    let (url, _) = mock_bank(vec![SAL_A]);
    let mut c = depot_connector(&url, false);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd[0].allowed.insert("HKSAL".into());
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        r.hints
            .iter()
            .any(|h| h.contains("von der Bank nicht angeboten")),
        "{:?}",
        r.hints
    );
}

#[tokio::test]
async fn a_depot_whose_holdings_were_not_delivered_does_not_take_the_hksal_figure() {
    // HKSAL answers, HKWPD gets no statement: the cash figure is not the depot value (#1743)
    let (url, _) = mock_bank(vec![SAL_A, WPD_WITHOUT_DATA]);
    let mut c = depot_connector(&url, true);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd[0].allowed.insert("HKSAL".into());
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
}

#[tokio::test]
async fn a_depot_without_hkwpd_does_not_take_the_closing_balance_of_its_bookings() {
    // the MT940 fallback must not fill in what the unsupported HKWPD left unknown (#1743)
    let mt940 = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n\
        :61:2501020102DR23,45NDDTNONREF\r\n:86:105?00FOLGELASTSCHRIFT?20Einkauf REWE?32REWE Markt GmbH\r\n\
        :62F:C250103EUR3476,55\r\n";
    let (url, seen) = mock_bank(vec![reply_with_binary("HIKAZ:3:7:3+", mt940)]);
    let mut c = depot_connector(&url, false);
    c.st.versions.insert("HKKAZ".into(), vec![7]);
    c.upd[0].allowed.insert("HKKAZ".into());
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert!(
        seen.lock().unwrap().iter().flatten().any(|i| i == "HKKAZ"),
        "the bookings are still fetched"
    );
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
}

#[tokio::test]
async fn a_depot_known_only_by_its_product_name_keeps_its_value_without_hkwpd() {
    // Kontoart 1 (comdirect style), the product says "Depot": stored as a depot, so its value
    // is one too (#1743)
    let (url, _) = mock_bank(vec![SAL_A]);
    let mut c = depot_connector(&url, false);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd[0].allowed.insert("HKSAL".into());
    c.upd[0].kind_code = 1;
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.accounts[0].kind, AccountKind::Brokerage);
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
    assert!(
        r.hints
            .iter()
            .any(|h| h.contains("von der Bank nicht angeboten")),
        "{:?}",
        r.hints
    );
}

#[tokio::test]
async fn a_depotkonto_without_hkwpd_in_its_upd_stays_a_cash_account() {
    // #2040: Deutsche Bank lists the maxblue Depotkonto with Kontoart 1 and its cash
    // transactions, without HKWPD; the bank offers HKWPD for its depots. Asking HKWPD for it
    // made it a second copy of the depot.
    let (url, seen) = mock_bank(vec![SAL_A]);
    let mut c = depot_connector(&url, true);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd = vec![upd_acc(
        "0123456",
        "01",
        IBAN_A,
        "maxblue Depotkonto",
        &[
            "DKPAE", "HKCAZ", "HKCUB", "HKCUM", "HKFRD", "HKKAZ", "HKPAE", "HKPRO", "HKSAL",
            "HKSPA", "HKTAB", "HKTAN",
        ],
    )];
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.accounts[0].kind, AccountKind::Checking);
    assert_eq!(r.accounts[0].balance_cents, 123456);
    assert!(r.holdings.is_empty());
    let sent = seen.lock().unwrap();
    assert!(!sent.iter().flatten().any(|id| id == "HKWPD"), "{sent:?}");
}

/// HypoVereinsbank (#2997): one HIUPD entry (Kontoart 3, own IBAN) is both the cash account
/// and the depot, with the bookings and HKWPD.
const UPD_CASH_AND_DEPOT: &[u8] = b"HIUPD:5:6:4+0532013000::280:70020270+DE89370400440532013000+KUNDE+3+EUR+Muster+Alex+Depot Plus++HKKAZ:1+HKSAL:1+HKWPD:1'";

/// A login with `upd`. The bank answers balance and bookings (`cash`), then the holdings.
fn cash_and_depot_login(upd: &[u8], cash: bool) -> FinTsConnector {
    let statement = ":16R:FIN\r\n:35B:ISIN DE0000000001\r\n:90B::MRKT//ACTU/EUR10,\r\n:93B::AGGR//UNIT/5,\r\n:19A::HOLD//EUR50,\r\n:16S:FIN\r\n-";
    let bookings = reply_with_binary("HIKAZ:3:7:3+", MT940_CLOSING_347655);
    let holdings = reply_with_binary("HIWPD:3:6:3+", statement);
    let (url, _) = mock_bank(if cash {
        vec![SAL_A, bookings, holdings]
    } else {
        vec![holdings]
    });
    let mut c = depot_connector(&url, true);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.st.versions.insert("HKKAZ".into(), vec![7]);
    c.upd.clear();
    c.learn_bpd(&reply(upd));
    c
}

/// Account reference, name, kind and balance of everything fetched.
fn fetched(r: &crate::connectors::FetchResult) -> Vec<(&str, &str, AccountKind, i64)> {
    r.accounts
        .iter()
        .map(|a| {
            let reference = a.external_ref.as_str();
            (reference, a.name.as_str(), a.kind, a.balance_cents)
        })
        .collect()
}

#[tokio::test]
async fn an_entry_that_is_cash_account_and_depot_becomes_two_accounts() {
    let mut c = cash_and_depot_login(UPD_CASH_AND_DEPOT, true);
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(
        fetched(&r),
        [
            (IBAN_A, "Depot Plus", AccountKind::Checking, 123_456),
            ("0532013000", "Depot", AccountKind::Brokerage, 5_000),
        ]
    );
    let holdings: Vec<&str> = r.holdings.iter().map(|h| h.account_ref.as_str()).collect();
    assert_eq!(holdings, ["0532013000"]);
    assert!(!r.transactions.is_empty());
    assert!(r.transactions.iter().all(|t| t.account_ref == IBAN_A));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}

#[tokio::test]
async fn a_single_refresh_of_the_cash_half_also_reads_the_depot_half() {
    // Stored as one account until now, refreshed as one: the depot half must come along, or
    // the cash balance would be taken for the depot value.
    // A depot half the user switched off is not asked for.
    for (only, skipped, expected) in [
        (IBAN_A, None, vec![IBAN_A, "0532013000"]),
        ("0532013000", None, vec!["0532013000"]),
        (IBAN_A, Some("0532013000"), vec![IBAN_A]),
    ] {
        let mut c = cash_and_depot_login(UPD_CASH_AND_DEPOT, only == IBAN_A);
        let ctx = ConnectContext {
            only_account: Some(only.into()),
            skipped_accounts: skipped.into_iter().map(String::from).collect(),
            ..test_ctx()
        };
        let mut r = c.fetch(&ctx).await.unwrap();
        r.keep_only(only);
        let refs: Vec<&str> = fetched(&r).into_iter().map(|a| a.0).collect();
        assert_eq!(refs, expected);
    }
}

#[tokio::test]
async fn the_depot_half_takes_no_iban_the_sepa_list_has_under_its_number() {
    // another IBAN under the entry's number, for an account the UPD leaves out: its own account
    const LIST: &str = concat!(
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::OK.'",
        "HISPA:3:1:3+J:DE89370400440532013000:HYVEDEMMXXX:0532013000::280:70020270",
        "+J:DE02120300000000202051:HYVEDEMMXXX:0532013000::280:70020270'",
    );
    let (url, _) = mock_bank(vec![LIST]);
    let mut c = depot_connector(&url, true);
    c.st.versions.insert("HKSPA".into(), vec![1]);
    c.upd.clear();
    c.learn_bpd(&reply(UPD_CASH_AND_DEPOT));
    let list = c.account_list(&test_ctx()).await;
    let labels: Vec<String> = list
        .accounts
        .iter()
        .map(|(a, _)| account_label(a))
        .collect();
    assert_eq!(labels, [IBAN_A, "0532013000", IBAN_B]);
}

#[tokio::test]
async fn a_cash_account_whose_depot_the_bank_lists_itself_is_not_split() {
    // the depot has an entry of its own under the same number, as at comdirect (#805)
    let upd = [
        UPD_CASH_AND_DEPOT,
        b"HIUPD:6:6:4+0532013000:01:280:70020270++KUNDE+30+EUR+Muster+Alex+Depot++HKWPD:1'",
    ]
    .concat();
    let mut c = cash_and_depot_login(&upd, true);
    let r = c.fetch(&test_ctx()).await.unwrap();
    let refs: Vec<&str> = fetched(&r).into_iter().map(|a| a.0).collect();
    assert_eq!(refs, [IBAN_A, "0532013000-01"]);
}

/// A Sparkasse's answer to HKWPD for a depot whose HIUPD leaves it out (#2778).
const WPD_ACCOUNT_NOT_ASSIGNED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Die Nachricht enthält Fehler.'HIRMS:3:2:3+9010::Der Auftrag wurde nicht ausgeführt.+9010::Konto nicht zugeordnet. (MOB90000000071)'";

#[tokio::test]
async fn a_deka_depot_whose_upd_leaves_out_hkwpd_is_not_asked_for_its_holdings() {
    // #2778: the Sparkasse offers HKWPD (HIWPDS v5) but lists a Deka depot (Kontoart 60)
    // with HKSAL and its own DK jobs only. HKWPD came back as 9010 "Konto nicht zugeordnet"
    // on every sync; the depot is one the bank does not serve, not a failed fetch.
    let (url, seen) = mock_bank(vec![SAL_A, WPD_ACCOUNT_NOT_ASSIGNED]);
    let mut c = depot_connector(&url, true);
    c.st.versions.insert("HKWPD".into(), vec![5]);
    c.st.versions.insert("HKSAL".into(), vec![8]);
    let mut deka = upd_acc(
        "1234567890",
        "",
        "",
        "Deka-Depot",
        &["DKFDA", "DKPSA", "HKPAE", "HKSAL", "HKTAN"],
    );
    deka.kind_code = 60;
    c.upd = vec![deka];
    let r = c.fetch(&test_ctx()).await.unwrap();
    let sent = seen.lock().unwrap();
    assert!(!sent.iter().flatten().any(|id| id == "HKWPD"), "{sent:?}");
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(
        r.hints
            .iter()
            .any(|h| h.contains("von der Bank nicht angeboten")),
        "{:?}",
        r.hints
    );
    assert_eq!(r.accounts[0].kind, AccountKind::Brokerage);
}

/// A Sparkasse's Deka depot: Kontoart 60, no IBAN, HKSAL but no HKWPD in its HIUPD (#2778).
fn deka_depot(url: &str, allowed: &[&str]) -> FinTsConnector {
    let mut c = depot_connector(url, true);
    c.st.versions.insert("HKSAL".into(), vec![8]);
    let mut deka = upd_acc("1234567890", "", "", "Deka-Depot", allowed);
    deka.kind_code = 60;
    c.upd = vec![deka];
    c
}

#[tokio::test]
async fn a_fonds_depot_without_hkwpd_takes_its_balance_as_its_value() {
    // #2832: the Sparkasse's online banking shows a Deka depot's balance as its value
    let (url, _) = mock_bank(vec![SAL_A]);
    let r = deka_depot(&url, &["DKFDA", "HKSAL", "HKTAN"])
        .fetch(&test_ctx())
        .await
        .unwrap();
    assert!(r.balances_unknown.is_empty(), "{:?}", r.balances_unknown);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    // no positions: the hint stays
    assert!(
        r.hints
            .iter()
            .any(|h| h.contains("von der Bank nicht angeboten")),
        "{:?}",
        r.hints
    );
}

#[tokio::test]
async fn a_fonds_depot_takes_its_balance_also_when_asked_after_the_bookings() {
    // #1828: the bank wanted a TAN for HKSAL before, so it is asked last (#2832)
    let (url, seen) = mock_bank(vec![SAL_TAN_DEMANDED, SAL_A]);
    let mut c = deka_depot(&url, &["HKSAL"]);
    c.st.sca_seen.insert("HKSAL".into());
    let (ctx, asked) = tan_prompt(crate::connectors::PromptAnswer::Code(SecretString::new(
        "123456".into(),
    )));
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKSAL"]);
    assert!(r.balances_unknown.is_empty(), "{:?}", r.balances_unknown);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
}

#[tokio::test]
async fn a_fonds_depot_asks_for_its_late_balance_even_after_a_closing_balance() {
    // #1828 leaves out the late HKSAL when the bookings carry a closing balance; that one is
    // no Fonds-Depot's value, so HKSAL is still asked (review of #2947)
    let (url, seen) = mock_bank(vec![
        reply_with_binary("HIKAZ:3:7:3+", MT940_CLOSING_347655),
        SAL_TAN_DEMANDED,
        SAL_A,
    ]);
    let mut c = deka_depot(&url, &["HKKAZ", "HKSAL"]);
    c.st.versions.insert("HKKAZ".into(), vec![7]);
    c.st.sca_seen.insert("HKSAL".into());
    let (ctx, asked) = tan_prompt(crate::connectors::PromptAnswer::Code(SecretString::new(
        "123456".into(),
    )));
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ", "HKSAL"]);
    assert!(r.balances_unknown.is_empty(), "{:?}", r.balances_unknown);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
}

#[tokio::test]
async fn an_automatic_sync_does_not_ask_a_fonds_depots_late_balance_after_a_closing_balance() {
    // it could not ask for the TAN: the job would be left out and the sync back off (#1828)
    let (url, seen) = mock_bank(vec![reply_with_binary(
        "HIKAZ:3:7:3+",
        MT940_CLOSING_347655,
    )]);
    let mut c = deka_depot(&url, &["HKKAZ", "HKSAL"]);
    c.st.versions.insert("HKKAZ".into(), vec![7]);
    c.st.sca_seen.insert("HKSAL".into());
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ"]);
    assert!(!r.approval_skipped);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
}

#[tokio::test]
async fn a_fonds_depot_without_hkwpd_does_not_take_the_closing_balance_of_its_bookings() {
    // only its own HKSAL balance is a Fonds-Depot's value (#2832), not the bookings' (#1743)
    let mt940 = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n\
        :61:2501020102DR23,45NDDTNONREF\r\n:86:105?00FOLGELASTSCHRIFT?20Einkauf REWE?32REWE Markt GmbH\r\n\
        :62F:C250103EUR3476,55\r\n";
    let (url, _) = mock_bank(vec![reply_with_binary("HIKAZ:3:7:3+", mt940)]);
    let mut c = deka_depot(&url, &["HKKAZ"]);
    c.st.versions.insert("HKKAZ".into(), vec![7]);
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.balances_unknown.len(), 1, "{:?}", r.balances_unknown);
}

#[tokio::test]
async fn an_empty_depot_statement_is_a_finished_fetch_with_value_0() {
    let (url, _) = mock_bank(vec![WPD_WITH_DATA]);
    let r = depot_connector(&url, true)
        .fetch(&test_ctx())
        .await
        .unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.accounts[0].balance_cents, 0);
    assert!(r.balances_unknown.is_empty());
}

#[tokio::test]
async fn bookings_known_to_need_a_tan_are_left_out_of_an_automatic_fetch() {
    // #1828: HKCAZ wanted a TAN the last time; MT940 would send the next one to the app, so
    // neither is requested. Not a case for the 90-day hint: a shorter period would not help.
    let (url, seen) = mock_bank(vec![BALANCE]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKCAZ": [1], "HKKAZ": [7]}, "tan_required": {"HKCAZ": true, "HKKAZ": true}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"], "sca_seen": ["HKCAZ"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKSAL"]),
        upd_acc(
            "0000202051",
            "",
            IBAN_B,
            "Verrechnungskonto",
            &["HKCAZ", "HKKAZ"],
        ),
    ];
    let ctx = ConnectContext {
        since: days_ago(200),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            !seen.iter().flatten().any(|i| i == "HKCAZ" || i == "HKKAZ"),
            "{seen:?}"
        );
    }
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with(IBAN_B), "{:?}", r.warnings);
    assert!(r.warnings[0].contains("HKCAZ"), "{:?}", r.warnings);
    assert!(r.hints.is_empty(), "{:?}", r.hints);
    assert_eq!(r.balances_unknown, vec![IBAN_B.to_string()]);
}

#[tokio::test]
async fn a_login_tan_the_bank_asks_again_for_does_not_approve_the_dialog() {
    // #1828 (review of #1839): the answer to the TAN asks for a new one, so nothing
    // was accepted; a later reply without SCA may still clear `sca_seen`
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKTAN": [6]}, "tan_required": {}});
    for (answer, approved) in [(TAN_DEMANDED, false), (ACCEPT, true)] {
        let (url, _seen) = mock_bank(vec![answer]);
        let mut c = two_step_connector(&url, state.clone());
        c.task_reference = Some("TASK1".into());
        let tan = ChallengeResponse::Code(SecretString::new("123456".into()));
        c.respond(&test_ctx(), tan).await.unwrap();
        assert_eq!(c.sca_in_dialog, approved, "{answer}");
    }
}

#[tokio::test]
async fn the_account_list_that_comes_with_the_login_approval_is_learned() {
    // #3131: a bank that wants a TAN at the dialog init (Commerzbank) sends the changed user
    // parameter data (3050 "UPD nicht mehr aktuell") with the answer to the approval, not with
    // the init. Without it no account has a HIUPD: credit cards (which need HKKKU/DKKKU there)
    // were never fetched, and every account came from HKSPA alone.
    let reply: &'static str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+3060::Bitte beachten Sie die enthaltenen Warnungen/Hinweise.'HIRMS:3:2:3+3050::UPD nicht mehr aktuell, aktuelle UPD wird mitgesandt.+0020::Auftrag ausgefuehrt.'HIUPA:4:4:4+KUNDE+3+0'HIUPD:5:6:4+0532013000::280:50010517+DE89370400440532013000+KUNDE+1+EUR+Muster+Alex+Girokonto++HKSAL:1+HKKAZ:1'HIUPD:6:6:4+4000123456789012::280:50010517++KUNDE+3+EUR+Muster+Alex+Kreditkarte++DKKKU:1+HKKKU:1'";
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKTAN": [6]}, "tan_required": {}});
    let (url, _seen) = mock_bank(vec![reply]);
    let mut c = two_step_connector(&url, state);
    c.task_reference = Some("TASK1".into());
    assert!(c.upd.is_empty());
    let tan = ChallengeResponse::Code(SecretString::new("123456".into()));
    c.respond(&test_ctx(), tan).await.unwrap();
    let numbers: Vec<&str> = c.upd.iter().map(|a| a.account_number.as_str()).collect();
    assert_eq!(numbers, ["0532013000", "4000123456789012"]);
    assert!(
        c.upd[1].allowed.iter().any(|j| j == "DKKKU"),
        "{:?}",
        c.upd[1].allowed
    );
}

#[tokio::test]
async fn an_automatic_fetch_sends_further_pages_of_a_job_approved_in_the_app() {
    // review of #1882: an automatic sync learns HKCAZ from an app approval it then gets; the
    // next page of that request (3040) must still go out, or page 1's bookings are lost.
    // Jobs remembered before the sync, learned without an approval, or learned while only
    // another job was approved, stay left out.
    let seg = || super::syntax::SegmentBuilder::new("HKCAZ", 3, 1).build();
    for (stored, approved, sent) in [
        (false, Some("HKCAZ"), true),
        (true, Some("HKCAZ"), false),
        (false, None, false),
        (false, Some("HKSAL"), false),
    ] {
        let (url, seen) = mock_bank(vec![ACCEPT]);
        let mut c = savings_needing_sca_seen(&url, &["HKCAZ"]);
        if stored {
            c.stored.sca_seen.insert("HKCAZ".into());
        }
        if let Some(job) = approved {
            c.sca_in_dialog = true;
            c.sca_approved.insert(job.into());
        }
        let r = c.request(&test_ctx(), "HKCAZ", seg()).await;
        assert_eq!(
            r.is_ok(),
            sent,
            "stored={stored} approved={approved:?}: {r:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), usize::from(sent));
    }
}

const MT940_NO_CLOSING: &str = ":20:STARTUMSE\r\n:25:52090000/0012345678\r\n:28C:00000/001\r\n:60F:C250101EUR1000,00\r\n:61:2501030103CR2500,00NTRFNONREF\r\n:86:166?00GUTSCHRIFT?20SVWZ+Gehalt Januar?32Muster GmbH\r\n-\r\n";

/// One checking account allowing HKSAL + HKKAZ, both needing a TAN at the bank (flatex, #1828).
fn flatex_like(url: &str, sca_seen: &[&str]) -> FinTsConnector {
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKSAL": [7], "HKKAZ": [7], "HKTAN": [6]}, "tan_required": {"HKSAL": true, "HKKAZ": true}, "sca_seen": sca_seen});
    let mut c = two_step_connector(url, state);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Verrechnungskonto",
        &["HKSAL", "HKKAZ"],
    )];
    c.task_reference = Some("LOGINTASK".into());
    c
}

fn tan_prompt(
    answer: crate::connectors::PromptAnswer,
) -> (ConnectContext, tokio::task::JoinHandle<Vec<Phase>>) {
    let answer = Some(answer);
    let (prompt, asked) = answering_prompt(move |_| {
        // every question is answered the same way
        answer.as_ref().map(|a| match a {
            crate::connectors::PromptAnswer::Skip => crate::connectors::PromptAnswer::Skip,
            _ => crate::connectors::PromptAnswer::Code(SecretString::new("123456".into())),
        })
    });
    (
        ConnectContext {
            prompt: Some(prompt),
            ..test_ctx()
        },
        asked,
    )
}

fn business_requests(seen: &[Vec<String>]) -> Vec<String> {
    seen.iter()
        .flatten()
        .filter(|i| *i == "HKSAL" || *i == "HKKAZ")
        .cloned()
        .collect()
}

#[tokio::test]
async fn the_closing_balance_of_the_bookings_saves_the_tan_for_the_balance() {
    // #1828 (flatex): HKSAL is known to want a TAN; the bookings come first and their
    // :62F: is the balance, so one TAN per account
    let (url, seen) = mock_bank(vec![
        TAN_DEMANDED,
        reply_with_binary("HIKAZ:3:7:3+", MT940_CLOSING_347655),
    ]);
    let mut c = flatex_like(&url, &["HKSAL"]);
    let (ctx, asked) = tan_prompt(crate::connectors::PromptAnswer::Code(SecretString::new(
        "123456".into(),
    )));
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.accounts[0].balance_cents, 347_655);
    assert_eq!(r.accounts[0].balance_date, "2025-01-03");
    assert!(r.balances_unknown.is_empty());
    assert_eq!(asked.await.unwrap().len(), 1);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ"]);
}

#[tokio::test]
async fn the_balance_is_asked_for_after_bookings_without_a_closing_balance() {
    let (url, seen) = mock_bank(vec![
        TAN_DEMANDED,
        reply_with_binary("HIKAZ:3:7:3+", MT940_NO_CLOSING),
        SAL_TAN_DEMANDED,
        SAL_A,
    ]);
    let mut c = flatex_like(&url, &["HKSAL"]);
    let (ctx, asked) = tan_prompt(crate::connectors::PromptAnswer::Code(SecretString::new(
        "123456".into(),
    )));
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert!(r.balances_unknown.is_empty());
    assert_eq!(asked.await.unwrap().len(), 2);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ", "HKSAL"]);
}

#[tokio::test]
async fn a_skipped_tan_for_the_bookings_also_leaves_out_the_balance() {
    let (url, seen) = mock_bank(vec![TAN_DEMANDED, SAL_A]);
    let mut c = flatex_like(&url, &["HKSAL"]);
    let (ctx, asked) = tan_prompt(crate::connectors::PromptAnswer::Skip);
    // nothing was read: the fetch fails (the account's balance stays unknown, not 0)
    let e = c.fetch(&ctx).await.unwrap_err().to_string();
    drop(ctx);
    assert!(e.contains("übersprungen"), "{e}");
    assert_eq!(asked.await.unwrap().len(), 1);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ"]);
    assert!(c.tan_skipped);
}

#[tokio::test]
async fn the_balance_stays_first_when_the_bank_has_not_asked_for_a_tan_for_it() {
    let (url, seen) = mock_bank(vec![
        SAL_A,
        reply_with_binary("HIKAZ:3:7:3+", MT940_CLOSING_347655),
    ]);
    let mut c = flatex_like(&url, &[]);
    let r = c.fetch(&test_ctx()).await.unwrap();
    assert_eq!(r.accounts[0].balance_cents, 123_456);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKSAL", "HKKAZ"]);
}

#[tokio::test]
async fn a_tan_skipped_before_the_bookings_does_not_leave_out_the_balance() {
    // review of #1882: only a skipped TAN for the bookings leaves out the late HKSAL; one
    // skipped for the depot request (HKWPD) before them does not
    let (url, seen) = mock_bank(vec![
        TAN_DEMANDED, // HKWPD: skipped
        TAN_DEMANDED, // HKKAZ: TAN typed
        reply_with_binary("HIKAZ:3:7:3+", MT940_NO_CLOSING),
        SAL_TAN_DEMANDED, // late HKSAL: TAN typed
        SAL_A,
    ]);
    let mut c = flatex_like(&url, &["HKSAL"]);
    c.st.versions.insert("HKWPD".into(), vec![6]);
    c.upd = vec![upd_acc(
        "0532013000",
        "",
        IBAN_A,
        "Depot",
        &["HKSAL", "HKKAZ", "HKWPD"],
    )];
    // a depot with bookings of its own; with Kontoart 1 it would be split in two (#2997)
    c.upd[0].kind_code = 30;
    let mut first = true;
    let (prompt, asked) = answering_prompt(move |_| {
        Some(if std::mem::take(&mut first) {
            crate::connectors::PromptAnswer::Skip
        } else {
            crate::connectors::PromptAnswer::Code(SecretString::new("123456".into()))
        })
    });
    let ctx = ConnectContext {
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 3);
    assert_eq!(business_requests(&seen.lock().unwrap()), ["HKKAZ", "HKSAL"]);
    // the late HKSAL was asked for; but the depot's holdings were not read (#1743), so no other
    // figure stands in for its value: the stored balance stays
    assert_eq!(r.balances_unknown, vec![IBAN_A.to_string()]);
}

#[tokio::test]
async fn a_partial_card_reply_is_no_complete_list() {
    // #2113: only a complete card list may retire stored holds
    let complete = |reply: &'static str| async move {
        let (url, _) = mock_bank(vec![reply]);
        let mut state = synced();
        state["versions"] = serde_json::json!({"HKKKU": [1]});
        let mut c = two_step_connector(&url, state);
        let acc = sepa_acc("", "5232000011112222");
        let (_, _, complete) = c
            .statements_card(&test_ctx(), "HKKKU", &acc, "card", "EUR")
            .await
            .unwrap();
        complete
    };
    const OK: &str =
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::ok'HIKKU:3:1:3+5232000011112222'";
    const PARTIAL: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::ok'HIRMS:3:2:4+3997::Teilweise ausgefuehrt'HIKKU:4:1:3+5232000011112222'";
    assert!(complete(OK).await);
    assert!(!complete(PARTIAL).await);
}

#[tokio::test]
async fn a_failed_card_fetch_still_lists_the_holds_of_the_other_accounts() {
    // #2155: a card request that fails keeps only the card's holds; the giro
    // account's complete camt list still retires its holds the bank no longer lists
    const REJECTED: &str = "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+9050::Teilweise fehlerhaft.'HIRMS:3:2:3+9210::Auftrag abgelehnt.'";
    let (url, seen) = mock_bank(vec![ACCEPT, REJECTED]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKCAZ": [1], "HKKKU": [1]}, "tan_required": {}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKCAZ"]),
        upd_acc("5232000011112222", "", "", "Visa", &["HKKKU"]),
    ];

    let r = c.fetch(&test_ctx()).await.unwrap();

    let sent: Vec<String> = seen.lock().unwrap().iter().flatten().cloned().collect();
    assert!(
        ["HKCAZ", "HKKKU"]
            .iter()
            .all(|id| sent.iter().any(|s| s == id)),
        "{sent:?}"
    );
    assert!(
        r.warnings.iter().any(|w| w.contains("HKKKU")),
        "{:?}",
        r.warnings
    );
    assert_eq!(r.hold_prefix.as_deref(), Some(super::camt::HOLD_PREFIX));
    // only the failed card keeps its holds, the giro account is reconciled
    let giro = r
        .accounts
        .iter()
        .find(|a| a.iban.replace(' ', "") == IBAN_A)
        .map(|a| a.external_ref.clone())
        .expect("giro account");
    assert_eq!(r.holds_incomplete.len(), 1, "{:?}", r.holds_incomplete);
    assert!(!r.holds_incomplete[0].is_empty());
    assert!(
        !r.holds_incomplete.contains(&giro),
        "{:?}",
        r.holds_incomplete
    );
}

#[tokio::test]
async fn an_empty_card_list_gives_no_requested_start() {
    // #2155: a reply without card data proves no day, so old holds are not
    // looked for from the requested start
    const EMPTY_CARD: &str =
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::ok'HIKKU:3:1:3+5232000011112222'";
    let (url, _) = mock_bank(vec![ACCEPT, EMPTY_CARD]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"HKCAZ": [1], "HKKKU": [1]}, "tan_required": {}, "camt_formats": ["urn:iso:std:iso:20022:tech:xsd:camt.052.001.08"]});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![
        upd_acc("0532013000", "", IBAN_A, "Girokonto", &["HKCAZ"]),
        upd_acc("5232000011112222", "", "", "Visa", &["HKKKU"]),
    ];

    let r = c.fetch(&test_ctx()).await.unwrap();

    assert!(r.holds_since.is_empty(), "{:?}", r.holds_since);
}

#[tokio::test]
async fn a_card_balance_of_zero_is_a_reported_balance() {
    // a settled card: without this mark storing takes the 0 for "no data" and keeps
    // the amount that was open before the settlement
    let (url, _) = mock_bank(vec![
        "HNHBK:1:3+000000000000+300+DIALOG1+1'HIRMG:2:2+0010::Nachricht entgegengenommen.'DIKKU:3:2:3+5232000011112222++C:0,:EUR:20261202:1200'",
    ]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"DKKKU": [2]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc("5232000011112222", "", "", "Visa", &["DKKKU"])];

    let r = c.fetch(&test_ctx()).await.unwrap();

    assert_eq!(r.accounts[0].kind, AccountKind::CreditCard);
    assert_eq!(r.accounts[0].balance_cents, 0);
    assert_eq!(
        r.balances_reported,
        vec![r.accounts[0].external_ref.clone()]
    );
}

#[tokio::test]
async fn the_zero_of_a_debit_card_is_not_a_reported_balance() {
    // the connector sets it itself: a debit card the user keeps as a credit card
    // must not lose its stored amount to it
    let (url, _) = mock_bank(vec![ACCEPT]);
    let state = serde_json::json!({"system_id": "123", "sec_func": "946", "tan_method_name": "", "tan_medium": "", "versions": {"DKKKU": [2]}, "tan_required": {}});
    let mut c = two_step_connector(&url, state);
    c.upd = vec![upd_acc(
        "5232000011112222",
        "",
        "",
        "Visa Debit",
        &["DKKKU"],
    )];

    let r = c.fetch(&test_ctx()).await.unwrap();

    assert_eq!(r.accounts[0].kind, AccountKind::Checking);
    assert_eq!(r.accounts[0].balance_cents, 0);
    assert!(r.balances_reported.is_empty());
}

#[tokio::test]
async fn sparkasse_statements_fall_back_to_e_postfach_when_fints_offers_none() {
    // #2633: Sparkasse BLZ (29050101) whose HIUPD omits HKEKA/HKEKP falls back
    // directly to the myif e-Postfach instead of returning the "no statements" hint.
    use crate::connectors::sparkasse_postfach::{Binary, Page, Portal, PostfachState, ScaStatus};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct StubPortal {
        gets: Mutex<VecDeque<Page>>,
        posts: Mutex<VecDeque<Page>>,
        bins: Mutex<VecDeque<Binary>>,
    }
    #[async_trait::async_trait]
    impl Portal for StubPortal {
        fn seed_cookies(&self, _: &[(String, String)]) {}
        fn cookies(&self) -> Vec<(String, String)> {
            vec![("DeviceID".into(), "dev1".into())]
        }
        async fn get(&self, _: &str) -> CoreResult<Page> {
            Ok(self.gets.lock().unwrap().pop_front().unwrap())
        }
        async fn post(&self, path: &str, _: &[(String, String)]) -> CoreResult<Page> {
            if path.contains("logout") {
                return Ok(Page::default());
            }
            Ok(self.posts.lock().unwrap().pop_front().unwrap())
        }
        async fn post_binary(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            Ok(self.bins.lock().unwrap().pop_front().unwrap())
        }
        async fn post_multipart(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            Ok(self.bins.lock().unwrap().pop_front().unwrap())
        }
        async fn get_binary(&self, _: &str) -> CoreResult<Binary> {
            Ok(self.bins.lock().unwrap().pop_front().unwrap())
        }
        async fn sca_status(&self, _: &str) -> CoreResult<ScaStatus> {
            Ok(ScaStatus::Approved)
        }
    }

    let iban = "DE93290501010012345678";
    let inbox = r##"<html><body data-wfid="NBF_POSTBOX_INBOX">
        <form action="/de/home/onlinebanking/e_postfach/Posteingang.html?sp:ac=p1" method="post">
            <button type="submit" name="dl" disabled>Herunterladen</button>
            <tr class="postbox-message-row"><td>
                <input type="checkbox" name="cb" value="t1">
                <a class="postbox-message" href="/doc1">Kontoauszug 11/2026 vom 01.12.2026 zu Konto 12345678</a>
            </td></tr>
        </form></body></html>"##
        .to_string();
    let sammel = r#"<html><body data-wfid="NBF_POSTBOX_MULTIDOWNLOAD">
        <form action="/de/home/onlinebanking/e_postfach/sammeldownload.html?sp:ac=m1" method="post">
            <input type="submit" name="s" value="Senden">
        </form></body></html>"#;

    let portal = std::sync::Arc::new(StubPortal {
        gets: Mutex::new(VecDeque::from([Page {
            body: inbox,
            location: None,
        }])),
        posts: Mutex::new(VecDeque::from([Page {
            body: sammel.into(),
            location: None,
        }])),
        bins: Mutex::new(VecDeque::from([Binary {
            bytes: b"%PDF-1.4 statement".to_vec(),
            content_type: "application/pdf".into(),
            location: None,
        }])),
    });

    let (url, seen) = mock_bank(vec![ACCEPT]);
    let state = serde_json::json!({
        "system_id": "123",
        "sec_func": "923",
        "tan_method_name": "pushTAN 2.0",
        "tan_medium": "",
        "versions": {"HKSAL": [7], "HKEKA": [3], "HKTAN": [7]},
        "tan_required": {},
        "postfach": PostfachState {
            cookies: vec![("DeviceID".into(), "dev1".into())],
            documents: Vec::new(),
        }
    });
    let mut c = two_step_connector(&url, state);
    c.blz = "29050101".into();
    c.upd = vec![upd_acc(
        "12345678",
        "",
        iban,
        "Girokonto",
        &["HKSAL", "HKCAZ"],
    )];
    c.postfach_portal = Some(portal);

    let ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(iban.to_string()),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    assert_eq!(r.documents.len(), 1);
    assert_eq!(r.documents[0].account_ref, iban);
    assert_eq!(r.documents[0].doc_type, "kontoauszug");
    assert!(r.single_account);
    assert!(r.hints.is_empty());
    // FinTS must NOT have attempted HKEKA since HIUPD omitted it.
    assert!(
        !seen.lock().unwrap().iter().flatten().any(|s| s == "HKEKA"),
        "HKEKA must not be sent when HIUPD omits it"
    );
    // Persisted FinTsState keeps the downloaded doc id inside `postfach`.
    let saved: FinTsState = r.state.unwrap().decode().unwrap();
    assert_eq!(saved.postfach.unwrap().documents.len(), 1);
}

#[tokio::test]
async fn sparkasse_statements_fall_back_to_e_postfach_when_hkeka_returns_9370() {
    // Even if HIUPD does not exclude HKEKA, a 9370 ("keine Auftragsberechtigung")
    // on HKEKA triggers the Sparkasse e-Postfach fallback instead of failing.
    use crate::connectors::sparkasse_postfach::{Binary, Page, Portal, PostfachState, ScaStatus};

    struct EmptyInboxPortal;
    #[async_trait::async_trait]
    impl Portal for EmptyInboxPortal {
        fn seed_cookies(&self, _: &[(String, String)]) {}
        fn cookies(&self) -> Vec<(String, String)> {
            vec![("DeviceID".into(), "dev1".into())]
        }
        async fn get(&self, _: &str) -> CoreResult<Page> {
            Ok(Page {
                body: r#"<body data-wfid="NBF_POSTBOX_INBOX"></body>"#.into(),
                location: None,
            })
        }
        async fn post(&self, _: &str, _: &[(String, String)]) -> CoreResult<Page> {
            Ok(Page::default())
        }
        async fn post_binary(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn post_multipart(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn get_binary(&self, _: &str) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn sca_status(&self, _: &str) -> CoreResult<ScaStatus> {
            Ok(ScaStatus::Approved)
        }
    }

    let iban = "DE93290501010012345678";
    let reject_9370 = "HNHBK:1:3+000000000000+300+D1+2'HIRMG:2:2+9050::Die Nachricht enthaelt Fehler.'HIRMS:3:2:3+9010::Der Auftrag wurde nicht ausgefuehrt.+9370::Es ist keine Auftragsberechtigung vorhanden.'";
    let (url, seen) = mock_bank(vec![reject_9370, ACCEPT]);
    let state = serde_json::json!({
        "system_id": "123",
        "sec_func": "923",
        "tan_method_name": "pushTAN 2.0",
        "tan_medium": "",
        "versions": {"HKSAL": [7], "HKEKA": [3], "HKTAN": [7]},
        "tan_required": {},
        "postfach": PostfachState {
            cookies: vec![("DeviceID".into(), "dev1".into())],
            documents: Vec::new(),
        }
    });
    let mut c = two_step_connector(&url, state);
    c.blz = "29050101".into();
    c.upd = vec![upd_acc(
        "12345678",
        "",
        iban,
        "Girokonto",
        &["HKSAL", "HKEKA"],
    )];
    c.postfach_portal = Some(std::sync::Arc::new(EmptyInboxPortal));

    let ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(iban.to_string()),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    assert!(r.documents.is_empty());
    assert!(r.warnings.is_empty());
    assert!(seen.lock().unwrap().iter().flatten().any(|s| s == "HKEKA"));
}

#[tokio::test]
async fn sparkasse_statements_skip_fints_dialog_only_for_denied_account() {
    let iban_denied = "DE93290501010012345678";
    let iban_other = "DE64290501010087654321";
    let (url, seen) = mock_bank(vec![]);
    let state = serde_json::json!({
        "system_id": "123",
        "sec_func": "923",
        "tan_method_name": "pushTAN 2.0",
        "tan_medium": "",
        "versions": {"HKSAL": [7]},
        "tan_required": {},
        "postfach": {"cookies": [["DeviceID", "dev1"]], "documents": []},
        "fints_statements_denied": [iban_denied]
    });
    let mut c = FinTsConnector::new("29050101");
    let mut ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(iban_denied.to_string()),
        state: crate::secret::SecretJson::encode(&state).unwrap(),
        ..test_ctx()
    };
    ctx.settings.insert(
        "fints.url.29050101".into(),
        crate::secret::SecretString::new(url.clone()),
    );
    ctx.settings.insert(
        "fints.product_id".into(),
        crate::secret::SecretString::new("TESTPRODUCT".into()),
    );

    let phase = c.begin(&ctx).await.unwrap();
    assert!(matches!(phase, Phase::Ready));
    assert!(c.postfach_only);
    assert!(
        seen.lock().unwrap().is_empty(),
        "FinTS must not be contacted when this account is in fints_statements_denied"
    );

    // Another account on the same login (even with `postfach` set) must NOT skip FinTS.
    let (url2, seen2) = mock_bank(vec!["HNHBK:1:3+000000000000+300+D1+1'HIRMG:2:2+0010::ok'"]);
    let mut c2 = FinTsConnector::new("29050101");
    let mut ctx2 = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(iban_other.to_string()),
        state: crate::secret::SecretJson::encode(&state).unwrap(),
        ..test_ctx()
    };
    ctx2.settings.insert(
        "fints.url.29050101".into(),
        crate::secret::SecretString::new(url2),
    );
    ctx2.settings.insert(
        "fints.product_id".into(),
        crate::secret::SecretString::new("TESTPRODUCT".into()),
    );
    let phase2 = c2.begin(&ctx2).await.unwrap();
    assert!(matches!(phase2, Phase::Ready));
    assert!(!c2.postfach_only);
    assert!(!seen2.lock().unwrap().is_empty());
}

#[test]
fn failed_fetch_keeps_postfach_trust_cookies_but_drops_unsaved_doc_ids() {
    use crate::connectors::sparkasse_postfach::PostfachState;
    let mut c = FinTsConnector::new("29050101");
    c.stored.postfach = Some(PostfachState {
        cookies: Vec::new(),
        documents: vec!["old_doc|2026-01-01".into()],
    });
    c.st.postfach = Some(PostfachState {
        cookies: vec![("DeviceID".into(), "fresh_dev".into())],
        documents: vec!["old_doc|2026-01-01".into(), "unsaved_doc|2026-02-01".into()],
    });
    c.postfach_changed = true;
    let kept: FinTsState = c.state_after_failed_fetch().unwrap().decode().unwrap();
    let pf = kept.postfach.unwrap();
    assert_eq!(pf.cookies, vec![("DeviceID".into(), "fresh_dev".into())]);
    assert_eq!(pf.documents, vec!["old_doc|2026-01-01"]);
}

#[tokio::test]
async fn empty_hiupd_allowed_list_does_not_clear_confirmed_statement_denial() {
    let iban = "DE93290501010012345678";
    let (url, _) = mock_bank(vec![
        "HNHBK:1:3+000000000000+300+D1+1'HIRMG:2:2+0010::ok'HISAL:3:7:3+0012345678::280:29050101+Giro+EUR+C:100,00:EUR:20261201'",
        ACCEPT,
    ]);
    let mut c = two_step_connector(&url, synced());
    c.blz = "29050101".into();
    c.st.versions.insert("HKEKA".into(), vec![3]);
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.st.fints_statements_denied.push(iban.into());
    // HIUPD with empty `allowed` list (bank sent no per-account job list).
    c.upd.push(UpdAccount {
        account_number: "0012345678".into(),
        blz: "29050101".into(),
        iban: iban.into(),
        currency: "EUR".into(),
        kind_code: 1,
        ..Default::default()
    });
    let r = c.fetch(&test_ctx()).await.unwrap();
    let saved: FinTsState = r.state.unwrap().decode().unwrap();
    assert!(
        saved.fints_statements_denied.iter().any(|x| x == iban),
        "empty HIUPD allowed list must not clear a confirmed denial"
    );
    assert_eq!(saved.postfach_accounts.len(), 1);
    assert_eq!(saved.postfach_accounts[0].number, "12345678");
}

#[tokio::test]
async fn sparkasse_auto_statements_skip_portal_without_trust_cookie_even_with_prompt() {
    use crate::connectors::sparkasse_postfach::{Binary, Page, Portal, ScaStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingPortal {
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Portal for CountingPortal {
        fn seed_cookies(&self, _: &[(String, String)]) {}
        fn cookies(&self) -> Vec<(String, String)> {
            Vec::new()
        }
        async fn get(&self, _: &str) -> CoreResult<Page> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Page::default())
        }
        async fn post(&self, _: &str, _: &[(String, String)]) -> CoreResult<Page> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Page::default())
        }
        async fn post_binary(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn post_multipart(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn get_binary(&self, _: &str) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn sca_status(&self, _: &str) -> CoreResult<ScaStatus> {
            unreachable!()
        }
    }

    let iban = "DE93290501010012345678";
    let (url, _) = mock_bank(vec![
        "HNHBK:1:3+000000000000+300+D1+1'HIRMG:2:2+0010::ok'HISAL:3:7:3+0012345678::280:29050101+Giro+EUR+C:100,00:EUR:20261201'",
        ACCEPT,
    ]);
    let mut c = two_step_connector(&url, synced());
    c.blz = "29050101".into();
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.upd = vec![upd_acc("12345678", "", iban, "Girokonto", &["HKSAL"])];
    let portal = std::sync::Arc::new(CountingPortal {
        calls: AtomicUsize::new(0),
    });
    c.postfach_portal = Some(portal.clone());

    let (prompt, asked) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Skip));
    let ctx = ConnectContext {
        documents: crate::connectors::Documents::On {
            statements: vec![iban.to_string()],
            catchup_since: None,
        },
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert!(asked.await.unwrap().is_empty());
    assert_eq!(portal.calls.load(Ordering::SeqCst), 0);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(!r.approval_skipped);
}

#[tokio::test]
async fn sparkasse_auto_statements_interactive_skip_clears_stale_cookie() {
    use crate::connectors::sparkasse_postfach::{Binary, Page, Portal, PostfachState, ScaStatus};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ExpiredPortal {
        calls: AtomicUsize,
        gets: Mutex<VecDeque<Page>>,
        posts: Mutex<VecDeque<Page>>,
    }
    #[async_trait::async_trait]
    impl Portal for ExpiredPortal {
        fn seed_cookies(&self, _: &[(String, String)]) {}
        fn cookies(&self) -> Vec<(String, String)> {
            Vec::new()
        }
        async fn get(&self, _: &str) -> CoreResult<Page> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.gets.lock().unwrap().pop_front().unwrap())
        }
        async fn post(&self, _: &str, _: &[(String, String)]) -> CoreResult<Page> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.posts.lock().unwrap().pop_front().unwrap())
        }
        async fn post_binary(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn post_multipart(&self, _: &str, _: &[(String, String)]) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn get_binary(&self, _: &str) -> CoreResult<Binary> {
            unreachable!()
        }
        async fn sca_status(&self, _: &str) -> CoreResult<ScaStatus> {
            unreachable!()
        }
    }

    let iban = "DE93290501010012345678";
    let login_page = r#"<html><body>
        <form action="/de/home/onlinebanking/e_postfach.html?sp:ac=l1" method="post">
            <input type="text" name="user">
            <input type="password" name="pin">
            <input type="submit" name="go" value="Anmelden">
        </form></body></html>"#;
    let sca_page = r#"<html><body data-wfid="SCA_LEGITIMATION">
        <script>pushTanDecoupledStatus</script>
        <form action="/de/home/onlinebanking/sca.html?sp:ac=s1" method="post">
            <input type="submit" name="go" value="Senden">
        </form></body></html>"#;

    let portal = std::sync::Arc::new(ExpiredPortal {
        calls: AtomicUsize::new(0),
        gets: Mutex::new(VecDeque::from([Page {
            body: login_page.into(),
            location: None,
        }])),
        posts: Mutex::new(VecDeque::from([Page {
            body: sca_page.into(),
            location: None,
        }])),
    });

    let sal = "HNHBK:1:3+000000000000+300+D1+1'HIRMG:2:2+0010::ok'HISAL:3:7:3+0012345678::280:29050101+Giro+EUR+C:100,00:EUR:20261201'";
    let (url, _) = mock_bank(vec![sal, ACCEPT]);
    let mut c = two_step_connector(&url, synced());
    c.blz = "29050101".into();
    c.st.versions.insert("HKSAL".into(), vec![7]);
    c.st.postfach = Some(PostfachState {
        cookies: vec![("DeviceID".into(), "expired".into())],
        documents: vec!["doc1|2026-01-01".into()],
    });
    c.upd = vec![upd_acc("12345678", "", iban, "Girokonto", &["HKSAL"])];
    c.postfach_portal = Some(portal.clone());

    let (prompt, asked) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Skip));
    let ctx = ConnectContext {
        documents: crate::connectors::Documents::On {
            statements: vec![iban.to_string()],
            catchup_since: None,
        },
        prompt: Some(prompt),
        ..test_ctx()
    };
    let r = c.fetch(&ctx).await.unwrap();
    drop(ctx);
    assert_eq!(asked.await.unwrap().len(), 1);
    assert!(
        !r.approval_skipped,
        "optional auto statement skip must not trigger 24h back-off"
    );
    assert_eq!(r.hints.len(), 1);
    assert!(r.statements_fetched.is_empty());
    let saved: FinTsState = r.state.unwrap().decode().unwrap();
    let pf = saved.postfach.as_ref().unwrap();
    assert!(
        !pf.has_trust_cookie(),
        "stale trust cookie must be cleared after interactive skip"
    );
    assert_eq!(pf.documents, vec!["doc1|2026-01-01"]);

    // Second manual sync with the saved state must not contact the portal again.
    let calls_before = portal.calls.load(Ordering::SeqCst);
    let (url2, _) = mock_bank(vec![sal, ACCEPT]);
    let mut c2 = two_step_connector(&url2, serde_json::to_value(&saved).unwrap());
    c2.blz = "29050101".into();
    c2.upd = vec![upd_acc("12345678", "", iban, "Girokonto", &["HKSAL"])];
    c2.postfach_portal = Some(portal.clone());
    let (prompt2, asked2) = answering_prompt(|_| Some(crate::connectors::PromptAnswer::Skip));
    let ctx2 = ConnectContext {
        documents: crate::connectors::Documents::On {
            statements: vec![iban.to_string()],
            catchup_since: None,
        },
        prompt: Some(prompt2),
        ..test_ctx()
    };
    let r2 = c2.fetch(&ctx2).await.unwrap();
    drop(ctx2);
    assert!(asked2.await.unwrap().is_empty());
    assert_eq!(portal.calls.load(Ordering::SeqCst), calls_before);
    assert!(r2.hints.is_empty());
}

#[tokio::test]
async fn sparkasse_postfach_only_quiet_without_trust_cookie_reports_skipped_and_hint() {
    let iban = "DE93290501010012345678";
    let (url, _) = mock_bank(vec![]);
    let state = serde_json::json!({
        "system_id": "123",
        "sec_func": "923",
        "tan_method_name": "pushTAN 2.0",
        "tan_medium": "",
        "versions": {"HKSAL": [7]},
        "tan_required": {},
        "fints_statements_denied": [iban]
    });
    let mut c = FinTsConnector::new("29050101");
    let mut ctx = ConnectContext {
        documents: crate::connectors::Documents::StatementsOnly(iban.to_string()),
        state: crate::secret::SecretJson::encode(&state).unwrap(),
        ..test_ctx()
    };
    ctx.settings.insert(
        "fints.url.29050101".into(),
        crate::secret::SecretString::new(url),
    );
    ctx.settings.insert(
        "fints.product_id".into(),
        crate::secret::SecretString::new("TESTPRODUCT".into()),
    );
    assert!(matches!(c.begin(&ctx).await.unwrap(), Phase::Ready));
    assert!(c.postfach_only);

    let r = c.fetch(&ctx).await.unwrap();
    assert!(r.documents.is_empty());
    assert!(r.approval_skipped);
    assert!(!r.hints.is_empty());
}
