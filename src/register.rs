//! Compact EP Register documents, for `register_retrieve` and `register_search`.
//!
//! OPS sends a Register document (`reg:register-document`, after `tools::simplify`) as a deep
//! tree that also keeps its history: every version of an element sits beside the others, marked
//! with `@change-date` and `@change-gazette-num` (one patent's `term-of-grant` came as 15
//! cumulative snapshots of its lapsed countries), and every party comes with a postal address.
//! A biblio document is about 8 times shorter once compacted:
//!
//! ```json
//! {"application": "EP17197096", "filing_date": "20171018",
//!  "publications": [{"publication": "EP.3346425.A1", "date": "20180711"}, …],
//!  "status": "No opposition filed within time limit", "status_date": "20241025",
//!  "title": {"en": "…", "de": "…", "fr": "…"},
//!  "applicants": [{"name": "NordwindChips S.r.l.", "country": "IT"}], "inventors": […],
//!  "representatives": […], "priorities": [{"number": "US201715423279", "date": "20170202"}],
//!  "designated_states": ["AL", "AT", …], "lapsed_in": {"AT": "20231220", …},
//!  "ipc": ["G06N3/063"], "cpc": ["G06N3/063"],
//!  "citations": [{"patent": "US2015170021", "phase": "search", "category": "XI"}, {"npl": "…"}],
//!  "dates": {"request-for-examination": "20190108"}, "opposition-data": {"opposition-not-filed": "20240923"},
//!  "events": [{"date": "20260605", "code": "0009250", "text": "Lapse of the patent in a contracting state"}],
//!  "procedural_steps": [{"code": "RFEE", "text": "Renewal fee payment", "year": "03", "date_of_payment": "20191021"}]}
//! ```
//!
//! `application` is in epodoc form (what `register_retrieve` takes with reference_type
//! 'application'); publications are docdb, as in the other tools. Of each versioned element only
//! the latest version is kept. Elements without a dedicated shape here (oppositions, appeals,
//! Unitary Patent data, …) are kept through [`clean`]: the latest version, without history
//! attributes, internal ids and `reg:` prefixes, document ids as numbers. So no data is dropped
//! except history and addresses; `raw` on the tools returns the document as OPS sends it.

use serde_json::{json, Map, Value};

/// A list as a slice-friendly vector: an array's items, one value alone, or nothing.
fn items(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Null) | None => vec![],
        Some(one) => vec![one],
    }
}

/// The text of a value: a string, or an object's `$`.
fn text(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(m) => m.get("$").and_then(Value::as_str),
        _ => None,
    }
}

/// The `@change-date` of a Register element version (`""` when absent, which sorts first).
fn change_date(v: &Value) -> &str {
    v.get("@change-date").and_then(Value::as_str).unwrap_or("")
}

/// Of the versions of an element (items with `@change-date`), those of the latest date: an
/// element that changed keeps its newest version, and distinct items changed together (titles in
/// three languages) all stay.
fn latest(v: Option<&Value>) -> Vec<&Value> {
    let all = items(v);
    let newest = all.iter().map(|x| change_date(x)).max().unwrap_or("").to_string();
    all.into_iter().filter(|x| change_date(x) == newest).collect()
}

/// A `document-id` (with or without the `reg:` prefix) as a number: docdb-like `CC.number.kind`
/// when it has a kind, else country and number joined (`EP17197096`).
fn number(d: &Value) -> Option<String> {
    let d = d.get("reg:document-id").or_else(|| d.get("document-id")).unwrap_or(d);
    let f = |k: &str| d.get(format!("reg:{k}")).or_else(|| d.get(k)).and_then(text).map(str::trim);
    let (country, num) = (f("country").unwrap_or(""), f("doc-number")?);
    if num.is_empty() {
        return None;
    }
    let num = num.strip_prefix(country).filter(|_| !country.is_empty()).unwrap_or(num);
    Some(match f("kind").filter(|k| !k.is_empty()) {
        Some(kind) => format!("{country}.{num}.{kind}"),
        None => format!("{country}{num}"),
    })
}

