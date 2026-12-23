//! Compact rendering of INPADOC legal events for the `legal` and `family` tools.
//!
//! OPS returns each legal event (`ops:legal`) as about 900 bytes of JSON, most of it repeated
//! on every event: the member's own country, number format (F/P), number, kind, IPR type and
//! PRS document type (fields L001–L006), the member's date and DOCDB numbers (L014, L017, L020),
//! the event code a second time (L008), exchange bookkeeping (L013, L018, L019, `@dateMigr`), a
//! `@desc` label on every field, and the whole event
//! again as a fixed-width text line (`ops:pre`). One family can exceed the response size limit on legal events alone.
//!
//! [`compact`] rewrites every `ops:legal` entry in a response, wherever it sits, to:
//!
//! ```json
//! {
//!   "code": "17Q",                              // INPADOC event code
//!   "desc": "FIRST EXAMINATION REPORT DESPATCHED",
//!   "influence": "+",                           // OPS `@infl`: effect on the right (+, -, …)
//!   "gazette_date": "2002-06-05",               // L007
//!   "details": { "Effective DATE": "20020423" } // remaining fields, keyed by OPS's label
//! }
//! ```
//!
//! Fields not listed in [`DROPPED`] are kept in `details` under their OPS label (e.g.
//! "Designated State(s)", "Year of Fee Payment", "OWNER"), so unfamiliar event types lose
//! nothing but the repeated identifiers. Each member's events are put in chronological order of
//! gazette date (OPS sends them grouped by code, not by date); events without a gazette date come
//! last, in the order OPS sent them. Everything outside `ops:legal` is left as it is.
//! Call it after `tools::simplify`, which turns `{"$": "x"}` into `"x"`.
//!
//! [`summarize`] then adds to each family member with events (after `crate::family::compact`) a
//! `status` read from its renewal-fee and lapse events, per country:
//!
//! ```json
//! "status": {
//!   "renewed_in": ["DE"],
//!   "lapsed_in": ["AT", "BE", "CH", "FR", "GB", …],
//!   "by_event": {"fee for year 10 paid 20260922": ["DE"],
//!                "lapsed 20231220: failure to submit a translation …": ["AT", "CZ", "DK", …],
//!                "lapsed 20241031: non-payment of due fees": ["BE", "CH", "FR"], …}
//! }
//! ```
//!
//! An EP patent's events name the designated state each concerns (`Ref Country Code`), so a
//! granted EP patent's 80 or so events give a line per state; other events count for the
//! member's own country. `by_event` gives each line once, with the countries it applies to: most
//! states of an EP patent lapse on the same day for the same reason, so a patent with 34 states
//! takes a few hundred characters instead of about 4,000.
//! Of a country's fee payments, lapses and reinstatements (which undo an earlier lapse and count
//! as renewed), the one published last decides; a country with neither
//! kind of event is not listed. `office_status` is the office's latest status event (EP STAA, US
//! STPP and STC*), as "YYYYMMDD: text". Each such member also gets an `expiry_estimate` (see
//! `crate::expiry`), which uses those outcomes and the family's priority chains.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Field numbers dropped from every event: identity of the family member (already given by
/// the member's references: L001–L006 as in the OPS reference guide's legal examples, and the
/// member's date and DOCDB numbers L014, L017, L020), the duplicate event code (L008) and
/// exchange bookkeeping (L013 record status, L018, L019). Field meanings: INPADOC user
/// documentation 14.11, table 3.1.
const DROPPED: &[&str] =
    &["001", "002", "003", "004", "005", "006", "008", "013", "014", "017", "018", "019", "020"];
/// Gazette publication date of the event, promoted to `gazette_date`.
const GAZETTE_DATE: &str = "007";

