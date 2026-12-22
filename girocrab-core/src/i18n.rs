//! Localisation of user-facing core texts (German source, English translation).
//!
//! German is the source language and the default. Every user-facing string is
//! written in German at its call site and routed through [`tr`] (static text)
//! or [`trf`] (text with `{0}`, `{1}` … placeholders). The English text is
//! looked up in [`english`]; a missing entry falls back to German, and a unit
//! test makes sure every `tr`/`trf` literal in the crate has an entry.
//!
//! The Swift app calls [`set_language`] once at start-up with
//! `Locale.preferredLanguages.first`. Tests never touch the process-wide
//! language: they use [`tr_in`] or `with_language` (a thread-local override
//! that only exists in test builds, so no async path can depend on the
//! thread it runs on), so tests asserting German messages stay deterministic
//! while `cargo test` runs them in parallel threads.
//!
//! Built-in account group and starter category names are stored in German in
//! the vault. Immutable `builtin_role` keys identify them independently of
//! editable names. Only unchanged names with a role are translated.

#[cfg(test)]
use std::cell::Cell;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};

/// UI language of the core texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    De,
    En,
}

impl Lang {
    fn to_u8(self) -> u8 {
        match self {
            Lang::De => 0,
            Lang::En => 1,
        }
    }
    fn from_u8(v: u8) -> Lang {
        if v == 1 { Lang::En } else { Lang::De }
    }
}

static LANGUAGE: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static OVERRIDE: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// Maps a BCP-47 tag ("en-US", "de-DE", "en") to a supported language:
/// any `en*` tag is English, everything else German.
pub fn parse_language(code: &str) -> Lang {
    let code = code.trim().to_ascii_lowercase();
    let primary = code.split(['-', '_']).next().unwrap_or("");
    if primary == "en" { Lang::En } else { Lang::De }
}

/// Sets the process-wide language of all core texts (BCP-47 tag, e.g.
/// "en-US" or "de-DE"). Any `en*` tag selects English, everything else German.
pub fn set_language(code: String) {
    LANGUAGE.store(parse_language(&code).to_u8(), Ordering::Relaxed);
}

/// The language in effect (process-wide; tests may override it per thread).
pub fn current() -> Lang {
    #[cfg(test)]
    if let Some(lang) = OVERRIDE.with(|o| o.get()) {
        return lang;
    }
    Lang::from_u8(LANGUAGE.load(Ordering::Relaxed))
}

/// Runs `f` with `lang` as the language of the current thread only
/// (for tests; the process-wide setting is left untouched).
#[cfg(test)]
pub fn with_language<R>(lang: Lang, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Lang>);
    impl Drop for Reset {
        fn drop(&mut self) {
            OVERRIDE.with(|o| o.set(self.0));
        }
    }
    let _reset = Reset(OVERRIDE.with(|o| o.replace(Some(lang))));
    f()
}