/// The date of a Register `document-id`, as a JSON string, when it has one.
fn date_of(d: &Value) -> Option<Value> {
    let d = d.get("reg:document-id").unwrap_or(d);
    d.get("reg:date").and_then(text).filter(|s| !s.is_empty()).map(|s| json!(s))
}

/// A party (applicant, inventor, representative, opponent…) as {name, country}.
fn party(p: &Value) -> Value {
    let book = p.get("reg:addressbook").unwrap_or(p);
    let mut e = Map::new();
    if let Some(n) = book.get("reg:name").and_then(text) {
        e.insert("name".into(), json!(n.trim()));
    }
    if let Some(c) =
        book.pointer("/reg:address/reg:country").and_then(text).filter(|c| !c.is_empty())
    {
        e.insert("country".into(), json!(c));
    }
    Value::Object(e)
}

/// The parties of the latest version of `group` (e.g. `reg:applicants`), each `member` of it.
fn parties(group: Option<&Value>, member: &str) -> Vec<Value> {
    latest(group).into_iter().flat_map(|g| items(g.get(member))).map(party).collect()
}

/// Attributes that only describe the record's history or internal ids.
fn noise(key: &str) -> bool {
    matches!(
        key,
        "@change-date"
            | "@change-gazette-num"
            | "@id"
            | "@mixed.layout"
            | "@cdsid"
            | "@sequence"
            | "@dtd-version"
    )
}

/// Any Register element, generically: its latest version, without [`noise`] attributes, `reg:`
/// prefixes and addresses, document ids as numbers, `{"date": d}` as `d`.
pub fn clean(v: &Value) -> Value {
    match v {
        Value::Array(a) => {
            let kept: Vec<&Value> = if a.iter().any(|x| x.get("@change-date").is_some()) {
                latest(Some(v))
            } else {
                a.iter().collect()
            };
            let out: Vec<Value> = kept.into_iter().map(clean).filter(|x| !empty(x)).collect();
            match out.len() {
                1 => out.into_iter().next().unwrap_or(Value::Null),
                _ => Value::Array(out),
            }
        }
        Value::Object(m) => {
            if m.contains_key("reg:doc-number") || m.contains_key("reg:document-id") {
                if let Some(n) = number(v) {
                    return match date_of(v) {
                        Some(d) => json!({ "number": n, "date": d }),
                        None => json!(n),
                    };
                }
            }
            if m.contains_key("reg:addressbook") {
                return party(v);
            }
            let mut out = Map::new();
            for (k, x) in m {
                if noise(k) || k == "reg:address" {
                    continue;
                }
                let key = k.strip_prefix("reg:").unwrap_or(k);
                let x = clean(x);
                if !empty(&x) {
                    out.insert(key.to_string(), x);
                }
            }
            match (out.len(), out.get("date")) {
                (1, Some(d)) => d.clone(),
                _ if out.len() == 1 && out.contains_key("$") => {
                    out.remove("$").unwrap_or(Value::Null)
                }
                _ => Value::Object(out),
            }
        }
        other => other.clone(),
    }
}

/// Whether a value carries nothing worth showing (null, blank text, empty list or object).
fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// A CPC symbol from the Register's fixed-width text, e.g. `G06N   3/063       20130101 FI…`.
fn cpc_symbol(t: &str) -> Option<String> {
    let mut parts = t.split_whitespace();
    let (sub, group) = (parts.next()?, parts.next()?);
    group.contains('/').then(|| format!("{sub}{group}"))
}

/// A Register citation as {patent or npl, phase, category, office, doi}.
fn citation(c: &Value) -> Value {
    let mut e = Map::new();
    if let Some(p) = c.get("reg:patcit") {
        if let Some(n) = number(p) {
            e.insert("patent".into(), json!(n));
        }
    } else if let Some(t) = c.get("reg:nplcit").and_then(|n| n.get("reg:text")).and_then(text) {
        e.insert("npl".into(), json!(t.trim()));
    }
    for (from, to) in
        [("@cited-phase", "phase"), ("reg:category", "category"), ("@office", "office")]
    {
        if let Some(v) = c.get(from).and_then(text).filter(|s| !s.is_empty()) {
            e.insert(to.into(), json!(v));
        }
    }
    if let Some(d) = c.get("reg:doi").and_then(text) {
        e.insert("doi".into(), json!(d));
    }
    Value::Object(e)
}

