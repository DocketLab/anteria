//! Estimated end of term of a family member's right, for the `legal` and `family` tools.
//!
//! [`estimate`] gives each member with legal events (one per application in a family: OPS
//! attaches the events to one of its publications) an `expiry_estimate`, computed here from the
//! data already fetched, at no quota cost:
//!
//! ```json
//! "expiry_estimate": {
//!   "date": "20220705",
//!   "rule": "20 years from the international filing date 20020705 (US.0221349.W)",
//!   "term_ended": true,
//!   "lapsed_before": ["MC"],
//!   "spc_in": ["AT", "BE", "DE", "FR", …],
//!   "not_included": "US patent term adjustment …"
//! }
//! ```
//!
//! - **`date`, `rule`:** 20 years from the filing date that starts the term. That is the member's
//!   own filing date (an EP divisional already carries its parent's date in DOCDB, and an EP
//!   application from a PCT the international filing date), or, where DOCDB gives the date of
//!   entry into the national phase, the international filing date of the PCT application it
//!   entered from: the latest priority of kind `W`, active or not. An earlier `W` is a PCT whose
//!   priority was claimed, which does not start the term. A US application's term runs from the earliest US non-provisional or PCT
//!   application it continues or divides from (35 U.S.C. 154(a)(2)): DOCDB lists those parents as
//!   priorities, mostly marked inactive, and the chain is followed through the family's members.
//!   A US application filed before 8 June 1995 gets the longer of 17 years from grant and 20 from
//!   filing. Provisional applications and Paris priorities do not count.
//! - **`term_ended`:** `date` is past (extensions aside).
//! - **`lapsed_before`:** countries whose latest fee or lapse event (see `crate::legal`) is a lapse
//!   effective more than a month before `date`: the right ended there early. A lapse near `date` is
//!   the end of term itself.
//! - **`ended_early`:** the office's latest status event (`status.office_status`) when it says the
//!   application or patent was withdrawn, refused, revoked or abandoned, or lapsed for non-payment.
//! - **`spc_in`:** countries with supplementary protection certificate events. An SPC extends the
//!   right for one product by up to 5 years (5.5 with a paediatric extension); its end date is not
//!   computed.
//! - **`extension_events`:** other events naming a term extension (e.g. a JP or US patent term
//!   extension), as "date: description".
//! - **`not_included`** (US, filed from 8 June 1995): the patent term adjustment, which OPS does not
//!   have (often hundreds of days; printed on the grant), term extensions and terminal disclaimers.
//!
//! Utility models, designs, SPC certificates (kind I), US reissues and WO publications get no
//! estimate. National rules for applications filed before TRIPS (1995) are not modelled outside the
//! US.

use chrono::{Datelike, NaiveDate};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::legal::Outcome;

/// Filing dates, priority chains and grant dates of a family's applications, by docdb number.
#[derive(Default)]
pub struct Family {
    /// Application or priority number -> its filing date.
    dates: HashMap<String, String>,
    /// Application number -> the numbers of every priority its members claim (active or not).
    parents: HashMap<String, Vec<String>>,
    /// Application number -> publication date of its earliest grant.
    grants: HashMap<String, String>,
}