/// Rewrite every `ops:legal` entry in `v` in place.
pub fn compact(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "ops:legal" {
                    match child {
                        Value::Array(events) => {
                            events.iter_mut().for_each(compact_event);
                            // Stable: events of one date keep OPS's order.
                            events.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
                        }
                        event => compact_event(event),
                    }
                } else {
                    compact(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(compact),
        _ => {}
    }
}

/// Dated events first, by gazette date (ISO "YYYY-MM-DD", so text order is date order).
fn sort_key(event: &Value) -> (bool, &str) {
    match event.get("gazette_date").and_then(Value::as_str) {
        Some(d) => (false, d),
        None => (true, ""),
    }
}

/// One legal event made compact: `code`, `desc`, `influence` from its attributes, and the
/// labelled `ops:Lnnn` fields in `details` (see [`collect_fields`]).
fn compact_event(event: &mut Value) {
    let Value::Object(src) = event else { return };
    let mut out = Map::new();
    let attr =
        |name: &str| src.get(name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(code) = attr("@code") {
        out.insert("code".into(), json!(code));
    }
    if let Some(desc) = attr("@desc") {
        out.insert("desc".into(), json!(desc));
    }
    if let Some(infl) = attr("@infl") {
        out.insert("influence".into(), json!(infl));
    }
    let mut details = Map::new();
    collect_fields(src, &mut out, &mut details);
    if !details.is_empty() {
        out.insert("details".into(), Value::Object(details));
    }
    *event = Value::Object(out);
}

/// Walk the `ops:Lnnn..` fields (some nest others, e.g. L500 holds L501–L525).
fn collect_fields(
    src: &Map<String, Value>,
    out: &mut Map<String, Value>,
    details: &mut Map<String, Value>,
) {
    for (k, v) in src {
        let Some(num) = field_number(k) else { continue };
        if let Value::Object(inner) = v {
            if inner.keys().any(|ik| field_number(ik).is_some()) {
                collect_fields(inner, out, details);
                continue;
            }
        }
        if DROPPED.contains(&num) {
            continue;
        }
        let (label, value) = match v {
            Value::Object(o) => (
                o.get("@desc").and_then(Value::as_str).unwrap_or(k).trim().to_string(),
                o.get("$").and_then(Value::as_str).unwrap_or("").trim().to_string(),
            ),
            Value::String(s) => (k.clone(), s.trim().to_string()),
            _ => continue,
        };
        if value.is_empty() {
            continue;
        }
        if num == GAZETTE_DATE {
            out.insert("gazette_date".into(), json!(value));
            continue;
        }
        match details.get_mut(&label) {
            Some(Value::String(existing)) => {
                existing.push_str("; ");
                existing.push_str(&value);
            }
            _ => {
                details.insert(label, json!(value));
            }
        }
    }
}

/// "ops:L525EP" -> Some("525"); anything else -> None.
fn field_number(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("ops:L")?;
    let num = rest.get(..3)?;
    num.bytes().all(|b| b.is_ascii_digit()).then_some(num)
}

/// Event codes of a renewal fee paid (EP states' PGFP, US FPAY/MAFP); any event with a
/// "Year of Fee Payment" counts too.
const FEE_CODES: &[&str] = &["PGFP", "FPAY", "MAFP", "PLFP"];
/// Event codes of a lapse: PG25 (lapse in an EP contracting state), GBPC (GB: ceased through
/// non-payment, without a country code), US FP/LAPS/EXP (lapsed or expired for non-payment of a maintenance fee); any
/// event whose text starts with "LAPSE" counts too.
const LAPSE_CODES: &[&str] = &["PG25", "GBPC", "FP", "LAPS", "EXP"];

/// Event codes of a reinstatement, which undoes the lapses published before it: PGRI (patent
/// reinstated in an EP contracting state), US PRDP and REIN (reinstated after a late maintenance
/// fee).
const REINSTATED_CODES: &[&str] = &["PGRI", "PRDP", "REIN"];

/// A country's latest fee, lapse or reinstatement event, as [`crate::expiry`] reads it.
pub struct Outcome {
    /// The latest event is a lapse (else a fee payment or a reinstatement).
    pub lapsed: bool,
    /// Effective date of the lapse or reinstatement, or date of the payment (YYYYMMDD).
    pub effective: String,
}

/// Add a `status` and an `expiry_estimate` to every family member that has legal events (see the
/// module documentation and `crate::expiry`).
pub fn summarize(v: &mut Value) {
    let today = chrono::Local::now().format("%Y%m%d").to_string();
    summarize_on(v, &today);
}

/// [`summarize`] as of `today` (YYYYMMDD).
fn summarize_on(v: &mut Value, today: &str) {
    match v {
        Value::Object(map) => {
            // A compacted family: its members' priority chains are read across members.
            if let Some(Value::Array(members)) = map.get("ops:family-member") {
                let family = crate::expiry::Family::new(map.get("priorities"), members);
                if let Some(Value::Array(members)) = map.get_mut("ops:family-member") {
                    for m in members.iter_mut() {
                        summarize_member(m, Some(&family), today);
                    }
                }
                return;
            }
            if map.contains_key("ops:legal") && map.contains_key("publication") {
                summarize_member(v, None, today);
                return;
            }
            map.values_mut().for_each(|x| summarize_on(x, today));
        }
        Value::Array(items) => items.iter_mut().for_each(|x| summarize_on(x, today)),
        _ => {}
    }
}

/// One member: its `status` and `expiry_estimate`, when it has legal events.
fn summarize_member(m: &mut Value, family: Option<&crate::expiry::Family>, today: &str) {
    let Some(country) = m
        .get("publication")
        .and_then(Value::as_str)
        .and_then(|p| p.split('.').next())
        .map(str::to_string)
    else {
        return;
    };
    let events: Vec<Value> = match m.get("ops:legal") {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::Object(_)) => vec![m["ops:legal"].clone()],
        _ => return,
    };
    let decided = outcomes(&country, &events);
    let office = office_status(&events);
    let status = status(&decided, office.as_deref());
    let own;
    let family = match family {
        Some(f) => f,
        None => {
            own = crate::expiry::Family::new(None, std::slice::from_ref(m));
            &own
        }
    };
    let by_country: BTreeMap<String, Outcome> =
        decided.into_iter().map(|(c, (o, _))| (c, o)).collect();
    let estimate =
        crate::expiry::estimate(m, family, &events, &by_country, office.as_deref(), today);
    let Value::Object(map) = m else { return };
    if let Some(s) = status {
        map.insert("status".into(), s);
    }
    if let Some(e) = estimate {
        map.insert("expiry_estimate".into(), e);
    }
}

/// Codes of an office's status events: the EPO's STAA, the USPTO's STPP (prosecution) and STC*
/// (STCF grant, STCH patent discontinuation, STCB application discontinuation, STCV appeal, …).
fn is_status_event(code: &str) -> bool {
    code == "STAA" || code == "STPP" || code.starts_with("STC")
}

/// The office's latest status event, as "YYYYMMDD: text" (lower case, without "STATUS: ").
fn office_status(events: &[Value]) -> Option<String> {
    events.iter().rev().find_map(|e| {
        let code = e.get("code").and_then(Value::as_str)?;
        let date = e.get("gazette_date").and_then(Value::as_str)?;
        let text = e
            .get("details")
            .and_then(|d| d.get("Free Format Text"))
            .and_then(Value::as_str)?
            .trim();
        if !is_status_event(code) || text.is_empty() {
            return None;
        }
        Some(format!(
            "{}: {}",
            date.replace('-', ""),
            text.strip_prefix("STATUS: ").unwrap_or(text).to_lowercase()
        ))
    })
}

/// Per country of a member from `country` with `events` (compacted): its latest fee payment or
/// lapse, the later of the two deciding, with its `by_event` line.
fn outcomes(country: &str, events: &[Value]) -> BTreeMap<String, (Outcome, String)> {
    // country -> (gazette date, effective date, text) of the latest fee payment and of the latest lapse.
    let mut fees: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut lapses: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut reinstated: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    for e in events {
        let code = e.get("code").and_then(Value::as_str).unwrap_or("");
        let details = e.get("details");
        let detail = |k: &str| {
            details
                .and_then(|d| d.get(k))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|x| !x.is_empty())
        };
        let text = detail("Free Format Text").unwrap_or("");
        let date = e.get("gazette_date").and_then(Value::as_str).unwrap_or("").to_string();
        // GBPC is the GB office's own notice, without a country code.
        let at = detail("Ref Country Code")
            .unwrap_or(if code == "GBPC" { "GB" } else { country })
            .to_string();
        let year = detail("Year of Fee Payment")
            .map(|y| y.trim_start_matches('0').to_string())
            .or_else(|| fee_year(text));
        if FEE_CODES.contains(&code) || detail("Year of Fee Payment").is_some() {
            let paid =
                detail("Payment DATE").map(str::to_string).unwrap_or_else(|| date.replace('-', ""));
            let line = match year {
                Some(y) => format!("fee for year {y} paid {paid}"),
                None => format!("fee paid {paid}"),
            };
            keep_latest(&mut fees, at, date, paid, line);
        } else if REINSTATED_CODES.contains(&code) {
            let effective = detail("Effective DATE")
                .map(str::to_string)
                .unwrap_or_else(|| date.replace('-', ""));
            let line = format!("reinstated {effective}");
            keep_latest(&mut reinstated, at, date, effective, line);
        } else if LAPSE_CODES.contains(&code) || text.starts_with("LAPSE") {
            let effective = detail("Effective DATE")
                .map(str::to_string)
                .unwrap_or_else(|| date.replace('-', ""));
            let reason = text.strip_prefix("LAPSE BECAUSE OF ").unwrap_or(text).to_lowercase();
            let reason = if reason.is_empty() {
                e.get("desc").and_then(Value::as_str).unwrap_or("").to_lowercase()
            } else {
                reason
            };
            let line = if reason.is_empty() {
                format!("lapsed {effective}")
            } else {
                format!("lapsed {effective}: {reason}")
            };
            keep_latest(&mut lapses, at, date, effective, line);
        }
    }
    // A reinstatement cancels the lapse published before it (or with it), and stands for a
    // payment unless a later one is known.
    for (c, r) in reinstated {
        if lapses.get(&c).is_some_and(|l| l.0 <= r.0) {
            lapses.remove(&c);
        }
        keep_latest(&mut fees, c, r.0, r.1, r.2);
    }
    let countries: BTreeSet<String> = fees.keys().chain(lapses.keys()).cloned().collect();
    let mut out = BTreeMap::new();
    for c in countries {
        // The later event decides; a lapse published the same day as a payment wins.
        let (kept, lapsed) = match (fees.get(&c), lapses.get(&c)) {
            (Some(f), Some(l)) if f.0 > l.0 => (f, false),
            (_, Some(l)) => (l, true),
            (Some(f), None) => (f, false),
            (None, None) => continue,
        };
        out.insert(c, (Outcome { lapsed, effective: kept.1.clone() }, kept.2.clone()));
    }
    out
}