/// One `reg:register-document` made compact (see the module docs).
pub fn compact_document(doc: &Value) -> Value {
    let mut r = Map::new();
    let put = |r: &mut Map<String, Value>, k: &str, v: Value| {
        if !empty(&v) {
            r.insert(k.into(), v);
        }
    };
    let empty_map = Value::Object(Map::new());
    let b = doc.get("reg:bibliographic-data").unwrap_or(&empty_map);

    // Applications: the EP one, and the PCT one of a Euro-PCT application.
    // Each keeps its own latest version: they need not have changed on the same day.
    let mut applications: Vec<&Value> = items(b.get("reg:application-reference"));
    applications.sort_by_key(|a| change_date(a));
    for a in applications {
        let Some(n) = number(a) else { continue };
        let key = if n.starts_with("WO") { "pct_application" } else { "application" };
        put(&mut r, key, json!(n));
        if key == "application" {
            put(&mut r, "filing_date", date_of(a).unwrap_or(Value::Null));
        }
    }
    let pubs: Vec<Value> = items(b.get("reg:publication-reference"))
        .into_iter()
        .filter_map(|p| {
            let mut e = json!({ "publication": number(p)? });
            if let Some(d) = date_of(p) {
                e["date"] = d;
            }
            Some(e)
        })
        .collect();
    put(&mut r, "publications", json!(pubs));
    let statuses = items(doc.pointer("/reg:ep-patent-statuses/reg:ep-patent-status"));
    if let Some(s) = statuses.iter().max_by_key(|s| change_date(s)) {
        put(&mut r, "status", json!(text(s)));
        put(&mut r, "status_date", json!(change_date(s)));
    }
    let mut titles = Map::new();
    for t in latest(b.get("reg:invention-title")) {
        if let (Some(lang), Some(s)) = (t.get("@lang").and_then(Value::as_str), text(t)) {
            titles.insert(lang.to_lowercase(), json!(s.trim()));
        }
    }
    put(&mut r, "title", Value::Object(titles));
    let p = b.get("reg:parties").unwrap_or(&empty_map);
    put(&mut r, "applicants", json!(parties(p.get("reg:applicants"), "reg:applicant")));
    put(&mut r, "inventors", json!(parties(p.get("reg:inventors"), "reg:inventor")));
    put(&mut r, "representatives", json!(parties(p.get("reg:agents"), "reg:agent")));
    for (k, x) in p.as_object().into_iter().flatten() {
        if !matches!(k.as_str(), "reg:applicants" | "reg:inventors" | "reg:agents") && !noise(k) {
            put(&mut r, k.trim_start_matches("reg:"), clean(x));
        }
    }
    let priorities: Vec<Value> = latest(b.get("reg:priority-claims"))
        .into_iter()
        .flat_map(|g| items(g.get("reg:priority-claim")))
        .filter_map(|c| {
            let mut e = json!({ "number": number(c)? });
            if let Some(d) = date_of(c) {
                e["date"] = d;
            }
            Some(e)
        })
        .collect();
    put(&mut r, "priorities", json!(priorities));
    let states: Vec<&str> = latest(b.get("reg:designation-of-states"))
        .into_iter()
        .flat_map(|d| items(d.pointer("/reg:designation-pct/reg:regional/reg:country")))
        .filter_map(text)
        .collect();
    put(&mut r, "designated_states", json!(states));
    let mut lapsed = Map::new();
    for t in latest(b.get("reg:term-of-grant")) {
        for c in items(t.get("reg:lapsed-in-country")) {
            if let (Some(cc), Some(d)) =
                (c.get("reg:country").and_then(text), c.get("reg:date").and_then(text))
            {
                lapsed.insert(cc.into(), json!(d));
            }
        }
    }
    put(&mut r, "lapsed_in", Value::Object(lapsed));
    let ipc: Vec<String> = latest(b.get("reg:classifications-ipcr"))
        .into_iter()
        .flat_map(|g| items(g.get("reg:classification-ipcr")))
        .filter_map(|c| c.get("reg:text").and_then(text))
        .flat_map(|t| t.split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>())
        .filter(|s| !s.is_empty())
        .collect();
    put(&mut r, "ipc", json!(ipc));
    let cpc: Vec<String> = latest(b.get("reg:classifications-cpc"))
        .into_iter()
        .flat_map(|g| items(g.get("reg:classification-cpc")))
        .filter_map(|c| c.get("reg:text").and_then(text).and_then(cpc_symbol))
        .collect();
    put(&mut r, "cpc", json!(cpc));
    let cits: Vec<Value> =
        items(b.pointer("/reg:references-cited/reg:citation")).into_iter().map(citation).collect();
    put(&mut r, "citations", json!(cits));
    if let Some(d) = b.get("reg:dates-rights-effective") {
        put(&mut r, "dates", clean(d));
    }
    const DONE: &[&str] = &[
        "reg:application-reference",
        "reg:publication-reference",
        "reg:invention-title",
        "reg:parties",
        "reg:priority-claims",
        "reg:designation-of-states",
        "reg:term-of-grant",
        "reg:classifications-ipcr",
        "reg:classifications-cpc",
        "reg:references-cited",
        "reg:dates-rights-effective",
    ];
    for (k, x) in b.as_object().into_iter().flatten() {
        if !DONE.contains(&k.as_str()) && !k.starts_with('@') {
            put(&mut r, k.trim_start_matches("reg:"), clean(x));
        }
    }

    let events: Vec<Value> = items(doc.get("reg:events-data"))
        .into_iter()
        .map(|e| e.get("reg:dossier-event").unwrap_or(e))
        .map(|e| {
            let mut o = Map::new();
            if let Some(d) = e.pointer("/reg:event-date/reg:date").and_then(text) {
                o.insert("date".into(), json!(d));
            }
            if let Some(c) = e.get("reg:event-code").and_then(text) {
                o.insert("code".into(), json!(c));
            }
            if let Some(t) = e.get("reg:event-text").and_then(text) {
                o.insert("text".into(), json!(t));
            }
            if let Some(g) = e.pointer("/reg:gazette-reference/reg:gazette-num").and_then(text) {
                o.insert("gazette".into(), json!(g));
            }
            Value::Object(o)
        })
        .collect();
    put(&mut r, "events", json!(events));

    let steps: Vec<Value> = items(doc.pointer("/reg:procedural-data/reg:procedural-step"))
        .into_iter()
        .map(|s| {
            let mut o = Map::new();
            if let Some(c) = s.get("reg:procedural-step-code").and_then(text) {
                o.insert("code".into(), json!(c));
            }
            if let Some(ph) =
                s.get("@procedure-step-phase").and_then(text).filter(|p| *p != "undefined")
            {
                o.insert("phase".into(), json!(ph));
            }
            for t in items(s.get("reg:procedural-step-text")) {
                let kind = t.get("@step-text-type").and_then(Value::as_str).unwrap_or("text");
                let key = if kind == "STEP_DESCRIPTION" {
                    "text".to_string()
                } else {
                    kind.to_lowercase()
                };
                if let Some(x) = text(t) {
                    o.insert(key, json!(x));
                }
            }
            for d in items(s.get("reg:procedural-step-date")) {
                let kind = d
                    .get("@step-date-type")
                    .and_then(Value::as_str)
                    .unwrap_or("date")
                    .to_lowercase();
                if let Some(x) = d.get("reg:date").and_then(text) {
                    o.insert(kind, json!(x));
                }
            }
            for (k, x) in s.as_object().into_iter().flatten() {
                if !matches!(
                    k.as_str(),
                    "reg:procedural-step-code"
                        | "reg:procedural-step-text"
                        | "reg:procedural-step-date"
                ) && !k.starts_with('@')
                {
                    let x = clean(x);
                    if !empty(&x) {
                        o.insert(k.trim_start_matches("reg:").replace('-', "_"), x);
                    }
                }
            }
            Value::Object(o)
        })
        .collect();
    put(&mut r, "procedural_steps", json!(steps));

    // Anything else the document carries (e.g. Unitary Patent data).
    for (k, x) in doc.as_object().into_iter().flatten() {
        if !matches!(
            k.as_str(),
            "reg:bibliographic-data"
                | "reg:ep-patent-statuses"
                | "reg:events-data"
                | "reg:procedural-data"
        ) && !k.starts_with('@')
        {
            put(&mut r, k.trim_start_matches("reg:"), clean(x));
        }
    }
    Value::Object(r)
}

