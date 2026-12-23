//! Compact rendering of INPADOC family members for the `family` and `legal` tools.
//!
//! OPS returns each family member as about 800 characters of JSON: its publication in docdb and
//! epodoc form, its application with internal ids, and every priority claim in full, although
//! most members of a family claim the same priorities. A family of 40 members took about 35,000
//! characters before any biblio or legal data.
//!
//! [`compact`] rewrites every `ops:patent-family` to:
//!
//! ```json
//! {
//!   "@total-result-count": "42",
//!   "summary": {
//!     "members": 42,
//!     "applications": 23,
//!     "granted_in": ["CN", "EP", "US"],
//!     "by_country": {"CN": {"A": 5, "B": 5, "U": 4}, "EP": {"A1": 5, "B1": 5}, "US": {"A1": 10, "B2": 9}},
//!     "utility_models_in": ["CN"]
//!   },
//!   "priorities": [{"number": "US.201715423284.A", "date": "20170202"}, …],
//!   "ops:family-member": [
//!     {"publication": "EP.3346427.A1", "publication_date": "20180711",
//!      "application": {"number": "EP.17197155.A", "date": "20171018"},
//!      "family_id": "60268182", "representative": true,
//!      "priorities": ["US.201715423284.A", "IN.201711000422.A"]},
//!     …
//!   ]
//! }
//! ```
//!
//! Each member lists the numbers of the priorities it claims; their dates are given once, in the
//! family's `priorities`. A claim OPS marks as not active is listed in `inactive_priorities`.
//! `summary.by_country` counts the members per country and kind code (in most offices a B kind
//! is a granted patent and an A kind an application). `summary.granted_in` lists the countries
//! with a granted patent among the members (see [`is_grant`]), so a client need
//! not read kind codes office by office; it says nothing of whether the patent is still in force.
//! `summary.utility_models_in` lists the countries with a utility model (U or Y kind), when any. The member list is always an array, and a
//! member's biblio record (`exchange-document`) and legal events (`ops:legal`) are kept beside
//! these fields. Call it after `tools::simplify`.
//!
//! [`flatten`] then lifts a `family` or `legal` result out of OPS's envelope
//! (`ops:world-patent-data/ops:patent-family`), like the search tools' results:
//!
//! ```json
//! {"number": "EP.3346425.A1", "family_id": "60190579", "total": 42,
//!  "granted_as": ["EP.3346425.B1"], "summary": {…}, "priorities": […], "members": […]}
//! ```
//!
//! `number` is the publication asked for, and `granted_as` the granted publications of its own
//! application (absent when it has none). In each member, `ops:legal` becomes `legal` and
//! `exchange-document` (the biblio record) becomes `biblio`. A `legal` result keeps only
//! `number`, `family_id` and `members`: its members are the publications asked for, not the
//! family, so a summary of them would mislead.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Rewrite every `ops:patent-family` in `v` in place.
pub fn compact(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "ops:patent-family" {
                    compact_family(child);
                } else {
                    compact(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(compact),
        _ => {}
    }
}

/// One `ops:patent-family` made compact: its members (see `compact_member`), the family's
/// priorities once rather than per member, and a summary of countries, kinds and applications.
fn compact_family(family: &mut Value) {
    let Value::Object(fam) = family else { return };
    let members: Vec<Value> = match fam.remove("ops:family-member") {
        Some(Value::Array(a)) => a,
        Some(Value::Null) | None => vec![],
        Some(one) => vec![one],
    };
    let mut priorities: Vec<(String, Option<String>)> = Vec::new();
    let mut by_country: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut applications = BTreeSet::new();
    let members: Vec<Value> = members
        .into_iter()
        .map(|m| {
            let m = compact_member(m, &mut priorities);
            if let Some(p) = m.get("publication").and_then(Value::as_str) {
                let mut parts = p.split('.');
                if let (Some(c), Some(_), Some(k)) = (parts.next(), parts.next(), parts.next()) {
                    *by_country
                        .entry(c.to_string())
                        .or_default()
                        .entry(k.to_string())
                        .or_default() += 1;
                }
            }
            if let Some(a) =
                m.get("application").and_then(|a| a.get("number")).and_then(Value::as_str)
            {
                applications.insert(a.to_string());
            }
            m
        })
        .collect();
    if !members.is_empty() {
        let mut summary = json!({
            "members": members.len(),
            "applications": applications.len(),
            "granted_in": countries_with(&by_country, is_grant),
            "by_country": by_country,
        });
        let utility = countries_with(&by_country, is_utility_model);
        if !utility.is_empty() {
            summary["utility_models_in"] = json!(utility);
        }
        fam.insert("summary".into(), summary);
    }
    if !priorities.is_empty() {
        let list: Vec<Value> = priorities
            .into_iter()
            .map(|(n, d)| match d {
                Some(d) => json!({ "number": n, "date": d }),
                None => json!({ "number": n }),
            })
            .collect();
        fam.insert("priorities".into(), Value::Array(list));
    }
    fam.insert("ops:family-member".into(), Value::Array(members));
}

/// A member's publication and application numbers (docdb), for [`granted_as`].
pub type Filing = (String, String);

/// The publication and application of each member (after [`compact`]) that has both.
pub fn filings(members: &[Value]) -> Vec<Filing> {
    members
        .iter()
        .filter_map(|m| {
            let p = m.get("publication")?.as_str()?;
            let a = m.get("application")?.get("number")?.as_str()?;
            Some((p.to_string(), a.to_string()))
        })
        .collect()
}

/// The granted publications (see [`is_grant`]) filed under the same application as the
/// publication `asked` (with or without kind code, docdb or epodoc), in member order: e.g.
/// EP.3346425.B1 for EP3346425A1. Empty when `asked` is not a member or its application has no
/// grant yet.
pub fn granted_as(filings: &[Filing], asked: &str) -> Vec<String> {
    let want = crate::tools::number_key(asked);
    let is_asked = |p: &str| {
        crate::tools::number_key(p) == want
            || p.rsplit_once('.').is_some_and(|(n, _)| crate::tools::number_key(n) == want)
    };
    let apps: BTreeSet<&str> =
        filings.iter().filter(|(p, _)| is_asked(p)).map(|(_, a)| a.as_str()).collect();
    filings
        .iter()
        .filter(|(p, a)| {
            let mut parts = p.split('.');
            apps.contains(a.as_str())
                && matches!((parts.next(), parts.next(), parts.next()), (Some(c), Some(_), Some(k)) if is_grant(c, k))
        })
        .map(|(p, _)| p.clone())
        .collect()
}

/// Lift a `family` (`legal == false`) or `legal` result, after [`compact`], out of OPS's
/// envelope (see the module documentation). Anything else is left as it is.
pub fn flatten(v: &mut Value, legal: bool) {
    let Some(Value::Object(mut fam)) = v
        .get_mut("ops:world-patent-data")
        .and_then(|w| w.get_mut("ops:patent-family"))
        .map(Value::take)
    else {
        return;
    };
    let mut members = match fam.remove("ops:family-member") {
        Some(Value::Array(a)) => a,
        _ => vec![],
    };
    for m in &mut members {
        if let Value::Object(m) = m {
            if let Some(l) = m.remove("ops:legal") {
                m.insert("legal".into(), l);
            }
            if let Some(b) = m.remove("exchange-document") {
                m.insert("biblio".into(), b);
            }
        }
    }
    let mut out = Map::new();
    // The number asked for: `ops:publication-reference` (or the application or priority one).
    let asked = fam
        .iter()
        .find(|(k, _)| k.starts_with("ops:") && k.ends_with("-reference"))
        .and_then(|(_, r)| docdb(r))
        .map(|(n, _)| n);
    if let Some(n) = &asked {
        out.insert("number".into(), json!(n));
    }
    if let Some(f) = members.iter().find_map(|m| m.get("family_id").cloned()) {
        out.insert("family_id".into(), f);
    }
    if !legal {
        if let Some(t) = fam
            .get("@total-result-count")
            .and_then(Value::as_str)
            .and_then(|t| t.trim().parse::<u64>().ok())
        {
            out.insert("total".into(), json!(t));
        }
        if let Some(n) = &asked {
            let granted = granted_as(&filings(&members), n);
            if !granted.is_empty() {
                out.insert("granted_as".into(), json!(granted));
            }
        }
        for k in ["summary", "priorities"] {
            if let Some(x) = fam.remove(k) {
                out.insert(k.into(), x);
            }
        }
    }
    out.insert("members".into(), Value::Array(members));
    *v = Value::Object(out);
}

/// A kind code of a granted patent: B in nearly every office (US B1/B2, EP B1, CN B, JP B2, KR B1,
/// FR B1, …); C in those that publish or published grants as C (CA C, RU C1/C2, DE C1/C2 before
/// 2004, CN C before 2010, UA C2, SE C, …), but not WO C (a corrected application) or US C (a
/// reexamination certificate); and US A, the kind of US grants until 2001, when applications were
/// not published. Whether the patent is still in force is not known from the kind code (see the
/// `legal` tool).
pub fn is_grant(country: &str, kind: &str) -> bool {
    match kind.as_bytes().first() {
        Some(b'B') => true,
        Some(b'C') => !matches!(country, "WO" | "US"),
        Some(b'A') => country == "US" && kind == "A",
        _ => false,
    }
}

/// A kind code of a utility model (CN U, DE U1, JP U, older CN/JP Y), which is not a patent.
fn is_utility_model(_country: &str, kind: &str) -> bool {
    kind.starts_with('U') || kind.starts_with('Y')
}

/// The countries (in order) with at least one member of a kind `pred` accepts.
fn countries_with(
    by_country: &BTreeMap<String, BTreeMap<String, u64>>,
    pred: fn(&str, &str) -> bool,
) -> Vec<String> {
    by_country
        .iter()
        .filter(|(c, kinds)| kinds.keys().any(|k| pred(c, k)))
        .map(|(c, _)| c.clone())
        .collect()
}

/// One member; its priority claims are added to `priorities` (number, date) in first-seen order.
fn compact_member(m: Value, priorities: &mut Vec<(String, Option<String>)>) -> Value {
    let Value::Object(mut src) = m else { return m };
    // Not a member as expected: leave it alone.
    if !src.contains_key("publication-reference") {
        return Value::Object(src);
    }
    let mut out = Map::new();
    if let Some((num, date)) = src.remove("publication-reference").as_ref().and_then(docdb) {
        out.insert("publication".into(), json!(num));
        if let Some(d) = date {
            out.insert("publication_date".into(), json!(d));
        }
    }
    if let Some(a) = src.remove("application-reference") {
        if let Some((num, date)) = docdb(&a) {
            let mut app = Map::new();
            app.insert("number".into(), json!(num));
            if let Some(d) = date {
                app.insert("date".into(), json!(d));
            }
            out.insert("application".into(), Value::Object(app));
        }
        if a.get("@is-representative").and_then(Value::as_str) == Some("YES") {
            out.insert("representative".into(), json!(true));
        }
    }
    if let Some(f) = src.remove("@family-id") {
        out.insert("family_id".into(), f);
    }
    if let Some(claims) = src.remove("priority-claim") {
        let (mut active, mut inactive) = (vec![], vec![]);
        for c in items(&claims) {
            let Some((num, date)) = docdb(c) else { continue };
            match priorities.iter_mut().find(|(n, _)| *n == num) {
                Some(entry) if entry.1.is_none() => entry.1 = date,
                Some(_) => {}
                None => priorities.push((num.clone(), date)),
            }
            if c.get("priority-active-indicator").and_then(Value::as_str) == Some("NO") {
                inactive.push(json!(num));
            } else {
                active.push(json!(num));
            }
        }
        if !active.is_empty() {
            out.insert("priorities".into(), Value::Array(active));
        }
        if !inactive.is_empty() {
            out.insert("inactive_priorities".into(), Value::Array(inactive));
        }
    }
    // Biblio record, legal events and anything unknown, as they are.
    for (k, v) in src {
        out.entry(k).or_insert(v);
    }
    Value::Object(out)
}

/// The items of a field that OPS sends as one object or as a list of them.
fn items(v: &Value) -> impl Iterator<Item = &Value> {
    let slice: &[Value] = match v {
        Value::Array(a) => a,
        x => std::slice::from_ref(x),
    };
    slice.iter()
}

/// The docdb number ("EP.3346427.A1") and date of a node holding `document-id`s; falls back to
/// epodoc, then original, when there is no docdb form.
fn docdb(node: &Value) -> Option<(String, Option<String>)> {
    let ids: Vec<&Value> = items(node.get("document-id")?).collect();
    let s = |d: &Value, k: &str| {
        d.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
    };
    let date = ids.iter().find_map(|d| s(d, "date"));
    let of = |t: &str| {
        ids.iter().find(|d| d.get("@document-id-type").and_then(Value::as_str) == Some(t)).copied()
    };
    if let Some(d) = of("docdb") {
        let parts: Vec<String> =
            ["country", "doc-number", "kind"].iter().filter_map(|k| s(d, k)).collect();
        if !parts.is_empty() {
            return Some((parts.join("."), date));
        }
    }
    let n = of("epodoc").or_else(|| of("original")).and_then(|d| s(d, "doc-number"))?;
    Some((n, date))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(t: &str, c: &str, n: &str, k: &str, date: &str) -> Value {
        json!({"@document-id-type": t, "country": c, "doc-number": n, "kind": k, "date": date})
    }

    /// A member as OPS sends it (after `simplify`), from the family of EP3346427.
    fn member(pub_cc: &str, pub_no: &str, kind: &str, app_no: &str, representative: bool) -> Value {
        let mut app = json!({"@doc-id": "484979494", "document-id": id("docdb", pub_cc, app_no, "A", "20171018")});
        if representative {
            app["@is-representative"] = json!("YES");
        }
        json!({
            "@family-id": "60268182",
            "application-reference": app,
            "priority-claim": [
                {"@kind": "national", "@sequence": "1", "document-id": id("docdb", "US", "201715423284", "A", "20170202"),
                 "priority-active-indicator": "YES"},
                {"@kind": "national", "@sequence": "2", "document-id": id("docdb", "IN", "201711000422", "A", "20170104"),
                 "priority-active-indicator": "NO"}],
            "publication-reference": {"document-id": [
                id("docdb", pub_cc, pub_no, kind, "20180711"),
                {"@document-id-type": "epodoc", "date": "20180711", "doc-number": format!("{pub_cc}{pub_no}")}]}
        })
    }

    #[test]
    fn compacts_members_and_summarises() {
        let mut v = json!({"ops:world-patent-data": {"ops:patent-family": {
            "@legal": "false", "@total-result-count": "3",
            "ops:family-member": [
                member("EP", "3346427", "A1", "17197155", true),
                member("EP", "3346427", "B1", "17197155", true),
                member("US", "2018189229", "A1", "201715423284", false)]}}});
        compact(&mut v);
        assert_eq!(
            v,
            json!({"ops:world-patent-data": {"ops:patent-family": {
                "@legal": "false", "@total-result-count": "3",
                "summary": {"members": 3, "applications": 2, "granted_in": ["EP"],
                    "by_country": {"EP": {"A1": 1, "B1": 1}, "US": {"A1": 1}}},
                "priorities": [{"number": "US.201715423284.A", "date": "20170202"}, {"number": "IN.201711000422.A", "date": "20170104"}],
                "ops:family-member": [
                    {"publication": "EP.3346427.A1", "publication_date": "20180711",
                     "application": {"number": "EP.17197155.A", "date": "20171018"}, "representative": true,
                     "family_id": "60268182", "priorities": ["US.201715423284.A"], "inactive_priorities": ["IN.201711000422.A"]},
                    {"publication": "EP.3346427.B1", "publication_date": "20180711",
                     "application": {"number": "EP.17197155.A", "date": "20171018"}, "representative": true,
                     "family_id": "60268182", "priorities": ["US.201715423284.A"], "inactive_priorities": ["IN.201711000422.A"]},
                    {"publication": "US.2018189229.A1", "publication_date": "20180711",
                     "application": {"number": "US.201715423284.A", "date": "20171018"},
                     "family_id": "60268182", "priorities": ["US.201715423284.A"], "inactive_priorities": ["IN.201711000422.A"]}]
            }}})
        );
    }

    #[test]
    fn lists_grants_and_utility_models_by_country() {
        let mut v = json!({"ops:patent-family": {"ops:family-member": [
            member("CN", "108268940", "A", "1", false), member("CN", "108268940", "B", "1", false),
            member("CN", "207517054", "U", "2", false), member("DE", "19500001", "C2", "3", false),
            member("JP", "2019001", "A", "4", false), member("US", "10402527", "B2", "5", false)]}});
        compact(&mut v);
        let s = &v["ops:patent-family"]["summary"];
        assert_eq!(s["granted_in"], json!(["CN", "DE", "US"]));
        assert_eq!(s["utility_models_in"], json!(["CN"]));
        // C kinds are grants in most offices that use them, and so is US A; not WO C nor US C.
        let mut v = json!({"ops:patent-family": {"ops:family-member": [
            member("CA", "2345678", "C", "1", false), member("RU", "2412345", "C2", "2", false),
            member("US", "5948554", "A", "3", false), member("WO", "2001012345", "C1", "4", false),
            member("AU", "200012345", "A", "5", false)]}});
        compact(&mut v);
        let s = &v["ops:patent-family"]["summary"];
        assert_eq!(s["granted_in"], json!(["CA", "RU", "US"]));
        assert!(!is_grant("US", "C1") && !is_grant("US", "A1") && !is_grant("EP", "A"));
        // No grant yet: an empty list, and no utility-model entry.
        let mut v = json!({"ops:patent-family": {"ops:family-member": [member("EP", "1", "A1", "2", false)]}});
        compact(&mut v);
        assert_eq!(v["ops:patent-family"]["summary"]["granted_in"], json!([]));
        assert!(v["ops:patent-family"]["summary"].get("utility_models_in").is_none());
    }

    #[test]
    fn is_much_smaller() {
        let members: Vec<Value> = (0..40)
            .map(|i| {
                member("CN", &format!("1082689{i:02}"), "A", &format!("2017109092{i:02}"), false)
            })
            .collect();
        let mut v = json!({"ops:patent-family": {"ops:family-member": members}});
        let before = v.to_string().len();
        compact(&mut v);
        let after = v.to_string().len();
        assert!(after * 3 < before, "{before} -> {after}");
    }

    #[test]
    fn keeps_records_and_events_and_wraps_a_single_member() {
        let mut m = member("EP", "1", "A1", "2", false);
        m["exchange-document"] = json!({"publication": "EP.1.A1"});
        m["ops:legal"] = json!([{"code": "17Q"}]);
        let mut v = json!({"ops:patent-family": {"ops:family-member": m}});
        compact(&mut v);
        let members = v["ops:patent-family"]["ops:family-member"].as_array().expect("an array");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0]["publication"], "EP.1.A1");
        assert_eq!(members[0]["exchange-document"], json!({"publication": "EP.1.A1"}));
        assert_eq!(members[0]["ops:legal"], json!([{"code": "17Q"}]));
    }

    fn envelope(members: Vec<Value>) -> Value {
        json!({"ops:world-patent-data": {"ops:patent-family": {
            "@legal": "false", "@total-result-count": members.len().to_string(),
            "ops:publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": "1", "kind": "A1"}},
            "ops:family-member": members}}})
    }

    #[test]
    fn flattens_a_family_and_names_the_grants_of_the_number_asked() {
        // EP.1.A1 and EP.1.B1 share application 2; US.11.B2 is another application.
        let mut v = envelope(vec![
            member("EP", "1", "A1", "2", true),
            member("EP", "1", "B1", "2", false),
            member("US", "11", "B2", "3", false),
        ]);
        compact(&mut v);
        flatten(&mut v, false);
        assert_eq!(v["number"], "EP.1.A1");
        assert_eq!(v["family_id"], "60268182");
        assert_eq!(v["total"], 3);
        assert_eq!(v["granted_as"], json!(["EP.1.B1"]));
        assert_eq!(v["summary"]["granted_in"], json!(["EP", "US"]));
        assert_eq!(v["members"].as_array().unwrap().len(), 3);
        assert!(v.get("ops:world-patent-data").is_none() && v.get("@legal").is_none(), "{v}");
    }

    #[test]
    fn flattens_legal_results_without_a_family_summary() {
        let mut m = member("EP", "1", "B1", "2", false);
        m["ops:legal"] = json!([{"code": "PGFP"}]);
        m["exchange-document"] = json!({"title": "x"});
        let mut v = envelope(vec![m]);
        compact(&mut v);
        flatten(&mut v, true);
        assert_eq!(v["number"], "EP.1.A1");
        assert!(
            v.get("summary").is_none() && v.get("total").is_none() && v.get("granted_as").is_none(),
            "{v}"
        );
        assert_eq!(v["members"][0]["legal"], json!([{"code": "PGFP"}]));
        assert_eq!(v["members"][0]["biblio"], json!({"title": "x"}));
        assert!(v["members"][0].get("ops:legal").is_none());
        // Not a family: left alone.
        let mut other = json!({"ops:world-patent-data": {"exchange-documents": {}}});
        let before = other.clone();
        flatten(&mut other, false);
        assert_eq!(other, before);
    }

    #[test]
    fn granted_as_follows_the_application_of_the_number_asked() {
        let f = |p: &str, a: &str| (p.to_string(), a.to_string());
        let filings = vec![
            f("US.2013279762.A1", "US.1.A"),
            f("US.9569695.B2", "US.1.A"),
            f("US.9600744.B2", "US.2.A"),
            f("DE.5.C2", "DE.5.A"),
            f("DE.5.A1", "DE.5.A"),
        ];
        assert_eq!(granted_as(&filings, "US.2013279762.A1"), vec!["US.9569695.B2"]);
        assert_eq!(
            granted_as(&filings, "US2013279762"),
            vec!["US.9569695.B2"],
            "epodoc without kind"
        );
        assert_eq!(
            granted_as(&filings, "US.9569695.B2"),
            vec!["US.9569695.B2"],
            "a grant names itself"
        );
        assert_eq!(granted_as(&filings, "DE5A1"), vec!["DE.5.C2"], "C kind in Germany");
        assert!(granted_as(&filings, "EP.9.A1").is_empty(), "not a member");
    }

    #[test]
    fn leaves_other_documents_alone() {
        let mut v =
            json!({"ops:biblio-search": {"ops:search-result": {"ops:publication-reference": []}}});
        let before = v.clone();
        compact(&mut v);
        assert_eq!(v, before);
        // A member without a publication reference is kept as it came.
        let mut v = json!({"ops:patent-family": {"ops:family-member": [{"x": 1}]}});
        compact(&mut v);
        assert_eq!(v["ops:patent-family"]["ops:family-member"], json!([{"x": 1}]));
    }
}