/// Translates a static German text into the current language.
pub fn tr(de: &'static str) -> &'static str {
    tr_in(current(), de)
}

/// Translates a static German text into `lang` (pure; used by tests).
pub fn tr_in(lang: Lang, de: &'static str) -> &'static str {
    match lang {
        Lang::De => de,
        Lang::En => english(de).unwrap_or(de),
    }
}

/// Translates a German template and fills its `{0}`, `{1}` … placeholders.
pub fn trf(de: &'static str, args: &[&dyn Display]) -> String {
    trf_in(current(), de, args)
}

/// [`trf`] for an explicit language.
pub fn trf_in(lang: Lang, de: &'static str, args: &[&dyn Display]) -> String {
    fill(tr_in(lang, de), args)
}

/// [`trf`] for a count: `one` when `n` is 1, else `other` (German and English both
/// pick their forms this way); `{0}` is the count.
pub fn trn(n: i64, one: &'static str, other: &'static str) -> String {
    trf(if n == 1 { one } else { other }, &[&n])
}

fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let idx = after
            .find('}')
            .and_then(|end| after[..end].parse::<usize>().ok().map(|i| (i, end)));
        match idx {
            Some((i, end)) if i < args.len() => {
                out.push_str(&args[i].to_string());
                rest = &after[end + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Display an explicitly identified built-in; custom and renamed entries stay literal.
pub(crate) fn role_name(stored: &str, role: Option<&str>) -> String {
    if role == Some(stored) {
        display_name(stored)
    } else {
        stored.to_owned()
    }
}

/// Translate a catalog key. Callers displaying vault data must use `role_name`.
pub fn display_name(stored: &str) -> String {
    display_name_in(current(), stored)
}

pub fn display_name_in(lang: Lang, stored: &str) -> String {
    match lang {
        Lang::De => stored.to_string(),
        Lang::En => default_name_en(stored).unwrap_or(stored).to_string(),
    }
}

/// [`display_name`] for every segment of a "Parent › Child" category path.
pub fn display_path(path: &str) -> String {
    display_path_in(current(), path)
}

pub fn display_path_in(lang: Lang, path: &str) -> String {
    match lang {
        Lang::De => path.to_string(),
        Lang::En => path
            .split(" › ")
            .map(|p| display_name_in(lang, p))
            .collect::<Vec<_>>()
            .join(" › "),
    }
}

/// English names of the built-in account groups (`connectors::group_for`) and
/// the starter categories (`demo.rs`). Keys are the German names stored in
/// the vault.
fn default_name_en(de: &str) -> Option<&'static str> {
    Some(match de {
        // Account groups (sidebar sections). "Bargeld" is the same word
        // as a starter category below and shares its translation.
        "Girokonten" => "Checking accounts",
        "Tagesgeld / Sparen" => "Savings",
        "Festgeld" => "Time deposits",
        "Zahlungsdienste" => "Payment services",
        "Kreditkarten" => "Credit cards",
        "Depots & ETFs" => "Portfolios & ETFs",
        "Darlehen & Kredite" => "Loans",
        "Bausparen" => "Building savings",
        "Bestellkonten" => "Order accounts",
        "Bestellungen" => "Orders",
        "Importierte Konten" => "Imported accounts",
        // Starter categories.
        "Einnahmen" => "Income",
        "Gehalt" => "Salary",
        "Zinsen & Dividenden" => "Interest & dividends",
        "Erstattungen" => "Refunds",
        "Sonstige Einnahmen" => "Other income",
        "Wohnen & Energie" => "Housing & utilities",
        "Miete" => "Rent",
        "Energie" => "Energy",
        "Internet & Telefon" => "Internet & phone",
        "Haushalt" => "Household",
        "Lebensmittel" => "Food",
        "Supermarkt" => "Supermarket",
        "Bäcker & Metzger" => "Bakery & butcher",
        "Lebensmittelrettung" => "Food rescue",
        "Restaurants & Cafés" => "Restaurants & cafés",
        "Lieferdienste" => "Food delivery",
        "Mobilität" => "Transport",
        "ÖPNV & Bahn" => "Public transport & rail",
        "Tanken" => "Fuel",
        "Fahrrad" => "Bike",
        "Reisen" => "Travel",
        "Einkaufen" => "Shopping",
        "Online-Shopping" => "Online shopping",
        "Elektronik" => "Electronics",
        "Drogerie" => "Drugstore",
        "Freizeit" => "Leisure",
        "Streaming & Musik" => "Streaming & music",
        "Sport & Fitness" => "Sports & fitness",
        "Spiele" => "Games",
        "Versicherungen" => "Insurance",
        "Krankenversicherung" => "Health insurance",
        "Haftpflicht & Hausrat" => "Liability & home insurance",
        "Mitgliedschaften" => "Memberships",
        "Gebühren & Bargeld" => "Fees & cash",
        "Bankgebühren" => "Bank fees",
        "Bargeld" => "Cash",
        "Kredite & Darlehen" => "Loans & credit",
        "Darlehensraten" => "Loan payments",
        "Sparen & Investieren" => "Saving & investing",
        "ETF-Sparpläne" => "ETF savings plans",
        "Krypto" => "Crypto",
        "Aktien" => "Stocks",
        "Saveback & Round up" => "Saveback & round up",
        "Umbuchungen" => "Transfers",
        "Kreditkartenabrechnung" => "Credit card statement",
        "Tagesgeld" => "Savings account",
        "Eigene Konten" => "Own accounts",
        _ => return None,
    })
}

/// English text for a German source string; `None` = no translation.
fn english(de: &str) -> Option<&'static str> {
    Some(match de {
        "Bitte das bestehende Advanzia-Konto einmalig für diesen Zugang bestätigen." => {
            "Please confirm the existing Advanzia account once for this connection."
        }
        "Für einen Advanzia-Umsatz bestehen mehrere Kennungen. Es wurden keine Daten verändert." => {
            "An Advanzia transaction has multiple identifiers. No data was changed."
        }
        "Eine bestehende Advanzia-Buchungskennung widerspricht den Bankdaten. Es wurden keine Daten verändert." => {
            "An existing Advanzia transaction identifier conflicts with the bank data. No data was changed."
        }
        "Ungültiges Freigabeverfahren." => "Invalid approval method.",
        "Das Advanzia-Konto ist einem anderen Bankkonto zugeordnet. Bitte die Kontozuordnung prüfen; es wurden keine Daten verändert." => {
            "The Advanzia account is linked to a different bank account. Please check the account mapping; no data was changed."
        }
        "Web-Login mit SMS- oder App-Freigabe" => "Web login with SMS or app approval",
        "Advanzia-Benutzername" => "Advanzia username",
        "Inoffizielle Web-Schnittstelle: Kreditkartenumsätze (mein.advanzia.com) oder Tagesgeldkonto (mein.advanziakonto.com). Beim Hinzufügen das Portal wählen. SMS-Code im Bankfenster eingeben oder in der Advanzia-App bestätigen. Getrennte Sitzungen für verschiedene Logins. Die Nutzung kann gegen Nutzungsbedingungen verstoßen." => {
            "Unofficial web interface: card transactions (mein.advanzia.com) or overnight savings account (mein.advanziakonto.com). Choose the portal when adding. Enter the SMS code in the bank window or approve in the Advanzia app. Separate sessions for different logins. Use may violate terms of service."
        }
        "Bitte bei Advanzia im Bankfenster anmelden und die gewählte Freigabe bestätigen." => {
            "Please sign in to Advanzia in the bank window and confirm the chosen approval method."
        }
        "Bitte Advanzia im Bankfenster abrufen." => "Please fetch Advanzia in the bank window.",
        "Bitte im Portal-Fenster anmelden und abrufen." => {
            "Please sign in and fetch in the portal window."
        }
        "Edenred-Benefitkarten (z. B. Essenszuschuss, Sachbezug): Guthaben und Kartenumsätze aus nutzer.edenred.de. Anmeldung im eingebetteten Browser-Fenster wie gewohnt. Inoffiziell: liest die Daten, die das Portal selbst lädt, Änderungen sind möglich." => {
            "Edenred benefit cards (e.g. meal allowance, benefits in kind): balance and card transactions from nutzer.edenred.de. Sign in as usual in the embedded browser window. Unofficial: reads the data the portal loads itself, changes are possible."
        }
        "Ungültige Konto-Zuordnung." => "Invalid account mapping.",
        "Bankzugang nicht gefunden." => "Bank connection not found.",
        "Der Einstandskurs darf nicht negativ sein." => "The purchase price must not be negative.",
        "Die Position hat weder ISIN noch WKN." => "The position has neither an ISIN nor a WKN.",
        "Crypto-Bestand {0}" => "crypto holding {0}",
        "Bitte ein Kürzel aus Buchstaben und Ziffern angeben (z. B. BTC)." => {
            "Please enter a ticker of letters and digits (e.g. BTC)."
        }
        "Die Stückzahl muss größer als 0 sein." => "The quantity must be greater than 0.",
        "{0} ist bereits in diesem Bestand." => "{0} is already in this holding.",
        "Der Wert des Bestands ist zu groß." => "The value of the holding is too large.",
        "„{0}“ ist als Kürzel nicht möglich." => "“{0}” cannot be used as a ticker.",
        "Crypto-Kurs abgerufen" => "Crypto price fetched",
        "kein Euro-Kurs für das abgefragte Kürzel" => "no euro price for the requested ticker",
        "Crypto-Kurse: {0}" => "Crypto prices: {0}",
        "Crypto-Kurse: {0} aktualisiert" => "Crypto prices: {0} updated",
        ", {0} ohne Euro-Kurs" => ", {0} without a euro price",
        "Unerwartete Antwort der Kurs-API" => "Unexpected answer of the price API",
        "Für das Kürzel {0} gibt es keinen Euro-Kurs. Bitte das Kürzel prüfen." => {
            "There is no euro price for the ticker {0}. Please check the ticker."
        }
        "Depotposition" => "Depot position",
        "Falscher Bankzugang." => "Wrong bank connection.",
        "Ungültiger Sitzungszustand." => "Invalid session state.",
        "Die Konto-Zuordnung hat sich geändert. Bitte erneut anmelden." => {
            "The account mapping has changed. Please sign in again."
        }
        "Konto-Zuordnung fehlt." => "Account mapping is missing.",
        "Nur ein unverbundenes aktives EUR-Kreditkartenkonto darf zugeordnet werden." => {
            "Only an unconnected active EUR credit card account can be linked."
        }
        "Ungültiges Portal." => "Invalid portal.",
        "Das Portal lässt sich nicht mehr ändern, solange ein Konto zugeordnet ist." => {
            "The portal cannot be changed while an account is linked."
        }
        "Nur ein unverbundenes aktives EUR-Tagesgeldkonto darf zugeordnet werden." => {
            "Only an unconnected active EUR overnight savings account can be linked."
        }
        "Das Advanzia-Tagesgeldkonto ist einem anderen Bankkonto zugeordnet. Bitte die Kontozuordnung prüfen; es wurden keine Daten verändert." => {
            "The Advanzia overnight savings account is linked to another bank account. Please check the account mapping; no data was changed."
        }
        "Ungültige IBAN." => "Invalid IBAN.",
        "Ungültige Tagesgeld-Buchung." => "Invalid overnight savings transaction.",
        "Ungültige Tagesgeld-Kontodaten." => "Invalid overnight savings account data.",
        "Ungültiger Tagesgeld-Kontostand." => "Invalid overnight savings balance.",
        "Ungültige Tagesgeld-Umsatzdaten." => "Invalid overnight savings transaction data.",
        "Dieser Zugang ist bereits einer anderen Karte zugeordnet." => {
            "This connection is already linked to another card."
        }
        "Bitte den Abruf erneut starten." => "Please start the fetch again.",
        "Bitte das Bankfenster erneut öffnen." => "Please reopen the bank window.",
        "Diese Vormerkung darf nicht verworfen werden." => {
            "This pending charge cannot be discarded."
        }
        "Ungültiger Betrag." => "Invalid amount.",
        "Ungültiger Bankkontostand." => "Invalid bank balance.",
        "Antwort zu groß." => "Response is too large.",
        "Ungültige Umsatzantwort." => "Invalid transaction response.",
        "Umsatzliste fehlt." => "Transaction list is missing.",
        "Unbekannter Buchungsstatus." => "Unknown transaction status.",
        "Unerwartete Buchungswährung." => "Unexpected transaction currency.",
        "Ungültiges Buchungsdatum." => "Invalid booking date.",
        "Händlername fehlt." => "Merchant name is missing.",
        "Buchungsreferenz fehlt." => "Transaction reference is missing.",
        "Unvollständige oder zu große Umsatzantwort." => {
            "Incomplete or oversized transaction response."
        }
        "Widersprüchliche Buchungsreferenz." => "Conflicting transaction reference.",
        "Zugangsbezeichnung" => "Connection label",
        "Der Dokumentenabruf ist für diesen Zugang ausgeschaltet." => {
            "Document retrieval is switched off for this connection."
        }
        "Der Name des Händlers fehlt." => "The merchant name is missing.",
        "Der Name des Händlers ist länger als 80 Zeichen." => {
            "The merchant name is longer than 80 characters."
        }
        "Diesen Händler gibt es in der eingebauten Liste nicht." => {
            "This merchant is not in the built-in list."
        }
        "Diesen eigenen Händler gibt es nicht mehr." => "This custom merchant no longer exists.",
        "Ein Suchwort ist länger als 60 Zeichen." => "A search word is longer than 60 characters.",
        "Mindestens ein Suchwort mit zwei oder mehr Buchstaben oder Ziffern angeben." => {
            "Enter at least one search word with two or more letters or digits."
        }
        "Der Name des Tags fehlt." => "The tag name is missing.",
        "Der Name des Tags ist länger als 64 Zeichen." => {
            "The tag name is longer than 64 characters."
        }
        "Die Farbe ist ungültig (#RRGGBB)." => "The colour is invalid (#RRGGBB).",
        "Es gibt schon einen Tag mit diesem Namen." => "A tag with this name already exists.",
        "Ein Tag kann nicht mit sich selbst zusammengeführt werden." => {
            "A tag cannot be merged with itself."
        }
        "Der Saldo dieses Kontos kommt von der Bank. Ein Startsaldo gilt nur für Konten, deren Saldo GiroCrab aus den Umsätzen berechnet." => {
            "This account's balance comes from the bank. An opening balance only applies to accounts whose balance GiroCrab computes from the bookings."
        }
        "Ungültiges Datum: {0}" => "Invalid date: {0}",
        "Die Bank lieferte die Daueraufträge nicht vollständig (zu viele Seiten)." => {
            "The bank did not return the standing orders completely (too many pages)."
        }
        "{0}: Daueraufträge – Die Bank hat diesen Abruf nicht freigegeben ({1}). Die gespeicherten Daueraufträge bleiben unverändert." => {
            "{0}: standing orders – The bank did not allow this request ({1}). The stored standing orders stay as they are."
        }
        "Die Bank lieferte die Terminüberweisungen nicht vollständig (zu viele Seiten)." => {
            "The bank did not return the scheduled transfers completely (too many pages)."
        }
        "Die Bank lieferte die Terminüberweisungen nicht vollständig." => {
            "The bank did not return the scheduled transfers completely."
        }
        "{0}: Terminüberweisungen – Die Bank hat diesen Abruf nicht freigegeben ({1}). Die gespeicherten Terminüberweisungen bleiben unverändert." => {
            "{0}: scheduled transfers – The bank did not allow this request ({1}). The stored scheduled transfers stay as they are."
        }
        "{0} von {1} Aufträgen der Bank konnten nicht gelesen werden." => {
            "{0} of {1} orders from the bank could not be read."
        }
        "Der Betrag ist größer als SEPA erlaubt (999.999.999,99 €)." => {
            "The amount exceeds what SEPA allows (999,999,999.99 EUR)."
        }
        "Das Mandat „{0}“ steht mehrfach im Einzug." => {
            "The mandate “{0}” appears more than once in the collection."
        }
        "Das einmalige Mandat „{0}“ wurde schon eingezogen." => {
            "The one-off mandate “{0}” has already been collected."
        }
        "Die Mandate haben sich seit dem Erzeugen der Dateien geändert. Bitte die Dateien neu erzeugen." => {
            "The mandates changed since the files were created. Please create the files again."
        }
        "IBAN ungültig" => "Invalid IBAN",
        "Konto aufgelöst" => "Account closed",
        "Konto gesperrt" => "Account blocked",
        "Lastschrift auf diesem Konto nicht zulässig" => {
            "Direct debit not allowed on this account"
        }
        "Ungültige Transaktionsart" => "Invalid transaction type",
        "Konto nicht gedeckt" => "Insufficient funds",
        "Doppelte Lastschrift" => "Duplicate collection",
        "Gläubiger-ID unbekannt" => "Creditor ID unknown",
        "Kein gültiges Mandat" => "No valid mandate",
        "Zahlungspflichtiger widerspricht" => "Debtor objects",
        "Zahlungspflichtiger verstorben" => "Debtor deceased",
        "Abgelehnt durch den Zahlungspflichtigen" => "Refused by the debtor",
        "Grund nicht angegeben" => "No reason given",
        "BIC fehlerhaft" => "Incorrect BIC",
        "Spezielle Bankvereinbarung" => "Special bank agreement",
        "Für diese Bank werden Lastschriften nicht unterstützt." => {
            "Direct debits are not supported for this bank."
        }
        "Die Bank braucht für diese Lastschrift mindestens {0} Tage Vorlauf; frühestens möglich: {1}." => {
            "The bank needs at least {0} days' notice for this collection; earliest possible: {1}."
        }
        "Die Bank nimmt diese Lastschrift höchstens {0} Tage im Voraus an; spätestens möglich: {1}." => {
            "The bank accepts this collection at most {0} days in advance; latest possible: {1}."
        }
        "Dieses Konto oder diese Bank erlaubt keine Lastschrift-Einreichung ({0}) per FinTS. Bitte die Datei im Online-Banking hochladen." => {
            "This account or bank does not allow submitting direct debits ({0}) via FinTS. Please upload the file in online banking."
        }
        "Die Bank erlaubt höchstens {0} Lastschriften pro Einreichung." => {
            "The bank allows at most {0} collections per submission."
        }
        "Die Bank bucht Lastschriften nur als Sammelbuchung." => {
            "The bank books direct debits only as one sum."
        }
        "Für Lastschriften ist ein TAN-Verfahren nötig; es wurde keines gefunden. Bitte zuerst eine Synchronisation mit TAN-Verfahren durchführen." => {
            "Direct debits need a TAN method; none was found. Please run a sync with a TAN method first."
        }
        "Die Bank akzeptiert keines der unterstützten pain.008-Formate." => {
            "The bank accepts none of the supported pain.008 formats."
        }
        "Bei Firmen-Lastschriften (B2B) muss bestätigt werden, dass die Mandate bei den Banken der Zahlungspflichtigen hinterlegt sind." => {
            "For business direct debits (B2B) you must confirm that the mandates are on file at the debtors' banks."
        }
        "Lastschriften können nur über FinTS-Konten eingereicht werden." => {
            "Direct debits can only be submitted from FinTS accounts."
        }
        "Lastschrift-Einzug ({0} Lastschriften)" => "Direct debit collection ({0} collections)",
        "Der Zeitraum endet vor seinem Beginn." => "The period ends before it begins.",
        "CAMT.053 gibt es nicht für Darlehen und Depots: Ihr Saldo ergibt sich nicht aus eigenen Umsätzen." => {
            "CAMT.053 is not available for loans and securities accounts: their balance is not the sum of their own bookings."
        }
        "CAMT.053 erfordert eine lückenlose Auswahl. Markiere alle Umsätze eines zusammenhängenden Zeitraums." => {
            "CAMT.053 requires a selection without gaps. Mark all bookings of a continuous period."
        }
        "EquatePlus: Unvollständige oder nicht unterstützte Bestandsdaten. Es wurden keine Daten übernommen." => {
            "EquatePlus: Incomplete or unsupported inventory data. No data was imported."
        }
        "EquatePlus: Neue Programmkennungen konnten den bisherigen Depots nicht eindeutig zugeordnet werden. Prüfen und archivieren Sie die alten Depots vor einem erneuten Abruf." => {
            "EquatePlus: The new program IDs could not be reliably matched to your existing depots. Review and archive the old depots before trying again."
        }
        "Bitte bei EquatePlus im Browserfenster anmelden und die Bestände abrufen." => {
            "Please sign in to EquatePlus in the browser window and fetch your holdings."
        }
        "Mitarbeiteraktien und Programme mit verfügbaren und gesperrten Beständen. Anmeldung im Browserfenster mit EquateAccess oder SMS. Inoffizielle Portal-Schnittstelle; Änderungen und Einschränkungen durch Nutzungsbedingungen sind möglich. PDF-Dokumente lassen sich optional laden; sie liegen unter „Belege & Postbox“ und werden nicht automatisch Umsätzen oder Aktivitäten zugeordnet." => {
            "Employee share plans with available and restricted holdings. Sign in in the browser window with EquateAccess or SMS. Unofficial portal interface; subject to change and restrictions under the terms of use. PDF documents can optionally be loaded; they are kept under “Documents & Postbox” and are not assigned to bookings or activities automatically."
        }
        "quirion: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "quirion: Incomplete or invalid portal response. No data was imported."
        }
        "Bitte bei quirion im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to quirion in the browser window and fetch your data."
        }
        "Bitte bei quirion im Browserfenster abrufen." => {
            "Please fetch your data in the quirion browser window."
        }
        "AirPlus: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "AirPlus: Incomplete or invalid portal response. No data was imported."
        }
        "AirPlus Corporate Card" => "AirPlus Corporate Card",
        "Bitte bei AirPlus im Browserfenster anmelden und die Umsätze abrufen." => {
            "Please sign in to AirPlus in the browser window and fetch your transactions."
        }
        "Bitte bei AirPlus im Browserfenster abrufen." => {
            "Please fetch your data in the AirPlus browser window."
        }
        "AirPlus Corporate Card: gebuchte Umsätze und verbrauchtes Limit. Anmeldung im Browserfenster mit SMS-TAN. Inoffizielle Portal-Schnittstelle; Änderungen und Einschränkungen durch Nutzungsbedingungen sind möglich. Vorgemerkte Umsätze und Abrechnungs-PDFs werden noch nicht übernommen." => {
            "AirPlus Corporate Card: booked transactions and used limit. Sign in in the browser window with an SMS TAN. Unofficial portal interface; subject to change and restrictions under the terms of use. Pending transactions and statement PDFs are not imported yet."
        }
        "Schwäbisch Hall: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Schwäbisch Hall: Incomplete or invalid portal response. No data was imported."
        }
        "Bitte bei Schwäbisch Hall im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to Schwäbisch Hall in the browser window and fetch your data."
        }
        "Anmeldename und PIN werden benötigt." => "Login name and PIN are required.",
        "Zu viele Weiterleitungen der Bank." => "Too many redirects from the bank.",
        "Login-Formular der Bank nicht gefunden" => "Bank login form not found",
        "PIN-Schritt des Logins nicht gefunden" => "PIN step of the login not found",
        "Legitimations-Formular nicht gefunden" => "Credentials form not found",
        "Die pushTAN-Freigabe ist abgelaufen." => "The pushTAN confirmation has expired.",
        "Die pushTAN-Freigabe wurde abgelehnt oder abgebrochen ({0})." => {
            "The pushTAN confirmation was rejected or cancelled ({0})."
        }
        "PIN wurde nicht akzeptiert." => "The PIN was not accepted.",
        "Unbekannter Anmeldeschritt der Bank ({0})." => "Unknown bank login step ({0}).",
        "Anmeldung konnte nicht abgeschlossen werden." => "Sign-in could not be completed.",
        "Sitzung abgelaufen – bitte den Zugang erneut abrufen." => {
            "Session expired – please fetch the connection again."
        }
        "Posteingang nicht erreichbar (Schritt {0})." => "Inbox not reachable (step {0}).",
        "Nicht alle Postfach-Dokumente konnten heruntergeladen werden – bitte erneut abrufen." => {
            "Not all mailbox documents could be downloaded – please fetch again."
        }
        "Postfach-Dokumente konnten nicht geladen werden: {0}" => {
            "Mailbox documents could not be loaded: {0}"
        }
        "Posteingang-Formular nicht gefunden" => "Inbox form not found",
        "Herunterladen-Schalter nicht gefunden" => "Download button not found",
        "Workflow-Formular nicht gefunden" => "Workflow form not found",
        "Speichern-Formular nicht gefunden" => "Save form not found",
        "Freigabe erforderlich" => "Confirmation required",
        "Bitte bestätigen Sie die Anmeldung in der pushTAN-App der Sparkasse." => {
            "Please confirm the login in the pushTAN app of the Sparkasse."
        }
        "Kein Sparkassen-Portal-Host" => "Not a Sparkasse portal host",
        "Das Online-Banking der Sparkasse ist vorübergehend nicht erreichbar (HTTP {0})." => {
            "Sparkasse online banking is temporarily unavailable (HTTP {0})."
        }
        "Bank verwies auf ungültige Adresse." => "Bank redirected to an invalid address.",
        "Bank verwies auf fremden Host." => "Bank redirected to a foreign host.",
        "Erwarteter Formular-Schalter ({0}) nicht gefunden." => {
            "Expected form button ({0}) not found."
        }
        "Bank lieferte kein Dokument ({0} Bytes, Typ {1})" => {
            "Bank returned no document ({0} bytes, type {1})"
        }
        "Die Freigabe für das Sparkassen-Postfach wurde übersprungen." => {
            "Confirmation for the Sparkasse mailbox was skipped."
        }
        "Für das Sparkassen-Postfach ist eine pushTAN-Freigabe erforderlich – bitte Kontoauszüge manuell abrufen." => {
            "A pushTAN confirmation is required for the Sparkasse mailbox – please fetch statements manually."
        }
        "Unerwartete Antwort der Sparkasse (HTTP {0})." => {
            "Unexpected response from Sparkasse (HTTP {0})."
        }
        "Ungültiges Dokumentenarchiv der Sparkasse." => "Invalid document archive from Sparkasse.",
        "Sharinbox: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Sharinbox: Incomplete or invalid portal response. No data was imported."
        }
        "Bitte bei Sharinbox im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to Sharinbox in the browser window and fetch your data."
        }
        "Bitte bei Sharinbox im Browserfenster abrufen." => {
            "Please fetch your data in the Sharinbox browser window."
        }
        "Sharinbox: Dokument {0} abgelehnt, Feld {1} ungültig." => {
            "Sharinbox: document {0} rejected, field {1} invalid."
        }
        "Mitarbeiteraktien" => "Employee shares",
        "Mitarbeiter Shareplan" => "Employee share plan",
        "AXA Shareplan: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "AXA Shareplan: incomplete or invalid portal response. No data was imported."
        }
        "Bitte beim AXA Mitarbeiter Shareplan im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to the AXA employee share plan in the browser window and fetch your data."
        }
        "Bitte beim AXA Mitarbeiter Shareplan im Browserfenster abrufen." => {
            "Please fetch your data in the AXA employee share plan browser window."
        }
        "AXA Mitarbeiter Shareplan: Anteile des Mitarbeiterbeteiligungsplans (PEEG) mit Stückzahl, Einstandspreis und Wert, eine Position je Plan. Anmeldung im Browserfenster mit SMS-Code. Interne Portal-Schnittstelle; Änderungen sind möglich." => {
            "AXA employee share plan: the funds of the employee savings plan (PEEG) with quantity, average purchase price and value, one position per fund. Sign in in the browser window with an SMS code. Internal portal interface; subject to change."
        }
        "Weindepot" => "Wine depot",
        "Raisin: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Raisin: Incomplete or invalid portal response. No data was imported."
        }
        "Raisin: Das Portfolio „{0}“ wurde übersprungen, weil die Positionen nicht zum Portfoliowert passen. Der bisherige Bestand bleibt erhalten." => {
            "Raisin: The portfolio \"{0}\" was skipped because its positions do not match the portfolio value. The existing holdings are kept."
        }
        "Raisin: Das Portfolio „{0}“ wurde übersprungen, weil die Positionen nicht abgerufen werden konnten. Der bisherige Bestand bleibt erhalten." => {
            "Raisin: The portfolio \"{0}\" was skipped because its positions could not be fetched. The existing holdings are kept."
        }
        "Bitte bei Raisin im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to Raisin in the browser window and fetch your data."
        }
        "Bitte bei Raisin im Browserfenster abrufen." => {
            "Please fetch your data in the Raisin browser window."
        }
        "Raisin / WeltSparen: Salden und gebuchte Umsätze von Verrechnungskonto, Tages- und Festgeldern bei den Partnerbanken sowie Salden und Positionen von Investment-Portfolios. Anmeldung im Browserfenster mit E-Mail, Passwort und SMS-TAN. Interne Portal-Schnittstelle; Änderungen sind möglich." => {
            "Raisin / WeltSparen: balances and booked transactions for the clearing account and deposits at partner banks, plus balances and holdings for investment portfolios. Sign in in the browser window with e-mail, password and SMS code. Internal portal interface; changes are possible."
        }
        "Verrechnungskonto" => "Clearing account",
        "Kündigungsgeld" => "Notice deposit",
        "Tagesgeld" => "Savings account",
        "Festgeld" => "Time deposit",
        "bis" => "until",
        "Berghaus: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Berghaus & Cie: Incomplete or invalid portal response. No data was imported."
        }
        "Bitte bei Berghaus & Cie im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to Berghaus & Cie in the browser window and fetch your data."
        }
        "Bitte bei Berghaus & Cie im Browserfenster abrufen." => {
            "Please fetch your data in the Berghaus & Cie browser window."
        }
        "Berghaus & Cie: Weindepot mit Flaschen, Einstandspreis und aktueller Bewertung als Depotpositionen. Anmeldung im Browserfenster mit E-Mail und Passwort. Interne Portal-Schnittstelle; Änderungen sind möglich." => {
            "Berghaus & Cie: wine depot with bottles, purchase price and current valuation as depot positions. Sign in in the browser window with e-mail and password. Internal portal interface; subject to change."
        }
        "Aktienrechte (noch nicht zugeteilt)" => "Share rights (not yet allotted)",
        "noch nicht zugeteilt" => "not yet allotted",
        "Sharinbox (Société Générale): Mitarbeiteraktien mit Stückzahl und Wert, optional die PDF-Dokumente aus der Postbox. Anmeldung im Browserfenster mit E-Mail, Passwort und Authenticator-App. Interne Portal-Seiten; Änderungen sind möglich." => {
            "Sharinbox (Société Générale): employee shares with quantity and value, optionally the PDF documents from the mailbox. Sign in in the browser window with e-mail, password and authenticator app. Internal portal pages; subject to change."
        }
        "Union Investment: Postbox-Eintrag {0} abgelehnt, Feld {1} ungültig." => {
            "Union Investment: mailbox entry {0} rejected, field {1} invalid."
        }
        "Union Investment: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Union Investment: Incomplete or invalid portal response. No data was imported."
        }
        "Bitte bei Union Investment im Browserfenster anmelden und die Daten abrufen." => {
            "Please sign in to Union Investment in the browser window and fetch your data."
        }
        "Bitte bei Union Investment im Browserfenster abrufen." => {
            "Please fetch your data in the Union Investment browser window."
        }
        "Union Investment (UnionDepot): Depotwert, Fondspositionen und PDF-Postbox. Anmeldung im Browserfenster mit SMS-TAN. Interne Portal-Schnittstelle; Änderungen sind möglich." => {
            "Union Investment (UnionDepot): depot value, fund positions and PDF mailbox. Sign in in the browser window with an SMS code. Internal portal interface; subject to change."
        }
        "Schwäbisch Hall Dokument" => "Schwäbisch Hall document",
        "Bausparkasse Schwäbisch Hall: Bausparverträge mit Saldo und Umsätzen, optional die PDF-Dokumente aus dem Postfach. Anmeldung im Browserfenster von „Mein Konto“. Interne Portal-API; Änderungen sind möglich." => {
            "Bausparkasse Schwäbisch Hall: building savings contracts with balance and transactions, optionally the PDF documents from the mailbox. Sign in in the “Mein Konto” browser window. Internal portal API; subject to change."
        }
        "quirion: Depotpositionen, Liquiditätskonto, Verrechnungskonto und gebuchte Umsätze. Anmeldung im Browserfenster. Interne Portal-API; Änderungen sind möglich." => {
            "quirion: securities positions, liquidity account, clearing account and booked transactions. Sign in in the browser window. Internal portal API; subject to change."
        }
        "FNZ Bank / ebase / finvesto: Kontosalden, Fondspositionen, Konto- und Depotumsätze sowie PDF-Postkorb einschließlich Archiv. Direkt-Login mit Zugangs-ID und PIN; wird „PIN im Tresor speichern“ abgewählt, gilt die PIN nur für diesen Abruf. Danach die Freigabe in der FNZsecure-App. Ohne Zugangsdaten öffnet sich das Browserfenster." => {
            "FNZ Bank / ebase / finvesto: account balances, fund positions, cash and depot transactions, and PDF mailbox including the archive. Direct login with access ID and PIN; if \"save the PIN in the vault\" is switched off, the PIN is used for this fetch only. Then approve with FNZsecure. Without credentials the browser window opens."
        }
        "Direkt-Login (Zugangs-ID + PIN)" => "Direct login (access ID + PIN)",
        "FNZ: Die Anmeldung hat unerwartet geantwortet. Wahrscheinlich wurde die Portal-Schnittstelle geändert; bitte GiroCrab aktualisieren." => {
            "FNZ: The sign-in answered unexpectedly. The portal interface has most likely changed; please update GiroCrab."
        }
        "FNZ: Anmeldung fehlgeschlagen. Bitte Zugangs-ID und PIN prüfen." => {
            "FNZ: Sign-in failed. Please check the access ID and PIN."
        }
        "FNZ: Die Anmeldung ist nicht mehr gültig. Bitte den Abruf erneut starten." => {
            "FNZ: The session is no longer valid. Please start the fetch again."
        }
        "FNZ: Die Freigabe konnte nicht gestartet werden. Bitte den Abruf erneut versuchen." => {
            "FNZ: The approval could not be started. Please try the fetch again."
        }
        "FNZ: Die Freigabe hat unerwartet geantwortet. Bitte den Abruf erneut starten." => {
            "FNZ: The approval answered unexpectedly. Please start the fetch again."
        }
        "FNZ: Die Freigabe wurde bestätigt, aber der Anmeldeschritt fehlt. Bitte den Abruf erneut starten." => {
            "FNZ: The approval was confirmed, but the sign-in step is missing. Please start the fetch again."
        }
        "FNZ: Unerwartete Weiterleitung. Der Abruf wurde abgebrochen." => {
            "FNZ: Unexpected redirect. The fetch was aborted."
        }
        "FNZ: Die Anmeldung wurde nicht abgeschlossen. Bitte den Abruf erneut starten (FNZsecure-Freigabe nötig?)." => {
            "FNZ: The sign-in was not completed. Please start the fetch again (FNZsecure approval needed?)."
        }
        "FNZ: {0} wurde abgelehnt (HTTP {1})." => "FNZ: {0} was rejected (HTTP {1}).",
        "FNZ: Das Portal hat die Anfrage abgelehnt (HTTP {0})." => {
            "FNZ: The portal rejected the request (HTTP {0})."
        }
        "FNZ: Das Portal ist nicht erreichbar. Bitte später erneut versuchen." => {
            "FNZ: The portal is unreachable. Please try again later."
        }
        "FNZsecure verlangt die Freigabe in der FNZsecure-App; ein Code kann die Anmeldung nicht abschließen. Bitte in der App bestätigen." => {
            "FNZsecure requires approval in the FNZsecure app; a code cannot complete the sign-in. Please approve in the app."
        }
        "Bitte die Anmeldung in der FNZsecure-App bestätigen." => {
            "Please approve the sign-in in the FNZsecure app."
        }
        "FNZ: Unvollständige Umsatzliste. Bitte den Abruf erneut starten." => {
            "FNZ: Incomplete transaction list. Please start the fetch again."
        }
        "FNZ: Unvollständige Dokumentenliste. Bitte den Abruf erneut starten." => {
            "FNZ: Incomplete document list. Please start the fetch again."
        }
        "FNZ: Keine Kontoübersicht erkannt. Bitte den Abruf erneut starten." => {
            "FNZ: No account overview found. Please start the fetch again."
        }
        "FNZ: Konto ohne eindeutige Kennung." => "FNZ: Account without a unique identifier.",
        "FNZ: Der Depotbestand stimmt nicht mit der Kontoübersicht überein." => {
            "FNZ: The depot inventory does not match the account overview."
        }
        "FNZ: Konto {0}: Angaben konnten nicht geladen werden – der nächste Abruf wiederholt es." => {
            "FNZ: Account {0}: details could not be loaded – the next fetch tries again."
        }
        "FNZ: Das Dokument ist keine gültige PDF-Datei." => {
            "FNZ: The document is not a valid PDF file."
        }
        "FNZ: Umsatz ohne Kennung." => "FNZ: Transaction without an identifier.",
        "FNZ: Wiederholte Umsatzseite. Bitte den Abruf erneut starten." => {
            "FNZ: Repeated transaction page. Please start the fetch again."
        }
        "FNZ: Dokument ohne Kennung." => "FNZ: Document without an identifier.",
        "FNZ: Wiederholte Dokumentenseite. Bitte den Abruf erneut starten." => {
            "FNZ: Repeated document page. Please start the fetch again."
        }
        "Bitte bei FNZ anmelden und in FNZsecure freigeben." => {
            "Please sign in to FNZ and approve with FNZsecure."
        }
        "Bitte im FNZ-Browserfenster abrufen." => "Please fetch data in the FNZ browser window.",
        "FNZ: Unvollständige Konten-, Bestands- oder Umsatzdaten. Es wurden keine Daten übernommen." => {
            "FNZ: Incomplete account, position or transaction data. No data has been imported."
        }
        "Ungültiger Klassifizierungsschlüssel." => "Invalid classification key.",
        "FNZ: Unvollständige Portalantwort. Bitte erneut anmelden." => {
            "FNZ: Incomplete portal response. Please sign in again."
        }
        "FNZ: Ungültige Kontoübersicht." => "FNZ: Invalid account overview.",
        "FNZ: Keine Kontoübersicht erkannt. Bitte erneut anmelden." => {
            "FNZ: No account overview found. Please sign in again."
        }
        "FNZ: Unvollständige Kontoübersicht." => "FNZ: Incomplete account overview.",
        "FNZ: Bestände sind ausgeblendet oder veraltet. Es wurden keine Salden aktualisiert." => {
            "FNZ: Values are hidden or outdated. No balances have been updated."
        }
        "FNZ: Unbekannte Kontowährung." => "FNZ: Unknown account currency.",
        "FNZ: Ungültiger Saldo in der Kontoübersicht." => {
            "FNZ: Invalid balance in the account overview."
        }
        "FNZ: Keine aktuellen Konten oder Depotwerte erkannt." => {
            "FNZ: No current accounts or depot values found."
        }
        "Keine FNZ-Bankverbindung." => "Not an FNZ connection.",
        "FNZ: Ungültige Dokumentenliste." => "FNZ: Invalid document list.",
        "FNZ: Ungültige Dokumentdaten." => "FNZ: Invalid document metadata.",
        "FNZ: Der Download ist kein PDF." => "FNZ: The download is not a PDF.",
        "FNZ: Zum Dokument gehört ein unbekanntes Konto oder Depot. Bitte zuerst die Salden abrufen." => {
            "FNZ: The document belongs to an unknown account or depot. Please fetch balances first."
        }
        // ------------------------------------------------------------ error.rs
        "Datenbankfehler: {0}" => "Database error: {0}",
        "Der Tresor konnte nicht entsperrt werden (falscher Schlüssel oder beschädigte Datei)" => {
            "The vault could not be unlocked (wrong key or damaged file)"
        }
        "Nicht gefunden: {0}" => "Not found: {0}",
        "Ungültige Eingabe: {0}" => "Invalid input: {0}",
        "Einstellung fehlt: {0}. Bitte in den Einstellungen eintragen." => {
            "Missing setting: {0}. Please enter it in Settings."
        }
        "Netzwerkfehler: {0}" => "Network error: {0}",
        "Die Bank hat die Anfrage abgelehnt: {0} {1}" => "The bank rejected the request: {0} {1}",
        "Anmeldung fehlgeschlagen: {0}" => "Sign-in failed: {0}",
        "Protokollfehler: {0}" => "Protocol error: {0}",
        "Browser-Anmeldung nötig: {0}" => "Browser sign-in required: {0}",
        "Dieser Abruf ist nicht mehr aktiv" => "This sync is no longer active",
        "Dieser Tresor wurde mit einer neueren GiroCrab-Version gespeichert. Bitte die App aktualisieren." => {
            "This vault was saved by a newer version of GiroCrab. Please update the app."
        }
        // ------------------------------------------------------------ vault_manager.rs
        "Der Name des Tresors darf nicht leer sein" => "The vault name must not be empty",
        "Der Name des Tresors ist zu lang" => "The vault name is too long",
        "Der Name des Tresors enthält unzulässige Zeichen" => {
            "The vault name contains characters that aren't allowed"
        }
        "Keine Tresor-Datei" => "Not a vault file",
        "Ein Tresor mit diesem Namen existiert bereits" => "A vault with this name already exists",
        "Ungültiger Tresorname" => "Invalid vault name",
        // ------------------------------------------------------------ connectors (catalog, sessions, persist)
        "VR-NetKey oder Alias" => "VR-NetKey or alias",
        "Online-Banking-PIN" => "Online banking PIN",
        "Die BLZ muss aus genau 8 Ziffern bestehen." => {
            "The bank code (BLZ) must be exactly 8 digits."
        }
        "Die FinTS-URL muss mit https:// beginnen." => "The FinTS URL must start with https://.",
        "FinTS-Bank" => "FinTS bank",
        "Anmeldename / VR-NetKey / Kontonummer" => "Login name / VR-NetKey / account number",
        "Beliebige FinTS-3.0-Bank (PIN/TAN). BLZ und FinTS-URL stehen im Bankzugang." => {
            "Any FinTS 3.0 (PIN/TAN) bank. Bank code and FinTS URL are stored with the login."
        }
        "Freigabe in der SecureGo-plus-App (Decoupled, TAN-Prozess 4, HKTAN v7). Server: fints1.atruvia.de" => {
            "Approve in the SecureGo plus app (decoupled, TAN process 4, HKTAN v7). Server: fints1.atruvia.de"
        }
        "Anmeldename / Kontonummer" => "Login name / account number",
        "Nur lesend über FinTS (Umsätze, Salden, Depot, Dokumente): 1822direkt hat SEPA-Überweisungen über FinTS seit 09/2025 abgeschaltet. pushTAN-App (Decoupled) oder chipTAN. Server: banking-hs6.s-fints-pt-hs.de" => {
            "Read-only via FinTS (transactions, balances, securities, documents): 1822direkt disabled SEPA transfers over FinTS in 09/2025. pushTAN app (decoupled) or chipTAN. Server: banking-hs6.s-fints-pt-hs.de"
        }
        "comdirect REST-API (OAuth2 + Session-TAN)" => "comdirect REST API (OAuth2 + session TAN)",
        "Zugangsnummer" => "Access number",
        "Zugangs-ID" => "Access ID",
        "Session-TAN per photoTAN-Push, photoTAN-Grafik oder mobileTAN." => {
            "Session TAN via photoTAN push, photoTAN image or mobileTAN."
        }
        "PayPal Transaction Search REST-API" => "PayPal Transaction Search REST API",
        "E-Mail (nur Anzeige)" => "Email (display only)",
        "(nicht nötig – nutzt Ihre REST-App)" => "(not needed – uses your REST app)",
        "OAuth2 Client Credentials (REST-App) oder API-Signatur (klassische NVP-API, unter Erweitert); Historie in 31-Tage-Fenstern." => {
            "OAuth2 client credentials (REST app) or API signature (classic NVP API, under Advanced); history in 31-day windows."
        }
        "WebSocket-API + 2FA" => "WebSocket API + 2FA",
        "Telefonnummer (+49…)" => "Phone number (+49…)",
        "4-stellige App-PIN" => "4-digit app PIN",
        "Web-Login mit 4-stelligem Code aus der App/SMS. Inoffizielle Schnittstelle – kann sich jederzeit ändern." => {
            "Web login with a 4-digit code from the app or SMS. Unofficial interface – may change at any time."
        }
        "Direkt-Login (Web-Session) oder CSV/PDF-Kontoauszug" => {
            "Direct login (web session) or CSV/PDF statement"
        }
        "Direkt-Login (Web-Session)" => "Direct login (web session)",
        "Kontobezeichnung" => "Account name",
        "Bitte im Browser-Fenster bei Amazon anmelden." => {
            "Please sign in to Amazon in the browser window."
        }
        "Keine Bestellungen erkannt." => "No orders recognised.",
        "Liest Ihre Bestellungen aus dem Amazon-Kundenkonto (amazon.de). Anmeldung im eingebetteten Browser inkl. Captcha/2FA – keine Zugangsdaten werden gespeichert." => {
            "Reads your orders from your Amazon customer account (amazon.de). Sign in inside the embedded browser incl. captcha/2FA – no credentials are stored."
        }
        "Kartenbezeichnung" => "Card name",
        "(Anmeldung im Browser-Fenster)" => "(sign in via the browser window)",
        "Anmeldung im eingebetteten Browser (Benutzername, Passwort, 2FA wie gewohnt) – keine API-Schlüssel nötig. Optional: eigene PSD2-/Enable-Banking-API unter „Erweitert“." => {
            "Sign in via the built-in browser (user name, password, 2FA as usual) – no API keys needed. Optional: your own PSD2/Enable Banking API under “Advanced”."
        }
        "Herausgeber: Open Bank S.A. (Zinia). Anmeldung im eingebetteten Browser – keine API-Schlüssel nötig. Optional: eigene PSD2-/Enable-Banking-API unter „Erweitert“." => {
            "Issuer: Open Bank S.A. (Zinia). Sign in via the built-in browser – no API keys needed. Optional: your own PSD2/Enable Banking API under “Advanced”."
        }
        "Für diese Bank werden Überweisungen nicht unterstützt." => {
            "Transfers aren’t supported for this bank."
        }
        "Der Betrag muss größer als 0 sein." => "The amount must be greater than 0.",
        "Die Empfänger-IBAN ist ungültig." => "The recipient IBAN is invalid.",
        "Die BIC ist ungültig." => "The BIC is invalid.",
        "Der Empfängername fehlt." => "The recipient name is missing.",
        "Vom Tagesgeldkonto sind nur Umbuchungen auf eigene Girokonten möglich." => {
            "Only transfers to your own current accounts are possible from a savings account."
        }
        "Zahlung {0}: {1}" => "Payment {0}: {1}",
        "Lastschrift {0}: {1}" => "Direct debit {0}: {1}",
        "Der Name des Zahlungspflichtigen fehlt." => "The debtor's name is missing.",
        "Die IBAN des Zahlungspflichtigen ist ungültig." => "The debtor's IBAN is invalid.",
        "Die Mandatsreferenz fehlt oder ist länger als 35 Zeichen." => {
            "The mandate reference is missing or longer than 35 characters."
        }
        "Das Datum der Mandatsunterschrift fehlt." => "The mandate signature date is missing.",
        "Der Einzug enthält keine Lastschrift." => "The collection contains no direct debit.",
        "Die Gläubiger-ID ist ungültig." => "The creditor ID is invalid.",
        "Die IBAN des Gläubigers ist ungültig." => "The creditor's IBAN is invalid.",
        "Die Summe des Einzugs ist zu groß." => "The total of the collection is too large.",
        "Diese Mandatsreferenz gibt es für dieses Konto schon." => {
            "This mandate reference already exists for this account."
        }
        "Das Mandat gibt es nicht mehr." => "The mandate no longer exists.",
        "Die Datei enthält keine SEPA-Lastschrift (pain.008)." => {
            "The file contains no SEPA direct debit (pain.008)."
        }
        "Die Datei enthält einen unlesbaren Betrag (pain.008)." => {
            "The file contains an unreadable amount (pain.008)."
        }
        "Anzahl oder Kontrollsumme der Datei stimmen nicht mit den Lastschriften überein (pain.008)." => {
            "The count or control sum of the file does not match its direct debits (pain.008)."
        }
        "Die Datei gehört zu einem anderen Gläubigerkonto als dem gewählten." => {
            "The file belongs to a different creditor account than the one selected."
        }
        "Die Mandatsreferenz enthält Zeichen, die SEPA nicht erlaubt (nur Buchstaben ohne Umlaute, Ziffern und / - ? : ( ) . , ' + Leerzeichen)." => {
            "The mandate reference contains characters SEPA does not allow (only letters without umlauts, digits and / - ? : ( ) . , ' + space)."
        }
        "Das Fälligkeitsdatum ist ungültig." => "The due date is invalid.",
        "Das Konto gibt es nicht mehr." => "The account no longer exists.",
        "Für dieses Konto ist keine Gläubiger-ID hinterlegt." => {
            "No creditor ID is set for this account."
        }
        "Das Mandat „{0}“ ist nicht aktiv." => "The mandate “{0}” is not active.",
        "Unbekannte Lastschriftart „{0}“." => "Unknown direct debit type “{0}”.",
        "Es fehlen Spalten (nötig: Name, IBAN, Mandatsreferenz, Datum der Unterschrift)." => {
            "Columns are missing (required: name, IBAN, mandate reference, signature date)."
        }
        "Die Datei enthält keine Mandate." => "The file contains no mandates.",
        "{0}: Daueraufträge – {1}" => "{0}: standing orders – {1}",
        "{0}: Terminüberweisungen – {1}" => "{0}: scheduled transfers – {1}",
        "Sammelüberweisungen sind nur für FinTS-Konten möglich." => {
            "Batch transfers are only possible for FinTS accounts."
        }
        "Sammelüberweisung ({0} Zahlungen)" => "Batch transfer ({0} payments)",
        "Für diese Bank werden Sammelüberweisungen nicht unterstützt." => {
            "Batch transfers are not supported for this bank."
        }
        "Dieses Konto oder diese Bank erlaubt keine Sammelüberweisungen per FinTS (HKCCM). Bitte in der Banking-App überweisen." => {
            "This account or bank does not allow batch transfers via FinTS (HKCCM). Please transfer in the banking app."
        }
        "Die Bank erlaubt höchstens {0} Zahlungen pro Sammelüberweisung." => {
            "The bank allows at most {0} payments per batch transfer."
        }
        "Die Bank verlangt für diesen Auftrag eine Empfängerprüfung (Verification of Payee), die GiroCrab für Sammelüberweisungen noch nicht unterstützt. Bitte in der Banking-App überweisen." => {
            "The bank requires a payee check (Verification of Payee) for this order, which GiroCrab does not yet support for batch transfers. Please transfer in the banking app."
        }
        "Daueraufträge lassen sich nur bei FinTS-Konten ändern." => {
            "Standing orders can only be changed for FinTS accounts."
        }
        "Der Empfängername muss 1 bis 70 Zeichen lang sein." => {
            "The recipient name must be 1 to 70 characters long."
        }
        "Der erste Termin ist ungültig (JJJJ-MM-TT)." => "The first date is invalid (YYYY-MM-DD).",
        "Der erste Termin muss in der Zukunft liegen." => "The first date must be in the future.",
        "Der letzte Termin ist ungültig (JJJJ-MM-TT)." => "The last date is invalid (YYYY-MM-DD).",
        "Der letzte Termin darf nicht vor dem ersten liegen." => {
            "The last date must not be before the first."
        }
        "Der Rhythmus muss Monate oder Wochen sein." => "The schedule must be in months or weeks.",
        "Der Rhythmus muss zwischen 1 und 99 liegen." => "The interval must be between 1 and 99.",
        "Der Ausführungstag ist ungültig." => "The execution day is invalid.",
        "Die erste Ausführung passt nicht zum Ausführungstag." => {
            "The first execution does not match the execution day."
        }
        "Die Bank erlaubt nicht, diesen Dauerauftrag zu löschen." => {
            "The bank does not allow deleting this standing order."
        }
        "Der Dauerauftrag ist nicht mehr vorhanden. Bitte die Konten neu abrufen." => {
            "The standing order no longer exists. Please refresh the accounts."
        }
        "Die Bank hat für diesen Dauerauftrag keine Auftragsnummer gemeldet. Bitte in der Banking-App ändern." => {
            "The bank did not report an order number for this standing order. Please change it in the banking app."
        }
        "Die Bank erlaubt nicht, diesen Dauerauftrag zu ändern." => {
            "The bank does not allow changing this standing order."
        }
        "Für diese Bank werden Daueraufträge nicht unterstützt." => {
            "Standing orders are not supported for this bank."
        }
        "Der erste Termin muss mindestens {0} Tage in der Zukunft liegen." => {
            "The first date must be at least {0} days ahead."
        }
        "Der erste Termin darf höchstens {0} Tage in der Zukunft liegen." => {
            "The first date must be at most {0} days ahead."
        }
        "Die Bank erlaubt diesen Rhythmus nicht." => "The bank does not allow this schedule.",
        "Die Bank erlaubt diesen Ausführungstag nicht." => {
            "The bank does not allow this execution day."
        }
        "Dieses Konto oder diese Bank erlaubt diese Änderung am Dauerauftrag per FinTS ({0}) nicht. Bitte in der Banking-App ändern." => {
            "This account or bank does not allow this standing order change via FinTS ({0}). Please change it in the banking app."
        }
        "Die Bank bucht Sammelüberweisungen nur als Sammelbuchung." => {
            "The bank books batch transfers only as a single batch booking."
        }
        "In der Kopfzeile fehlt die Spalte „{0}“." => "The header line has no “{0}” column.",
        "Die Datei enthält keine Zahlungen." => "The file contains no payments.",
        "Zu wenige Spalten (erwartet: Name, IBAN, Betrag, Zweck)." => {
            "Too few columns (expected: name, IBAN, amount, purpose)."
        }
        "Der Name ist länger als 70 Zeichen." => "The name is longer than 70 characters.",
        "Der Betrag ist ungültig oder fehlt." => "The amount is invalid or missing.",
        "Der Verwendungszweck ist länger als 140 Zeichen." => {
            "The purpose is longer than 140 characters."
        }
        "Die Sammelüberweisung enthält keine Zahlung." => {
            "The batch transfer contains no payment."
        }
        "Die Summe der Sammelüberweisung ist zu groß." => {
            "The total of the batch transfer is too large."
        }
        "Der Verwendungszweck darf höchstens 140 Zeichen lang sein." => {
            "The payment reference can be at most 140 characters."
        }
        "Die beiden Buchungen lassen sich nicht (mehr) zusammenführen." => {
            "These two bookings can't be merged (any more)."
        }
        "Dieses Konto hat keine Bankverbindung." => "This account has no bank connection.",
        "Für dieses Konto ist kein Einzelabruf möglich." => {
            "This account cannot be fetched individually."
        }
        "Dieses Konto ist archiviert oder vom Abruf ausgenommen." => {
            "This account is archived or excluded from syncing."
        }
        "Überweisungen sind nur für FinTS- und bunq-Konten möglich." => {
            "Transfers are only possible for FinTS and bunq accounts."
        }
        "Das Konto hat keine IBAN." => "The account has no IBAN.",
        "Die IBAN ist ungültig." => "The IBAN is invalid.",
        "Diese IBAN gehört schon zu einem anderen Konto." => {
            "This IBAN already belongs to another account."
        }
        "Die IBAN dieses Kontos kommt von der Bank und lässt sich nicht ändern." => {
            "This account's IBAN comes from the bank and cannot be changed."
        }
        "Bankverbindung {0}" => "bank connection {0}",
        "Konto {0}" => "account {0}",
        "Dokument {0}" => "document {0}",
        // ------------------------------------------------------ offline.rs
        "Der Text ist zu lang (höchstens {0} Zeichen)." => {
            "The text is too long (at most {0} characters)."
        }
        "Manuelle Buchungen sind nur in Offline-Konten möglich." => {
            "Manual bookings are only possible in offline accounts."
        }
        "Der Betrag darf nicht 0 sein." => "The amount must not be 0.",
        "Depots und Darlehen werden nicht als Offline-Konto angelegt." => {
            "Depots and loans are not created as offline accounts."
        }
        "Die Währung muss ein dreistelliger ISO-Code sein (z. B. EUR)." => {
            "The currency must be a three-letter ISO code (e.g. EUR)."
        }
        "Eine Buchung lässt sich nicht in ihr eigenes Konto spiegeln." => {
            "A booking cannot be mirrored into its own account."
        }
        "Darlehen / Kredit" => "Loan / credit",
        "Der ursprüngliche Kreditbetrag muss größer als 0 sein." => {
            "The original loan amount must be greater than 0."
        }
        "Buchung und Darlehenskonto müssen dieselbe Währung haben." => {
            "The booking and the loan account must use the same currency."
        }
        "Der Tilgungsanteil muss größer als 0 und höchstens so hoch wie die Abbuchung sein." => {
            "The principal must be greater than 0 and cannot exceed the debit."
        }
        "Beim Spiegeln auf ein Darlehenskonto bitte den Tilgungsanteil angeben." => {
            "Enter the principal when mirroring a booking to a loan account."
        }
        "Für diese Rate wurde bereits eine Tilgung auf dieses Darlehenskonto übernommen." => {
            "A principal payment for this instalment has already been recorded in this loan account."
        }
        "Saldokorrektur" => "Balance correction",
        // ------------------------------------------------------ user_groups.rs
        "Gruppe {0}" => "group {0}",
        "Ungültige Farbe: {0}" => "Invalid colour: {0}",
        "Kein Symbol angegeben" => "No symbol given",
        "Ohne Gruppe" => "Ungrouped",
        "Nur archivierte Konten können gelöscht werden. Bitte das Konto zuerst archivieren." => {
            "Only archived accounts can be deleted. Please archive the account first."
        }
        "Eine Gruppe kann nicht in sich selbst oder eine ihrer Untergruppen verschoben werden" => {
            "A group can’t be moved into itself or one of its own subgroups"
        }
        "Alltag" => "Everyday",
        "Sparen & Vorsorge" => "Savings & retirement",
        "Haus" => "Home",
        "Der Gruppenname darf nicht leer sein" => "The group name must not be empty",
        "Es gibt schon eine Gruppe „{0}“" => "A group named “{0}” already exists",
        // ------------------------------------------------------------ connectors/fints
        "Bitte in der Banking-App freigeben" => "Approve in your banking app",
        "TAN eingeben" => "Enter TAN",
        // TAN prompts during the fetch (#1730)
        "TAN für {0}" => "TAN for {0}",
        "{0} in der Banking-App freigeben" => "Approve {0} in your banking app",
        "Saldo" => "balance",
        "Umsätze" => "transactions",
        "Kartenumsätze" => "card transactions",
        "Depotbestand" => "holdings",
        "Daueraufträge" => "standing orders",
        "Terminüberweisungen" => "scheduled transfers",
        "Kontoauszüge" => "statements",
        "diesen Auftrag" => "this order",
        "Die TAN-Eingabe für {0} wurde übersprungen." => "The TAN for {0} was skipped.",
        "Die Bank hat die TAN für {0} nicht angenommen." => {
            "The bank did not accept the TAN for {0}."
        }
        "Dieses Konto oder diese Bank erlaubt keine Echtzeitüberweisungen per FinTS (HKIPZ). Bitte in der Banking-App überweisen." => {
            "This account or bank doesn’t allow instant transfers via FinTS (HKIPZ). Please make the transfer in your banking app."
        }
        "Dieses Konto oder diese Bank erlaubt keine Terminüberweisungen per FinTS (HKCSE). Bitte in der Banking-App überweisen." => {
            "This account or bank doesn’t allow scheduled transfers via FinTS (HKCSE). Please make the transfer in your banking app."
        }
        "Echtzeitüberweisungen können nicht terminiert werden." => {
            "Instant transfers cannot be scheduled."
        }
        "Die Datei ist zu groß (maximal 50 MB)." => "The file is too large (50 MB maximum).",
        "Das Ausführungsdatum ist ungültig (JJJJ-MM-TT)." => {
            "The execution date is invalid (YYYY-MM-DD)."
        }
        "Das Ausführungsdatum muss in der Zukunft liegen." => {
            "The execution date must be in the future."
        }
        "Echtzeit- und Terminüberweisungen sind nur für FinTS-Konten möglich." => {
            "Instant and scheduled transfers are only possible for FinTS accounts."
        }
        "Dieses Konto oder diese Bank erlaubt keine SEPA-Überweisungen per FinTS (HKCCS). Bitte in der Banking-App überweisen." => {
            "This account or bank doesn’t allow SEPA transfers via FinTS (HKCCS). Please make the transfer in your banking app."
        }
        "Für Überweisungen ist ein TAN-Verfahren nötig; es wurde keines gefunden. Bitte zuerst eine Synchronisation mit TAN-Verfahren durchführen." => {
            "Transfers need a TAN method, but none was found. Please sync with a TAN method first."
        }
        "PIN ist leer" => "PIN is empty",
        "TAN-Verfahren {0}" => "TAN method {0}",
        "{0}: Freigabe ohne Auftragsreferenz" => "{0}: approval without task reference",
        "Die Bank verlangt für {0} eine TAN-Eingabe, die während des Abrufs nicht möglich ist. Bitte ein App-Verfahren der Bank (Freigabe in der Banking-App) verwenden." => {
            "The bank requires a TAN for {0}, which can’t be entered during a sync. Please use one of the bank’s app methods (approval in the banking app)."
        }
        "Die Bank verlangt für {0} eine TAN. Automatische Abrufe fragen nicht danach, ein selbst gestarteter Abruf schon." => {
            "The bank requires a TAN for {0}. Automatic syncs do not ask for it; a sync you start does."
        }
        "Umsätze der letzten 90 Tage gibt die Bank meist ohne TAN heraus. Bei einem neuen Konto lässt sich der Zeitraum beim ersten Abruf in den Einstellungen auf 90 Tage stellen." => {
            "Banks usually hand out the last 90 days of bookings without a TAN. For a new account, the period of the first fetch can be set to 90 days in Settings."
        }
        "Kontenliste (HKSPA) – {0}" => "Account list (HKSPA) – {0}",
        "Kontoauszug {0}" => "Statement {0}",
        "Die heruntergeladene Datei ist kein PDF-Dokument der norisbank." => {
            "The downloaded file is not a norisbank PDF document."
        }
        "Dieser Bankzugang hat kein Postfach, aus dem GiroCrab Dokumente übernehmen kann." => {
            "This bank connection has no mailbox GiroCrab can take documents from."
        }
        "norisbank Dokument" => "norisbank document",
        "Konto {0} bei der Bank{1}" => "account {0} at the bank{1}",
        "{0}: Saldo – {1}" => "{0}: balance – {1}",
        "{0}: Depotbestand (HKWPD) – {1}" => "{0}: holdings (HKWPD) – {1}",
        "{0}: Depotbestand (HKWPD) – Wert einzelner Positionen fehlt" => {
            "{0}: holdings (HKWPD) – value of some positions missing"
        }
        "{0}: Depotbestand (HKWPD) – von der Bank nicht angeboten" => {
            "{0}: holdings (HKWPD) – not offered by the bank"
        }
        "Die Bank hat keinen Depotbestand geliefert." => "The bank did not deliver any holdings.",
        "Die Bank hat keinen Depotbestand geliefert ({0})." => {
            "The bank did not deliver any holdings ({0})."
        }
        "{0}: Umsätze (HKCAZ/camt.052) – {1}" => "{0}: transactions (HKCAZ/camt.052) – {1}",
        "{0}: Umsätze (HKKAZ/MT940) – {1}" => "{0}: transactions (HKKAZ/MT940) – {1}",
        "{0}: Kartenumsätze ({1}) – {2}" => "{0}: card transactions ({1}) – {2}",
        "Postbox" => "Postbox",
        "Online-Archiv" => "Online archive",
        "QR-Code mit dem TAN-Generator scannen" => "Scan the QR code with the TAN generator",
        "Scannen Sie den QR-Code mit dem SecurePlus Generator und geben Sie die angezeigte TAN ein. GiroCrab lädt danach die Dokumente aus dem Online-Archiv." => {
            "Scan the QR code with the SecurePlus generator and enter the TAN it shows. GiroCrab then downloads the documents from the online archive."
        }
        "Anmeldung mit TAN bestätigen" => "Confirm the login with a TAN",
        "Erzeugen Sie eine TAN mit der Consorsbank App oder dem SecurePlus Generator und geben Sie sie hier ein. GiroCrab lädt danach die Dokumente aus dem Online-Archiv." => {
            "Generate a TAN with the Consorsbank app or the SecurePlus generator and enter it here. GiroCrab then downloads the documents from the online archive."
        }
        "Die Consorsbank hat die TAN für das Online-Archiv abgelehnt." => {
            "Consorsbank rejected the TAN for the online archive."
        }
        "{0}: {1}" => "{0}: {1}",
        "{0} wird geladen" => "Loading {0}",
        "Dokument aus dem Online-Archiv" => "Document from the online archive",
        "In der Consorsbank App freigeben" => "Approve in the Consorsbank app",
        "Öffnen Sie die Consorsbank App und geben Sie die Anmeldung frei. GiroCrab lädt danach die Dokumente aus dem Online-Archiv." => {
            "Open the Consorsbank app and approve the login. GiroCrab then downloads the documents from the online archive."
        }
        "Die Consorsbank hat die Anmeldung zum Online-Archiv nicht bestätigt." => {
            "Consorsbank did not confirm the login to the online archive."
        }
        "Die Sitzung beim Consorsbank-Online-Archiv ist abgelaufen." => {
            "The Consorsbank online archive session has expired."
        }
        "Die Freigabe in der Consorsbank App ist abgelaufen." => {
            "The approval in the Consorsbank app has expired."
        }
        "Die Anmeldung zum Online-Archiv wurde in der Consorsbank App nicht freigegeben." => {
            "The login to the online archive was not approved in the Consorsbank app."
        }
        "Freigabe erhalten. {0} von {1} Dokumenten geladen, danach folgt der Abruf der Konten." => {
            "Approved. {0} of {1} documents loaded, then the accounts are fetched."
        }
        "Die Postbox lässt sich nur für comdirect-Zugänge per FinTS zusätzlich abrufen." => {
            "The Postbox can only be fetched additionally for comdirect logins via FinTS."
        }
        "Der Postbox-Abruf ist für diesen Zugang nicht eingeschaltet." => {
            "Fetching the Postbox is not switched on for this login."
        }
        "{0}: Die Freigabe in der Banking-App ist nicht rechtzeitig erfolgt. Bitte erneut abrufen und in der App bestätigen." => {
            "{0}: the approval in the banking app did not arrive in time. Please fetch again and confirm in the app."
        }
        "Anmeldename oder PIN wurden abgelehnt. Bei manchen Banken ist die PIN das Kennwort des Online-Bankings (z. B. Deutsche Bank: Kennwort der Deutsche Bank ID). Bitte prüfen, bevor Sie es erneut versuchen: Nach mehreren Fehlversuchen sperrt die Bank den Zugang." => {
            "Login name or PIN was refused. At some banks the PIN is the online banking password (e.g. Deutsche Bank: the password of the Deutsche Bank ID). Please check before trying again: after several failed attempts the bank locks the access."
        }
        "Die Bank meldet Ihren Zugang als vorläufig gesperrt. Heben Sie die PIN-Sperre im Online-Banking oder in der App Ihrer Bank auf (oder wenden Sie sich an die Bank) und rufen Sie danach erneut ab." => {
            "The bank reports your access as temporarily locked. Lift the PIN lock in your bank's online banking or app (or contact the bank), then fetch again."
        }
        "Die Bank verlangt den Namen Ihres TAN-Mediums (z. B. den Gerätenamen aus der BestSign-Verwaltung). Tragen Sie ihn im Bankzugang unter „TAN-Medium“ ein und rufen Sie erneut ab." => {
            "The bank requires the name of your TAN medium (e.g. the device name from your BestSign management). Enter it under “TAN medium” in the bank connection and fetch again."
        }
        "{0}: Die Bank hat nur einen Teil des angeforderten Zeitraums geliefert (Rückmeldung 3997)." => {
            "{0}: the bank delivered only part of the requested period (return code 3997)."
        }
        "{0}: Die Bank hat den angeforderten Zeitraum abgelehnt. Abgerufen wurden nur die Umsätze ab dem {1}, ältere fehlen." => {
            "{0}: the bank refused the requested period. Only transactions from {1} on were fetched, older ones are missing."
        }
        "{0}: Die Vormerkungen konnten nicht vollständig abgerufen werden. Bereits gespeicherte Vormerkungen bleiben bis zum nächsten Abruf stehen." => {
            "{0}: the pending transactions could not be fetched completely. Pending transactions already stored stay until the next fetch."
        }
        "{0}: Die Umsatzliste war länger als 50 Seiten und wurde nicht vollständig gelesen." => {
            "{0}: the transaction list was longer than 50 pages and was not read completely."
        }
        // ------------------------------------------------------------ connectors/fints RAH-10 (bank_keys.rs, keyfile.rs, rah10.rs)
        "Ungültige Bankleitzahl." => "Invalid bank code.",
        "Bankschlüssel-Metadaten ungültig." => "Invalid bank key metadata.",
        "Unbekannte Bankschlüsselart." => "Unknown bank key type.",
        "Öffentlicher RSA-Bankschlüssel ungültig." => "Invalid public RSA bank key.",
        "RSA-Parameter des Bankschlüssels werden nicht unterstützt." => {
            "The bank key's RSA parameters are not supported."
        }
        "RSA-Exponent ungültig." => "Invalid RSA exponent.",
        "RSA-Schlüssel ungültig." => "Invalid RSA key.",
        "RSA-Schlüsselmaterial fehlt." => "RSA key material is missing.",
        "Schlüsselnummer ungültig." => "Invalid key number.",
        "Schlüsselversion ungültig." => "Invalid key version.",
        "Bitte den vollständigen SHA-256-Prüfwert (64 Hex-Zeichen) aus einer unabhängigen Commerzbank-Quelle eingeben." => {
            "Please enter the full SHA-256 fingerprint (64 hex characters) from an independent Commerzbank source."
        }
        "Signatur- und Verschlüsselungsschlüssel müssen separat bestätigt werden." => {
            "The signature and encryption keys must be confirmed separately."
        }
        "Bankschlüssel gehört zu einer anderen Bankleitzahl." => {
            "The bank key belongs to a different bank code."
        }
        "Der Bankschlüssel stimmt nicht mit dem unabhängig bestätigten Prüfwert überein. Keine Übernahme." => {
            "The bank key does not match the independently confirmed fingerprint. It was not adopted."
        }
        "Bankschlüsselart doppelt vorhanden." => "Duplicate bank key type.",
        "Bitte eine Schlüsseldatei mit genau einem Bankzugang verwenden." => {
            "Please use a key file with exactly one bank login."
        }
        "Die Schlüsseldatei enthält keinen unterstützten Commerzbank-Zugang." => {
            "The key file contains no supported Commerzbank login."
        }
        "Unvollständige Antwort beim Bankschlüsselabruf." => {
            "Incomplete reply while fetching the bank keys."
        }
        "Ungültige Nachrichtenhülle beim Bankschlüsselabruf." => {
            "Invalid message envelope while fetching the bank keys."
        }
        "Der Bankschlüsselabruf wurde abgelehnt{0}.{1} Die Antwort ist noch nicht authentifiziert." => {
            "The bank key request was refused{0}.{1} The reply is not authenticated yet."
        }
        " (unbestätigte FinTS-Rückmeldecodes: {0})" => " (unconfirmed FinTS return codes: {0})",
        " Bezüge: {0}{1}." => " References: {0}{1}.",
        "; weitere Bezüge ausgeblendet" => "; further references hidden",
        "nicht zugeordnet" => "unassigned",
        "Segmentbezug ungültig" => "invalid segment reference",
        "Nachricht, kein Segmentbezug" => "message, no segment reference",
        "Segmentbezug fehlt" => "segment reference missing",
        "kein Feldbezug" => "no field reference",
        "Feld {0}" => "field {0}",
        "Feldbezug ungültig" => "invalid field reference",
        "Unerwartete Bankschlüssel-Antwort." => "Unexpected bank key reply.",
        "Mehrere Bankschlüssel derselben Art empfangen; keine automatische Auswahl." => {
            "Received several bank keys of the same type; none is picked automatically."
        }
        "Signatur- und Verschlüsselungsschlüssel wurden nicht vollständig geliefert." => {
            "The signature and encryption keys were not both delivered."
        }
        "Dieser Bankzugang ist bereits vorhanden." => "This bank login already exists.",
        "RAH-10 unterstützt zunächst nur Kontoabrufe." => {
            "For now RAH-10 only supports fetching accounts."
        }
        "Schlüsseldatei beschädigt oder Format noch nicht unterstützt." => {
            "The key file is damaged or its format is not supported yet."
        }
        "Passwort falsch oder Schlüsseldatei verändert." => {
            "Wrong password, or the key file was modified."
        }
        "Ungültige gespeicherte Schlüsseldatei." => "Invalid stored key file.",
        "Diese Bank bietet kein FinTS mehr an. Über diesen Zugang lassen sich keine Konten abrufen." => {
            "This bank no longer offers FinTS. No accounts can be fetched through this login."
        }
        "RAH-10-Nachricht unvollständig oder kryptografisch nicht verifiziert." => {
            "RAH-10 message incomplete or not cryptographically verified."
        }
        "Öffentliche Bankschlüssel fehlen. Bitte im Einrichtungsdialog die Bankschlüssel abrufen und ihre Prüfwerte unabhängig mit der Commerzbank-Quelle vergleichen." => {
            "The bank's public keys are missing. In the setup dialog, fetch the bank keys and compare their fingerprints independently with the Commerzbank source."
        }
        // ------------------------------------------------------------ connectors/fints transfer codes
        "Die Nachricht enthält Fehler." => "The message contains errors.",
        "Die Bank hat die Nachricht nicht verarbeitet." => "The bank didn’t process the message.",
        "Ein Pflichtfeld der Überweisung fehlt oder ist ungültig." => {
            "A required field of the transfer is missing or invalid."
        }
        "Der Auftrag wurde abgelehnt (Daten ungültig oder nicht erlaubt)." => {
            "The order was rejected (invalid or not permitted data)."
        }
        "Der Auftrag ist ungültig; bitte IBAN, Betrag und Name prüfen." => {
            "The order is invalid; please check IBAN, amount and name."
        }
        "Der Betrag überschreitet das Limit des Kontos." => {
            "The amount exceeds the account limit."
        }
        "Das Konto lässt diese Überweisung nicht zu." => {
            "The account doesn’t allow this transfer."
        }
        "Das Konto ist für Überweisungen gesperrt." => "The account is blocked for transfers.",
        "PIN oder Zugangsdaten wurden abgelehnt." => "PIN or login details were rejected.",
        "Die TAN ist ungültig oder abgelaufen." => "The TAN is invalid or has expired.",
        "Die Freigabe wurde abgelehnt oder ist abgelaufen." => {
            "The approval was rejected or has expired."
        }
        "Starke Kundenauthentifizierung ist erforderlich, wurde aber nicht abgeschlossen." => {
            "Strong customer authentication is required but wasn’t completed."
        }
        "{0} Die Bank hat die Überweisung abgelehnt: {1}{2}" => {
            "{0} The bank rejected the transfer: {1}{2}"
        }
        "{0} {1} Bank: {2}{3}" => "{0} {1} Bank: {2}{3}",
        // ------------------------------------------------------------ connectors/comdirect.rs
        "In der comdirect photoTAN-App freigeben" => "Approve in the comdirect photoTAN app",
        "Öffnen Sie die photoTAN-App und geben Sie die Session-TAN frei." => {
            "Open the photoTAN app and approve the session TAN."
        }
        "photoTAN-Grafik scannen" => "Scan the photoTAN image",
        "mobileTAN eingeben" => "Enter mobileTAN",
        "Scannen Sie die Grafik mit der photoTAN-App und geben Sie die TAN ein." => {
            "Scan the image with the photoTAN app and enter the TAN."
        }
        "Eine TAN wurde an {0} gesendet." => "A TAN was sent to {0}.",
        "Ihr Telefon" => "your phone",
        "Vorgemerkt" => "Pending",
        // ------------------------------------------------------------ connectors/finpension.rs
        "finpension Web-API (SMS-2FA)" => "finpension Web API (SMS 2FA)",
        "Handynummer (z. B. +41… oder +49…)" => "Mobile number (e.g. +41… or +49…)",
        "Finpension (Schweiz): Säule 3a, Freizügigkeit und 1e. Synchronisiert Portfolios, Wertschriften und Cash-Bestände via finpension.ch. SMS-Code bei der Erstanmeldung erforderlich; die Sitzung wird verschlüsselt gespeichert." => {
            "Finpension (Switzerland): pillar 3a, vested benefits and 1e. Synchronises portfolios, securities and cash reserves via finpension.ch. SMS code required on first login; the session is stored encrypted."
        }
        "Konnte Ländercode nicht aus der Telefonnummer ermitteln („{0}“). Bitte im Format +41… oder +49… eingeben." => {
            "Could not determine country code from phone number (\"{0}\"). Please enter in +41… or +49… format."
        }
        "finpension: Passwort erforderlich." => "finpension: password required.",
        "SMS-Code erforderlich" => "SMS code required",
        "Es wurde ein SMS-Code an {0} gesendet. Bitte den Code eingeben:" => {
            "An SMS code has been sent to {0}. Please enter the code:"
        }
        "finpension SMS-Code" => "finpension SMS code",
        "finpension: Unerwartete Antwort beim Anmeldeversuch." => {
            "finpension: unexpected response during login attempt."
        }
        "finpension benötigt den SMS-Code." => "finpension requires the SMS code.",
        "Kein SMS-Code eingegeben." => "No SMS code entered.",
        "Passwort nicht mehr im Speicher. Bitte Anmeldung neu starten." => {
            "Password no longer in memory. Please restart login."
        }
        "finpension: Kein Token in der 2FA-Antwort." => "finpension: no token in 2FA response.",
        "Liquidität" => "Liquidity",
        "Einzahlung Säule 3a" => "Pillar 3a deposit",
        "Pauschalgebühr" => "Flat fee",
        "Datei-Import (CSV/JSON-Export)" => "File import (CSV/JSON export)",
        "Bezeichnung" => "Label",
        "Das ist ein privater Schlüssel. Bitte nur den erweiterten öffentlichen Schlüssel (xpub, ypub oder zpub) eintragen." => {
            "This is a private key. Please enter only the extended public key (xpub, ypub or zpub)."
        }
        "Dieses Schlüsselformat wird nicht unterstützt. Möglich sind xpub, ypub und zpub (Bitcoin-Mainnet, Einzelsignatur)." => {
            "This key format is not supported. Possible are xpub, ypub and zpub (Bitcoin mainnet, single signature)."
        }
        "Der Schlüssel ist ungültig. Bitte den erweiterten öffentlichen Schlüssel (xpub, ypub oder zpub) vollständig eintragen." => {
            "The key is invalid. Please enter the complete extended public key (xpub, ypub or zpub)."
        }
        "Die Adresse des Bitcoin-Servers ist ungültig. Erwartet wird z. B. https://mempool.space/api." => {
            "The Bitcoin server address is invalid. Expected is e.g. https://mempool.space/api."
        }
        "Der Bitcoin-Server hat unerwartet geantwortet." => {
            "The Bitcoin server sent an unexpected answer."
        }
        "Der Bitcoin-Server hat die Anfrage abgelehnt" => "The Bitcoin server refused the request",
        "Der aktuelle Bitcoin-Kurs ist nicht verfügbar." => {
            "The current Bitcoin price is not available."
        }
        "Für einzelne Bitcoin-Umsätze ist kein Tageskurs verfügbar; sie stehen ohne Euro-Wert in der Liste." => {
            "No daily price is available for some Bitcoin transactions; they are listed without a euro value."
        }
        "Bitcoin-Wallet (nur lesen, xpub/ypub/zpub)" => {
            "Bitcoin wallet (read-only, xpub/ypub/zpub)"
        }
        "Erweiterter öffentlicher Schlüssel (xpub, ypub oder zpub)" => {
            "Extended public key (xpub, ypub or zpub)"
        }
        "(kein Passwort nötig)" => "(no password needed)",
        "Nur lesen: Mit dem erweiterten öffentlichen Schlüssel des Wallet-Kontos (z. B. m/84'/0'/0') werden Empfangs- und Wechselgeld-Adressen abgeleitet; damit lässt sich nichts ausgeben. Die Umsätze kommen von mempool.space oder einem eigenen Esplora-Server (Einstellungen der Verbindung); dieser Server sieht alle Adressen des Wallets. Der Euro-Kurs kommt von mempool.space. Niemals den privaten Schlüssel (xprv) oder die Wiederherstellungswörter eingeben." => {
            "Read-only: the extended public key of the wallet account (e.g. m/84'/0'/0') derives the receive and change addresses; it cannot spend anything. Transactions come from mempool.space or your own Esplora server (connection settings); that server sees all addresses of the wallet. The euro price comes from mempool.space. Never enter the private key (xprv) or the recovery words."
        }
        "Eingang" => "Incoming",
        "Das ist kein Schlüssel eines Wallet-Kontos. Bitte den Konto-Schlüssel eintragen (z. B. m/84'/0'/0')." => {
            "This is not the key of a wallet account. Please enter the account key (e.g. m/84'/0'/0')."
        }
        "Der Bitcoin-Server hat unvollständige Transaktionsdaten geliefert." => {
            "The Bitcoin server sent incomplete transaction data."
        }
        "Das Wallet nutzt mehr Adressen, als ein Abruf durchsucht (5000 je Kette). Der Saldo wäre unvollständig." => {
            "The wallet uses more addresses than one sync searches (5000 per chain). The balance would be incomplete."
        }
        "Keine Umsätze gefunden. Bitte prüfen, ob der Schlüssel zum richtigen Wallet-Konto gehört." => {
            "No transactions found. Please check that the key belongs to the right wallet account."
        }
        "Das ist der Schlüssel einer einzelnen Adresskette. Bitte den Schlüssel des Wallet-Kontos eintragen (z. B. m/84'/0'/0'), sonst fehlen die Wechselgeld-Adressen." => {
            "This is the key of a single address chain. Please enter the key of the wallet account (e.g. m/84'/0'/0'), otherwise the change addresses are missing."
        }
        "Die Wallet-Historie ist unvollständig: Es wurde mehr ausgegeben als empfangen. Bitte den Schlüssel des Wallet-Kontos (z. B. m/84'/0'/0') prüfen." => {
            "The wallet history is incomplete: more was spent than received. Please check the key of the wallet account (e.g. m/84'/0'/0')."
        }
        "Keine Umsätze gefunden. Der Schlüssel ist kein Konto-Schlüssel (z. B. m/84'/0'/0'); viele Wallets nutzen nur Adressen unterhalb eines solchen." => {
            "No transactions found. The key is not an account key (e.g. m/84'/0'/0'); most wallets only use addresses below one."
        }
        "Ausgang" => "Outgoing",
        "Finpension (Schweiz): Säule 3a, Freizügigkeit und 1e. Die CSV- oder JSON-Exportdatei (Positionen und Cash-Buchungen) wird über „Datei importieren“ eingelesen; es gibt keine Anmeldung und keinen Netzwerkzugriff." => {
            "Finpension (Switzerland): pillar 3a, vested benefits and 1e. The CSV or JSON export (holdings and cash transactions) is read with “Import file”; there is no login and no network access."
        }
        "Bitte die Exportdatei über „Datei importieren“ einlesen." => {
            "Please read the export file with “Import file”."
        }
        "Die Verbindung gehört nicht zu Finpension." => {
            "The connection does not belong to Finpension."
        }
        "Keine Positionen oder Buchungen erkannt." => "No holdings or transactions recognised.",
        // ------------------------------------------------------------ connectors/scalable.rs
        "OAuth-Geräteanmeldung + GraphQL-API der offiziellen CLI" => {
            "OAuth device login + GraphQL API of the official CLI"
        }
        "(nicht nötig – Anmeldung im Browser)" => "(not needed – sign in in the browser)",
        "Vorher im Browser auf scalable.capital (nicht in der Scalable-App) unter Profil → Sicherheit → „Agentic Investing“ den CLI-Zugriff einschalten. Die Anmeldung läuft im Browser und muss alle 7 Tage erneuert werden. Nur Lesezugriff." => {
            "First enable CLI access in the browser on scalable.capital (not in the Scalable app) under Profile → Security → “Agentic Investing”. You sign in in the browser; the login has to be renewed every 7 days. Read-only."
        }
        "Keine Scalable-Sitzung – bitte anmelden." => "No Scalable session – please sign in.",
        "Scalable-Sitzung abgelaufen ({0}) – bitte erneut anmelden." => {
            "Scalable session expired ({0}) – please sign in again."
        }
        "Scalable Capital: Ratenlimit erreicht – bitte später erneut abrufen." => {
            "Scalable Capital: rate limit reached – please try again later."
        }
        "Scalable: {0} Buchung(en) mit unlesbarem Datum wurden nicht übernommen. Falls Umsätze fehlen, bitte melden." => {
            "Scalable: {0} booking(s) with an unreadable date were not imported. Please report if transactions are missing."
        }
        "Scalable Capital: Ratenlimit beim Laden der Transaktionsdetails erreicht – offene Details werden in späteren Abrufen portionsweise nachgeladen." => {
            "Scalable Capital: rate limit reached while loading transaction details – remaining details will be fetched in batches on later syncs."
        }
        "Scalable Capital: Anmeldung vorübergehend abgelehnt – offene Details werden später nachgeladen." => {
            "Scalable Capital: sign-in temporarily rejected – remaining details will be fetched later."
        }
        "Scalable Capital: {0} Transaktionsdetail(s) konnten nicht geladen werden – offene Details werden in späteren Abrufen erneut versucht." => {
            "Scalable Capital: {0} transaction detail(s) could not be loaded – remaining details will be retried on later syncs."
        }
        "Scalable Capital: Anmeldung konnte nicht gestartet werden ({0}: {1})." => {
            "Scalable Capital: could not start the login ({0}: {1})."
        }
        "Bei Scalable Capital im Browser anmelden" => "Sign in to Scalable Capital in the browser",
        "Öffnen Sie {0} und bestätigen Sie dort den Code {1}. Danach wartet GiroCrab automatisch auf die Freigabe. Erscheint dort „Aktivierung abgelehnt – Wir können Ihr Gerät nicht aktivieren“, schalten Sie zuerst im Browser auf scalable.capital (nicht in der Scalable-App) unter Profil → Sicherheit → „Agentic Investing“ den Zugriff ein und starten Sie die Anmeldung neu." => {
            "Open {0} and confirm the code {1} there. GiroCrab then waits for the approval automatically. If it shows “Activation denied – We are not able to activate your device”, first switch on access in the browser on scalable.capital (not in the Scalable app) under Profile → Security → “Agentic Investing”, and start the login again."
        }
        "Browser-Anmeldung" => "Browser login",
        "Die Browser-Anmeldung ist abgelaufen – bitte erneut starten." => {
            "The browser login expired – please start again."
        }
        "Die Anmeldung wurde im Browser abgelehnt. Prüfen Sie, ob im Browser auf scalable.capital (nicht in der Scalable-App) unter Profil → Sicherheit → „Agentic Investing“ der Zugriff eingeschaltet ist, und starten Sie die Anmeldung neu." => {
            "The login was declined in the browser. Check that access is switched on in the browser on scalable.capital (not in the Scalable app) under Profile → Security → “Agentic Investing”, and start the login again."
        }
        "Anmeldung in der Scalable-App freigeben" => "Approve the login in the Scalable app",
        "Scalable Capital hat eine Freigabe-Anfrage an Ihr verknüpftes Gerät gesendet. Bitte dort bestätigen." => {
            "Scalable Capital sent an approval request to your linked device. Please confirm it there."
        }
        "2FA in der Scalable-App" => "2FA in the Scalable app",
        "Einzahlung" => "Deposit",
        "Auszahlung" => "Withdrawal",
        "Ausschüttung" => "Distribution",
        "Kauf" => "Buy",
        "Verkauf" => "Sell",
        "Gebühr" => "Fee",
        "Steuer" => "Tax",
        "Steuererstattung" => "Tax refund",
        "Tausch" => "Swap",
        "Bonus" => "Bonus",
        "Wiederanlage" => "Reinvestment",
        "Währungstausch" => "Currency switch",
        "Die Freigabe wurde in der Scalable-App abgelehnt." => {
            "The approval was declined in the Scalable app."
        }
        "Die Freigabe in der Scalable-App ist abgelaufen – bitte erneut anmelden." => {
            "The approval in the Scalable app expired – please sign in again."
        }
        // ------------------------------------------------------------ connectors/trade_republic.rs
        " – AWS-WAF-Schutz von Trade Republic. Bitte „Im Browser-Fenster anmelden“ verwenden." => {
            " – Trade Republic’s AWS WAF protection. Please use “Sign in with browser”."
        }
        " – CLIENT_VERSION_OUTDATED: Trade Republic verlangt einen neueren Client. Bitte „Im Browser-Fenster anmelden“ verwenden." => {
            " – CLIENT_VERSION_OUTDATED: Trade Republic requires a newer client. Please use “Sign in with browser”."
        }
        " – PIN, Code oder Sitzung ungültig." => " – invalid PIN, code or session.",
        " – zu viele Versuche, bitte etwas warten." => {
            " – too many attempts, please wait a moment."
        }
        "App-Code (oder SMS)" => "App code (or SMS)",
        "Trade Republic schützt die Anmeldung mit AWS WAF. Bitte im Browser-Fenster anmelden – die Sitzung wird danach gespeichert und wiederverwendet." => {
            "Trade Republic protects its login with AWS WAF. Please sign in using the browser window – the session is then saved and reused."
        }
        "Bitte die 4-stellige Trade-Republic-PIN eingeben (oder „Im Browser-Fenster anmelden“)." => {
            "Please enter your 4-digit Trade Republic PIN (or use “Sign in with browser”)."
        }
        "Die Trade-Republic-Sitzung ist abgelaufen. Bitte die 4-stellige PIN eingeben (oder „Im Browser-Fenster anmelden“)." => {
            "Your Trade Republic session has expired. Please enter your 4-digit PIN (or use “Sign in with browser”)."
        }
        "Die Trade-Republic-Sitzung ist abgelaufen. Bitte im Browser-Fenster neu anmelden – die neue Sitzung wird danach gespeichert." => {
            "Your Trade Republic session has expired. Please sign in again using the browser window – the new session is then saved."
        }
        "Login (keine processId)" => "login (no processId)",
        "Geben Sie den 4-stelligen Code ein, der in der Trade-Republic-App angezeigt wird. Keine Push-Nachricht erhalten? „Code per SMS“ wählen." => {
            "Enter the 4-digit code shown in the Trade Republic app. No push notification? Choose “Code via SMS”."
        }
        "Kein Trade-Republic-Zugang." => "This is not a Trade Republic connection.",
        "Trade Republic benötigt den 4-stelligen Code" => "Trade Republic needs the 4-digit code",
        "SMS-Anforderung" => "SMS request",
        "Der Code wurde per SMS gesendet. Bitte die 4 Ziffern eingeben." => {
            "The code was sent by SMS. Please enter the 4 digits."
        }
        "Der Code muss aus 4 Ziffern bestehen." => "The code must be 4 digits.",
        "2FA-Bestätigung" => "2FA confirmation",
        "Trade Republic {0}{1} Antwort: {2}" => "Trade Republic {0}{1} Response: {2}",
        "Telefonnummer fehlt oder ist ungültig („{0}“). Bitte z. B. +4915112345678 eintragen." => {
            "Phone number missing or invalid (“{0}”). Please enter e.g. +4915112345678."
        }
        "AWS WAF hat den Login abgelehnt (HTTP {0}). Bitte im Browser-Fenster anmelden." => {
            "AWS WAF rejected the login (HTTP {0}). Please sign in using the browser window."
        }
        "Trade Republic hat keine Sitzung (tr_session) gesetzt. HTTP {0}, Antwort: {1}" => {
            "Trade Republic didn’t set a session (tr_session). HTTP {0}, response: {1}"
        }
        "Trade-Republic-Sitzung abgelaufen ({0}). Bitte im Browser-Fenster neu anmelden." => {
            "Trade Republic session expired ({0}). Please sign in again using the browser window."
        }
        "WebSocket-Verbindung abgelehnt: {0}" => "WebSocket connection refused: {0}",
        "Trade Republic hat „connect 31“ nicht bestätigt (Zeitüberschreitung)." => {
            "Trade Republic didn’t confirm “connect 31” (timeout)."
        }
        "WebSocket wurde vor „connected“ geschlossen – Sitzung abgelaufen?" => {
            "WebSocket closed before “connected” – session expired?"
        }
        "Unerwartete Antwort auf connect: {0}" => "Unexpected response to connect: {0}",
        "Trade Republic hat auf „{0}“ nicht geantwortet." => {
            "Trade Republic didn’t respond to “{0}”."
        }
        "WebSocket während „{0}“ geschlossen." => "WebSocket closed during “{0}”.",
        "Fehler-Frame: {0}" => "Error frame: {0}",
        // ------------------------------------------------------------ connectors/enable_banking.rs
        "Zustimmung beim Kartenherausgeber erteilen" => "Grant consent at the card issuer",
        "Zustimmung bei der Bank erteilen" => "Grant consent at your bank",
        "Mit echtem Konto getestet: Girokonto, Gemeinschaftskonto und Tagesgeld-Pocket (auch ohne eigene IBAN); Abruf ohne TAN, Zustimmung 180 Tage." => {
            "Tested with a real account: current account, joint account and savings Pocket (also without its own IBAN); syncs without a TAN, consent 180 days."
        }
        "Bei PayPal über PSD2 können Aufladungen vom Bankkonto und Verwendungszwecke fehlen. Manche Gebühren sind im Zahlungsbetrag enthalten und werden nicht separat ausgewiesen." => {
            "When using PayPal via PSD2, bank account top-ups and payment references may be missing. Some fees are included in the payment amount and are not listed separately."
        }
        "Das ist eine Sandbox-Anwendung. Für echte Konten auf enablebanking.com eine Anwendung mit „Production“ registrieren." => {
            "This is a sandbox application. For real accounts, register an application with “Production” on enablebanking.com."
        }
        "Die Anwendung ist noch nicht aktiv. Auf enablebanking.com bei der Anwendung „Activate by linking accounts“ wählen und alle gewünschten Konten verknüpfen." => {
            "The application isn’t active yet. On enablebanking.com, choose “Activate by linking accounts” for the application and link every account you want."
        }
        "Die Redirect-URL „{0}“ ist in der Anwendung nicht eingetragen. Bitte auf enablebanking.com unter „Allowed redirect URLs“ ergänzen." => {
            "The redirect URL “{0}” isn’t registered in the application. Please add it on enablebanking.com under “Allowed redirect URLs”."
        }
        "Application-ID und privater Schlüssel gehören zusammen: bitte beide angeben." => {
            "Application ID and private key belong together: please enter both."
        }
        "Enable Banking kennt diese Kombination aus Application-ID und Schlüssel nicht. Bitte die .pem-Datei der Anwendung wählen." => {
            "Enable Banking doesn’t recognise this combination of application ID and key. Please choose the application’s .pem file."
        }
        "Enable Banking: Unerwartete Antwort auf die Umsatzabfrage." => {
            "Enable Banking: Unexpected response to the transactions request."
        }
        "Automatischer PSD2-Abruf (Stunden)" => "Automatic PSD2 sync (hours)",
        "Solange GiroCrab läuft, werden PSD2-Bankzugänge (Enable Banking) alle N Stunden ohne TAN abgerufen, solange die Zustimmung gilt. Banken erlauben meist nur 4 Abrufe pro Tag. 0 = aus." => {
            "While GiroCrab is running, PSD2 bank connections (Enable Banking) are synced every N hours without a TAN as long as the consent is valid. Banks usually allow only 4 syncs per day. 0 = off."
        }
        "PSD2-Zustimmung abgelaufen oder widerrufen – bitte die Verbindung neu verbinden" => {
            "PSD2 consent expired or revoked – please reconnect"
        }
        "Abruflimit der Bank für heute erreicht – bitte später erneut synchronisieren" => {
            "The bank’s daily access limit is reached – please sync again later"
        }
        "Seite öffnen, anmelden und Zugriff erlauben. Danach die Adresse einfügen, auf die der Browser weitergeleitet wurde." => {
            "Open the page, sign in and allow access. Then paste the address the browser was redirected to."
        }
        "PSD2-Weiterleitung" => "PSD2 redirect",
        "Bitte die Weiterleitungsadresse einfügen" => "Please paste the redirect address",
        "Status stimmt nicht überein – bitte die Zustimmung neu starten" => {
            "State mismatch – please start the consent again"
        }
        "Kein „code“ in der eingefügten Adresse" => "No “code” in the pasted address",
        "Bitte die Adresse einfügen, auf die Sie weitergeleitet wurden" => {
            "Paste the address you were redirected to"
        }
        "ASPSP „{0}“: {1}" => "ASPSP “{0}”: {1}",
        // ------------------------------------------------------------ connectors/demo.rs
        "Demo: Eine Push-Nachricht wurde „gesendet“. Die Freigabe wird nach wenigen Sekunden simuliert." => {
            "Demo: a push notification was “sent”. Approval is simulated after a few seconds."
        }
        "Demo: beliebigen 4-stelligen Code eingeben." => "Demo: enter any 4-digit code.",
        "App-Code (Demo)" => "App code (demo)",
        "Demo: beliebigen 6-stelligen Code eingeben." => "Demo: enter any 6-digit code.",
        "SMS-TAN (Demo)" => "SMS TAN (demo)",
        // ------------------------------------------------------------ connectors/volkswagen_bank.rs
        "Online-Banking-Portal (Direkt-Login, photoTAN/pushTAN)" => {
            "Online banking portal (direct login, photoTAN/pushTAN)"
        }
        "Passwort / PIN" => "Password / PIN",
        "Volkswagen Bank: Konten, Salden, Umsätze und PDF-Kontoauszüge; die Anmeldung wird per pushTAN in der Volkswagen-Bank-App freigegeben. photoTAN wird noch nicht unterstützt. Interne Portal-API; Änderungen sind möglich." => {
            "Volkswagen Bank: accounts, balances, transactions and PDF statements; sign-in is approved with pushTAN in the Volkswagen Bank app. photoTAN is not supported yet. Internal portal API; subject to change."
        }
        "Volkswagen Bank: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "Volkswagen Bank: incomplete or invalid portal response. No data was imported."
        }
        "Volkswagen Bank: Anmeldung abgelehnt (Status: {0})." => {
            "Volkswagen Bank: sign-in rejected (status: {0})."
        }
        "Volkswagen Bank: Zugriff abgelehnt (HTTP {0})." => {
            "Volkswagen Bank: access denied (HTTP {0})."
        }
        "Volkswagen Bank: Unerwartete Antwort (HTTP {0})." => {
            "Volkswagen Bank: unexpected response (HTTP {0})."
        }
        "Volkswagen Bank: photoTAN wird noch nicht unterstützt. Bitte pushTAN in der Volkswagen-Bank-App einrichten." => {
            "Volkswagen Bank: photoTAN is not supported yet. Please set up pushTAN in the Volkswagen Bank app."
        }
        "Volkswagen Bank: Die pushTAN wurde abgelehnt oder ist abgelaufen (Status: {0})." => {
            "Volkswagen Bank: the pushTAN was rejected or has expired (status: {0})."
        }
        "Bitte die Grafik mit der photoTAN-App scannen und den angezeigten Code eingeben." => {
            "Please scan the graphic with the photoTAN app and enter the code it shows."
        }
        "Bitte den Auftrag in der Volkswagen-Bank-App per pushTAN freigeben." => {
            "Please approve the request with pushTAN in the Volkswagen Bank app."
        }
        "Bitte die photoTAN eingeben." => "Please enter the photoTAN.",
        "Volkswagen Bank: Nicht alle Kontoauszüge konnten geladen werden (fehlgeschlagen: {0}). Bitte später erneut abrufen." => {
            "Volkswagen Bank: not all statements could be downloaded (failed: {0}). Please try again later."
        }
        "Volkswagen Bank: {0} Einträge der Kontoauszugsliste waren unlesbar und wurden übersprungen." => {
            "Volkswagen Bank: {0} entries of the statement list were unreadable and were skipped."
        }
        "Volkswagen Bank: Das Archiv enthält Dokumente, aber keines ließ sich dem gewählten Konto zuordnen." => {
            "Volkswagen Bank: the archive holds documents, but none could be matched to the chosen account."
        }
        "Volkswagen Bank: Das gewählte Konto fehlt in der Kontoliste der Bank." => {
            "Volkswagen Bank: the chosen account is missing from the bank's account list."
        }
        "Volkswagen Bank: Das Online-Archiv der Bank hat für den angefragten Zeitraum keine Kontoauszüge gemeldet." => {
            "Volkswagen Bank: the bank's online archive reported no statements for the requested period."
        }
        "Volkswagen Bank: Keine neuen Kontoauszüge; bereits früher geladen: {0}." => {
            "Volkswagen Bank: no new statements; already downloaded earlier: {0}."
        }
        "Volkswagen Bank: Unerwartete Antwort auf die TAN-Abfrage." => {
            "Volkswagen Bank: unexpected answer to the TAN request."
        }
        // ------------------------------------------------------------ connectors/bwbank.rs
        "BW-Bank Kartenservice: Unerwartete Antwort (HTTP {0})." => {
            "BW-Bank card service: Unexpected response (HTTP {0})."
        }
        "BW-Bank Kartenservice: Sitzung abgelaufen. Bitte erneut abrufen." => {
            "BW-Bank card service: Session expired. Please sync again."
        }
        "BW-Bank Kartenservice antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "BW-Bank card service is not responding (HTTP {0}). Please try again later."
        }
        "BW-Bank Kartenservice: {0}" => "BW-Bank card service: {0}",
        "BW-Bank Kartenservice: Die Umsatzliste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "BW-Bank card service: The booking list was not delivered completely. Please start the sync again."
        }
        "BW-Bank Kartenservice: 16-stellige Kartennummer und PIN (Passwort) erforderlich." => {
            "BW-Bank card service: 16-digit card number and PIN (password) required."
        }
        "BW-Bank Kartenservice: Bitte zuerst auf kso.bw-bank.de eine neue PIN vergeben, dann erneut abrufen." => {
            "BW-Bank card service: Please set a new PIN on kso.bw-bank.de first, then sync again."
        }
        "BW-Bank Kartenservice: Unvollständige Buchung in der Antwort. Es wurden keine Daten übernommen." => {
            "BW-Bank card service: Incomplete booking in the response. No data was taken over."
        }
        "BW-Bank Kartenservice: Die Umsätze der Karte {0} konnten nicht geladen werden ({1}). Sie lassen sich in den Einstellungen des Zugangs unter „Umsätze“ › „Beim nächsten Abruf“ erneut abrufen." => {
            "BW-Bank card service: The bookings of card {0} could not be loaded ({1}). They can be fetched again in the login's settings under “Transactions” › “On the next fetch”."
        }
        "Kartenservice online (Direkt-Login)" => "Card service online (direct login)",
        "Kreditkartennummer" => "Credit card number",
        "PIN (Passwort)" => "PIN (password)",
        "BW-Bank Kreditkarte über den Kartenservice online: Saldo und gebuchte Umsätze, Anmeldung mit Kreditkartennummer und der PIN des Kartenservice. Partnerkarten landen im Konto ihrer Hauptkarte. Vorgemerkte Umsätze werden noch nicht abgerufen. Wer die Karte im Online-Banking der BW-Bank sieht, nutzt besser den FinTS-Zugang. Inoffiziell: nutzt die Schnittstelle der Web-App, Änderungen sind möglich." => {
            "BW-Bank credit card via the card service online: balance and booked transactions, login with the credit card number and the card service PIN. Partner cards go into the account of their main card. Pending transactions are not fetched yet. If you see the card in BW-Bank's online banking, the FinTS login is the better choice. Unofficial: uses the web app's interface, changes are possible."
        }
        // ------------------------------------------------------------ connectors/monefit.rs
        "Ayvens Bank (ehemals LeasePlan Bank): Salden und alle Umsätze der Tagesgeldkonten; Anmeldung mit Benutzername, Passwort und SMS-Code. Festgeld wird noch nicht abgerufen. Inoffiziell: nutzt die Schnittstelle der Web-App, Änderungen sind möglich." => {
            "Ayvens Bank (formerly LeasePlan Bank): balances and all bookings of the savings accounts; login with user name, password and SMS code. Term deposits are not fetched yet. Unofficial: uses the web app's interface, changes are possible."
        }
        "Ayvens Bank: Unerwartete Antwort der Schnittstelle (HTTP {0})." => {
            "Ayvens Bank: Unexpected response from the interface (HTTP {0})."
        }
        "Ayvens Bank: Sitzung abgelaufen. Bitte erneut abrufen." => {
            "Ayvens Bank: Session expired. Please sync again."
        }
        "Ayvens Bank: Anmeldung fehlgeschlagen. Bitte Benutzername und Passwort prüfen." => {
            "Ayvens Bank: Login failed. Please check user name and password."
        }
        "Bitte den SMS-Code eingeben, den die Ayvens Bank an die hinterlegte Mobilnummer gesendet hat." => {
            "Please enter the SMS code Ayvens Bank sent to your registered mobile number."
        }
        "Ayvens Bank: Der Anmeldedienst antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "Ayvens Bank: The login service is not responding (HTTP {0}). Please try again later."
        }
        "Ayvens Bank: Benutzername und Passwort erforderlich." => {
            "Ayvens Bank: User name and password required."
        }
        "Ayvens Bank: Der SMS-Code konnte nicht angefordert werden (HTTP {0})." => {
            "Ayvens Bank: The SMS code could not be requested (HTTP {0})."
        }
        "Ayvens Bank: Der SMS-Code wurde abgelehnt. Bitte den Abruf erneut starten." => {
            "Ayvens Bank: The SMS code was refused. Please start the sync again."
        }
        "Ayvens Bank: Für Konto {0} kamen keine Umsätze. Bei mehreren Konten ist der Abruf noch nicht geprüft." => {
            "Ayvens Bank: No bookings came for account {0}. With several accounts the fetch is not verified yet."
        }
        "Ayvens Bank: Die Umsätze von Konto {0} konnten nicht geladen werden ({1}). Sie lassen sich in den Einstellungen des Zugangs unter „Umsätze“ › „Beim nächsten Abruf“ erneut abrufen." => {
            "Ayvens Bank: The bookings of account {0} could not be loaded ({1}). They can be fetched again in the login's settings under “Transactions” › “On the next fetch”."
        }
        "Ayvens Bank: Unvollständige Buchung in der Antwort. Es wurden keine Daten übernommen." => {
            "Ayvens Bank: Incomplete booking in the response. No data was taken over."
        }
        "Monefit: Unerwartete Antwort der API (HTTP {0})." => {
            "Monefit: Unexpected API response (HTTP {0})."
        }
        "Monefit: Sitzung abgelaufen. Bitte erneut abrufen." => {
            "Monefit: Session expired. Please sync again."
        }
        "Monefit: E-Mail-Adresse und Passwort erforderlich." => {
            "Monefit: Email address and password required."
        }
        "Monefit: Der Anmeldedienst antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "Monefit: The login service is not responding (HTTP {0}). Please try again later."
        }
        "Monefit: Die Anmeldung verlangt einen zweiten Faktor; das wird noch nicht unterstützt." => {
            "Monefit: The login requires a second factor, which is not supported yet."
        }
        "Monefit: Anmeldung fehlgeschlagen. Bitte E-Mail-Adresse und Passwort prüfen." => {
            "Monefit: Login failed. Please check email address and password."
        }
        "Monefit: Unvollständige Buchung in der Antwort. Es wurden keine Daten übernommen." => {
            "Monefit: Incomplete booking in the response. No data was taken over."
        }
        "Monefit: Die Umsatzliste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "Monefit: The list of bookings was not delivered completely. Please start the sync again."
        }
        "Monefit SmartSaver: Saldo und alle Umsätze des Sparkontos. Inoffiziell: nutzt die Schnittstelle der Web-App, Änderungen sind möglich. Eine Anmeldung mit zweitem Faktor wird noch nicht unterstützt." => {
            "Monefit SmartSaver: balance and all bookings of the savings account. Unofficial: uses the web app's interface, changes are possible. A login with a second factor is not supported yet."
        }
        // ------------------------------------------------------------ connectors/bitpanda.rs
        "Bitpanda: Unerwartete Antwort der API (HTTP {0})." => {
            "Bitpanda: Unexpected API response (HTTP {0})."
        }
        "Bitpanda: Unvollständige Daten in der Antwort. Es wurden keine Daten übernommen." => {
            "Bitpanda: Incomplete data in the response. No data was taken over."
        }
        "Bitpanda: API-Schlüssel ungültig, abgelaufen oder ohne die Bereiche „balance“, „transaction“ und „trading“. Bitte bei Bitpanda unter Kontoeinstellungen → API-Schlüssel prüfen oder neu anlegen." => {
            "Bitpanda: API key invalid, expired or without the scopes “balance”, “transaction” and “trading”. Please check it at Bitpanda under Account settings → API keys or create a new one."
        }
        "Bitpanda: Die API antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "Bitpanda: The API does not respond (HTTP {0}). Please try again later."
        }
        "Bitpanda: Die Liste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "Bitpanda: The list was not delivered completely. Please start the sync again."
        }
        "Bitpanda: API-Schlüssel erforderlich." => "Bitpanda: API key required.",
        "Bitpanda: Das Guthaben {0} konnte nicht abgerufen werden ({1}). Der gespeicherte Stand bleibt." => {
            "Bitpanda: The {0} balance could not be fetched ({1}). The stored state stays."
        }
        "Bitpanda: Zu einer Depotposition fehlen die Stammdaten. Der gespeicherte Stand des Depots bleibt." => {
            "Bitpanda: The master data of a depot position is missing. The stored state of the depot stays."
        }
        // ------------------------------------------------------------ connectors/sumup.rs
        "SumUp: Unvollständige Daten in der Antwort. Es wurden keine Daten übernommen." => {
            "SumUp: Incomplete data in the response. No data was taken over."
        }
        "SumUp-Gebühr" => "SumUp fee",
        "SumUp: Der API-Schlüssel ist ungültig oder wurde widerrufen. Bitte unter me.sumup.com › Einstellungen › Für Entwickler › API-Schlüssel prüfen." => {
            "SumUp: The API key is invalid or was revoked. Please check it at me.sumup.com › Settings › For developers › API keys."
        }
        "SumUp: Der Schlüssel darf diese Daten nicht lesen." => {
            "SumUp: The key may not read this data."
        }
        "SumUp: Die API antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "SumUp: The API does not respond (HTTP {0}). Please try again later."
        }
        "SumUp: Unerwartete Antwort der API (HTTP {0})." => {
            "SumUp: Unexpected API response (HTTP {0})."
        }
        "SumUp: Die Liste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "SumUp: The list was not delivered completely. Please start the sync again."
        }
        "SumUp: API-Schlüssel erforderlich." => "SumUp: API key required.",
        "SumUp: Bitte den geheimen API-Schlüssel verwenden (beginnt mit „sup_sk_“). Ein öffentlicher Schlüssel („sup_pk_“) kann keine Umsätze lesen." => {
            "SumUp: Please use the secret API key (starts with “sup_sk_”). A public key (“sup_pk_”) cannot read transactions."
        }
        "SumUp: Abzüge der Art „{0}“ sind nicht übernommen. Der Kontostand kann deshalb abweichen." => {
            "SumUp: Deductions of type “{0}” were not taken over. The balance may therefore differ."
        }
        "SumUp API (eigener API-Schlüssel)" => "SumUp API (own API key)",
        "SumUp: Kartenzahlungen, Erstattungen, Gebühren und Auszahlungen. API-Schlüssel unter me.sumup.com › Einstellungen › Für Entwickler › API-Schlüssel anlegen. SumUp kennt keinen Schlüssel nur zum Lesen; die App sendet nur lesende Abfragen." => {
            "SumUp: card payments, refunds, fees and payouts. Create an API key at me.sumup.com › Settings › For developers › API keys. SumUp has no read-only key; the app only sends reading requests."
        }
        // ------------------------------------------------------------ connectors/stripe.rs
        "Stripe: Unvollständige Daten in der Antwort. Es wurden keine Daten übernommen." => {
            "Stripe: Incomplete data in the response. No data was taken over."
        }
        "Auszahlung zurück" => "Payout returned",
        "Korrektur" => "Adjustment",
        "Stripe-Gebühr" => "Stripe fee",
        "Aufladung" => "Top-up",
        "Stripe: Dem Schlüssel fehlt ein Leserecht. Stripe meldet: {0}" => {
            "Stripe: The key lacks a reading permission. Stripe says: {0}"
        }
        "Stripe: Der API-Schlüssel ist ungültig oder wurde widerrufen. Bitte im Stripe-Dashboard unter Entwickler → API-Schlüssel prüfen." => {
            "Stripe: The API key is invalid or was revoked. Please check it in the Stripe dashboard under Developers → API keys."
        }
        "Stripe: Die API antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "Stripe: The API does not respond (HTTP {0}). Please try again later."
        }
        "Stripe: Unerwartete Antwort der API (HTTP {0})." => {
            "Stripe: Unexpected API response (HTTP {0})."
        }
        "Stripe: Die Liste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "Stripe: The list was not delivered completely. Please start the sync again."
        }
        "Stripe: API-Schlüssel erforderlich." => "Stripe: API key required.",
        "PayPal hat „Transaction Search“ für diese App noch nicht freigegeben. Prüfe den Haken unter {0} und speichere; sonst später noch einmal abrufen." => {
            "PayPal has not yet granted “Transaction Search” to this app. Check the box under {0} and save; otherwise fetch again later."
        }
        " Das alte Zugriffsrecht konnte nicht abgemeldet werden." => {
            " The old access token could not be revoked."
        }
        "Stripe: Das ist ein Schlüssel aus dem Testmodus. Bitte einen Schlüssel aus dem Live-Modus verwenden." => {
            "Stripe: This is a test mode key. Please use a key from live mode."
        }
        "Stripe: Bitte einen eingeschränkten Schlüssel verwenden (beginnt mit „rk_“), nur mit Leserechten. Ein geheimer Schlüssel („sk_“) wird nicht angenommen." => {
            "Stripe: Please use a restricted key (starts with “rk_”) with reading permissions only. A secret key (“sk_”) is not accepted."
        }
        "Stripe: Der Schlüssel darf Zahlungen nicht lesen. Die Umsätze kommen ohne die Namen der Zahlenden." => {
            "Stripe: The key may not read payments. The bookings come without the payers' names."
        }
        "Stripe API (eigener eingeschränkter Schlüssel)" => "Stripe API (own restricted key)",
        "Stripe: Guthaben und alle Bewegungen (Zahlungen, Gebühren, Erstattungen, Auszahlungen). Eingeschränkten Schlüssel im Stripe-Dashboard unter Entwickler → API-Schlüssel anlegen, nur mit Leserechten." => {
            "Stripe: balance and all movements (payments, fees, refunds, payouts). Create a restricted key in the Stripe dashboard under Developers → API keys, with reading permissions only."
        }
        "Bitpanda Public API (eigener API-Schlüssel)" => "Bitpanda Public API (own API key)",
        "Name (nur Anzeige)" => "Name (display only)",
        "Bitpanda: Depot mit allen Positionen (Krypto, Aktien, ETFs, Metalle) und das Fiat-Guthaben mit allen Umsätzen. API-Schlüssel bei Bitpanda unter Kontoeinstellungen → API-Schlüssel anlegen, nur mit den lesenden Bereichen „balance“, „transaction“ und „trading“ (keine „-write“-Bereiche). Ein Schlüssel gilt höchstens ein Jahr." => {
            "Bitpanda: depot with all positions (crypto, stocks, ETFs, metals) and the fiat balance with all bookings. Create the API key at Bitpanda under Account settings → API keys, with the reading scopes “balance”, “transaction” and “trading” only (no “-write” scopes). A key is valid for one year at most."
        }
        "Kauf (Fusion)" => "Buy (Fusion)",
        "Verkauf (Fusion)" => "Sell (Fusion)",
        "Trading-Prämie" => "Trading premium",
        "{0} zu {1} {2}" => "{0} at {1} {2}",
        "{0}, Gebühr {1} {2}" => "{0}, fee {1} {2}",
        "{0} (Gebühr {1} {2})" => "{0} (fee {1} {2})",
        // ------------------------------------------------------------ connectors/goandgrow.rs
        "Go & Grow: Anmeldeseite nicht erkannt (Seite geändert?)." => {
            "Go & Grow: Login page not recognised (page changed?)."
        }
        "Go & Grow: Anmeldung fehlgeschlagen. Bitte E-Mail-Adresse und Passwort prüfen." => {
            "Go & Grow: Login failed. Please check email address and password."
        }
        "Go & Grow: Unerwartete Antwort der API (HTTP {0})." => {
            "Go & Grow: Unexpected API response (HTTP {0})."
        }
        "Go & Grow: Weiterleitung zu einer unbekannten Adresse ({0}) abgebrochen." => {
            "Go & Grow: Redirect to an unknown address ({0}) stopped."
        }
        "Go & Grow: Kein Konto in der Antwort gefunden." => {
            "Go & Grow: No account found in the response."
        }
        "Go & Grow: Sitzung abgelaufen. Bitte erneut abrufen." => {
            "Go & Grow: Session expired. Please sync again."
        }
        "Go & Grow: E-Mail-Adresse und Passwort erforderlich." => {
            "Go & Grow: Email address and password required."
        }
        "Go & Grow: Unvollständige Buchung in der Antwort. Es wurden keine Daten übernommen." => {
            "Go & Grow: Incomplete booking in the response. No data was taken over."
        }
        "Go & Grow: Die Konten in der Antwort lassen sich nicht eindeutig unterscheiden. Es wurden keine Daten übernommen." => {
            "Go & Grow: The accounts in the response cannot be told apart. No data was taken over."
        }
        "Go & Grow: Die Umsätze ließen sich keinem der Konten zuordnen und wurden nicht übernommen. Die Kontostände sind aktuell." => {
            "Go & Grow: The bookings could not be assigned to one of the accounts and were not taken over. The balances are up to date."
        }
        "Go & Grow (ehemals Bondora): Saldo und Umsätze. Die Schnittstelle liefert nur die letzten zehn Buchungen (Zinsen, Ein- und Auszahlungen); ältere lassen sich nur per Import übernehmen. Darum abrufen, bevor mehr als zehn neue Buchungen anfallen – bei täglichen Zinsen ohne weitere Buchungen also spätestens alle zehn Tage. Inoffiziell: nutzt die Schnittstelle der Web-App, Änderungen sind möglich." => {
            "Go & Grow (formerly Bondora): balance and bookings. The interface delivers only the latest ten bookings (interest, deposits and withdrawals); older ones can only be added by an import. Sync before more than ten new bookings accumulate – with daily interest and no other bookings, at least every ten days. Unofficial: uses the web app's interface, changes are possible."
        }
        "Web-App (Direkt-Login)" => "Web app (direct login)",
        // ------------------------------------------------------------ connectors/kontist.rs
        "Kontist GraphQL-API (OAuth2 + Freigabe in der App)" => {
            "Kontist GraphQL API (OAuth2 + approval in the app)"
        }
        "Kontist: Geschäftskonto mit Saldo und Umsätzen über die offizielle API. Nötig ist ein eigener API-Client auf kontist.dev (Client Management), dessen Client-ID in den Einstellungen eingetragen wird. Die erste Anmeldung wird in der Kontist-App bestätigt, danach läuft der Abruf ohne Freigabe, solange Kontist die Anmeldung gelten lässt." => {
            "Kontist: business account with balance and bookings via the official API. Requires your own API client on kontist.dev (Client Management) whose client ID is entered in the settings. The first login is confirmed in the Kontist app; after that, syncs run without approval as long as Kontist keeps the login valid."
        }
        "Kontist-App" => "Kontist app",
        "Bitte die Anmeldung in der Kontist-App bestätigen." => {
            "Please confirm the login in the Kontist app."
        }
        "Bargeldauszahlung" => "Cash withdrawal",
        "Lastschriftrückgabe" => "Direct debit return",
        "Kontist: Anmeldung fehlgeschlagen. Bitte E-Mail-Adresse und Passwort prüfen." => {
            "Kontist: Login failed. Please check email address and password."
        }
        "Kontist: Anmeldung fehlgeschlagen (HTTP {0})." => "Kontist: Login failed (HTTP {0}).",
        "Kontist: Dem OAuth2-Client fehlen Berechtigungen (benötigt: offline, accounts, transactions, users)." => {
            "Kontist: The OAuth2 client lacks permissions (needed: offline, accounts, transactions, users)."
        }
        "Kontist: Die OAuth2-Client-ID (oder das Secret) wurde abgelehnt. Bitte die Client-ID in den Einstellungen mit kontist.dev (Client Management) vergleichen; ohne angezeigtes Secret das Secret-Feld leer lassen." => {
            "Kontist: The OAuth2 client ID (or secret) was rejected. Please compare the client ID in the settings with kontist.dev (Client Management); if no secret is shown there, leave the secret field empty."
        }
        "Kontist: Die Anmeldung wurde in der Kontist-App abgelehnt." => {
            "Kontist: The login was denied in the Kontist app."
        }
        "Kontist: Die Freigabe in der App konnte nicht gestartet werden." => {
            "Kontist: The approval in the app could not be started."
        }
        "Kontist: Die Freigabe ist abgelaufen. Bitte den Abruf erneut starten." => {
            "Kontist: The approval has expired. Please start the sync again."
        }
        "Kontist: E-Mail-Adresse und Passwort erforderlich." => {
            "Kontist: Email address and password required."
        }
        "Kontist: Kein Konto in der Antwort gefunden." => {
            "Kontist: No account found in the response."
        }
        "Kontist: Zugriff verweigert. Bitte den Abruf erneut starten und in der Kontist-App freigeben." => {
            "Kontist: Access denied. Please start the sync again and approve it in the Kontist app."
        }
        "Kontist: Unerwartete Antwort der API (HTTP {0})." => {
            "Kontist: Unexpected API response (HTTP {0})."
        }
        "Kontist: Der Anmeldedienst antwortet nicht (HTTP {0}). Bitte später erneut versuchen." => {
            "Kontist: The login service is not responding (HTTP {0}). Please try again later."
        }
        "Kontist: Die Umsatzliste wurde nicht vollständig geliefert. Bitte den Abruf erneut starten." => {
            "Kontist: The list of bookings was not delivered completely. Please start the sync again."
        }
        // ------------------------------------------------------------ connectors/uberspace.rs
        // ------------------------------------------------------------ connectors/bitcoin_core.rs
        "Bitcoin Core: Die RPC-Adresse ist ungültig." => {
            "Bitcoin Core: The RPC address is invalid."
        }
        "Bitcoin Core: Zugang abgelehnt. Die .cookie-Datei ist veraltet oder Benutzer:Passwort stimmt nicht." => {
            "Bitcoin Core: Access denied. The .cookie file is outdated or user:password is wrong."
        }
        "Bitcoin Core: unerwartete Antwort des Knotens." => {
            "Bitcoin Core: unexpected answer from the node."
        }
        "Bitcoin Core ist nicht erreichbar. Läuft der Knoten, und ist der RPC-Server eingeschaltet (server=1)?" => {
            "Bitcoin Core cannot be reached. Is the node running, with the RPC server switched on (server=1)?"
        }
        "Bitcoin Core meldet: {0}" => "Bitcoin Core reports: {0}",
        "Bitcoin Core: Die RPC-Adresse muss auf diesem Rechner liegen (127.0.0.1 oder localhost)." => {
            "Bitcoin Core: The RPC address must be on this computer (127.0.0.1 or localhost)."
        }
        "Bitcoin Core: Die Wallet „{0}“ ist im Knoten nicht geladen." => {
            "Bitcoin Core: The wallet “{0}” is not loaded in the node."
        }
        "Bitcoin Core: Im Knoten ist keine Wallet geladen." => {
            "Bitcoin Core: The node has no wallet loaded."
        }
        "Bitcoin Core: Der Knoten hat mehrere Wallets geladen. Bitte den Wallet-Namen eintragen." => {
            "Bitcoin Core: The node has several wallets loaded. Please enter the wallet name."
        }
        "Bitcoin-Kurs nicht abrufbar. Der Bestand wurde nicht aktualisiert." => {
            "Bitcoin price not available. The holdings were not updated."
        }
        "Bitcoin Core: Keine .cookie-Datei in {0}. Läuft der Knoten mit eingeschaltetem RPC-Server (server=1)?" => {
            "Bitcoin Core: No .cookie file in {0}. Is the node running with the RPC server switched on (server=1)?"
        }
        "Bitcoin Core: Die .cookie-Datei ist unlesbar." => {
            "Bitcoin Core: The .cookie file cannot be read."
        }
        "Eigener Knoten (lokale JSON-RPC-Schnittstelle)" => "Own node (local JSON-RPC interface)",
        "Wallet-Name (leer = einzige geladene Wallet)" => {
            "Wallet name (empty = the only loaded wallet)"
        }
        "(nicht nötig – nutzt die .cookie-Datei des Knotens)" => {
            "(not needed – uses the node's .cookie file)"
        }
        "Bitcoin Core: der Bestand einer Wallet im eigenen Knoten als Depot mit der Position Bitcoin, bewertet zum aktuellen Euro-Kurs. Der Knoten muss beim Abruf laufen, mit eingeschaltetem RPC-Server (server=1); die Anmeldung erfolgt über seine .cookie-Datei. Über Adressen und Bestand verlässt nichts den Rechner, nur der Kurs wird öffentlich abgefragt." => {
            "Bitcoin Core: the balance of a wallet in your own node as a depot with the position Bitcoin, valued at the current euro price. The node must be running during the sync, with the RPC server switched on (server=1); it logs in with the node's .cookie file. Nothing about addresses or holdings leaves the computer; only the price is queried publicly."
        }
        "Bitcoin-Core-Datenverzeichnis" => "Bitcoin Core data directory",
        "Ordner des eigenen Knotens mit der .cookie-Datei; leer = Standardordner (Mac: ~/Library/Application Support/Bitcoin)." => {
            "Folder of your own node with the .cookie file; empty = default folder (Mac: ~/Library/Application Support/Bitcoin)."
        }
        "Bitcoin-Core-RPC-Adresse" => "Bitcoin Core RPC address",
        "Adresse des RPC-Servers auf diesem Rechner; leer = http://127.0.0.1:8332." => {
            "Address of the RPC server on this computer; empty = http://127.0.0.1:8332."
        }
        // ------------------------------------------------------------ connectors/hanseatic.rs
        "Online-Banking (Direkt-Login, Freigabe in der App)" => {
            "Online banking (direct login, approval in the app)"
        }
        "Hanseatic Bank: Kreditkarten mit vorgemerkten Umsätzen sowie SparBriefe, Tages- und Festgeld mit Saldo und Umsätzen. Ältere Umsätze, für die die Bank eine zusätzliche Freigabe verlangt, werden nicht abgerufen. Die erste Anmeldung wird in der App der Hanseatic Bank (oder per smsTAN) bestätigt; danach merkt sich GiroCrab das Gerät. Kontoauszüge und weitere Dokumente aus der Postbox lassen sich abrufen; ungelesene Dokumente gelten danach bei der Bank als gelesen. Inoffiziell: nutzt die Schnittstelle des Online-Bankings, Änderungen sind möglich." => {
            "Hanseatic Bank: credit cards with pending transactions as well as SparBrief, instant-access and fixed-term savings with balance and transactions. Older transactions for which the bank requires an additional approval are not fetched. The first login is approved in the Hanseatic Bank app (or via smsTAN); GiroCrab then remembers the device. Statements and other Postbox documents can be fetched; unread documents then count as read at the bank. Unofficial: uses the interface of the online banking, changes are possible."
        }
        "Hanseatic Bank: Antwort nicht erkannt (Online-Banking geändert?)." => {
            "Hanseatic Bank: response not recognised (online banking changed?)."
        }
        "Hanseatic Bank: Unvollständige oder ungültige Antwort. Es wurden keine Daten übernommen." => {
            "Hanseatic Bank: Incomplete or invalid response. No data was imported."
        }
        "Hanseatic Bank: Anmeldung fehlgeschlagen. Bitte Kundennummer und Passwort prüfen." => {
            "Hanseatic Bank: Login failed. Please check customer number and password."
        }
        "Hanseatic Bank: Der Zugang ist gesperrt. Bitte an die Bank wenden." => {
            "Hanseatic Bank: Access is locked. Please contact the bank."
        }
        "Hanseatic Bank: Die Sitzung wurde beendet. Bitte den Abruf erneut starten." => {
            "Hanseatic Bank: The session has ended. Please start the sync again."
        }
        "Hanseatic Bank: Die Anmeldung wurde in der App nicht bestätigt." => {
            "Hanseatic Bank: The login was not approved in the app."
        }
        "Hanseatic Bank: Die Freigabe in der App ist abgelaufen. Bitte den Abruf erneut starten." => {
            "Hanseatic Bank: The approval in the app has expired. Please start the sync again."
        }
        "Hanseatic Bank: Die smsTAN ist ungültig." => "Hanseatic Bank: The smsTAN is invalid.",
        "Hanseatic Bank: Die Anfrage wurde abgelehnt." => {
            "Hanseatic Bank: The request was rejected."
        }
        "Hanseatic Bank: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "Hanseatic Bank: Unexpected redirect to another address – aborted."
        }
        "Hanseatic Bank: Kundennummer und Passwort erforderlich." => {
            "Hanseatic Bank: Customer number and password required."
        }
        "Bitte die Anmeldung in der App der Hanseatic Bank bestätigen." => {
            "Please approve the login in the Hanseatic Bank app."
        }
        "Bitte die smsTAN eingeben, die die Hanseatic Bank an die hinterlegte Mobilnummer gesendet hat." => {
            "Please enter the smsTAN the Hanseatic Bank sent to your registered mobile number."
        }
        "Web-Dashboard (Direkt-Login)" => "Web dashboard (direct login)",
        "E-Mail-Adresse" => "Email address",
        "Uberspace-Hosting: Guthaben und Buchungen aller Asteroids, die zur E-Mail-Adresse des Dashboards gehören. Inoffiziell: liest die Seiten des Dashboards, Änderungen sind möglich." => {
            "Uberspace hosting: balance and bookings of every Asteroid that belongs to the dashboard's email address. Unofficial: reads the dashboard pages, changes are possible."
        }
        "Uberspace: Anmeldeseite nicht erkannt (Dashboard geändert?)." => {
            "Uberspace: login page not recognised (dashboard changed?)."
        }
        "Uberspace: Unvollständige oder ungültige Dashboard-Antwort. Es wurden keine Daten übernommen." => {
            "Uberspace: Incomplete or invalid dashboard response. No data was imported."
        }
        "Uberspace: Kein Kontostand für Asteroid „{0}“ gefunden; er wurde übersprungen, sein bisheriger Stand bleibt." => {
            "Uberspace: No balance found for Asteroid \"{0}\"; it was skipped and its previous state is kept."
        }
        "Uberspace: Anmeldung fehlgeschlagen. Bitte E-Mail-Adresse und Passwort prüfen." => {
            "Uberspace: Login failed. Please check email address and password."
        }
        "Uberspace: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "Uberspace: Unexpected redirect to another address – aborted."
        }
        "Uberspace: Die Anfrage wurde abgelehnt." => "Uberspace: The request was rejected.",
        "Uberspace: E-Mail-Adresse und Passwort erforderlich." => {
            "Uberspace: Email address and password required."
        }
        "Uberspace: Keine Asteroids gefunden (Dashboard geändert?)." => {
            "Uberspace: No Asteroids found (dashboard changed?)."
        }
        // ------------------------------------------------------------ connectors/bhw.rs
        "BHW: Antwort nicht erkannt (myBHW geändert?)." => {
            "BHW: response not recognised (myBHW changed?)."
        }
        "BHW: Unvollständige oder ungültige Antwort. Es wurden keine Daten übernommen." => {
            "BHW: Incomplete or invalid response. No data was imported."
        }
        "BHW: Bitte die 10-stellige Vertragsnummer oder die 11-stellige BHW-ID als Anmeldenamen eintragen." => {
            "BHW: Please enter the 10-digit contract number or the 11-digit BHW ID as the login name."
        }
        "BHW: Bitte Vorname, Geburtsdatum und Postleitzahl getrennt durch Semikolon eintragen, z. B. „Erika;31.12.1970;12345“." => {
            "BHW: Please enter first name, date of birth and postcode separated by semicolons, e.g. “Erika;31.12.1970;12345”."
        }
        "BHW: Anmeldung fehlgeschlagen. Bitte Vertragsnummer oder BHW-ID, Vorname, Geburtsdatum und Postleitzahl prüfen." => {
            "BHW: Login failed. Please check contract number or BHW ID, first name, date of birth and postcode."
        }
        "BHW: Für den Einmal-Code ist weder eine E-Mail-Adresse noch eine Mobilnummer hinterlegt." => {
            "BHW: Neither an email address nor a mobile number is registered for the one-time code."
        }
        "BHW: Bitte einmal im Browser bei myBHW anmelden und den Nutzungsbedingungen zustimmen." => {
            "BHW: Please log in to myBHW once in the browser and accept the terms of use."
        }
        "BHW: Der Einmal-Code konnte nicht angefordert werden." => {
            "BHW: The one-time code could not be requested."
        }
        "BHW: Der Einmal-Code wurde nicht akzeptiert. Bitte den Abruf erneut starten." => {
            "BHW: The one-time code was not accepted. Please start the sync again."
        }
        "BHW: Die Sitzung wurde beendet. Bitte den Abruf erneut starten." => {
            "BHW: The session has ended. Please start the sync again."
        }
        "BHW: Die Anfrage wurde abgelehnt." => "BHW: The request was rejected.",
        "BHW: Nicht alle Dokumente konnten geladen werden. Sie folgen mit dem nächsten Abruf." => {
            "BHW: Not all documents could be downloaded. They follow with the next fetch."
        }
        "BHW: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "BHW: Unexpected redirect to another address – aborted."
        }
        "Die BHW hat einen Einmal-Code an die hinterlegte E-Mail-Adresse geschickt. Bitte hier eingeben." => {
            "BHW has sent a one-time code to your registered email address. Please enter it here."
        }
        "Die BHW hat einen Einmal-Code per SMS an die hinterlegte Mobilnummer geschickt. Bitte hier eingeben." => {
            "BHW has sent a one-time code by SMS to your registered mobile number. Please enter it here."
        }
        "Einmal-Code per E-Mail" => "One-time code by email",
        "Einmal-Code per SMS" => "One-time code by SMS",
        "Einmal-Code per E-Mail (Demo)" => "One-time code by email (demo)",
        "myBHW-Portal (Direkt-Login, Einmal-Code per E-Mail oder SMS)" => {
            "myBHW portal (direct login, one-time code by email or SMS)"
        }
        "Vertragsnummer oder BHW-ID" => "Contract number or BHW ID",
        "Vorname;TT.MM.JJJJ;PLZ" => "First name;DD.MM.YYYY;postcode",
        "BHW Bausparkasse: Bausparverträge und Darlehen mit Saldo und Umsätzen. Anmeldung mit der 10-stelligen Vertragsnummer oder der 11-stelligen BHW-ID; statt eines Passworts kommen Vorname, Geburtsdatum und Postleitzahl getrennt durch Semikolon in das zweite Feld (z. B. „Erika;31.12.1970;12345“). Jede Anmeldung wird mit einem Einmal-Code per E-Mail oder SMS bestätigt. Dokumente aus dem myBHW-Postfach lassen sich abrufen. Inoffiziell: nutzt die Schnittstelle des myBHW-Portals, Änderungen sind möglich." => {
            "BHW Bausparkasse: building savings contracts and loans with balance and transactions. Log in with the 10-digit contract number or the 11-digit BHW ID; instead of a password, first name, date of birth and postcode go into the second field, separated by semicolons (e.g. “Erika;31.12.1970;12345”). Every login is confirmed with a one-time code by email or SMS. Documents from the myBHW mailbox can be fetched. Unofficial: uses the interface of the myBHW portal, changes are possible."
        }
        // ------------------------------------------------------------ connectors/opel.rs
        "Online-Banking (Direkt-Login, TwoVerify-App)" => {
            "Online banking (direct login, TwoVerify app)"
        }
        "Opel Direktbank: Tagesgeld- und Festgeldkonten mit Saldo und Umsätzen. Die Anmeldung wird in der TwoVerify-App bestätigt. Kontoauszüge und weitere Dokumente aus der Postbox lassen sich abrufen; ungelesene Dokumente gelten danach bei der Bank als gelesen. Inoffiziell: liest die Seiten des Online-Bankings, Änderungen sind möglich." => {
            "Opel Direktbank: instant-access and fixed-term savings accounts with balance and transactions. The login is approved in the TwoVerify app. Statements and other Postbox documents can be fetched; unread documents then count as read at the bank. Unofficial: reads the pages of the online banking, changes are possible."
        }
        "Opel Direktbank: Postbox wird geladen" => "Opel Direktbank: loading the Postbox",
        "Opel Direktbank: Die Umsätze von Konto {0} konnten nicht gelesen werden, übernommen wurde nur der Kontostand." => {
            "Opel Direktbank: The transactions of account {0} could not be read, only the balance was imported."
        }
        "Opel Direktbank: Seite nicht erkannt (Online-Banking geändert?)." => {
            "Opel Direktbank: page not recognised (online banking changed?)."
        }
        "Opel Direktbank: Unvollständige oder ungültige Antwort. Es wurden keine Daten übernommen." => {
            "Opel Direktbank: Incomplete or invalid response. No data was imported."
        }
        "Opel Direktbank: Anmeldung fehlgeschlagen. Bitte Benutzerkennung und Passwort prüfen." => {
            "Opel Direktbank: Login failed. Please check user ID and password."
        }
        "Opel Direktbank: Die Sitzung wurde beendet. Bitte den Abruf erneut starten." => {
            "Opel Direktbank: The session has ended. Please start the sync again."
        }
        "Opel Direktbank: Die Anmeldung wurde in der TwoVerify-App nicht bestätigt." => {
            "Opel Direktbank: The login was not approved in the TwoVerify app."
        }
        "Opel Direktbank: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "Opel Direktbank: Unexpected redirect to another address – aborted."
        }
        "Bitte die Anmeldung in der TwoVerify-App bestätigen." => {
            "Please approve the login in the TwoVerify app."
        }
        "Opel Direktbank: Die Anfrage wurde abgelehnt." => {
            "Opel Direktbank: The request was rejected."
        }
        "Opel Direktbank: Benutzerkennung und Passwort erforderlich." => {
            "Opel Direktbank: User ID and password required."
        }
        "Benutzerkennung" => "User ID",
        // ------------------------------------------------------------ connectors/fordmoney.rs
        "Online-Banking (Direkt-Login, Security-App)" => {
            "Online banking (direct login, Security app)"
        }
        "Ford Money (Ford Bank): Tagesgeld- und Festgeldkonten mit Saldo und Umsätzen. Die Anmeldung wird in der Ford-Money-Security-App bestätigt. Kontoauszüge und weitere Dokumente aus der Postbox lassen sich abrufen; ungelesene Dokumente gelten danach bei Ford Money als gelesen. Inoffiziell: liest die Seiten des Online-Bankings, Änderungen sind möglich." => {
            "Ford Money (Ford Bank): instant-access and fixed-term savings accounts with balance and transactions. The login is approved in the Ford Money Security app. Statements and other Postbox documents can be fetched; unread documents then count as read at Ford Money. Unofficial: reads the pages of the online banking, changes are possible."
        }
        "Ford Money: Seite nicht erkannt (Online-Banking geändert?)." => {
            "Ford Money: page not recognised (online banking changed?)."
        }
        "Ford Money: Unvollständige oder ungültige Antwort. Es wurden keine Daten übernommen." => {
            "Ford Money: Incomplete or invalid response. No data was imported."
        }
        "Ford Money: Anmeldung fehlgeschlagen. Bitte Kundennummer und Passwort prüfen." => {
            "Ford Money: Login failed. Please check customer number and password."
        }
        "Ford Money: Die Sitzung wurde beendet. Bitte den Abruf erneut starten." => {
            "Ford Money: The session has ended. Please start the sync again."
        }
        "Ford Money: Die Anmeldung wurde in der Security-App nicht bestätigt." => {
            "Ford Money: The login was not approved in the Security app."
        }
        "Ford Money: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "Ford Money: Unexpected redirect to another address – aborted."
        }
        "Bitte die Anmeldung in der Ford-Money-Security-App bestätigen." => {
            "Please approve the login in the Ford Money Security app."
        }
        "Ford Money: Die Anfrage wurde abgelehnt." => "Ford Money: The request was rejected.",
        "Ford Money: Kundennummer und Passwort erforderlich." => {
            "Ford Money: Customer number and password required."
        }
        "Ford Money: Der Kontostand von Konto {0} konnte nicht gelesen werden, das Konto wurde nicht abgerufen." => {
            "Ford Money: The balance of account {0} could not be read, the account was not synced."
        }
        "Ford Money: Die Umsätze von Konto {0} konnten nicht gelesen werden, übernommen wurde nur der Kontostand." => {
            "Ford Money: The transactions of account {0} could not be read, only the balance was imported."
        }
        "Kundennummer" => "Customer number",
        // ------------------------------------------------------------ connectors/ffb.rs
        "Web-Kundenbereich (Direkt-Login)" => "Web customer area (direct login)",
        "Login / Benutzername" => "Login / user name",
        "FFB-Fondsdepot: Fondsbestände (auch VL-Sparverträge) und Depotumsätze wie Sparplankäufe, Erträge und Entgelte. Das Abwicklungskonto wird nicht abgerufen. Depot- und Kontoauszüge, Abrechnungen und Steuerunterlagen aus dem Postfach lassen sich abrufen; ungelesene Dokumente können danach bei der FFB als gelesen gelten. Nur Lesezugriff. Inoffiziell: liest die Seiten des Kundenbereichs, Änderungen sind möglich." => {
            "FFB fund depot: fund positions (including VL savings contracts) and depot transactions such as savings plan purchases, income and fees. The settlement account is not fetched. Depot and account statements, settlements and tax documents from the mailbox can be fetched; unread documents may then count as read at FFB. Read-only. Unofficial: reads the pages of the customer area, changes are possible."
        }
        "FFB-Postfach wird geladen" => "Loading the FFB mailbox",
        "{0} von {1} Dokumenten geladen." => "{0} of {1} documents loaded.",
        "FFB: Anmeldeseite nicht erkannt (Webseite geändert?)." => {
            "FFB: login page not recognised (website changed?)."
        }
        "FFB: Unvollständige oder ungültige Antwort. Es wurden keine Daten übernommen." => {
            "FFB: Incomplete or invalid response. No data was imported."
        }
        "FFB: Anmeldung fehlgeschlagen. Bitte Login und Passwort/PIN prüfen." => {
            "FFB: Login failed. Please check login and password/PIN."
        }
        "FFB: Die Sitzung wurde beendet. Bitte den Abruf erneut starten." => {
            "FFB: The session has ended. Please start the sync again."
        }
        "FFB: Die Anfrage wurde abgelehnt." => "FFB: The request was rejected.",
        "FFB: Unerwartete Weiterleitung zu einer fremden Adresse – abgebrochen." => {
            "FFB: Unexpected redirect to another address – aborted."
        }
        "FFB: Login/Benutzername und Passwort/PIN erforderlich." => {
            "FFB: Login/user name and password/PIN required."
        }
        "FFB: Anmeldung nicht abgeschlossen. Die FFB verlangt möglicherweise eine zusätzliche Bestätigung, die GiroCrab noch nicht unterstützt." => {
            "FFB: Login not completed. FFB may require an additional confirmation that GiroCrab does not support yet."
        }
        // ------------------------------------------------------------ connectors/easybank.rs (catalog)
        "Online-Banking-API (Direkt-Login)" => "Online banking API (direct login)",
        "Benutzername" => "User name",
        "Benutzername und Passwort erforderlich" => "User name and password required",
        "Passwort" => "Password",
        "PIN" => "PIN",
        "easybank (ehemals Barclays Deutschland): Kreditkarten und Umsätze der letzten zwei Jahre. Beim ersten Abruf fragt easybank eine SMS-TAN ab, danach erkennt die Bank GiroCrab wieder. Interne Portal-API; Änderungen sind möglich." => {
            "easybank (formerly Barclays Germany): credit cards and transactions of the last two years. On the first sync easybank asks for an SMS TAN; afterwards it recognises GiroCrab. Internal portal API; subject to change."
        }
        "easybank: Die Anfrage wurde abgelehnt." => "easybank: The request was rejected.",
        "easybank verlangt ein Captcha. Bitte einmal auf banking.easybank.de anmelden und den Abruf danach wiederholen." => {
            "easybank requires a captcha. Please sign in once at banking.easybank.de and then retry."
        }
        "ohne JSON-Antwort (Sitzung abgelaufen oder Portal geändert)" => {
            "without a JSON response (session expired or portal changed)"
        }
        "Bitte die SMS-TAN eingeben, die easybank an Ihre Mobilnummer gesendet hat." => {
            "Please enter the SMS TAN easybank sent to your mobile number."
        }
        "Bitte die SMS-TAN eingeben, die easybank an die Mobilnummer mit der Endung {0} gesendet hat." => {
            "Please enter the SMS TAN easybank sent to the mobile number ending in {0}."
        }
        "easybank verlangt einen zusätzlichen Schritt (z. B. neue AGB oder Passwortwechsel). Bitte einmal auf banking.easybank.de anmelden und den Abruf danach wiederholen." => {
            "easybank requires an additional step (e.g. new terms or a password change). Please sign in once at banking.easybank.de and then retry."
        }
        "easybank: Anmeldeseite nicht erkannt (Portal geändert?)." => {
            "easybank: login page not recognised (portal changed?)."
        }
        "Bitte die SMS-TAN eingeben." => "Please enter the SMS TAN.",
        "easybank: Die SMS-TAN wurde nicht akzeptiert." => {
            "easybank: The SMS TAN was not accepted."
        }
        "Der Kontoauszug konnte nicht geladen werden." => "The statement could not be downloaded.",
        "easybank: Der Kontoauszug ist kein PDF." => "easybank: The statement is not a PDF.",
        "easybank: Unvollständige oder ungültige Portalantwort. Es wurden keine Daten übernommen." => {
            "easybank: Incomplete or invalid portal response. No data was imported."
        }
        "easybank: Ein Konto vom Typ „{0}“ wurde nicht übernommen, weil die Portalantwort unvollständig oder ungültig ist (Feld {1})." => {
            "easybank: An account of type “{0}” was not imported because the portal response is incomplete or invalid (field {1})."
        }
        "easybank: Die Umsatzliste eines Kontos vom Typ „{0}“ endet nach 60 Seiten (3000 Umsätze) nicht; das Konto wurde nicht übernommen." => {
            "easybank: The booking list of an account of type “{0}” does not end after 60 pages (3,000 bookings); the account was not imported."
        }
        "easybank: Ratenkredite ruft GiroCrab noch nicht ab, nur die Kreditkarten." => {
            "easybank: GiroCrab does not fetch installment loans yet, only the credit cards."
        }
        "Demo: Es wird keine echte Seite geöffnet. Beliebigen Text einfügen (z. B. https://localhost/cb?code=demo)." => {
            "Demo: no real page is opened. Paste any text (e.g. https://localhost/cb?code=demo)."
        }
        "PSD2-Weiterleitung (Demo)" => "PSD2 redirect (demo)",
        "Demo: Der Code muss 4 Ziffern haben" => "Demo: the code must be 4 digits",
        "Überweisung in der Banking-App freigeben" => "Approve the transfer in your banking app",
        "Demo: {0} an {1} wird nach wenigen Sekunden „freigegeben“." => {
            "Demo: {0} to {1} will be “approved” in a few seconds."
        }
        // ------------------------------------------------------------ importers/portal_import.rs
        "Keine Umsätze erkannt." => "No transactions found.",
        "Die Datei gehört zu einem anderen Konto (IBAN endet auf {0}). Es wurde nichts importiert." => {
            "The file belongs to another account (IBAN ends in {0}). Nothing was imported."
        }
        "Kartenzuordnung nicht eindeutig. Keine Daten übernommen." => {
            "The card could not be identified unambiguously. No data was imported."
        }
        "Kein eindeutiges aktives Konto für diese Karte. Bitte zuerst die Umsätze der Karte übernehmen." => {
            "No unique active account for this card. Please import the card's transactions first."
        }
        // ------------------------------------------------------------ vault/backup.rs
        "Falsches Passwort oder keine GiroCrab-Sicherung." => {
            "Wrong password or not a GiroCrab backup."
        }
        "Diese Datei ist keine GiroCrab-Sicherung, sondern die Datenbank einer anderen App. Zum Übernehmen bitte als Art des Imports diese App wählen." => {
            "This file is not a GiroCrab backup but another app's database. To import it, choose that app as the import type."
        }
        "Bitte ein Passwort für die Sicherung angeben." => {
            "Please enter a password for the backup."
        }
        "Das Passwort für die Sicherung muss mindestens 8 Zeichen lang sein." => {
            "The backup password must be at least 8 characters long."
        }
        // ------------------------------------------------------------ importers/moneymoney_import.rs
        "Keine Kopfzeile (Datum/Buchungstag und Betrag) gefunden." => {
            "No header row (date/booking date and amount) found."
        }
        // ------------------------------------------------------------ importers/moneymoney_db.rs
        "Datenimport" => "Data import",
        "Konten der Datenbank in {0} und {1} können nicht in dasselbe Konto übernommen werden – es wurde nichts übernommen." => {
            "Accounts in {0} and {1} from the database cannot be imported into the same account – nothing was imported."
        }
        "Datenimport: {0} neue Buchungen, {1} Konten neu, {2} zusammengeführt" => {
            "Data import: {0} new transactions, {1} accounts created, {2} merged"
        }
        "Eine Buchung weicht von den importierten Daten ab: {0}" => {
            "One booking differs from the imported data: {0}"
        }
        "{0} Buchungen weichen von den importierten Daten ab: {1}" => {
            "{0} bookings differ from the imported data: {1}"
        }
        "(und {0} weitere)" => "(and {0} more)",
        "ohne Datum" => "no date",
        "Ohne Namen" => "Unnamed",
        "Ohne Datum oder Betrag, nicht übernommen" => "No date or amount, not imported",
        "Teile ergeben nicht den Betrag, einzeln übernommen" => {
            "Parts don't add up to the amount, imported separately"
        }
        "Ein Teil in anderer Währung, einzeln übernommen" => {
            "A part in another currency, imported separately"
        }
        "Splitbuchung nicht gebucht, Teile einzeln übernommen" => {
            "Split booking not posted, parts imported separately"
        }
        "Splitbuchung schon übernommen, Teile nicht zusätzlich importiert" => {
            "Split booking already imported, parts not imported in addition"
        }
        "Frühere Teilbuchungen nicht eindeutig, bleiben einzeln" => {
            "Earlier part bookings ambiguous, kept separate"
        }
        "Frühere Teilbuchung gelöscht oder aufgeteilt, Teile bleiben einzeln" => {
            "An earlier part booking was deleted or split, parts kept separate"
        }
        "Frühere Teilbuchung mit Beleg oder Darlehen, Teile bleiben einzeln" => {
            "An earlier part booking has a receipt or loan, parts kept separate"
        }
        "Buchung der Bank gelöscht oder aufgeteilt, Teile bleiben einzeln" => {
            "The bank's booking was deleted or split, parts kept separate"
        }
        "Frühere Teilbuchung gehört zu einer anderen Buchung, Teile bleiben einzeln" => {
            "An earlier part booking belongs to another booking, parts kept separate"
        }
        "Frühere Teilbuchungen nur zum Teil da, bitte prüfen" => {
            "Earlier part bookings only partly there, please check"
        }
        "Import abgebrochen – es wurde nichts übernommen." => {
            "Import cancelled – nothing was imported."
        }
        "Dieses Konto wurde bereits importiert. Wählen Sie das vorhandene Konto als Ziel." => {
            "This account was already imported. Select the existing account as the destination."
        }
        "Ein Konto der Datenbank in {0} kann nicht in ein Konto in {1} übernommen werden – es wurde nichts übernommen." => {
            "An account in {0} from the database cannot be imported into an account in {1} – nothing was imported."
        }
        "Falsches Passwort oder keine unterstützte Datenbank." => {
            "Wrong password or not a supported database."
        }
        "Die Datenbank ist mit einem programmeigenen Schlüssel verschlüsselt, weil kein Datenbank-Passwort festgelegt ist. Legen Sie in dem Programm, das die Datenbank erstellt hat (nicht in GiroCrab), ein Passwort fest, beenden Sie es und geben Sie das Passwort dann im Feld „Datenbank-Passwort“ dieses Dialogs ein." => {
            "The database is encrypted with a key of its own because no database password is set. Set a password in the program that created the database (not in GiroCrab), quit it and then enter the password in this dialog’s “Database password” field."
        }
        "Datenbankdatei" => "Database file",
        "Die Datenbank ist noch in einem anderen Programm geöffnet und gesperrt. Beenden Sie dieses Programm vollständig und versuchen Sie es erneut." => {
            "The database is still open in another program and locked. Quit that program completely and try again."
        }
        "Anfangssaldo laut Saldenverlauf der Datenbank ({0}) + Umsätze" => {
            "Opening balance from the database’s balance history ({0}) + transactions"
        }
        "Saldo laut Datenbank" => "Balance as stored in the database",
        "Saldo laut Datenbank ({0})" => "Balance as stored in the database ({0})",
        "Anfangssaldo des Kontos + Umsätze" => "Account opening balance + transactions",
        "Summe der Umsätze" => "Sum of transactions",
        "Antwort der Bank zu groß (über {0} MB) – abgebrochen." => {
            "Bank response too large (over {0} MB) – aborted."
        }
        // ------------------------------------------------------------ connections.rs
        "Bankzugang {0}" => "bank connection {0}",
        "Nur comdirect-Zugänge lassen sich zwischen FinTS und der comdirect-Schnittstelle umstellen." => {
            "Only comdirect logins can be switched between FinTS and comdirect's own interface."
        }
        "Keine comdirect-IBAN gefunden: Die Bankleitzahl für FinTS lässt sich nicht bestimmen." => {
            "No comdirect IBAN found: the bank code for FinTS cannot be determined."
        }
        "Für diesen Anmeldenamen gibt es den Zugang auf diesem Weg schon." => {
            "A login with this name already exists for this access method."
        }
        "Keine Sitzungs-Cookies übergeben" => "No session cookies were passed",
        "Dieser Zugang hat keine PSD2-Sitzung" => "This login has no PSD2 session",
        "Die Sitzung ist nicht lesbar" => "The session cannot be read",
        // ------------------------------------------------------------ loans.rs (#36)
        "Bitte einen Namen für das Darlehen angeben." => "Please enter a name for the loan.",
        "Der Name ist zu lang (höchstens {0} Zeichen)." => {
            "The name is too long (at most {0} characters)."
        }
        "Ungültiges Stichtagsdatum." => "Invalid balance date.",
        "Ungültiges Ende der Zinsbindung." => "Invalid end of the fixed interest rate.",
        "Der Stichtag darf nicht in der Zukunft liegen." => {
            "The balance date can't be in the future."
        }
        "Die Restschuld darf nicht negativ sein." => "The outstanding balance can't be negative.",
        "Der Kreditbetrag muss größer als 0 sein." => "The loan amount must be greater than 0.",
        "Der Zinssatz muss zwischen 0 und 30 % liegen." => {
            "The interest rate must be between 0 and 30 %."
        }
        "Der Tilgungssatz muss zwischen 0 und 30 % liegen." => {
            "The repayment rate must be between 0 and 30 %."
        }
        "Ungültiges Datum einer Sondertilgung." => "Invalid date of an extra repayment.",
        "Eine Sondertilgung muss nach dem Start liegen." => {
            "An extra repayment must fall after the start."
        }
        "Eine Sondertilgung muss größer als 0 sein." => {
            "An extra repayment must be greater than 0."
        }
        "Ungültiges Datum eines Tilgungswechsels." => "Invalid date of a repayment change.",
        "Ein Tilgungswechsel muss nach dem Start liegen." => {
            "A repayment change must fall after the start."
        }
        "Ein Tilgungswechsel braucht eine Rate oder einen Tilgungssatz bis 30 %." => {
            "A repayment change needs a payment or a repayment rate up to 30 %."
        }
        "An einem Tag ist nur ein Tilgungswechsel möglich." => {
            "Only one repayment change is possible on a day."
        }
        "Die Zinsbindung muss an einem Ratentag enden." => {
            "The fixed rate must end on a payment day."
        }
        "Ungültiger Beginn eines Anschlussvertrags." => "Invalid start of a follow-up contract.",
        "Ein Anschlussvertrag nach einem variablen Zins braucht einen Beginn." => {
            "A follow-up contract after a variable rate needs a start day."
        }
        "Ein Anschlussvertrag muss nach dem Beginn des vorherigen Vertrags und darf nicht vor dem Ende seiner Zinsbindung beginnen." => {
            "A follow-up contract must start after the previous contract's start and not before its fixed rate ends."
        }
        "Die Zinsbindung eines Anschlussvertrags muss nach seinem Beginn enden." => {
            "The fixed rate of a follow-up contract must end after its start."
        }
        "Ein Anschlussvertrag braucht eine Rate oder einen Tilgungssatz bis 30 %." => {
            "A follow-up contract needs a payment or a repayment rate up to 30 %."
        }
        "Eine Aufstockung nach vollständiger Tilgung ist nicht möglich." => {
            "An increase after the loan is fully repaid is not possible."
        }
        "Die Zinsbindung darf nicht vor dem Start enden." => {
            "The fixed rate can't end before the start."
        }
        // ---------------------------------------------- savings.rs (#1785)
        "Der Zinssatz muss zwischen 0 und 100 % liegen." => {
            "The interest rate must be between 0 and 100 %."
        }
        "Ungültiges Startdatum." => "Invalid start date.",
        "Zinskonto {0}" => "savings account {0}",
        "Zinsen lassen sich nur für eigene Tagesgeldkonten ohne Bankanbindung einrichten." => {
            "Interest can only be set up for your own savings accounts without a bank connection."
        }
        "Zinsgutschrift" => "Interest credit",
        "Zinsen auf das Guthaben" => "Interest on the balance",
        "Das Datum einer Zinsgutschrift lässt sich nicht ändern." => {
            "The date of an interest credit can't be changed."
        }
        "Darlehen {0}" => "loan {0}",
        "Teilbuchung {0}" => "split part {0}",
        "Bitte eine Teilbuchung angeben." => "Please specify a split part.",
        "Buchungen eines Darlehenskontos lassen sich keinem anderen Darlehen zuordnen." => {
            "Transactions of a loan account can't be assigned to another loan."
        }
        "Der Zinssatz eines manuellen Darlehens steht in dessen Einstellungen." => {
            "The interest rate of a manual loan is kept in its settings."
        }
        "Der Suchbegriff eines manuellen Darlehens steht in dessen Einstellungen." => {
            "The search term of a manual loan is kept in its settings."
        }
        "Der Suchbegriff ist zu lang." => "The search term is too long.",
        "Zu viele Sondertilgungen." => "Too many extra repayments.",
        "Zu viele frühere Zinssätze." => "Too many earlier interest rates.",
        "Ungültiges Datum eines früheren Zinssatzes." => {
            "Invalid date of an earlier interest rate."
        }
        "Ungültiger Zinssatz." => "Invalid interest rate.",
        "Zwei frühere Zinssätze enden am selben Tag." => {
            "Two earlier interest rates end on the same day."
        }
        "Die Datei enthält keine Buchungen in {0}, der Währung dieses Kontos." => {
            "The file holds no bookings in {0}, this account's currency."
        }
        "Der Suchausdruck eines manuellen Darlehens steht in dessen Einstellungen." => {
            "The search expression of a manual loan is kept in its settings."
        }
        "Der Tilgungssatz darf höchstens 30 % betragen und nicht negativ sein." => {
            "The repayment rate can be at most 30 % and can't be negative."
        }
        "Die Monatsrate muss größer als 0 sein." => "The monthly payment must be greater than 0.",
        "Bitte Monatsrate oder Tilgungssatz angeben, nicht beides." => {
            "Please enter either a monthly payment or a repayment rate, not both."
        }
        "Das Ende der Zinsbindung muss ein Datum der Form JJJJ-MM-TT sein." => {
            "The end of the fixed-rate period must be a date as YYYY-MM-DD."
        }
        // ------------------------------------------------------------ assets.rs (#87)
        "Sachwerte" => "Tangible assets",
        "Sachwerte-Konto {0}" => "tangible assets account {0}",
        "Sachwert {0}" => "asset {0}",
        "Ein Verkauf muss nach dem Kaufdatum liegen." => "A sale must be after the purchase date.",
        "Die Anzahl ist größer als der Bestand an diesem Tag." => {
            "That is more than the quantity held on that day."
        }
        "Bitte einen Namen angeben." => "Please enter a name.",
        "Das Datum darf nicht in der Zukunft liegen." => "The date can't be in the future.",
        "Das Datum liegt vor dem Kaufdatum." => "The date is before the purchase date.",
        "Die Anzahl muss größer als 0 sein." => "The quantity must be greater than 0.",
        "Die Anzahl darf nicht negativ sein." => "The quantity can't be negative.",
        "Der Kaufpreis darf nicht negativ sein." => "The purchase price can't be negative.",
        "Bitte den Wert zum Kaufdatum angeben." => "Please enter the value on the purchase date.",
        "Unbekannte Kursquelle: {0}" => "Unknown price source: {0}",
        "Das Gewicht muss größer als 0 sein." => "The weight must be greater than 0.",
        "Der Feingehalt muss zwischen 0 und 1000 ‰ liegen." => {
            "The fineness must be between 0 and 1000 ‰."
        }
        "Der Kauf selbst kann nicht entfernt werden." => "The purchase itself can't be removed.",
        "Der Wert darf nicht negativ sein." => "The value can't be negative.",
        "Dieser Sachwert wird über den Kurs bewertet." => {
            "This asset is valued by its market price."
        }
        "Der Wert zum Kaufdatum kann nicht entfernt werden." => {
            "The value on the purchase date can't be removed."
        }
        "Der Kurs muss größer als 0 sein." => "The price must be greater than 0.",
        "Kurs-API antwortet mit HTTP {0}" => "The price API answered with HTTP {0}",
        "Fehlende Kurse lassen sich nur für Depots in Euro nachladen." => {
            "Missing prices can only be reloaded for depots in euros."
        }
        "Nicht jede Position des Depots hat ein Kürzel mit Tageskurs; fehlende Kurse lassen sich nicht nachladen." => {
            "Not every position of the depot has a ticker with a daily price; missing prices cannot be reloaded."
        }
        "Crypto-Verlauf: {0}" => "Crypto history: {0}",
        "Crypto-Verlauf: Kurse für {0} Tage nachgeladen" => {
            "Crypto history: prices for {0} days reloaded"
        }
        "Depot" => "Depot",
        "Unerwartete Antwort der Kurs-API: {0}" => "Unexpected answer from the price API: {0}",
        "Vor dem neuen Kaufdatum liegen noch Bestands- oder Wertänderungen. Bitte diese zuerst entfernen." => {
            "There are still quantity or value changes before the new purchase date. Please remove them first."
        }
        "Der Sachwert hat eingetragene Werte. Bitte diese zuerst entfernen, bevor er über den Kurs bewertet wird." => {
            "The asset has entered values. Please remove them first before it is valued by its market price."
        }
        // ------------------------------------------------------------ documents.rs
        "Leere Datei" => "Empty file",
        "Beleg {0}" => "receipt {0}",
        "Buchung {0}" => "transaction {0}",
        "Beleg bereits vorhanden" => "Receipt already exists",
        "Dokument bereits vorhanden" => "Document already exists",
        "Dokument bereits vorhanden: „{0}“ bei {1}" => "Document already exists: “{0}” in {1}",
        "Für diese Bank können keine Kontoauszüge abgerufen werden." => {
            "Statements cannot be fetched for this bank."
        }
        "Die Bank bietet für dieses Konto keine elektronischen Kontoauszüge per FinTS an." => {
            "The bank does not offer electronic statements via FinTS for this account."
        }
        "Export fehlgeschlagen: {0}" => "Export failed: {0}",
        "GiroCrab-Belege" => "GiroCrab Receipts",
        "ohne-Datum" => "no-date",
        // ------------------------------------------------------------ document_links.rs
        "Der Link fehlt." => "The link is missing.",
        "Der Link ist zu lang (höchstens 2048 Bytes)." => {
            "The link is too long (2048 bytes at most)."
        }
        "Der Link ist ungültig." => "The link is not valid.",
        "Nur Links, die mit http:// oder https:// beginnen, lassen sich verknüpfen." => {
            "Only links that start with http:// or https:// can be attached."
        }
        "Links mit eingebetteten Zugangsdaten werden nicht gespeichert." => {
            "Links with embedded credentials are not stored."
        }
        "Dieser Link hängt schon an der Buchung." => {
            "This link is already attached to the transaction."
        }
        "Ein verlinkter Beleg hat keine Datei." => "A linked receipt has no file.",
        // ------------------------------------------------------------ money.rs
        "Kein Betrag angegeben" => "No amount entered",
        "Kein gültiger Betrag: „{0}“" => "Not a valid amount: “{0}”",
        "Zu viele Nachkommastellen in „{0}“" => "Too many decimal places in “{0}”",
        "Betrag zu groß: „{0}“" => "Amount too large: “{0}”",
        "Kein gültiger Anteil: „{0}“" => "Not a valid share: “{0}”",
        // ------------------------------------------------------------ vault.rs
        "Ungültiger Monat." => "Invalid month.",
        "Ungültiger Cashflow-Zeitraum." => "Invalid cash flow period.",
        "Das Budget muss größer als 0 sein." => "The budget must be greater than 0.",
        "Kategorie {0}" => "Category {0}",
        "Eine Splitbuchung braucht mindestens zwei Teilbeträge ungleich 0." => {
            "A split booking needs at least two non-zero parts."
        }
        "Die Teilbeträge sind zu groß." => "The split amounts are too large.",
        "Vorgemerkte Buchungen lassen sich erst aufteilen, wenn die Bank sie gebucht hat." => {
            "A pending booking can only be split once the bank has booked it."
        }
        "Die Buchung ist einem Darlehen zugeordnet. Heben Sie die Zuordnung auf, bevor Sie sie aufteilen." => {
            "This booking is assigned to a loan. Remove the assignment before splitting it."
        }
        "Die Buchung ist aufgeteilt; ihre Teile haben eigene Kategorien. Entfernen Sie die Aufteilung, um ihr eine Kategorie zu geben." => {
            "This booking is split; its parts have their own categories. Remove the split to give it a category."
        }
        "Die Buchung ist aufgeteilt; ihre Teile haben eigene Tags. Ändern Sie die Tags an den Teilen." => {
            "This booking is split; its parts have their own tags. Change the tags on the parts."
        }
        "Aufgeteilte Buchungen lassen sich keinem Darlehen zuordnen. Entfernen Sie zuerst die Aufteilung." => {
            "A split booking can't be assigned to a loan. Remove the split first."
        }
        "Diese Erstattungszuordnung ist nicht möglich." => {
            "This refund assignment is not possible."
        }
        "Mehrere Buchungen lassen sich nur gemeinsam zuordnen, wenn alle Ausgaben oder alle Eingänge in derselben Währung sind und keine aufgeteilt ist." => {
            "Several bookings can only be assigned together if they are all expenses or all incomes in the same currency and none is split."
        }
        "Die Teilbuchung existiert nicht oder wurde mehrfach angegeben." => {
            "The split part does not exist or was specified more than once."
        }
        "Bitte passen Sie die Aufteilung zusammen mit dem Buchungsbetrag an." => {
            "Please update the split together with the booking amount."
        }
        "Die Teilbeträge ({0} ¢) ergeben nicht den Buchungsbetrag ({1} ¢)." => {
            "The parts ({0} ¢) do not add up to the booking amount ({1} ¢)."
        }
        "Vorlage {0}" => "Template {0}",
        "Name, Empfänger und IBAN der Vorlage dürfen nicht leer sein." => {
            "Template name, recipient and IBAN must not be empty."
        }
        "Der Vorlagenbetrag muss größer als 0 sein." => {
            "The template amount must be greater than 0."
        }
        "Der Kategorienpfad „{0}“ ist mehrdeutig." => "The category path “{0}” is ambiguous.",
        "Der Kategoriename ist leer." => "The category name is empty.",
        "Eine Kategorie kann nicht in sich selbst verschoben werden." => {
            "A category can’t be moved into itself."
        }
        "Die Zielkategorie existiert nicht mehr." => "The target category no longer exists.",
        "Das Suchmuster ist leer." => "The pattern is empty.",
        "Die Regel braucht eine Kategorie oder mindestens einen Tag." => {
            "The rule needs a category or at least one tag."
        }
        // rule / tag export and import (#1057)
        "Die Datei enthält keine Regeln oder Tags aus GiroCrab." => {
            "The file contains no rules or tags from GiroCrab."
        }
        "Die Datei stammt aus einer neueren GiroCrab-Version. Bitte GiroCrab aktualisieren." => {
            "The file is from a newer GiroCrab version. Please update GiroCrab."
        }
        "unbekannte Suchart" => "unknown match type",
        "unbekanntes Feld" => "unknown field",
        "Kategorie „{0}“ nicht gefunden" => "category “{0}” not found",
        "Konten nicht gefunden ({0})" => "accounts not found ({0})",
        "bereits vorhanden" => "already present",
        "ohne die nicht gefundenen Konten ({0})" => "without the accounts not found ({0})",
        "„{0}“ – {1}" => "“{0}” – {1}",
        "„{0}“: {1}" => "“{0}”: {1}",
        "Das Suchmuster ist zu lang." => "The pattern is too long.",
        "Der Suchausdruck ist leer." => "The search expression is empty.",
        "Das Feld „{0}“ wird nicht unterstützt." => "The field “{0}” isn't supported.",
        "{0} (nur für bestimmte Konten)" => "{0} (specific accounts only)",
        "Eine geänderte Kategorie hat einen leeren Namen oder fehlt in der Datenbank. Es wurde nichts importiert." => {
            "A changed category has an empty name or is missing from the database. Nothing was imported."
        }
        "Nicht eindeutige Kategorien: {0}. Dort haben mehrere Kategorien denselben Namen, auch bei anderer Groß- und Kleinschreibung. Benennen Sie sie in GiroCrab oder in dem Programm, das die Datenbank erstellt hat, eindeutig um, oder übernehmen Sie die Kategorien nicht. Es wurde nichts importiert." => {
            "Ambiguous categories: {0}. Several categories there have the same name, also with different capitalization. Give them distinct names in GiroCrab or in the program that created the database, or don't import the categories. Nothing was imported."
        }
        "Nicht eindeutige Kategorien: {0}. In der Datei unterscheiden sie sich nur in der Groß- und Kleinschreibung und kämen in dieselbe Kategorie. Benennen Sie sie in dem Programm, aus dem die Datei stammt, eindeutig um, oder übernehmen Sie die Kategorien nicht. Es wurde nichts importiert." => {
            "Ambiguous categories: {0}. In the file they differ only in capitalization and would end up in the same category. Give them distinct names in the program the file comes from, or don't import the categories. Nothing was imported."
        }
        "Die Datei enthält Buchungen mehrerer Konten: {0}. Wählen Sie als Ziel ein Konto mit einem dieser Namen oder benennen Sie die Datei nach einem davon (z. B. „{1}.txt“)." => {
            "The file holds bookings of several accounts: {0}. Choose a target account with one of these names, or name the file after one of them (e.g. “{1}.txt”)."
        }
        "Die Datei enthält für das Konto „{0}“ keine Buchungen." => {
            "The file holds no bookings for the account “{0}”."
        }
        "Der Suchausdruck ist unvollständig." => "The search expression is incomplete.",
        "Unerwartete schließende Klammer." => "Unexpected closing parenthesis.",
        "Klammer nicht geschlossen." => "Parenthesis not closed.",
        "Der Suchausdruck ist zu lang (höchstens {0} Zeichen)." => {
            "The search expression is too long (at most {0} characters)."
        }
        "Der Suchausdruck ist zu tief verschachtelt." => {
            "The search expression is nested too deeply."
        }
        "Anführungszeichen nicht geschlossen." => "Quotation mark not closed.",
        "Regulärer Ausdruck nicht mit / geschlossen." => "Regular expression not closed with /.",
        "Ungültiger regulärer Ausdruck: {0}" => "Invalid regular expression: {0}",
        "Ungültiger Betrag „{0}“" => "Invalid amount “{0}”",
        "Unbekanntes Feld „{0}“" => "Unknown field “{0}”",
        "Nach „{0}:“ fehlt ein Suchbegriff." => "A search term is missing after “{0}:”.",
        "Der Ausdruck endet nach „{0}“." => "The expression ends after “{0}”.",
        "„AND“ steht ohne Begriff davor." => "“AND” has no term before it.",
        "„OR“ steht ohne Begriff davor." => "“OR” has no term before it.",
        "Eigene FinTS-Produktregistrierung" => "Own FinTS product registration",
        "Nur nötig, wenn Sie Ihre eigene Registrierung statt der von GiroCrab verwenden. Kostenlos bei der Deutschen Kreditwirtschaft zu beantragen." => {
            "Only needed if you use your own registration instead of GiroCrab's. Free to apply for at Die Deutsche Kreditwirtschaft."
        }
        "FinTS-Produktversion" => "FinTS product version",
        "Versionsangabe, die mit HKVVB gesendet wird." => "Version string sent with HKVVB.",
        "Server Volksbank Kassel Göttingen (BLZ 52090000)" => {
            "Server Volksbank Kassel Göttingen (bank code 52090000)"
        }
        "FinTS-PIN/TAN-Adresse laut öffentlicher DK-Institutsliste." => {
            "FinTS PIN/TAN address from the public DK institute list."
        }
        "Server 1822direkt (BLZ 50050201)" => "Server 1822direkt (bank code 50050201)",
        // ------------------------------------------------------------ SEPA Instant
        "Demo: Wenn Sie die Überweisung trotzdem freigeben, kann das Geld auf einem Konto landen, das nicht dem gewünschten Empfänger gehört." => {
            "Demo: If you approve the transfer anyway, the money may end up in an account that does not belong to the intended recipient."
        }
        "Die Empfängerbank hat kein Ergebnis geliefert." => {
            "The recipient's bank did not return a result."
        }
        "Demo: Die Empfängerbank ist für Echtzeitüberweisungen gerade nicht erreichbar." => {
            "Demo: The recipient's bank is currently not reachable for instant transfers."
        }
        "Demo: 9800 Dialog abgebrochen." => "Demo: 9800 dialog aborted.",
        "Demo: Verbindung zur Bank unterbrochen." => "Demo: Connection to the bank lost.",
        "Die Bank bietet per FinTS keine Echtzeitüberweisung (HKIPZ) an." => {
            "The bank does not offer instant transfers (HKIPZ) via FinTS."
        }
        "Für dieses Konto ist die Echtzeitüberweisung per FinTS nicht freigeschaltet." => {
            "Instant transfers via FinTS are not enabled for this account."
        }
        "Die Bank erwartet für Echtzeitüberweisungen ein Datenformat, das GiroCrab nicht unterstützt." => {
            "The bank expects a data format for instant transfers that GiroCrab does not support."
        }
        "comdirect Client-ID" => "comdirect client ID",
        "Aus dem comdirect-Entwicklerportal (Persönlicher Bereich › Verwaltung › Entwicklerzugang)." => {
            "From the comdirect developer portal (Persönlicher Bereich › Verwaltung › Entwicklerzugang)."
        }
        "Kontist Client-ID" => "Kontist client ID",
        "Auf kontist.dev unter Client Management einen Client anlegen (Redirect-URI z. B. https://localhost/girocrab/callback, Scopes Offline, Accounts, Transactions, Users) und dessen Client-ID hier eintragen." => {
            "Create a client on kontist.dev under Client Management (redirect URI e.g. https://localhost/girocrab/callback, scopes Offline, Accounts, Transactions, Users) and enter its client ID here."
        }
        "Kontist Client-Secret" => "Kontist client secret",
        "Nur nötig, wenn kontist.dev zum Client ein Secret anzeigt; sonst leer lassen." => {
            "Only needed if kontist.dev shows a secret for the client; otherwise leave empty."
        }
        "Kontist" => "Kontist",
        "Bitcoin" => "Bitcoin",
        "Eigener Bitcoin-Server (Esplora)" => "Own Bitcoin server (Esplora)",
        "Optional: Adresse eines eigenen Esplora- oder mempool-Servers (z. B. https://node.local/api) für alle Bitcoin-Wallets. Leer = mempool.space. http ist nur im eigenen Netz erlaubt." => {
            "Optional: address of your own Esplora or mempool server (e.g. https://node.local/api) for all Bitcoin wallets. Empty = mempool.space. http is only allowed on your own network."
        }
        "Bitte mindestens eine Ethereum-Adresse (0x…) eintragen." => {
            "Please enter at least one Ethereum address (0x…)."
        }
        "Das ist ein privater Schlüssel. Bitte nur öffentliche Ethereum-Adressen (0x gefolgt von 40 Zeichen) eintragen." => {
            "This is a private key. Please enter only public Ethereum addresses (0x followed by 40 characters)."
        }
        "Das sind Wiederherstellungswörter. Bitte niemals eingeben, sondern nur öffentliche Ethereum-Adressen (0x…)." => {
            "These are recovery words. Never enter them; enter only public Ethereum addresses (0x…)."
        }
        "Eine Ethereum-Adresse ist ungültig. Erwartet wird 0x gefolgt von 40 Zeichen (0–9, a–f), mehrere getrennt durch Komma oder Zeilenumbruch." => {
            "An Ethereum address is invalid. Expected is 0x followed by 40 characters (0–9, a–f), several separated by comma or line break."
        }
        "Es sind höchstens 50 Ethereum-Adressen je Zugang möglich." => {
            "At most 50 Ethereum addresses are possible per login."
        }
        "Die Adresse des Ethereum-Servers ist ungültig. Erwartet wird z. B. https://node.local:8545." => {
            "The Ethereum server address is invalid. Expected is e.g. https://node.local:8545."
        }
        "Der Ethereum-Server hat unerwartet geantwortet." => {
            "The Ethereum server sent an unexpected answer."
        }
        "Der Ethereum-Server hat die Anfrage abgelehnt" => {
            "The Ethereum server refused the request"
        }
        "Der Ethereum-Server gehört nicht zum Ethereum-Mainnet. Bitte die Adresse des Servers prüfen." => {
            "The Ethereum server is not on the Ethereum mainnet. Please check the server address."
        }
        "Der aktuelle Ethereum-Kurs ist nicht verfügbar." => {
            "The current Ethereum price is not available."
        }
        "Ethereum-Adressen (nur lesen, Guthaben in ETH)" => {
            "Ethereum addresses (read-only, balance in ETH)"
        }
        "Öffentliche Ethereum-Adressen (0x…, mehrere durch Komma getrennt)" => {
            "Public Ethereum addresses (0x…, several separated by commas)"
        }
        "Nur lesen: Für jede öffentliche Adresse entsteht ein Depot mit dem ETH-Guthaben; damit lässt sich nichts ausgeben. Das Guthaben kommt von PublicNode oder einem eigenen Ethereum-Knoten (Einstellungen der Verbindung); dieser Server sieht die Adressen. Der Euro-Kurs kommt von der Kursquelle für Krypto-Bestände. Umsätze und Token (ERC-20) werden nicht abgerufen. Niemals den privaten Schlüssel oder die Wiederherstellungswörter eingeben." => {
            "Read-only: each public address becomes a depot with its ETH balance; nothing can be spent with it. The balance comes from PublicNode or your own Ethereum node (connection settings); this server sees the addresses. The euro price comes from the price source for crypto holdings. Transactions and tokens (ERC-20) are not fetched. Never enter the private key or the recovery words."
        }
        "Ethereum" => "Ethereum",
        "Eigener Ethereum-Server (JSON-RPC)" => "Own Ethereum server (JSON-RPC)",
        "Optional: Adresse eines eigenen Ethereum-Knotens (z. B. http://node.local:8545) für alle Ethereum-Adressen. Leer = PublicNode. http ist nur im eigenen Netz erlaubt." => {
            "Optional: address of your own Ethereum node (e.g. http://node.local:8545) for all Ethereum addresses. Empty = PublicNode. http is only allowed on your own network."
        }
        "Bitcoin Core" => "Bitcoin Core",
        "comdirect Client-Secret" => "comdirect client secret",
        "Wird beim Freischalten des API-Zugangs einmalig angezeigt." => {
            "Shown once when API access is activated."
        }
        "comdirect REST-API" => "comdirect REST API",
        "PayPal Client-ID" => "PayPal client ID",
        "REST-App auf developer.paypal.com mit aktivierter „Transaction Search“ anlegen." => {
            "Create a REST app on developer.paypal.com with “Transaction Search” enabled."
        }
        "Secret derselben REST-App." => "Secret of the same REST app.",
        "PayPal API-Benutzername" => "PayPal API username",
        "Nur für den Abruf per API-Signatur (klassische NVP-API): PayPal › Kontoeinstellungen › API-Zugriff." => {
            "Only for fetching via API signature (classic NVP API): PayPal › Account settings › API access."
        }
        "PayPal API-Passwort" => "PayPal API password",
        "Passwort derselben API-Zugangsdaten (nicht das Login-Passwort)." => {
            "Password of the same API credentials (not the login password)."
        }
        "PayPal API-Signatur" => "PayPal API signature",
        "Ist sie gesetzt, ruft GiroCrab per API-Signatur statt per REST-App ab." => {
            "When set, GiroCrab fetches via API signature instead of the REST app."
        }
        "PayPal-Umgebung" => "PayPal environment",
        "live (echte Daten) oder sandbox (nur Testdaten, z. B. „Initial Balance“)" => {
            "live (real data) or sandbox (test data only, e.g. “Initial Balance”)"
        }
        "Enable Banking Application-ID" => "Enable Banking application ID",
        "Bank oder Ländercode ungültig." => "Invalid bank or country code.",
        "Diese Bezeichnung wird für diese Bank bereits verwendet. Bitte eine andere Bezeichnung eingeben." => {
            "This label is already used for this bank. Please enter a different label."
        }
        "Bank per PSD2 (Enable Banking)" => "Bank via PSD2 (Enable Banking)",
        "PSD2 über Enable Banking (eigene Anwendung)" => {
            "PSD2 via Enable Banking (your own application)"
        }
        "Bezeichnung (z. B. Kontoname)" => "Label (e.g. account name)",
        "(Zustimmung im Browser)" => "(consent in the browser)",
        "Banken wie N26, Revolut oder C24 per PSD2. Benötigt eine kostenlose eigene Anwendung auf enablebanking.com (Application-ID, privater Schlüssel, Redirect-URL). Die Zustimmung erteilen Sie im Browser Ihrer Bank." => {
            "Banks such as N26, Revolut or C24 via PSD2. Needs a free application of your own on enablebanking.com (application ID, private key, redirect URL). You give consent in your bank's browser page."
        }
        "Anwendung auf enablebanking.com registrieren (wird als JWT-„kid“ verwendet)." => {
            "Register an application on enablebanking.com (used as the JWT “kid”)."
        }
        "RSA-Schlüssel der Anwendung; signiert das RS256-JWT." => {
            "The application’s RSA key; signs the RS256 JWT."
        }
        "Redirect-URL" => "Redirect URL",
        "Muss in Ihrer Enable-Banking-Anwendung freigegeben sein." => {
            "Must be allowed in your Enable Banking application."
        }
        "ASPSP-Name American Express" => "ASPSP name American Express",
        "Exakter Name aus GET /aspsps." => "Exact name from GET /aspsps.",
        "Die Freigabe wurde bei der Bank abgelehnt ({0})." => {
            "The consent was declined at the bank ({0})."
        }
        "Die Bank hat die Freigabe mit einem Fehler auf ihrer Seite beendet ({0}). Das liegt nicht an Ihren Angaben – bitte später erneut versuchen, gegebenenfalls mit weniger ausgewählten Konten." => {
            "The bank ended the consent with an error on its side ({0}). It isn't caused by your input – please try again later, if needed with fewer accounts selected."
        }
        "Die Freigabe ist fehlgeschlagen ({0})." => "The consent failed ({0}).",
        "„{0}“ ist über Enable Banking ({1}) nicht verfügbar. Für diese Bank gibt es in GiroCrab derzeit keinen Abruf." => {
            "“{0}” isn't available through Enable Banking ({1}). GiroCrab can't fetch this bank at the moment."
        }
        "Die Bank hat die Freigabe erteilt, Enable Banking liefert aber keine Konten. Bei einer Anwendung im eingeschränkten Modus müssen die Konten zuerst auf enablebanking.com mit der Anwendung verknüpft werden („Linked accounts“). Danach die Freigabe erneut starten." => {
            "The bank granted access, but Enable Banking returns no accounts. With an application in restricted mode, the accounts must first be linked to the application on enablebanking.com (“Linked accounts”). Then start the consent again."
        }
        "Land American Express" => "Country American Express",
        "American Express per Enable Banking abrufen" => "Sync American Express via Enable Banking",
        "Amazon Visa per Enable Banking abrufen" => "Sync Amazon Visa via Enable Banking",
        "1 = PSD2-API statt Web-Login (eigene Enable-Banking-Anwendung nötig). Leer oder 0 = Web-Login." => {
            "1 = PSD2 API instead of the web login (needs your own Enable Banking application). Empty or 0 = web login."
        }
        "Zweistelliger Ländercode." => "Two-letter country code.",
        "ASPSP-Name Amazon Visa" => "ASPSP name Amazon Visa",
        "Herausgeber in Deutschland: Open Bank S.A. (Marke Zinia). Je nach Listung „Open Bank“ oder „Zinia“ eintragen." => {
            "Issuer in Germany: Open Bank S.A. (brand Zinia). Enter “Open Bank” or “Zinia”, depending on the listing."
        }
        "Land Amazon Visa" => "Country Amazon Visa",
        "Händler-Logos online laden" => "Load merchant logos online",
        "Händler-Logos laden" => "Load merchant logos",
        "Aus" => "Off",
        "Anbieter für Händler-Logos: off, duckduckgo oder google. Logos werden verschlüsselt zwischengespeichert; übertragen wird nur die Händler-Domain (z. B. lidl.de). Standard: off." => {
            "Merchant logo provider: off, duckduckgo or google. Logos are cached encrypted; only the merchant domain (e.g. lidl.de) is sent. Default: off."
        }
        "Händler-Logos" => "Merchant logos",
        "Logos in der Depotansicht" => "Logos in the portfolio view",
        "1 = Wertpapierpositionen zeigen ihr Logo, sofern ein Logo-Anbieter eingestellt ist. 0 = nur das Symbol der Anlageklasse. Standard: 1." => {
            "1 = securities positions show their logo if a logo provider is set. 0 = only the asset class symbol. Default: 1."
        }
        "Bank-Logos in der Seitenleiste" => "Bank logos in the sidebar",
        "1 = Konten zeigen in der Seitenleiste das Logo ihrer Bank statt des Symbols, sofern ein Logo-Anbieter eingestellt ist und die Bank bekannt ist; nicht in der Ansicht „Nach Bank“, dort trägt der Kopf das Logo. 0 = das Symbol des Kontos. Standard: 1." => {
            "1 = accounts show the logo of their bank instead of their symbol in the sidebar if a logo provider is set and the bank is known; not when grouped by bank, where the group header carries the logo. 0 = the account's symbol. Default: 1."
        }
        "Zeitraum beim ersten Abruf" => "Period of the first fetch",
        "max = so weit Bank und Anbindung es zulassen, sonst Anzahl Tage. Gilt für neue Zugänge und Konten ohne Umsätze." => {
            "max = as far back as the bank and the connection allow, otherwise a number of days. Applies to new logins and to accounts without transactions."
        }
        "Allgemein" => "General",
        // ------------------------------------------------------------ vault.rs settings (same in both languages)
        "PayPal Secret" => "PayPal secret",
        "Enable Banking Private Key (PEM)" => "Enable Banking private key (PEM)",
        "FinTS 3.0" => "FinTS 3.0",
        "PayPal" => "PayPal",
        "Enable Banking (PSD2)" => "Enable Banking (PSD2)",
        // ------------------------------------------------------------ merchants.rs (payment method labels, asset classes)
        "Saveback" => "Saveback",
        "Round up" => "Round up",
        "Sparplan" => "Savings plan",
        "Zinsen" => "Interest",
        "Dauerauftrag" => "Standing order",
        "Lastschrift" => "Direct debit",
        "Kartenzahlung" => "Card payment",
        "Entgelt" => "Fee",
        "Kreditkarte" => "Credit card",
        "Gutschrift" => "Credit",
        "Bestellung" => "Order",
        "Erstattung" => "Refund",
        "Zahlung" => "Payment",
        "Überweisung" => "Transfer",
        "Buchung" => "Transaction",
        "Ordner nicht gefunden: {0}" => "Folder not found: {0}",
        "Nicht alle Dokumente konnten in den Ordner gesichert werden ({0} von {1}): {2}" => {
            "Not all documents could be copied to the folder ({0} of {1}): {2}"
        }
        "Ohne Konto" => "No account",
        "Bitte mindestens ein Datum angeben (z. B. 15.03.)." => {
            "Please enter at least one date (e.g. 15.03.)."
        }
        "Buchung ohne Gegenpartei kann nicht als wiederkehrend markiert werden." => {
            "A transaction without a counterparty can't be marked as recurring."
        }
        "ETF" => "ETF",
        "Aktie" => "Stock",
        "Gehalt" => "Salary",
        "Bargeld" => "Cash",
        "Krypto" => "Crypto",
        // ------------------------------------------------------------ bunq
        "bunq Public API (eigener API-Schlüssel)" => "bunq public API (your own API key)",
        "API-Schlüssel" => "API key",
        "API-Secret" => "API secret",
        "REST-API (API-Schlüssel und Secret)" => "REST API (API key and secret)",
        "In der Trading 212 App unter Einstellungen → API einen API-Schlüssel samt Secret erzeugen und hier eintragen. GiroCrab liest Verrechnungskonto, Depot, Trades, Dividenden sowie Ein- und Auszahlungen. Unterstützt werden Live-Konten (Invest und Stocks ISA), keine CFDs. Nur Lesezugriff." => {
            "Create an API key and secret in the Trading 212 app under Settings → API and enter them here. GiroCrab reads the cash account, portfolio, trades, dividends and deposits/withdrawals. Live accounts (Invest and Stocks ISA) are supported, not CFDs. Read-only."
        }
        "Bitte API-Schlüssel und API-Secret eingeben." => {
            "Please enter the API key and API secret."
        }
        "Trading 212: API-Schlüssel oder Secret ist ungültig." => {
            "Trading 212: the API key or secret is invalid."
        }
        "Trading 212: Abruflimit erreicht. Bitte in einer Minute erneut synchronisieren." => {
            "Trading 212: rate limit reached. Please sync again in a minute."
        }
        "Trading 212: Antwort ohne Kontonummer." => {
            "Trading 212: response without an account number."
        }
        "Trading 212: unerwartete Seitenadresse." => "Trading 212: unexpected page address.",
        "Trading 212: Positionenantwort ist keine Liste." => {
            "Trading 212: the positions response is not a list."
        }
        "Trading 212: Die Bestellungen konnten nicht vollständig geladen werden ({0})." => {
            "Trading 212: the orders could not be loaded completely ({0})."
        }
        "Trading 212: Die Dividenden konnten nicht vollständig geladen werden ({0})." => {
            "Trading 212: the dividends could not be loaded completely ({0})."
        }
        "Trading 212: Die Transaktionen konnten nicht vollständig geladen werden ({0})." => {
            "Trading 212: the transactions could not be loaded completely ({0})."
        }
        "Wertpapierkauf" => "Buy",
        "Wertpapierverkauf" => "Sell",
        "Dividende" => "Dividend",
        "Übertrag" => "Transfer",
        "Zinsen auf freies Guthaben" => "Interest on free cash",
        "Zinsen aus Wertpapierleihe" => "Securities lending interest",
        "Umbuchung" => "Transfer",
        "API-Schlüssel in der bunq-App unter Profil → Einstellungen → Entwickler → API-Schlüssel erstellen und „Alle IP-Adressen erlauben“ aktivieren. Keine PSD2-Registrierung nötig." => {
            "Create an API key in the bunq app under Profile → Settings → Developers → API keys and enable “Allow all IP addresses”. No PSD2 registration needed."
        }
        "bunq hat den API-Schlüssel oder diese IP-Adresse abgelehnt. Erstellen Sie in der bunq-App einen API-Schlüssel mit „Alle IP-Adressen erlauben“ und tragen Sie ihn neu ein." => {
            "bunq rejected the API key or this IP address. Create an API key with “Allow all IP addresses” in the bunq app and enter it again."
        }
        "Die Antwort von bunq ist nicht korrekt signiert." => {
            "The response from bunq is not correctly signed."
        }
        "Bitte den bunq-API-Schlüssel eingeben." => "Please enter your bunq API key.",
        // ------------------------------------------------------------ fin4u
        "fin4u-Kundenportal (app.fin4u.de)" => "fin4u customer portal (app.fin4u.de)",
        "fin4u-Benutzername (E-Mail)" => "fin4u username (e-mail)",
        "fin4u-Passwort" => "fin4u password",
        "Bausparverträge und Darlehen der Alte Leipziger über die Schnittstelle des fin4u-Portals. Inoffizielle Nutzung – kann sich ändern." => {
            "Alte Leipziger building savings contracts and loans via the fin4u portal API. Unofficial use – may change."
        }
        "fin4u-Sitzung abgelaufen. Bitte erneut abrufen." => {
            "fin4u session expired. Please sync again."
        }
        "Benutzername (E-Mail) und Passwort für fin4u erforderlich" => {
            "fin4u username (e-mail) and password required"
        }
        "Anmeldung bei fin4u fehlgeschlagen. Bitte Zugangsdaten prüfen." => {
            "fin4u login failed. Please check your credentials."
        }
        "fin4u hat kein Zugriffstoken geliefert" => "fin4u returned no access token",
        "fin4u hat unerwartet geantwortet ({0}). Wahrscheinlich wurde die Portal-Schnittstelle geändert; bitte GiroCrab aktualisieren." => {
            "fin4u answered unexpectedly ({0}). The portal interface has probably changed; please update GiroCrab."
        }
        "Sparen" => "Savings",
        "Rückbuchung" => "Reversal",
        "Abhebung" => "Withdrawal",
        "Kontoauszug {0} – {1}" => "Statement {0} – {1}",
        "vorgemerkt" => "pending",
        "Originalbetrag {0}" => "Original amount {0}",
        "Überweisung in der bunq-App freigeben" => "Approve the transfer in the bunq app",
        "Freigabe in der bunq-App" => "Approval in the bunq app",
        "bunq hat die Überweisung abgelehnt oder sie wurde abgebrochen." => {
            "bunq rejected the transfer or it was cancelled."
        }
        "Die Überweisung wurde in der bunq-App bereits freigegeben." => {
            "The transfer was already approved in the bunq app."
        }
        "bunq zeigt die Überweisung noch als offen." => "bunq still shows the transfer as open.",
        "bunq hat die Stornierung angenommen, der Status ist noch nicht bestätigt." => {
            "bunq accepted the cancellation, but the status is not confirmed yet."
        }
        "Die Überweisung wurde bereits ausgeführt." => "The transfer has already been executed.",
        "Ob die Überweisung ausgeführt wurde, ist unklar." => {
            "It is unclear whether the transfer was executed."
        }
        "bunq meldet den Status „{0}“." => "bunq reports the status \"{0}\".",
        "Das Quellkonto wurde bei bunq nicht gefunden." => {
            "The source account was not found at bunq."
        }
        "{0} an {1}: Bitte öffnen Sie die bunq-App und bestätigen Sie die Zahlung." => {
            "{0} to {1}: please open the bunq app and confirm the payment."
        }
        "Flex-Token" => "Flex token",
        "Flex-Query-ID" => "Flex query ID",
        "Flex Web Service (Token + Flex Query)" => "Flex Web Service (token + Flex Query)",
        "Im IBKR Client Portal unter Performance & Reports → Flex Queries eine Activity Flex Query (XML) mit Kontoinformationen, Offenen Positionen, Cash-Transaktionen und Trades anlegen und unter Flex Web Service Configuration ein Token erzeugen. Nur Lesezugriff." => {
            "In the IBKR Client Portal under Performance & Reports → Flex Queries, create an Activity Flex Query (XML) with account information, open positions, cash transactions and trades, and create a token under Flex Web Service Configuration. Read-only."
        }
        "Bitte Flex-Token und Flex-Query-ID eingeben." => {
            "Please enter the Flex token and Flex query ID."
        }
        "Interactive Brokers: unerwartete Antwort (HTTP {0})." => {
            "Interactive Brokers: unexpected response (HTTP {0})."
        }
        "Interactive Brokers: Antwort ohne Referenzcode." => {
            "Interactive Brokers: response without reference code."
        }
        "Interactive Brokers: unerwartete Abruf-Adresse." => {
            "Interactive Brokers: unexpected download address."
        }
        "Interactive Brokers erstellt den Bericht noch. Bitte in einer Minute erneut synchronisieren." => {
            "Interactive Brokers is still generating the report. Please sync again in a minute."
        }
        "Interactive Brokers: kein Bericht erhalten." => "Interactive Brokers: no report received.",
        "Interactive Brokers lehnt das Flex-Token ab ({0}): {1}" => {
            "Interactive Brokers rejects the Flex token ({0}): {1}"
        }
        "Interactive Brokers: Flex-Query-ID ungültig ({0}): {1}" => {
            "Interactive Brokers: invalid Flex query ID ({0}): {1}"
        }
        "Interactive Brokers meldet {0}: {1}" => "Interactive Brokers reports {0}: {1}",
        "Interactive Brokers: Bericht ist keine Flex-Query-Antwort." => {
            "Interactive Brokers: report is not a Flex Query response."
        }
        "Interactive Brokers: Der Bericht enthält kein FlexStatement. Bitte in der Flex Query Konten, Offene Positionen und Cash-Transaktionen aktivieren." => {
            "Interactive Brokers: the report contains no FlexStatement. Please enable accounts, open positions and cash transactions in the Flex Query."
        }
        "bunq" => "bunq",
        "bunq-Umgebung" => "bunq environment",
        "production oder sandbox (Test-API von bunq)." => {
            "production or sandbox (bunq's test API)."
        }
        "Lokaler Socket: {0}" => "Local socket: {0}",
        "Der Socket-Pfad braucht einen Ordner." => "The socket path needs a folder.",
        "Der Socket-Ordner gehört nicht diesem Benutzer." => {
            "The socket folder does not belong to this user."
        }
        "Andere Benutzer können den Socket-Ordner öffnen: {0}" => {
            "Other users can open the socket folder: {0}"
        }
        "Eine andere GiroCrab-Instanz verwendet diesen Socket bereits." => {
            "Another GiroCrab instance already uses this socket."
        }
        "Dieser Tresor ist bereits in einer anderen GiroCrab-Instanz geöffnet." => {
            "This vault is already open in another GiroCrab instance."
        }
        "Der Tresor wird gerade noch von einem laufenden Hintergrundvorgang verwendet. Bitte kurz warten und erneut versuchen." => {
            "The vault is still in use by a running background task. Please wait a moment and try again."
        }
        "Am Socket-Pfad liegt bereits eine andere Datei." => {
            "Another file already exists at the socket path."
        }
        "Konsum" => "Spending",
        "Einkommen" => "Income",
        "Investment" => "Investment",
        "Darlehen" => "Loan",
        "Neutral" => "Neutral",
        "Wie übergeordnete Kategorie (aktuell: {0})" => "Same as parent category (currently: {0})",
        "Standard ({0})" => "Default ({0})",
        // Print and PDF report (#3066), as in Localizable.xcstrings.
        "Einnahmen und Ausgaben" => "Income and Expenses",
        "Nur Einnahmen" => "Income Only",
        "Nur Ausgaben" => "Expenses Only",
        "{0} Buchung" => "{0} transaction",
        "{0} Buchungen" => "{0} transactions",
        "{0} Umsätze" => "{0} transactions",
        "Erstellt am {0}" => "Created on {0}",
        "Erstellt am {0} um {1} Uhr" => "Created on {0} at {1}",
        "Anfangssaldo" => "Opening balance",
        "Endsaldo" => "Closing balance",
        "Seite {0} von {1}" => "Page {0} of {1}",
        "Keine Buchungen ausgewählt." => "No bookings selected.",
        "Summe Konto" => "Account Total",
        "Summe" => "Total",
        "Kontostand am {0}" => "Balance on {0}",
        "Datum" => "Date",
        "Konto" => "Account",
        "Empfänger / Verwendungszweck" => "Payee / Reference",
        "Kategorie" => "Category",
        "Betrag" => "Amount",
        "Tagessaldo (alle Konten)" => "Daily Balance (All Accounts)",
        "Tagessaldo" => "Daily Balance",
        "von {0}" => "of {0}",
        "Ohne Kategorie" => "Uncategorised",
        "Zusätzlich: {0}" => "Also: {0}",
        "Einnahmen" => "Income",
        "Ausgaben" => "Expenses",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_german() {
        // The process-wide default is German; tests never change it.
        assert_eq!(Lang::from_u8(LANGUAGE.load(Ordering::Relaxed)), Lang::De);
        assert_eq!(
            tr("Dieser Abruf ist nicht mehr aktiv"),
            "Dieser Abruf ist nicht mehr aktiv"
        );
    }

    #[test]
    fn parses_language_tags() {
        assert_eq!(parse_language("en-US"), Lang::En);
        assert_eq!(parse_language("en"), Lang::En);
        assert_eq!(parse_language("EN_gb"), Lang::En);
        assert_eq!(parse_language("de-DE"), Lang::De);
        assert_eq!(parse_language("fr-FR"), Lang::De);
        assert_eq!(parse_language(""), Lang::De);
        assert_eq!(parse_language("eng"), Lang::De);
    }

    #[test]
    fn thread_override_is_scoped() {
        with_language(Lang::En, || {
            assert_eq!(current(), Lang::En);
            assert_eq!(
                tr("Dieser Abruf ist nicht mehr aktiv"),
                "This sync is no longer active"
            );
        });
        assert_eq!(current(), Lang::De);
    }

    #[test]
    fn templates_fill_placeholders() {
        assert_eq!(
            trf_in(
                Lang::En,
                "Die Bank hat die Anfrage abgelehnt: {0} {1}",
                &[&"9050", &"x"]
            ),
            "The bank rejected the request: 9050 x"
        );
        assert_eq!(
            trf_in(Lang::De, "Netzwerkfehler: {0}", &[&"timeout"]),
            "Netzwerkfehler: timeout"
        );
        // Unknown or out-of-range placeholders and stray braces are kept.
        assert_eq!(fill("a {1} {x} {", &[&1]), "a {1} {x} {");
    }

    #[test]
    fn plurals_pick_one_or_other() {
        let n = |lang, n| with_language(lang, || trn(n, "{0} Buchung", "{0} Buchungen"));
        assert_eq!(n(Lang::De, 1), "1 Buchung");
        assert_eq!(n(Lang::De, 0), "0 Buchungen");
        assert_eq!(n(Lang::De, 2), "2 Buchungen");
        assert_eq!(n(Lang::En, 1), "1 transaction");
        assert_eq!(n(Lang::En, 25), "25 transactions");
    }

    #[test]
    fn unknown_text_falls_back_to_german() {
        assert_eq!(tr_in(Lang::En, "Gibt es nicht"), "Gibt es nicht");
    }

    /// Every kind's sidebar section (#1003) has an English name and a place of its own, in the
    /// order the "Kontoart" view lists them; other views take both from here (#1631).
    #[test]
    fn every_account_kind_section_has_an_english_name_and_its_own_place() {
        use crate::connectors::account_kind_section_in as section;
        use crate::models::AccountKind::*;
        let kinds = [
            Checking,
            Savings,
            TimeDeposit,
            Cash,
            PaymentService,
            CreditCard,
            Brokerage,
            Loan,
            BuildingSavings,
        ];
        let orders: Vec<i32> = kinds
            .iter()
            .map(|&k| section(Lang::En, k).sort_order)
            .collect();
        assert!(orders.windows(2).all(|w| w[0] < w[1]), "{orders:?}");
        for kind in kinds {
            let (de, en) = (section(Lang::De, kind).name, section(Lang::En, kind).name);
            assert_ne!(de, en, "{kind:?} has no English section name");
        }
        assert_eq!(section(Lang::De, Checking).name, "Girokonten");
        assert_eq!(section(Lang::En, PaymentService).name, "Payment services");
    }

    #[test]
    fn default_names_translate() {
        assert_eq!(display_name_in(Lang::En, "Girokonten"), "Checking accounts");
        assert_eq!(display_name_in(Lang::En, "Lebensmittel"), "Food");
        assert_eq!(
            display_name_in(Lang::En, "Meine Kategorie"),
            "Meine Kategorie"
        );
        assert_eq!(display_name_in(Lang::De, "Kreditkarten"), "Kreditkarten");
        assert_eq!(
            display_path_in(Lang::En, "Lebensmittel › Supermarkt"),
            "Food › Supermarket"
        );
        assert_eq!(
            display_path_in(Lang::En, "Lebensmittel › Wochenmarkt"),
            "Food › Wochenmarkt"
        );
    }

    #[test]
    fn sample_messages_in_english() {
        assert_eq!(tr_in(Lang::En, "TAN eingeben"), "Enter TAN");
        assert_eq!(
            tr_in(Lang::En, "Der Betrag muss größer als 0 sein."),
            "The amount must be greater than 0."
        );
        assert_eq!(
            trf_in(Lang::En, "Eine TAN wurde an {0} gesendet.", &[&"+49 151 …"]),
            "A TAN was sent to +49 151 …."
        );
        assert_eq!(
            trf_in(Lang::De, "Eine TAN wurde an {0} gesendet.", &[&"+49 151 …"]),
            "Eine TAN wurde an +49 151 … gesendet."
        );
        let e = crate::error::CoreError::Bank {
            code: "9050".into(),
            message: "x".into(),
        };
        assert_eq!(
            with_language(Lang::En, || e.to_string()),
            "The bank rejected the request: 9050 x"
        );
        assert_eq!(e.to_string(), "Die Bank hat die Anfrage abgelehnt: 9050 x");
        assert_eq!(
            with_language(Lang::En, || crate::merchants::payment_method(
                "KARTENZAHLUNG",
                "",
                crate::models::AccountKind::Checking,
                -5_00,
                false
            )),
            "Card payment"
        );
    }

    #[test]
    fn settings_catalogue_is_translated() {
        for (key, label, help, group, ..) in crate::vault::KNOWN_SETTINGS {
            for de in [label, help, group] {
                assert!(english(de).is_some(), "{key}: no English for {de}");
            }
        }
    }

    /// Every `tr("…")` / `trf("…", …)` literal in the crate needs an English
    /// entry, otherwise English users would silently see German.
    #[test]
    fn every_source_string_has_an_english_translation() {
        let re = regex::Regex::new(r#"\btrf?\(\s*"((?:[^"\\]|\\.)*)""#).unwrap();
        // `trn(n, "one", "other")`: both forms.
        let plural =
            regex::Regex::new(r#"\btrn\([^,"]+,\s*"((?:[^"\\]|\\.)*)",\s*"((?:[^"\\]|\\.)*)""#)
                .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![root.clone()];
        let mut missing = Vec::new();
        let mut count = 0;
        while let Some(p) = files.pop() {
            if p.is_dir() {
                for e in std::fs::read_dir(&p).unwrap() {
                    files.push(e.unwrap().path());
                }
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("rs") || p.ends_with("i18n.rs") {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            let literals = re.captures_iter(&src).map(|c| c[1].to_string()).chain(
                plural
                    .captures_iter(&src)
                    .flat_map(|c| [c[1].to_string(), c[2].to_string()]),
            );
            for literal in literals {
                let de = literal
                    .replace("\\\"", "\"")
                    .replace("\\n", "\n")
                    .replace("\\\\", "\\");
                count += 1;
                if english(&de).is_none() {
                    missing.push(format!("{}: {de}", p.display()));
                }
            }
        }
        assert!(count > 10, "scanner found only {count} strings");
        assert!(
            missing.is_empty(),
            "missing English:\n{}",
            missing.join("\n")
        );
    }
}