/// A Register result after `biblio::flatten_search` ({query, total, range, hits}) with every hit
/// compacted; for `register_retrieve` (`retrieve`), `{records}` without the search envelope.
pub fn compact(v: &mut Value, retrieve: bool) {
    let Some(Value::Array(hits)) = v.get_mut("hits") else { return };
    let records: Vec<Value> = hits.iter().map(compact_document).collect();
    if retrieve {
        *v = json!({ "records": records });
    } else {
        *hits = records;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/fixtures/ops/{name}", env!("CARGO_MANIFEST_DIR"));
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        crate::biblio::flatten_search(&mut v);
        v
    }

    fn one(name: &str) -> Value {
        let mut v = fixture(name);
        compact(&mut v, true);
        v["records"][0].clone()
    }

    #[test]
    fn biblio_keeps_the_latest_version_of_each_element() {
        let raw = fixture("register_biblio.json").to_string().len();
        let r = one("register_biblio.json");
        assert!(r.to_string().len() * 5 < raw, "{} of {raw}", r.to_string().len());
        assert_eq!(
            (r["application"].clone(), r["filing_date"].clone()),
            (json!("EP17197096"), json!("20171018"))
        );
        assert_eq!(
            r["publications"],
            json!([{"publication": "EP.3346425.A1", "date": "20180711"}, {"publication": "EP.3346425.B1", "date": "20231220"}])
        );
        assert_eq!(
            (r["status"].clone(), r["status_date"].clone()),
            (json!("No opposition filed within time limit"), json!("20241025"))
        );
        assert_eq!(r["title"]["en"], "HARDWARE ACCELERATOR ENGINE AND METHOD");
        assert_eq!(r["applicants"][0], json!({"name": "NordwindChips S.r.l.", "country": "IT"}));
        assert_eq!(r["inventors"].as_array().unwrap().len(), 2);
        // Of three versions of the representatives, the latest only.
        assert_eq!(r["representatives"].as_array().unwrap().len(), 1, "{}", r["representatives"]);
        assert_eq!(r["priorities"][1], json!({"number": "US201715423279", "date": "20170202"}));
        assert_eq!(r["designated_states"].as_array().unwrap().len(), 38);
        // The latest of 15 cumulative lapse snapshots.
        assert_eq!(r["lapsed_in"].as_object().unwrap().len(), 27);
        assert_eq!(r["lapsed_in"]["PT"], "20240422");
        assert_eq!(r["ipc"], json!(["G06N3/063", "G06N3/0464"]));
        assert_eq!(r["cpc"], json!(["G06N3/063", "G06N3/0464"]));
        assert_eq!(r["citations"][0]["patent"], "US2015170021");
        assert!(r["citations"].as_array().unwrap().iter().any(|c| c.get("npl").is_some()));
        assert_eq!(r["dates"]["request-for-examination"], "20190108");
        assert_eq!(r["opposition-data"]["opposition-not-filed"], "20240923");
        assert_eq!(r["language-of-filing"], "en");
        let text = r.to_string();
        for gone in ["@change", "@id", "mixed.layout", "reg:", "ADDRESS", "cdsid"] {
            assert!(!text.contains(gone), "{gone} in {text}");
        }
    }

    #[test]
    fn the_ep_and_pct_applications_keep_their_own_latest_version() {
        let app = |changed: &str, country: &str, n: &str, date: &str| {
            json!({"@change-date": changed, "reg:document-id":
                {"reg:country": country, "reg:doc-number": n, "reg:date": date}})
        };
        let r = compact_document(&json!({"reg:bibliographic-data": {"reg:application-reference": [
            app("20200301", "EP", "17197096", "20171018"),
            app("20190101", "EP", "17197096", "20171017"),
            app("20180711", "WO", "EP2017076543", "20171018")]}}));
        assert_eq!(r["application"], "EP17197096");
        assert_eq!(r["filing_date"], "20171018", "the newest version");
        assert_eq!(r["pct_application"], "WOEP2017076543");
    }

    #[test]
    fn events_and_procedural_steps() {
        let r = one("register_events.json");
        let events = r["events"].as_array().unwrap();
        assert_eq!(events.len(), 41);
        assert_eq!(
            events[0],
            json!({"date": "20260605", "code": "0009250", "text": "Lapse of the patent in a contracting state", "gazette": "2026/28"})
        );
        let r = one("register_procedural_steps.json");
        let steps = r["procedural_steps"].as_array().unwrap();
        assert_eq!(steps.len(), 12);
        let fee = steps.iter().find(|s| s["code"] == "RFEE").unwrap();
        assert_eq!(
            (fee["text"].clone(), fee["year"].clone()),
            (json!("Renewal fee payment"), json!("03"))
        );
        assert!(fee.get("date_of_payment").is_some(), "{fee}");
        assert!(steps.iter().any(|s| s.get("time_limit").is_some()), "{steps:?}");
    }

    #[test]
    fn an_old_withdrawn_application_and_search_hits() {
        let r = one("register_all_old.json");
        assert!(r["application"].as_str().unwrap().starts_with("EP"), "{r}");
        assert!(r.get("events").is_some() && r.get("procedural_steps").is_some(), "{r}");
        assert!(!r.to_string().contains("reg:"), "{r}");

        let mut v = fixture("register_search_biblio.json");
        let raw = v.to_string().len();
        compact(&mut v, false);
        assert_eq!(v["total"].as_u64().map(|t| t > 3), Some(true), "{v}");
        let hits = v["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 3);
        assert!(
            hits.iter().all(|h| h["application"].as_str().is_some_and(|a| a.starts_with("EP"))),
            "{v}"
        );
        assert!(
            hits.iter().any(|h| h.get("pct_application").is_some()),
            "Euro-PCT hits keep their WO number"
        );
        assert!(v.to_string().len() * 3 < raw);
    }

    #[test]
    fn clean_keeps_unknown_elements_without_history() {
        let v = json!({"reg:opposition-data": [
            {"@change-date": "20200101", "reg:opponent": {"reg:addressbook": {"reg:name": "OLD", "reg:address": {"reg:country": "DE"}}}},
            {"@change-date": "20210101", "@change-gazette-num": "2021/01", "reg:opponent": {"reg:addressbook": {"reg:name": "NEW AG", "reg:address": {"reg:address-1": "x", "reg:country": "DE"}}},
             "reg:opposition-date": {"reg:date": "20201231"}}]});
        assert_eq!(
            clean(&v),
            json!({"opposition-data": {"opponent": {"name": "NEW AG", "country": "DE"}, "opposition-date": "20201231"}})
        );
        assert_eq!(
            cpc_symbol("G06N   3/063       20130101 FI20180502BHEP"),
            Some("G06N3/063".into())
        );
        assert_eq!(
            number(
                &json!({"reg:document-id": {"reg:country": "EP", "reg:doc-number": "3346425", "reg:kind": "B1"}})
            ),
            Some("EP.3346425.B1".into())
        );
        assert_eq!(
            number(
                &json!({"reg:document-id": {"reg:country": "WO", "reg:doc-number": "WO2005CA01380"}})
            ),
            Some("WO2005CA01380".into())
        );
    }
}
