//! Bank and user parameter data (BPD/UPD): what the bank offers (segment
//! versions, TAN methods, order parameters) and which accounts the user has,
//! learned from the replies; picks the segment and pain.001 versions to send.

use std::collections::{HashMap, HashSet};

use super::syntax::Segment;
use super::{
    BankReply, FinTsConnector, FinTsState, UpdAccount, debit, sepa, standing_order, transfer,
};

/// Versions of each business transaction this client implements.
pub(crate) const IMPLEMENTED: &[(&str, &[u32])] = &[
    ("HKSAL", &[5, 6, 7, 8]),
    ("HKCAZ", &[1]),
    ("HKCCS", &[1]),
    // SEPA-Umbuchung between the login's own accounts (#1513)
    ("HKCUM", &[1]),
    ("HKIPZ", &[1]),
    ("HKCSE", &[1]),
    ("HKCSB", &[1]),
    ("HKCCM", &[1]),
    ("HKCDB", &[1, 2]),
    ("HKCDE", &[1]),
    ("HKCDN", &[1]),
    ("HKCDL", &[1, 2]),
    ("HKDSE", &[1]),
    ("HKDME", &[1]),
    ("HKDSC", &[1]),
    ("HKDMC", &[1]),
    ("HKBSE", &[1]),
    ("HKBME", &[1]),
    ("HKVPP", &[1]),
    ("HKKAZ", &[5, 6, 7]),
    ("HKTAN", &[6, 7]),
    ("HKSPA", &[1, 2, 3]),
    ("HKTAB", &[4, 5]),
    ("HKEKA", &[3, 4, 5]),
    ("HKEKP", &[1, 2]),
    ("HKQTG", &[1]),
    ("HKWPD", &[5, 6]),
    ("HKKKU", &[1]),
    // card bookings, predecessor of HKKKU (comdirect, #807)
    ("DKKKU", &[2]),
];

pub(super) fn is_segment_code(s: &str) -> bool {
    s.len() == 5
        && (s.starts_with("HK") || s.starts_with("DK"))
        && s[2..].chars().all(|c| c.is_ascii_uppercase())
}

/// Parses one HIUPD segment (v4–v6).
pub(super) fn parse_upd(upd: &Segment) -> UpdAccount {
    let mut a = UpdAccount {
        account_number: upd.get(1, 0).to_string(),
        sub_account: upd.get(1, 1).to_string(),
        blz: upd.get(1, 3).to_string(),
        iban: upd.get(2, 0).to_string(),
        kind_code: upd.get(4, 0).parse().unwrap_or(1),
        currency: upd.get(5, 0).to_string(),
        owner: format!("{} {}", upd.get(6, 0), upd.get(7, 0))
            .trim()
            .to_string(),
        product: upd.get(8, 0).to_string(),
        allowed: HashSet::new(),
    };
    // HIUPD v4/v5 have no IBAN element: shift if element 2 is the customer id
    if !a.iban.is_empty()
        && !(a.iban.len() >= 15 && a.iban.chars().take(2).all(|c| c.is_ascii_uppercase()))
    {
        a.iban.clear();
    }
    for el in upd.elements.iter().skip(9) {
        if let Some(first) = el.first()
            && is_segment_code(first.text())
        {
            a.allowed.insert(first.text().to_string());
        }
    }
    a
}