impl Family {
    /// From a compacted family: its `priorities` ([{number, date}]) and its members.
    pub fn new(priorities: Option<&Value>, members: &[Value]) -> Self {
        let mut f = Family::default();
        for p in priorities.and_then(Value::as_array).into_iter().flatten() {
            if let (Some(n), Some(d)) = (p["number"].as_str(), p["date"].as_str()) {
                f.dates.insert(n.to_string(), d.to_string());
            }
        }
        for m in members {
            let Some(app) = m["application"]["number"].as_str() else { continue };
            if let Some(d) = m["application"]["date"].as_str() {
                f.dates.insert(app.to_string(), d.to_string());
            }
            let parents = f.parents.entry(app.to_string()).or_default();
            for key in ["priorities", "inactive_priorities"] {
                for p in m[key].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if p != app && !parents.iter().any(|x| x == p) {
                        parents.push(p.to_string());
                    }
                }
            }
            if let (Some(pub_no), Some(pub_date)) =
                (m["publication"].as_str(), m["publication_date"].as_str())
            {
                if is_grant_publication(pub_no) {
                    let g = f.grants.entry(app.to_string()).or_insert_with(|| pub_date.to_string());
                    if pub_date < g.as_str() {
                        *g = pub_date.to_string();
                    }
                }
            }
        }
        f
    }

    /// The date that starts the term of `app` (filed in `country`), and where it comes from.
    fn start(&self, app: &str, country: &str) -> Option<(String, Start)> {
        self.start_from(app, country, &mut HashSet::new())
    }

    /// [`Family::start`], with `seen` the applications already visited, so that a loop of parents in
    /// OPS data cannot recurse forever. The PCT application entered from counts for every country
    /// (see [`Family::entered_from`]); a US continuation's term starts at its earliest US
    /// parent's filing.
    fn start_from(
        &self,
        app: &str,
        country: &str,
        seen: &mut HashSet<String>,
    ) -> Option<(String, Start)> {
        if !seen.insert(app.to_string()) {
            return None;
        }
        let mut best = self.dates.get(app).map(|d| (d.clone(), Start::Own));
        let mut consider = |date: String, from: Start| {
            if best.as_ref().is_none_or(|(d, _)| date < *d) {
                best = Some((date, from));
            }
        };
        if let Some((n, d)) = self.entered_from(app) {
            consider(d.clone(), Start::Pct(n.clone()));
        }
        for p in self.parents.get(app).into_iter().flatten() {
            let (pc, kind) =
                (p.split('.').next().unwrap_or(""), p.rsplit('.').next().unwrap_or(""));
            if country == "US" && pc == "US" && kind == "A" {
                if let Some((d, from)) = self.start_from(p, "US", seen) {
                    let from = if from == Start::Own { Start::Parent(p.clone()) } else { from };
                    consider(d, from);
                }
            }
        }
        best
    }

    /// The PCT application `app` entered the national phase from, with its international filing
    /// date, when `app`'s own date is not that date already.
    ///
    /// DOCDB lists as `W` priorities both that PCT and any PCT whose priority it claims (a PCT
    /// may claim the priority of an earlier one, filed up to a year before). The one entered from
    /// is the latest of them. An EP application always carries the international filing date, so a
    /// `W` of an earlier date is a priority: it is not looked for.
    fn entered_from(&self, app: &str) -> Option<(&String, &String)> {
        if app.starts_with("EP.") {
            return None;
        }
        let own = self.dates.get(app);
        self.parents
            .get(app)?
            .iter()
            .filter(|p| p.ends_with(".W"))
            .filter_map(|p| self.dates.get(p).map(|d| (p, d)))
            .filter(|(_, d)| own.is_none_or(|o| *d <= o))
            .max_by_key(|(_, d)| *d)
    }
}

/// Where the date that starts a term comes from.
#[derive(Clone, PartialEq, Debug)]
enum Start {
    /// The member's own filing date.
    Own,
    /// The international filing date of this PCT application.
    Pct(String),
    /// The filing date of this earlier US application.
    Parent(String),
}