/// The `status` of a member from its [`outcomes`] and [`office_status`], if it has either.
fn status(decided: &BTreeMap<String, (Outcome, String)>, office: Option<&str>) -> Option<Value> {
    if decided.is_empty() && office.is_none() {
        return None;
    }
    let (mut renewed, mut lapsed) = (vec![], vec![]);
    // line -> the countries it is the status of, in country order.
    let mut by_event: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (c, (o, line)) in decided {
        if o.lapsed {
            lapsed.push(json!(c))
        } else {
            renewed.push(json!(c))
        }
        by_event.entry(line.clone()).or_default().push(json!(c));
    }
    let mut s = json!({ "renewed_in": renewed, "lapsed_in": lapsed, "by_event": by_event });
    if let Some(o) = office {
        s["office_status"] = json!(o);
    }
    Some(s)
}

/// Keep (`date`, `effective`, `line`) for `country` when it was published (`date`) no earlier
/// than the one kept.
fn keep_latest(
    map: &mut BTreeMap<String, (String, String, String)>,
    country: String,
    date: String,
    effective: String,
    line: String,
) {
    match map.get(&country) {
        Some((d, _, _)) if *d > date => {}
        _ => {
            map.insert(country, (date, effective, line));
        }
    }
}

/// "PAYMENT OF MAINTENANCE FEE, 12TH YEAR, LARGE ENTITY" -> Some("12").
fn fee_year(text: &str) -> Option<String> {
    let i = text.find(" YEAR")?;
    let word = text[..i].rsplit([' ', ',']).next()?;
    let digits: String = word.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: &str, date: &str, details: Value) -> Value {
        json!({"code": code, "gazette_date": date, "details": details})
    }

    #[test]
    fn status_of_an_ep_patent_per_designated_state() {
        let mut v = json!({"members": [{"publication": "EP.3346425.B1", "ops:legal": [
            ev("PG25", "2024-07-05", json!({"Ref Country Code": "FR", "Effective DATE": "20231220",
                "Free Format Text": "LAPSE BECAUSE OF FAILURE TO SUBMIT A TRANSLATION"})),
            ev("PGFP", "2024-10-10", json!({"Ref Country Code": "FR", "Year of Fee Payment": "07", "Payment DATE": "20240901"})),
            ev("PG25", "2025-07-15", json!({"Ref Country Code": "FR", "Effective DATE": "20241031",
                "Free Format Text": "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"})),
            ev("GBPC", "2025-06-25", json!({"Effective DATE": "20241018"})),
            ev("PGFP", "2026-10-10", json!({"Ref Country Code": "DE", "Year of Fee Payment": "10", "Payment DATE": "20260922"})),
            ev("17Q", "2019-01-01", json!({}))]}]});
        summarize(&mut v);
        let s = &v["members"][0]["status"];
        assert_eq!(s["renewed_in"], json!(["DE"]));
        // FR: the lapse published after the payment wins. GBPC names no country but is GB's.
        assert_eq!(s["lapsed_in"], json!(["FR", "GB"]));
        assert_eq!(s["by_event"]["fee for year 10 paid 20260922"], json!(["DE"]));
        assert_eq!(s["by_event"]["lapsed 20241031: non-payment of due fees"], json!(["FR"]));
        assert_eq!(
            s["by_event"]["lapsed 20241018"],
            json!(["GB"]),
            "GBPC has no text: its date alone"
        );
    }

    #[test]
    fn a_reinstatement_undoes_the_lapse_before_it() {
        let mut v = json!({"members": [{"publication": "EP.1.B1", "ops:legal": [
            ev("PG25", "2024-07-05", json!({"Ref Country Code": "FR", "Effective DATE": "20240131",
                "Free Format Text": "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"})),
            ev("PGRI", "2024-11-05", json!({"Ref Country Code": "FR", "Effective DATE": "20241001"})),
            ev("PGRI", "2023-11-05", json!({"Ref Country Code": "IT", "Effective DATE": "20231001"})),
            ev("PG25", "2024-07-05", json!({"Ref Country Code": "IT", "Effective DATE": "20240131",
                "Free Format Text": "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"}))]}]});
        summarize(&mut v);
        let s = &v["members"][0]["status"];
        assert_eq!((&s["renewed_in"], &s["lapsed_in"]), (&json!(["FR"]), &json!(["IT"])));
        assert_eq!(s["by_event"]["reinstated 20241001"], json!(["FR"]));
    }

    #[test]
    fn countries_with_the_same_line_are_grouped() {
        let lapse = |c: &str| {
            ev(
                "PG25",
                "2024-07-05",
                json!({"Ref Country Code": c, "Effective DATE": "20231220",
            "Free Format Text": "LAPSE BECAUSE OF FAILURE TO SUBMIT A TRANSLATION"}),
            )
        };
        let mut v = json!({"members": [{"publication": "EP.1.B1", "ops:legal": [lapse("SE"), lapse("AT"), lapse("NL"),
            ev("PGFP", "2026-10-10", json!({"Ref Country Code": "DE", "Year of Fee Payment": "10", "Payment DATE": "20260922"}))]}]});
        summarize(&mut v);
        assert_eq!(
            v["members"][0]["status"],
            json!({"renewed_in": ["DE"], "lapsed_in": ["AT", "NL", "SE"], "by_event": {
            "fee for year 10 paid 20260922": ["DE"],
            "lapsed 20231220: failure to submit a translation": ["AT", "NL", "SE"]}})
        );
    }

    #[test]
    fn status_of_a_us_patent_and_members_without_fee_events() {
        let mut v = json!({"members": [
            {"publication": "US.9569695.B2", "ops:legal": [
                ev("MAFP", "2020-07-23", json!({"Free Format Text": "PAYMENT OF MAINTENANCE FEE, 4TH YEAR, LARGE ENTITY"})),
                ev("MAFP", "2024-07-23", json!({"Free Format Text": "PAYMENT OF MAINTENANCE FEE, 8TH YEAR, LARGE ENTITY"}))]},
            {"publication": "US.7.B2", "ops:legal": [
                ev("FPAY", "2012-03-26", json!({"Year of Fee Payment": "4"})),
                ev("FP", "2016-05-01", json!({"Effective DATE": "20160401", "Free Format Text": "LAPSED DUE TO FAILURE TO PAY MAINTENANCE FEE"}))]},
            {"publication": "EP.1.A1", "ops:legal": [ev("17Q", "2019-01-01", json!({}))]}]});
        summarize(&mut v);
        assert_eq!(
            v["members"][0]["status"],
            json!({"renewed_in": ["US"], "lapsed_in": [],
            "by_event": {"fee for year 8 paid 20240723": ["US"]}})
        );
        assert_eq!(v["members"][1]["status"]["lapsed_in"], json!(["US"]));
        assert_eq!(
            v["members"][1]["status"]["by_event"],
            json!({"lapsed 20160401: lapsed due to failure to pay maintenance fee": ["US"]})
        );
        assert!(v["members"][2].get("status").is_none(), "no fee or lapse event");
    }

    #[test]
    fn family_members_get_an_office_status_and_an_expiry_estimate() {
        // A US continuation lists its parent as an inactive priority; the parent's member lapsed.
        let mut v = json!({"priorities": [{"number": "US.201313869639.A", "date": "20130424"}], "ops:family-member": [
            {"publication": "US.2020160102.A1", "application": {"number": "US.202016752347.A", "date": "20200124"},
             "inactive_priorities": ["US.202016752347.A", "US.201313869639.A"],
             "ops:legal": [{"code": "STCF", "gazette_date": "2022-09-28", "details": {"Free Format Text": "PATENTED CASE"}}]},
            {"publication": "US.2013301930.A1", "application": {"number": "US.201313869639.A", "date": "20130424"},
             "ops:legal": [
                ev("FP", "2023-06-27", json!({"Effective DATE": "20230428"})),
                {"code": "STCH", "gazette_date": "2023-06-05",
                 "details": {"Free Format Text": "PATENT EXPIRED DUE TO NONPAYMENT OF MAINTENANCE FEES UNDER 37 CFR 1.362"}}]},
            {"publication": "US.11475238.B2", "application": {"number": "US.202016752347.A", "date": "20200124"}}]});
        summarize_on(&mut v, "20261127");
        let ms = &v["ops:family-member"];
        assert_eq!(
            ms[0]["status"],
            json!({"renewed_in": [], "lapsed_in": [], "by_event": {}, "office_status": "20220928: patented case"})
        );
        assert_eq!(ms[0]["expiry_estimate"]["date"], "20330424");
        assert_eq!(ms[1]["expiry_estimate"]["lapsed_before"], json!(["US"]));
        assert!(ms[1]["expiry_estimate"]["ended_early"].as_str().unwrap().contains("nonpayment"));
        assert!(
            ms[2].get("expiry_estimate").is_none(),
            "no events: OPS gave them to another publication"
        );
    }

    #[test]
    fn compacts_events_anywhere() {
        let mut v = json!({"ops:patent-family": {"ops:family-member": [{
            "publication-reference": {"document-id": {"doc-number": "1000000"}},
            "ops:legal": [{
                "@code": "17Q ", "@dateMigr": "00010101", "@desc": "FIRST EXAMINATION REPORT DESPATCHED", "@infl": "+",
                "ops:L001EP": {"$": "EP", "@desc": "Country Code"},
                "ops:L003EP": {"$": "99203729", "@desc": "Document Number"},
                "ops:L006EP": {"$": "P", "@desc": "PRS DOCUMENT TYPE"},
                "ops:L007EP": {"$": "2002-06-05", "@desc": "Gazette DATE"},
                "ops:L008EP": {"$": "17Q", "@desc": "Legal Event Code 1"},
                "ops:L013EP": {"$": "N", "@desc": "Status"},
                "ops:L014EP": {"$": "20000104", "@desc": "Document DATE"},
                "ops:L017EP": {"$": "EP1020282A2", "@desc": "DOCDB publication number"},
                "ops:L019EP": {"$": "2003-01-31", "@desc": "DATE first created"},
                "ops:L020EP": {"$": "15706421", "@desc": "DOCDB application id"},
                "ops:L500EP": {
                    "ops:L501EP": {"$": "CH", "@desc": "Ref Country Code"},
                    "ops:L510EP": {"$": "AL;LT", "@desc": "Free Format Text"},
                    "ops:L525EP": {"$": "20020423", "@desc": "Effective DATE"}
                },
                "ops:pre": {"$": "EP    99203729A  2002-06-0517Q +FIRST EXAMINATION", "@line": "00001"}
            }]
        }]}});
        compact(&mut v);
        assert_eq!(
            v,
            json!({"ops:patent-family": {"ops:family-member": [{
                "publication-reference": {"document-id": {"doc-number": "1000000"}},
                "ops:legal": [{
                    "code": "17Q",
                    "desc": "FIRST EXAMINATION REPORT DESPATCHED",
                    "influence": "+",
                    "gazette_date": "2002-06-05",
                    "details": {"Ref Country Code": "CH", "Free Format Text": "AL;LT", "Effective DATE": "20020423"}
                }]
            }]}})
        );
    }

    #[test]
    fn events_are_in_date_order() {
        let ev = |code: &str, date: Option<&str>| {
            let mut e = json!({"@code": code, "@desc": "X"});
            if let Some(d) = date {
                e["ops:L007EP"] = json!({"$": d, "@desc": "Gazette DATE"});
            }
            e
        };
        let mut v = json!({"ops:legal": [
            ev("STAA", Some("2020-10-01")), ev("STAA", Some("2019-07-26")), ev("NOD", None),
            ev("AK", Some("2019-08-28")), ev("AX", Some("2019-08-28")), ev("STAA", Some("2020-01-24"))]});
        compact(&mut v);
        let order: Vec<(String, String)> = v["ops:legal"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["code"].as_str().unwrap().into(),
                    e["gazette_date"].as_str().unwrap_or("-").into(),
                )
            })
            .collect();
        let expected = [
            ("STAA", "2019-07-26"),
            ("AK", "2019-08-28"),
            ("AX", "2019-08-28"),
            ("STAA", "2020-01-24"),
            ("STAA", "2020-10-01"),
            ("NOD", "-"),
        ];
        assert_eq!(order, expected.map(|(c, d)| (c.to_string(), d.to_string())));
    }

    #[test]
    fn leaves_other_documents_alone() {
        let mut v = json!({"ops:biblio-search": {"ops:query": "ti=x"}});
        let before = v.clone();
        compact(&mut v);
        assert_eq!(v, before);
    }
}