/// pain.001 descriptors from a BPD parameter segment (HICCSS / HIIPZS / HICSES).
pub(super) fn pain_formats(reply: &BankReply, seg_id: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for seg in reply.all(seg_id) {
        for el in &seg.elements {
            for v in el {
                let t = v.text();
                if t.starts_with("urn:iso:std:iso:20022:tech:xsd:pain.00")
                    && !t.ends_with(".xsd")
                    && !out.iter().any(|f| f == t)
                {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

/// Storage period (days) of a statement parameter segment (HIKAZS / HICAZS):
/// the first value of its parameters, from the segment of `version`. Another
/// version's segment only while nothing is `known` yet (0): it must not
/// replace what the version in use said. `None`: nothing to learn here.
pub(super) fn storage_days(
    reply: &BankReply,
    seg_id: &str,
    version: u32,
    known: i64,
) -> Option<i64> {
    let days = |s: &Segment| s.get(4, 0).parse().unwrap_or(0);
    match reply.all(seg_id).filter(|s| s.version() == version).last() {
        Some(seg) => Some(days(seg)),
        None if known == 0 => reply.all(seg_id).last().map(days),
        None => None,
    }
}

/// What HITANS says about a two-step function besides its name (#2188).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct TanMethod {
    /// DK TAN method ("Decoupled", "DecoupledPush", "HHD", …); empty when the bank leaves it out.
    dk_method: String,
    /// HITANS v7: most status queries of an app approval and the seconds before the first
    /// and each further one (0 = not given).
    max_polls: u32,
    first_wait: u32,
    next_wait: u32,
    /// Process variant 1: takes no HKTAN process 4 (login, orders), only a last resort (#1876).
    #[serde(default)]
    single_process: bool,
}

impl TanMethod {
    /// `Some(true)` for an app approval, `None` when the bank does not say.
    fn decoupled(&self) -> Option<bool> {
        (!self.dk_method.is_empty())
            .then(|| self.dk_method.to_ascii_lowercase().starts_with("decoupled"))
    }

    /// Takes what `other` states; empty fields keep what is known (v6 after v7 or the other way).
    fn merge(&mut self, other: TanMethod) {
        if !other.dk_method.is_empty() {
            self.dk_method = other.dk_method;
        }
        if other.max_polls > 0 {
            self.max_polls = other.max_polls;
            self.first_wait = other.first_wait;
            self.next_wait = other.next_wait;
        }
        // like `single_process_methods`: one HITANS entry with variant 1 is enough
        self.single_process |= other.single_process;
    }
}

/// Picks the TAN function from the codes allowed by 3920: app approvals first (DK method
/// "Decoupled" in HITANS; by name – SecureGo plus, pushTAN … – only where the bank leaves that
/// field empty, #2188), then a fixed preference list, never 999 (one-step).
fn choose_tan_function(
    allowed: &[String],
    names: &HashMap<String, String>,
    methods: &HashMap<String, TanMethod>,
) -> String {
    let decoupled = |a: &String| methods.get(a).and_then(TanMethod::decoupled);
    let by_name = |a: &&String| {
        let n = names.get(*a).map(|s| s.to_lowercase()).unwrap_or_default();
        decoupled(a).is_none()
            && [
                "decoupled",
                "securego",
                "pushtan",
                "push",
                "app",
                "banking-app",
            ]
            .iter()
            .any(|k| n.contains(k))
    };
    let pick = allowed
        .iter()
        .find(|a| decoupled(a) == Some(true))
        .or_else(|| allowed.iter().find(by_name));
    if let Some(a) = pick {
        return a.clone();
    }
    // chipTAN: QR (913) shows an image; manual (910) takes a typed code; optical (911) and
    // USB/Bluetooth (912) need the generator itself and cannot be answered here (#1641)
    for pref in [
        "946", "944", "942", "921", "962", "972", "982", "920", "923", "913", "910", "911", "912",
        "900",
    ] {
        if allowed.iter().any(|a| a == pref) {
            return pref.to_string();
        }
    }
    allowed.first().cloned().unwrap_or_else(|| "999".into())
}

/// chipTAN optical (flicker code) and USB/Bluetooth: GiroCrab cannot show their challenge
/// (#1641), so the user cannot choose them (#2047).
const UNSHOWABLE_TAN_FUNCTIONS: [&str; 2] = ["911", "912"];

/// The TAN methods a FinTS login's state lists for the user's choice (#2047): those the bank
/// allowed at the last sync (code, name), in the bank's order, without the ones GiroCrab cannot
/// show. A method HITANS gives no name is named by its code. Empty before the first sync.
pub(crate) fn offered_tan_functions(state: &crate::secret::SecretJson) -> Vec<(String, String)> {
    let Ok(st) = state.decode::<FinTsState>() else {
        return Vec::new();
    };
    st.tan_functions
        .into_iter()
        .filter(|(code, _)| !UNSHOWABLE_TAN_FUNCTIONS.contains(&code.as_str()))
        .map(|(code, name)| {
            let name = if name.trim().is_empty() {
                crate::i18n::trf("TAN-Verfahren {0}", &[&code])
            } else {
                name
            };
            (code, name)
        })
        .collect()
}

/// Structural trace of the TAN parameters (HITANS/HIPINS, TAN media classes) for the
/// `GIROCRAB_DEPOT_DEBUG=1` log. Bank-wide parameters and method names only; the TAN media
/// entries (card numbers, device names) are reduced to class and status.
/// GroupBanking: names of the TAN media in a HITAB answer, in the bank's order, without
/// duplicates. `active_only`: only media with status 1 (active).
pub(super) fn tan_media_names(reply: &BankReply, active_only: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(hitab) = reply.first("HITAB") else {
        return out;
    };
    for el in hitab.elements.iter().skip(2) {
        let texts: Vec<&str> = el.iter().map(|v| v.text()).collect();
        if active_only && texts.get(1) != Some(&"1") {
            continue;
        }
        // The name has a fixed place (v4: 12, v5: 13, after card data, account and validity).
        // Elsewhere stand IDs such as the card number ("ABC1234567-10" at apoBank), which the
        // bank does not take as the medium name.
        let at = if hitab.version() >= 5 { 13 } else { 12 };
        let name: Option<&str> = texts
            .get(at)
            .copied()
            .filter(|t| t.chars().any(|c| c.is_alphabetic()) && t.len() > 2)
            .or_else(|| {
                let found: Vec<&str> = texts
                    .iter()
                    .skip(2)
                    .copied()
                    .filter(|t| t.chars().any(|c| c.is_alphabetic()) && t.len() > 2)
                    .collect();
                // only what reads like a name (lower-case letters or a space): an ID such as a
                // card number or an IBAN is never offered as a medium name
                found
                    .iter()
                    .copied()
                    .find(|t| t.chars().any(|c| c.is_lowercase() || c == ' '))
            });
        if let Some(name) = name
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_string());
        }
    }
    out
}

/// GroupBanking: the login ends here so that the app can ask which TAN medium to use.
pub(super) fn tan_medium_choice(names: &[String]) -> crate::CoreError {
    crate::CoreError::Bank {
        code: "TANMEDIUM".into(),
        message: names.join("\n"),
    }
}

fn trace_tan_parameters(reply: &BankReply) {
    for id in ["HITANS", "HIPINS"] {
        for s in reply.all(id) {
            let params: Vec<String> = s
                .elements
                .iter()
                .skip(4)
                .map(|el| el.iter().map(|v| v.text()).collect::<Vec<_>>().join(":"))
                .collect();
            crate::depot_debug::log(&format!(
                "fints {id} v{}: {}",
                s.version(),
                params.join(" + ")
            ));
        }
    }
    if let Some(hitab) = reply.first("HITAB") {
        let media: Vec<String> = hitab
            .elements
            .iter()
            .skip(2)
            .map(|el| {
                let t = |i: usize| el.get(i).map(|v| v.text()).unwrap_or_default();
                format!("{}:{}", t(0), t(1))
            })
            .collect();
        crate::depot_debug::log(&format!("fints HITAB: {media:?}"));
    }
}

/// Versions of `tx` this client implements.
fn implemented(tx: &str) -> &'static [u32] {
    IMPLEMENTED
        .iter()
        .find(|(k, _)| *k == tx)
        .map(|(_, v)| *v)
        .unwrap_or(&[])
}

impl FinTsConnector {
    /// Highest version of `tx` that both the bank (BPD) and this client support.
    fn negotiated(&self, tx: &str) -> Option<u32> {
        let ours = implemented(tx);
        self.st
            .versions
            .get(tx)
            .and_then(|vs| vs.iter().copied().filter(|v| ours.contains(v)).max())
    }

    /// Like `negotiated`, but falls back to our highest version when the bank
    /// sent no parameters for it (e.g. before the first BPD).
    pub(super) fn version(&self, tx: &str) -> u32 {
        self.negotiated(tx).unwrap_or_else(|| {
            IMPLEMENTED
                .iter()
                .find(|(k, _)| *k == tx)
                .and_then(|(_, v)| v.iter().max().copied())
                .unwrap_or(1)
        })
    }

    /// Whether the transfer document should be `pain.001.001.09` (true) or `.03` (false).
    /// Instant payments (HKIPZ) are always `.09`. Otherwise the BPD descriptors decide:
    /// `.09` whenever advertised, else `.03`; nothing advertised (or only formats we
    /// cannot produce) falls back to `.03`.
    pub(super) fn pain_version(&self, code: &str) -> Option<sepa::PainVersion> {
        // reading scheduled transfers advertises no formats of its own: the ones of HKCSE
        let formats = self.st.pain_formats.get(code).or_else(|| {
            (code == "HKCSB")
                .then(|| self.st.pain_formats.get("HKCSE"))
                .flatten()
        });
        if code == "HKIPZ" {
            return sepa::PainVersion::pick(formats.map(Vec::as_slice).unwrap_or(&[]));
        }
        // .09 whenever offered: banks that still list .03 may refuse it
        // (comdirect: "Sepa-Format nicht mehr gültig").
        let has = |suffix: &str| formats.is_some_and(|l| l.iter().any(|f| f.ends_with(suffix)));
        // comdirect lists only the DK profile `.003.03` for HKCCS and rejects `.001.03`
        // as not valid any more (#1792): use what the bank lists.
        Some(if has(".001.09") {
            sepa::PainVersion::V09
        } else if !has(".001.03") && has(".003.03") {
            sepa::PainVersion::V03Dk
        } else {
            sepa::PainVersion::V03
        })
    }

    pub(super) fn bank_supports(&self, tx: &str) -> bool {
        self.negotiated(tx).is_some()
    }

    /// HKTAN version of the open dialog (fixed at its init, #2276); outside a dialog the
    /// learned one.
    pub(super) fn hktan_version(&self) -> u32 {
        self.dialog_hktan_version
            .unwrap_or_else(|| self.learned_hktan_version())
    }

    /// HKTAN version for the chosen two-step function: the HITANS version that describes it,
    /// else the highest both sides support (#1641).
    pub(super) fn learned_hktan_version(&self) -> u32 {
        self.st
            .tan_function_versions
            .get(&self.st.sec_func)
            .copied()
            .unwrap_or_else(|| self.version("HKTAN"))
    }

    /// Seconds before the first and each further status query of an app approval and how many
    /// queries: the bank's HITANS v7 values for the chosen function (waits 1–30 s, about 5 min
    /// in all at most), else 3 s and 60 queries (#2188).
    pub(super) fn decoupled_polling(&self) -> (u32, u32, u32) {
        match self.st.tan_methods.get(&self.st.sec_func) {
            Some(m) if m.max_polls > 0 => {
                let next = m.next_wait.clamp(1, 30);
                (m.first_wait.clamp(1, 30), next, m.max_polls.min(300 / next))
            }
            _ => (3, 3, 60),
        }
    }

    /// HKTAN versions both sides support other than the one in use, highest first.
    pub(super) fn other_hktan_versions(&self) -> Vec<u32> {
        let current = self.hktan_version();
        let ours = implemented("HKTAN");
        let mut out: Vec<u32> = self
            .st
            .versions
            .get("HKTAN")
            .map(|vs| {
                vs.iter()
                    .copied()
                    .filter(|v| *v != current && ours.contains(v))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_unstable_by(|a, b| b.cmp(a));
        out
    }

    /// The bank's two-step functions other than `refused` with their names, best first
    /// (the order `choose_tan_function` would pick them in).
    pub(super) fn tan_function_fallbacks(&self, refused: &str) -> Vec<(String, String)> {
        let names: HashMap<String, String> = self.st.tan_functions.iter().cloned().collect();
        let mut rest: Vec<String> = self
            .st
            .tan_functions
            .iter()
            .map(|(code, _)| code.clone())
            .filter(|code| code != refused)
            .collect();
        let mut ordered = Vec::new();
        while !rest.is_empty() {
            let pick = choose_tan_function(&rest, &names, &self.st.tan_methods);
            rest.retain(|code| *code != pick);
            let name = names.get(&pick).cloned().unwrap_or_default();
            ordered.push((pick, name));
        }
        ordered
    }

    /// The TAN method the user chose for this login (#2047) goes first while the bank allows it;
    /// a 9110 retry starts from it. Without a choice, or once the bank no longer offers it, a
    /// method the choice had set gives way to the automatic pick.
    pub(super) fn apply_tan_function_choice(&mut self) {
        let names: HashMap<String, String> = self.st.tan_functions.iter().cloned().collect();
        let pick = if names.contains_key(&self.tan_function_override) {
            self.tan_function_override.clone()
        } else if self.st.tan_function_chosen && !names.is_empty() {
            // the automatic pick of `learn_bpd`: process variant 1 only as a last resort
            let codes: Vec<String> = self
                .st
                .tan_functions
                .iter()
                .map(|(c, _)| c.clone())
                .collect();
            let usable: Vec<String> = codes
                .iter()
                .filter(|c| {
                    !self
                        .st
                        .tan_methods
                        .get(*c)
                        .is_some_and(|m| m.single_process)
                })
                .cloned()
                .collect();
            let pool = if usable.is_empty() { &codes } else { &usable };
            choose_tan_function(pool, &names, &self.st.tan_methods)
        } else {
            return;
        };
        self.st.tan_function_chosen = pick == self.tan_function_override;
        if pick != self.st.sec_func {
            self.st.tan_method_name = names.get(&pick).cloned().unwrap_or_default();
            self.st.sec_func = pick;
            // a new function: the bank may take HKTAN in the init again (#1641), or two steps at
            // all; a 9010 refusal falls back to one step again
            self.st.init_without_hktan = false;
            self.st.single_step = false;
        }
    }

    pub(super) fn learn_bpd(&mut self, reply: &BankReply) {
        if crate::depot_debug::enabled() {
            // Which business transactions the bank offers at all (segment names and
            // versions only), incl. bank-specific ones such as DIKKUS (card statements).
            let mut offered: Vec<String> = reply
                .segments
                .iter()
                .filter(|s| {
                    let id = s.id();
                    id.len() == 6
                        && id.ends_with('S')
                        && (id.starts_with("HI") || id.starts_with("DI"))
                })
                .map(|s| format!("{}:{}", s.id(), s.version()))
                .collect();
            if offered.len() > 5 {
                offered.sort();
                offered.dedup();
                crate::depot_debug::log(&format!("fints BPD offers: {}", offered.join(" ")));
            }
            trace_tan_parameters(reply);
        }
        // A new BPD version replaces the HKEKA formats like the pain formats below; cleared
        // before this reply's HIEKAS segments fill them in again.
        let bpd_version = reply.first("HIBPA").map(|bpa| bpa.get(1, 0));
        if bpd_version.is_some_and(|v| !v.is_empty() && v != self.st.bpd_version) {
            self.st.hkeka_formats.clear();
        }
        for s in &reply.segments {
            let id = s.id();
            // Bank-specific parameter segments (DI…S) announce DK… business
            // transactions; only those GiroCrab sends (`IMPLEMENTED`) are ever used.
            if id.starts_with("DI") && id.ends_with('S') && id.len() == 6 {
                let tx = format!("DK{}", &id[2..5]);
                let v = self.st.versions.entry(tx).or_default();
                if !v.contains(&s.version()) {
                    v.push(s.version());
                }
                if id == "DIKKUS" || id == "DIKKSS" {
                    // bank parameters only (same for every customer)
                    let params: Vec<String> = s
                        .elements
                        .iter()
                        .skip(4)
                        .map(|el| el.iter().map(|v| v.text()).collect::<Vec<_>>().join(":"))
                        .collect();
                    crate::depot_debug::log(&format!(
                        "fints BPD {id} v{} params={}",
                        s.version(),
                        params.join("+")
                    ));
                }
            }
            if id.starts_with("HI") && id.ends_with('S') && id.len() == 6 {
                let tx = format!("HK{}", &id[2..5]);
                let v = self.st.versions.entry(tx).or_default();
                if !v.contains(&s.version()) {
                    v.push(s.version());
                }
                if id == "HIKAZS" || id == "HIKKUS" || id == "HIKKSS" {
                    // bank parameters only: storage period (days), flags
                    let params: Vec<String> = s
                        .elements
                        .iter()
                        .skip(4)
                        .map(|el| el.iter().map(|v| v.text()).collect::<Vec<_>>().join(":"))
                        .collect();
                    crate::depot_debug::log(&format!(
                        "fints BPD {id} v{} params={}",
                        s.version(),
                        params.join("+")
                    ));
                }
                if id == "HIEKAS" {
                    // bank parameters only (formats, flags) – no customer data
                    let params: Vec<String> = s
                        .elements
                        .iter()
                        .skip(4)
                        .map(|el| el.iter().map(|v| v.text()).collect::<Vec<_>>().join(":"))
                        .collect();
                    crate::depot_debug::log(&format!(
                        "statements: BPD HIEKAS v{} params={}",
                        s.version(),
                        params.join("+")
                    ));
                    // ParKontoauszug: index allowed, receipt needed, max entries allowed (J/N),
                    // then the formats offered
                    if let Some(par) = s.elements.get(4) {
                        let formats = par.iter().skip(3).map(|v| v.text().to_string());
                        let formats = formats.filter(|f| !f.is_empty()).collect();
                        self.st.hkeka_formats.insert(s.version(), formats);
                    }
                }
            }
            if id == "HIPINS" {
                // last element: list of (segment, J/N) pairs after 5 PIN fields
                if let Some(el) = s.elements.last() {
                    let texts: Vec<&str> = el.iter().map(|v| v.text()).collect();
                    for pair in texts.windows(2) {
                        if (pair[0].starts_with("HK") || pair[0].starts_with("DK"))
                            && pair[0].len() == 5
                            && (pair[1] == "J" || pair[1] == "N")
                        {
                            self.st
                                .tan_required
                                .insert(pair[0].to_string(), pair[1] == "J");
                        }
                    }
                }
            }
        }
        // HIKKUS: storage days : max entries allowed : date range allowed : account required
        // DIKKUS (DKKKU, the predecessor; comdirect) is read the same way: a value that
        // does not fit leaves the default (unknown period, date range, account).
        if let Some(p) = reply
            .all("HIKKUS")
            .last()
            .or_else(|| reply.all("DIKKUS").last())
        {
            self.st.kku_storage_days = p.get(4, 0).parse().unwrap_or(0);
            self.st.kku_no_date_range = p.get(4, 2) == "N";
            self.st.kku_no_account = p.get(4, 3) == "N";
        }
        // HIKAZS / HICAZS: storage days : … of the version in use (#1043)
        let kaz = self.st.kaz_storage_days;
        if let Some(days) = storage_days(reply, "HIKAZS", self.version("HKKAZ"), kaz) {
            self.st.kaz_storage_days = days;
        }
        let caz = self.st.caz_storage_days;
        if let Some(days) = storage_days(reply, "HICAZS", self.version("HKCAZ"), caz) {
            self.st.caz_storage_days = days;
        }
        if crate::depot_debug::enabled() && reply.all("HIPINS").next().is_some() {
            let mut jobs: Vec<(&String, &bool)> = self.st.tan_required.iter().collect();
            jobs.sort();
            let jobs: Vec<String> = jobs.iter().map(|(t, r)| format!("{t}={r}")).collect();
            crate::depot_debug::log(&format!("fints HIPINS: [{}]", jobs.join(",")));
        }
        for cazs in reply.all("HICAZS") {
            for el in &cazs.elements {
                for v in el {
                    let t = v.text();
                    if t.contains("camt.052") && !self.st.camt_formats.iter().any(|f| f == t) {
                        self.st.camt_formats.push(t.to_string());
                    }
                }
            }
            // best (newest) format first: …camt.052.001.08 > …001.02
            self.st.camt_formats.sort_by(|a, b| b.cmp(a));
        }
        // A full BPD comes with HIBPA. A new BPD version replaces the learned pain formats and
        // TAN function versions, so a schema the bank withdrew (e.g. .001.09 from HISPAS) stops being chosen. Replies
        // without HIBPA (HKTAB, …) and further messages of the same version only add.
        if let Some(bpa) = reply.first("HIBPA") {
            let version = bpa.get(1, 0);
            if !version.is_empty() && version != self.st.bpd_version {
                self.st.pain_formats.clear();
                self.st.tan_function_versions.clear();
                self.st.tan_methods.clear();
                self.st.bpd_version = version.to_string();
            }
        }
        for (seg, tx) in [
            ("HICCSS", "HKCCS"),
            ("HIIPZS", "HKIPZ"),
            ("HICSES", "HKCSE"),
            ("HICSBS", "HKCSB"),
            ("HICCMS", "HKCCM"),
            ("HICUMS", "HKCUM"),
            ("HICDBS", "HKCDB"),
            ("HICDES", "HKCDE"),
            ("HICDNS", "HKCDN"),
            ("HICDLS", "HKCDL"),
            ("HIDSES", "HKDSE"),
            ("HIDMES", "HKDME"),
            ("HIDSCS", "HKDSC"),
            ("HIDMCS", "HKDMC"),
            ("HIBSES", "HKBSE"),
            ("HIBMES", "HKBME"),
        ] {
            // Merge across BPD messages of the same BPD version (anonymous and
            // authenticated dialog); a new version was cleared above.
            for f in pain_formats(reply, seg) {
                let list = self.st.pain_formats.entry(tx.to_string()).or_default();
                if !list.contains(&f) {
                    list.push(f);
                }
            }
        }
        // FinTS 3.0 banks (e.g. comdirect, #1419) advertise supported SEPA schemas
        // centrally in HISPAS while HICCSS carries no format list of its own.
        for spas in reply.all("HISPAS") {
            for el in &spas.elements {
                for v in el {
                    let t = v.text();
                    let targets: &[&str] = if t.contains("pain.001.") {
                        &[
                            "HKCCS", "HKCUM", "HKCSE", "HKCSB", "HKCCM", "HKCDE", "HKCDN", "HKCDL",
                            "HKCDB",
                        ]
                    } else if t.contains("pain.008.") {
                        &["HKDSE", "HKDME", "HKDSC", "HKDMC", "HKBSE", "HKBME"]
                    } else {
                        continue;
                    };
                    for tx in targets {
                        let list = self.st.pain_formats.entry((*tx).to_string()).or_default();
                        let norm = t.strip_suffix(".xsd").unwrap_or(t);
                        if !list.iter().any(|f| f == norm) {
                            list.push(norm.to_string());
                        }
                    }
                }
            }
        }
        if let Some(seg) = reply.first("HICCMS") {
            self.st.batch_params = Some(transfer::parse_batch_params(seg));
        }
        if let Some(seg) = reply.first("HICDES") {
            self.st.standing_params.create = Some(standing_order::parse_create_rules(seg));
        }
        if let Some(seg) = reply.first("HICDNS") {
            self.st.standing_params.change = Some(standing_order::parse_change_rules(seg));
        }
        for (seg, tx) in [
            ("HIDMES", "HKDME"),
            ("HIDMCS", "HKDMC"),
            ("HIBMES", "HKBME"),
        ] {
            if let Some(s) = reply.first(seg) {
                self.st
                    .debit_params
                    .insert(tx.to_string(), debit::parse_debit_params(s));
            }
        }
        if let Some(vpps) = reply.first("HIVPPS") {
            let (format, orders) = transfer::vop_parameters(vpps);
            self.st.vop_format = format;
            self.st.vop_orders = orders;
        }
        let upds: Vec<UpdAccount> = reply.all("HIUPD").map(parse_upd).collect();
        for a in upds {
            // No number and no IBAN: not an account, but the orders not tied to one (FinTS
            // 3.0 Formals E.3). The bank refuses every account order for it (#2997).
            if a.account_number.is_empty() && a.iban.is_empty() {
                crate::depot_debug::log("fints UPD entry without an account: skipped");
                continue;
            }
            if let Some(existing) = self
                .upd
                .iter_mut()
                .find(|e| e.account_number == a.account_number && e.sub_account == a.sub_account)
            {
                *existing = a;
            } else {
                self.upd.push(a);
            }
        }
        if let Some(sync) = reply.first("HISYN") {
            let id = sync.get(1, 0);
            if !id.is_empty() {
                self.st.system_id = id.to_string();
            }
        }
        // The HITANS version that describes each two-step function (#1641); further replies
        // of the same BPD version only add, the highest version wins (cleared with HIBPA above)
        for (code, version) in Self::tan_function_versions(reply) {
            let known = self.st.tan_function_versions.entry(code).or_default();
            *known = (*known).max(version);
        }
        // DK method and polling limits of each function (#2188), kept the same way
        for (code, method) in Self::tan_methods(reply) {
            self.st.tan_methods.entry(code).or_default().merge(method);
        }
        // Allowed TAN methods for this user.
        if let Some(c) = reply.code("3920") {
            let allowed: Vec<String> =
                c.3.iter()
                    .filter(|p| !p.is_empty() && p.as_str() != "999")
                    .cloned()
                    .collect();
            let names = self.tan_method_names(reply);
            // process variant 1 cannot take HKTAN process 4 (login, orders): only a last resort (#1876)
            let single = Self::single_process_methods(reply);
            let usable: Vec<String> = allowed
                .iter()
                .filter(|a| !single.contains(*a))
                .cloned()
                .collect();
            if !allowed.is_empty() {
                // an init reply carries no HITANS unless the BPD changed: keep the names
                let known: HashMap<String, String> =
                    self.st.tan_functions.iter().cloned().collect();
                self.st.tan_functions = allowed
                    .iter()
                    .map(|a| {
                        let name = names.get(a).or_else(|| known.get(a)).cloned();
                        (a.clone(), name.unwrap_or_default())
                    })
                    .collect();
            }
            if !allowed.is_empty()
                && (self.st.sec_func.is_empty() || !allowed.contains(&self.st.sec_func))
            {
                // The user's choice (#2047), else app based / decoupled methods first.
                let pick = if allowed.contains(&self.tan_function_override) {
                    self.tan_function_override.clone()
                } else {
                    choose_tan_function(
                        if usable.is_empty() { &allowed } else { &usable },
                        &names,
                        &self.st.tan_methods,
                    )
                };
                self.st.tan_function_chosen = pick == self.tan_function_override;
                self.st.tan_method_name = names.get(&pick).cloned().unwrap_or_default();
                self.st.sec_func = pick;
                // a new function: the bank may take HKTAN in the init again (#1641)
                self.st.init_without_hktan = false;
            }
        }
        if reply.first("HITAB").is_some() && self.tan_medium_override.is_empty() {
            // GroupBanking: one active medium is taken as before; with several the user chooses
            // (the first one may be a device no longer in use).
            let mut names = tan_media_names(reply, true);
            if names.len() == 1 {
                self.st.tan_medium = names.remove(0);
            } else if names.len() > 1 {
                self.tan_media_seen = names;
            }
        }
    }

    /// TAN functions whose HITANS entry has process variant 1 (code, process, …).
    fn single_process_methods(reply: &BankReply) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for s in reply.all("HITANS") {
            if let Some(el) = s.elements.get(4) {
                let t: Vec<&str> = el.iter().map(|v| v.text()).collect();
                for i in 0..t.len().saturating_sub(1) {
                    if t[i].len() == 3 && t[i].starts_with('9') && t[i + 1] == "1" {
                        out.insert(t[i].to_string());
                    }
                }
            }
        }
        out
    }

    /// code -> the highest HITANS version describing it, among the HKTAN versions we build.
    fn tan_function_versions(reply: &BankReply) -> HashMap<String, u32> {
        let ours = implemented("HKTAN");
        let mut out: HashMap<String, u32> = HashMap::new();
        for s in reply.all("HITANS").filter(|s| ours.contains(&s.version())) {
            if let Some(el) = s.elements.get(4) {
                let t: Vec<&str> = el.iter().map(|v| v.text()).collect();
                for i in 0..t.len().saturating_sub(1) {
                    if t[i].len() == 3
                        && t[i].starts_with('9')
                        && (t[i + 1] == "1" || t[i + 1] == "2")
                    {
                        let v = out.entry(t[i].to_string()).or_default();
                        *v = (*v).max(s.version());
                    }
                }
            }
        }
        out
    }

    /// code -> DK method (+3) and, from v7, max. status queries and the waits before the first
    /// and each further one (+21 … +23) of each two-step function (#2188).
    fn tan_methods(reply: &BankReply) -> HashMap<String, TanMethod> {
        let mut out: HashMap<String, TanMethod> = HashMap::new();
        for s in reply.all("HITANS") {
            let Some(el) = s.elements.get(4) else {
                continue;
            };
            let t: Vec<&str> = el.iter().map(|v| v.text()).collect();
            for i in 0..t.len().saturating_sub(5) {
                if !(t[i].len() == 3
                    && t[i].starts_with('9')
                    && (t[i + 1] == "1" || t[i + 1] == "2"))
                {
                    continue;
                }
                let num =
                    |k: usize| -> u32 { t.get(i + k).and_then(|v| v.parse().ok()).unwrap_or(0) };
                let mut m = TanMethod {
                    dk_method: t[i + 3].to_string(),
                    single_process: t[i + 1] == "1",
                    ..TanMethod::default()
                };
                if s.version() >= 7 {
                    m.max_polls = num(21);
                    m.first_wait = num(22);
                    m.next_wait = num(23);
                }
                out.entry(t[i].to_string()).or_default().merge(m);
            }
        }
        out
    }

    /// code -> human name, from HITANS (v6/v7: code, process, tech id, ZKA name, ZKA version, name …).
    fn tan_method_names(&self, reply: &BankReply) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for s in reply.all("HITANS") {
            if let Some(el) = s.elements.get(4) {
                let t: Vec<&str> = el.iter().map(|v| v.text()).collect();
                for i in 0..t.len().saturating_sub(5) {
                    if t[i].len() == 3
                        && t[i].starts_with('9')
                        && (t[i + 1] == "1" || t[i + 1] == "2")
                    {
                        out.insert(t[i].to_string(), t[i + 5].to_string());
                    }
                }
            }
        }
        out
    }
}