/// Whether a docdb publication number is that of a grant (see `crate::family::is_grant`).
fn is_grant_publication(publication: &str) -> bool {
    let mut parts = publication.split('.');
    let (Some(c), Some(_), Some(k)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    crate::family::is_grant(c, k)
}

/// No term to estimate: utility models (U, Y), designs (S), SPC certificates (I), US reissues
/// (E), and WO publications.
fn has_no_term(country: &str, kind: &str) -> bool {
    country == "WO"
        || kind.starts_with(['U', 'Y', 'S', 'I'])
        || (country == "US" && kind.starts_with('E'))
}

/// `date` (YYYYMMDD) plus `years`; 29 February becomes 28 February in a common year.
fn add_years(date: &str, years: i32) -> Option<String> {
    let d = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let y = d.year() + years;
    let out = NaiveDate::from_ymd_opt(y, d.month(), d.day())
        .or_else(|| NaiveDate::from_ymd_opt(y, d.month(), 28))?;
    Some(out.format("%Y%m%d").to_string())
}

/// `date` (YYYYMMDD) minus `days`.
fn minus_days(date: &str, days: u64) -> Option<String> {
    let d = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    Some((d - chrono::Days::new(days)).format("%Y%m%d").to_string())
}

/// US applications filed before this date keep the longer of 17 years from grant and 20 years
/// from filing (Uruguay Round Agreements Act).
const US_URAA: &str = "19950608";

/// Words of an office status (`status.office_status`) saying the right ended before its term.
const ENDED: &[&str] = &[
    "WITHDRAWN",
    "REFUSED",
    "REVOKED",
    "ABANDONED",
    "NONPAYMENT",
    "NON-PAYMENT",
    "FAILURE TO PAY",
];

/// The `expiry_estimate` of `member` (compacted, see the module documentation), or `None` when it
/// has no term to estimate. `outcomes` is its per-country fee or lapse outcome, `office_status`
/// its office's latest status line, and `today` YYYYMMDD.
pub fn estimate(
    member: &Value,
    family: &Family,
    events: &[Value],
    outcomes: &BTreeMap<String, Outcome>,
    office_status: Option<&str>,
    today: &str,
) -> Option<Value> {
    let publication = member["publication"].as_str()?;
    let mut parts = publication.split('.');
    let (country, _, kind) = (parts.next()?, parts.next()?, parts.next()?);
    if has_no_term(country, kind) {
        return None;
    }
    let app = member["application"]["number"].as_str()?;
    let filed = member["application"]["date"].as_str()?;
    let (start, from) =
        family.start(app, country).unwrap_or_else(|| (filed.to_string(), Start::Own));
    let twenty = add_years(&start, 20)?;
    let source = match &from {
        Start::Own => format!("the filing date {start}"),
        Start::Pct(n) => format!("the international filing date {start} ({n})"),
        Start::Parent(n) => format!("{start}, filing date of the earlier application {n}"),
    };
    let mut out = Map::new();
    let us_old = country == "US" && filed < US_URAA;
    let grant = family.grants.get(app).cloned().or_else(|| {
        member["publication_date"]
            .as_str()
            .filter(|_| is_grant_publication(publication))
            .map(str::to_string)
    });
    let (date, rule) = match (us_old, grant.as_deref().and_then(|g| add_years(g, 17).map(|s| (g, s)))) {
        (true, Some((g, seventeen))) if seventeen > twenty => (
            seventeen,
            format!("17 years from the grant {g} (filed before 8 June 1995: the longer of 17 years from grant and 20 years from {source})"),
        ),
        (true, Some(_)) => (twenty, format!("20 years from {source} (filed before 8 June 1995: the longer of that and 17 years from grant)")),
        (true, None) => (twenty, format!("20 years from {source}, or 17 years from grant if later (filed before 8 June 1995; grant date not in the data)")),
        (false, _) => (twenty, format!("20 years from {source}")),
    };
    out.insert("date".into(), json!(date));
    out.insert("rule".into(), json!(rule));
    if date.as_str() < today {
        out.insert("term_ended".into(), json!(true));
    }
    let margin = minus_days(&date, 31).unwrap_or_else(|| date.clone());
    let early: Vec<&String> = outcomes
        .iter()
        .filter(|(_, o)| o.lapsed && !o.effective.is_empty() && o.effective < margin)
        .map(|(c, _)| c)
        .collect();
    if !early.is_empty() {
        out.insert("lapsed_before".into(), json!(early));
    }
    if let Some(s) = office_status.filter(|s| {
        let up = s.to_uppercase();
        ENDED.iter().any(|w| up.contains(w))
    }) {
        out.insert("ended_early".into(), json!(s));
    }
    let (spc, extensions) = extensions(country, events);
    if !spc.is_empty() {
        out.insert("spc_in".into(), json!(spc));
    }
    if !extensions.is_empty() {
        out.insert("extension_events".into(), json!(extensions));
    }
    if country == "US" && !us_old {
        out.insert(
            "not_included".into(),
            json!("patent term adjustment (35 U.S.C. 154(b), often hundreds of days; OPS does not have it, the grant states it), patent term extension (35 U.S.C. 156) and terminal disclaimers"),
        );
    }
    Some(Value::Object(out))
}

/// Phrases of an event naming an extension of the patent's term.
const EXTENSION: &[&str] = &[
    "TERM EXTENSION",
    "EXTENSION OF TERM",
    "EXTENSION OF THE TERM",
    "EXTENSION OF PATENT TERM",
    "EXTENSION OF THE DURATION",
];

/// Most extension events listed.
const MAX_EXTENSION_EVENTS: usize = 5;

/// The countries with SPC events, and the other term-extension events as "date: description".
fn extensions(country: &str, events: &[Value]) -> (BTreeSet<String>, Vec<String>) {
    let (mut spc, mut other) = (BTreeSet::new(), vec![]);
    for e in events {
        let details = &e["details"];
        if details.get("SPC Suppl Protection Certif").is_some() {
            spc.insert(details["Ref Country Code"].as_str().unwrap_or(country).to_string());
            continue;
        }
        let desc = e["desc"].as_str().unwrap_or("");
        let text = details["Free Format Text"].as_str().unwrap_or("");
        let up = format!("{desc} {text}").to_uppercase();
        if other.len() < MAX_EXTENSION_EVENTS && EXTENSION.iter().any(|w| up.contains(w)) {
            let date = e["gazette_date"].as_str().unwrap_or("").replace('-', "");
            let line = if text.is_empty() {
                desc.to_lowercase()
            } else {
                format!("{desc}: {text}").to_lowercase()
            };
            other.push(format!("{date}: {line}"));
        }
    }
    (spc, other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(
        publication: &str,
        pub_date: &str,
        app: &str,
        filed: &str,
        inactive: &[&str],
    ) -> Value {
        json!({"publication": publication, "publication_date": pub_date,
               "application": {"number": app, "date": filed},
               "priorities": ["US.30347401.P"], "inactive_priorities": inactive})
    }

    fn est(m: &Value, fam: &Family) -> Value {
        estimate(m, fam, &[], &BTreeMap::new(), None, "20261127").unwrap()
    }

    #[test]
    fn ep_from_its_filing_date_and_us_through_its_parents() {
        // From the sitagliptin family (EP1412357): the EP and the US national phase from
        // PCT US.0221349.W, and US continuations whose own lists stop short of the PCT.
        let members = vec![
            member("EP.1412357.B1", "20060322", "EP.02749813.A", "20020705", &["US.0221349.W"]),
            member(
                "US.7125873.B2",
                "20061024",
                "US.48135303.A",
                "20031219",
                &["US.0221349.W", "US.48135303.A"],
            ),
            member(
                "US.2013217695.A1",
                "20130822",
                "US.201313847646.A",
                "20130320",
                &["US.48135303.A", "US.201313847646.A"],
            ),
            member("US.6699871.B2", "20040302", "US.18960302.A", "20020705", &["US.18960302.A"]),
        ];
        let prios = json!([{"number": "US.0221349.W", "date": "20020705"}, {"number": "US.30347401.P", "date": "20010706"},
                           {"number": "US.48135303.A", "date": "20031219"}]);
        let fam = Family::new(Some(&prios), &members);
        let ep = est(&members[0], &fam);
        assert_eq!(ep["date"], "20220705");
        assert_eq!(ep["rule"], "20 years from the filing date 20020705");
        assert_eq!(ep["term_ended"], true);
        assert!(ep.get("not_included").is_none());
        let nat = est(&members[1], &fam);
        assert_eq!(
            nat["rule"],
            "20 years from the international filing date 20020705 (US.0221349.W)"
        );
        let cont = est(&members[2], &fam);
        assert_eq!(cont["date"], "20220705", "through US.48135303.A to the PCT");
        assert!(cont["not_included"].as_str().unwrap().contains("patent term adjustment"));
        // A provisional does not start the term.
        assert_eq!(est(&members[3], &fam)["date"], "20220705");
    }

    #[test]
    fn a_pct_priority_does_not_start_the_term() {
        // PCT CN.2005002059.W (1 December 2005) claims the priority of PCT CN.2004001432.W.
        let ws = &["CN.2004001432.W", "CN.2005002059.W"];
        let prios = json!([{"number": "CN.2004001432.W", "date": "20041210"},
                           {"number": "CN.2005002059.W", "date": "20051201"}]);
        let members = vec![
            member("EP.1900000.B1", "20100101", "EP.05800000.A", "20051201", ws),
            // A date of national entry, and an office that gives the international filing date.
            member("US.7900000.B2", "20110301", "US.72000007.A", "20070601", ws),
            member("JP.4900000.B2", "20120321", "JP.2007543681.A", "20051201", ws),
            // Filed directly at the EPO, claiming the priority of the first PCT.
            member("EP.1800000.B1", "20100101", "EP.05020000.A", "20051130", &ws[..1]),
        ];
        let fam = Family::new(Some(&prios), &members);
        let dates: Vec<Value> = members.iter().map(|m| est(m, &fam)["date"].clone()).collect();
        assert_eq!(dates, ["20251201", "20251201", "20251201", "20251130"]);
        assert_eq!(
            est(&members[1], &fam)["rule"],
            "20 years from the international filing date 20051201 (CN.2005002059.W)"
        );
    }

    #[test]
    fn a_us_continuation_runs_from_its_parent() {
        let members = vec![member(
            "US.2020160102.A1",
            "20200521",
            "US.202016752347.A",
            "20200124",
            &["US.202016752347.A", "US.201313869639.A"],
        )];
        let prios = json!([{"number": "US.201313869639.A", "date": "20130424"}]);
        let e = est(&members[0], &Family::new(Some(&prios), &members));
        assert_eq!(e["date"], "20330424");
        assert_eq!(
            e["rule"],
            "20 years from 20130424, filing date of the earlier application US.201313869639.A"
        );
        assert!(e.get("term_ended").is_none());
    }

    #[test]
    fn old_us_patents_keep_17_years_from_grant() {
        let m = json!({"publication": "US.5720000.A", "publication_date": "19980301",
                       "application": {"number": "US.15270593.A", "date": "19931102"}});
        let e = est(&m, &Family::new(None, std::slice::from_ref(&m)));
        assert_eq!(e["date"], "20150301");
        assert!(e["rule"].as_str().unwrap().starts_with("17 years from the grant 19980301"));
        assert!(e.get("not_included").is_none());
        let filed_early = json!({"publication": "US.5000001.A", "publication_date": "19910319",
                                 "application": {"number": "US.1.A", "date": "19890101"}});
        let e = est(&filed_early, &Family::new(None, std::slice::from_ref(&filed_early)));
        assert_eq!(e["date"], "20090101", "20 years from filing is later than 17 from grant");
    }

    #[test]
    fn no_estimate_without_a_term() {
        let fam = Family::default();
        for p in
            ["CN.207440765.U", "FR.07C0041.I2", "WO.03004498.A1", "US.D900000.S1", "US.RE49000.E1"]
        {
            let m =
                json!({"publication": p, "application": {"number": "X.1.A", "date": "20200101"}});
            assert!(estimate(&m, &fam, &[], &BTreeMap::new(), None, "20261127").is_none(), "{p}");
        }
        // PT publishes EP translations with kind E: they have a term.
        let m = json!({"publication": "PT.1412357.E", "application": {"number": "PT.02749813.T", "date": "20020705"}});
        assert!(estimate(&m, &fam, &[], &BTreeMap::new(), None, "20261127").is_some());
    }

    #[test]
    fn lapses_spcs_extensions_and_office_status() {
        let m = json!({"publication": "EP.1412357.B1", "application": {"number": "EP.02749813.A", "date": "20020705"}});
        let lapse = |effective: &str| Outcome { lapsed: true, effective: effective.into() };
        let outcomes = BTreeMap::from([
            ("MC".to_string(), lapse("20060731")),
            ("GB".to_string(), lapse("20220704")),
            ("DE".to_string(), Outcome { lapsed: false, effective: "20210616".into() }),
        ]);
        let events = vec![
            json!({"code": "REG", "details": {"Ref Country Code": "FR", "SPC Suppl Protection Certif": "07C0041"}}),
            json!({"code": "REG", "details": {"Ref Country Code": "AT", "SPC Suppl Protection Certif": "SZ 1/2007"}}),
            json!({"code": "PTEX", "gazette_date": "2010-01-05", "desc": "PATENT TERM EXTENSION", "details": {}}),
            json!({"code": "AX", "desc": "REQUEST FOR EXTENSION OF THE EUROPEAN PATENT", "details": {}}),
        ];
        let e = estimate(
            &m,
            &Family::default(),
            &events,
            &outcomes,
            Some("20240105: the patent has been revoked"),
            "20261127",
        )
        .unwrap();
        assert_eq!(e["lapsed_before"], json!(["MC"]), "GB lapsed at the end of term");
        assert_eq!(e["spc_in"], json!(["AT", "FR"]));
        assert_eq!(e["extension_events"], json!(["20100105: patent term extension"]));
        assert_eq!(e["ended_early"], "20240105: the patent has been revoked");
        let e = estimate(
            &m,
            &Family::default(),
            &[],
            &BTreeMap::new(),
            Some("20241025: no opposition filed within time limit"),
            "20261127",
        )
        .unwrap();
        assert!(e.get("ended_early").is_none());
    }

    #[test]
    fn leap_days() {
        assert_eq!(add_years("20000229", 20).as_deref(), Some("20200229"));
        assert_eq!(add_years("20000229", 17).as_deref(), Some("20170228"));
    }
}
