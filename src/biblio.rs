//! Compact rendering of bibliographic records (`exchange-document`) for `published_search`,
//! `published_retrieve` and `family`.
//!
//! OPS returns a DOCDB bibliographic record as about 7,000 characters of JSON (measured over 484
//! records), most of it repetition: every CPC symbol is an object of ten fields (section, class,
//! subclass, main group, subgroup, scheme, office, value, position, generating office), every
//! number comes in docdb, epodoc and original form, every party is listed twice (epodoc and
//! original format) with a wrapper per name, and every citation repeats its number in two
//! formats. With the default response limit of 100,000 characters only about 13 records fit in a
//! response, so a search page of 100 results with biblio lost seven in eight records.
//!
//! [`compact_with`] rewrites every `exchange-document`, wherever it sits, to about a fifth of that:
//!
//! ```json
//! {
//!   "publication": "EP.3346425.A1",        // docdb: country.number.kind
//!   "family_id": "60190579",
//!   "publication_date": "20180711",
//!   "application": {"number": "EP.17197096.A", "date": "20171018"},
//!   "priorities": [{"number": "US.201715423279.A", "date": "20170202", "active": "YES"}],
//!   "title": {"en": "HARDWARE ACCELERATOR ENGINE AND METHOD"},
//!   "abstract": {"en": "Embodiments are directed towards …"},
//!   "applicants": [{"name": "NORDWIND CHIPS SRL", "country": "IT"}],
//!   "applicants_original": ["NordwindChips S.r.l."],
//!   "inventors": [{"name": "BOESCH THOMAS", "country": "CH"}],
//!   "inventors_original": ["BOESCH, Thomas"],
//!   "ipc": ["G06N3/063"],
//!   "ipc_original": ["G06F7/00"],         // IPC as first printed (older records only)
//!   "cpc": ["G06N3/063"],                 // inventive symbols
//!   "cpc_additional": ["G06N3/0464"],     // additional (non-inventive) symbols
//!   "other_classifications": ["UC:706/13"], // other schemes, as scheme:symbol
//!   "citations": [{"patent": "US.2008123747.A1", "by": "examiner", "phase": "search",
//!                  "category": "X", "claims": "1,9", "passage": "* paragraph [0012] *"},
//!                 {"npl": "DJARFOUR N ET AL: …", "by": "examiner", "category": "A"}]
//! }
//! ```
//!
//! `ipc` is the current IPC (OPS's `classifications-ipcr`); `ipc_original` is the IPC printed on
//! documents from before the 2006 IPC reform (OPS's `classification-ipc`), which can differ.
//! Paragraph numbers that some offices put at the start of an abstract ("\[0000\]    A system …")
//! are removed.
//!
//! `cpc` holds the inventive CPC symbols (`classification-value` I, or no value), first given
//! first, which is the usual basis for technology-field statistics (the first one as the main
//! field); `cpc_additional` the symbols that every office gave as additional (A) only. A symbol
//! one office gives as inventive and another as additional counts as inventive.
//!
//! Applicants and inventors (epodoc form) are `{name, country}` objects, the country being the
//! residence code OPS appends to the name ("BOESCH THOMAS \[CH\]"), absent when OPS gives none.
//! [`group_key`] reduces a name to a key that joins its spelling variants across records.
//!
//! When `language` is asked for and the title does not have it (OPS picked a CN, IT or FR member
//! as the family's representative), `title_language` gives the language(s) the title has, so that
//! a missing English text is visible: the English text is often on another family member.
//!
//! In `published_search`, OPS returns one publication per DOCDB simple family, of its choosing,
//! and `total` counts simple families, not publications: see `crate::tools`.
//!
//! [`compact_with`] takes [`Options`] that leave parts out of every record (citations, original
//! party names, classifications) or keep one language of the title and abstract, so that more
//! records fit in a response; `Options::default()` keeps everything.
//!
//! [`compact_references`] shortens the reference list of a search without constituents to
//! `{"publication": "EP.3346425.A1", "family_id": "60190579"}` per hit.
//!
//! Keys come out in alphabetical order (the order shown above is for reading). A number OPS does
//! not know comes back as `{"publication": "EP.9999999.A1", "status": "not found"}`.
//!
//! Numbers use the docdb format, which every tool accepts with `format: "docdb"`; a priority
//! without a docdb form falls back to epodoc, then original. Members that are absent or empty
//! are left out. Anything this module does not know (an attribute such as `@status`, or a
//! `bibliographic-data` member such as `classification-ipc` or `dates-of-public-availability`)
//! is kept under its OPS name, so unfamiliar records lose nothing but the repetition.
//! Call it after `tools::simplify`, which turns `{"$": "x"}` into `"x"`.

use serde_json::{json, Map, Value};

/// Parts of a record to leave out, and the language to keep.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// Drop `citations` (about a quarter of a record).
    pub omit_citations: bool,
    /// Drop `applicants_original` and `inventors_original`.
    pub omit_original_names: bool,
    /// Drop `ipc`, `ipc_original`, `cpc`, `cpc_additional` and `other_classifications`.
    pub omit_classifications: bool,
    /// Keep only this language ("en", "de", "fr", …) of the title and of the abstract, where
    /// the record has it; a title or abstract without it keeps all its languages.
    pub language: Option<String>,
}

/// The values the tools accept in `omit`.
pub const OMIT: &[&str] = &["citations", "original_names", "classifications"];

impl Options {
    /// From the tools' `omit` values (see [`OMIT`]) and `language`.
    pub fn new(omit: &[String], language: Option<&str>) -> Self {
        let has = |x: &str| omit.iter().any(|o| o == x);
        Options {
            omit_citations: has("citations"),
            omit_original_names: has("original_names"),
            omit_classifications: has("classifications"),
            language: language.map(|l| l.trim().to_ascii_lowercase()).filter(|l| !l.is_empty()),
        }
    }
}

/// Rewrite every `exchange-document` in `v` in place, leaving out what `opts` says.
pub fn compact_with(v: &mut Value, opts: &Options) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "exchange-document" {
                    match child {
                        Value::Array(docs) => {
                            docs.iter_mut().for_each(|d| compact_document(d, opts))
                        }
                        doc => compact_document(doc, opts),
                    }
                } else {
                    compact_with(child, opts);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|x| compact_with(x, opts)),
        _ => {}
    }
}

/// Lift a search result out of OPS's envelope (`ops:world-patent-data/ops:biblio-search/…` for
/// `published_search`, `ops:world-patent-data/ops:register-search/…` for `register_search`) to
///
/// ```json
/// {"query": "pa = siemens and ti = turbine", "total": 1234, "range": "1-25", "hits": [ … ]}
/// ```
///
/// For `published_search`, each hit is a reference (`{publication, family_id}`, see
/// [`compact_references`]) or, with constituents, a record as [`compact_with`] makes it (a list of
/// records when OPS returns several stages of one publication, as with `full-cycle`). For
/// `register_search`, each hit is a register document (`reg:register-document`) as OPS sends it.
/// `total` is OPS's total result count and `range` the positions of this page; `crate::fit` reads
/// both to say which hits a shortened page shows. Members this does not know are kept under their
/// OPS names. A value of another shape is left as it is. Call it after the record and reference
/// compaction.
pub fn flatten_search(v: &mut Value) {
    let Some(Value::Object(w)) = v.get_mut("ops:world-patent-data") else { return };
    let Some(Value::Object(mut search)) =
        ["ops:biblio-search", "ops:register-search"].iter().find_map(|k| w.remove(*k))
    else {
        return;
    };
    let mut out = Map::new();
    if let Some(q) = search.remove("ops:query") {
        out.insert(
            "query".into(),
            match q {
                Value::Object(mut m) => m.remove("$").unwrap_or(Value::Object(m)),
                other => other,
            },
        );
    }
    if let Some(t) = search.remove("@total-result-count") {
        out.insert(
            "total".into(),
            t.as_str().and_then(|s| s.trim().parse::<u64>().ok()).map_or(t, |n| json!(n)),
        );
    }
    if let Some(r) = search.remove("ops:range") {
        let n = |k: &str| r.get(k).and_then(text).unwrap_or_default();
        out.insert("range".into(), json!(format!("{}-{}", n("@begin"), n("@end"))));
    }
    // Same as the number of hits.
    search.remove("@publications-count");
    let as_list = |x: Option<Value>| match x {
        Some(Value::Array(a)) => a,
        Some(Value::Null) | None => vec![],
        Some(one) => vec![one],
    };
    let mut hits = vec![];
    if let Some(Value::Object(mut result)) = search.remove("ops:search-result") {
        let list = result
            .remove("ops:publication-reference")
            .or_else(|| result.remove("exchange-documents"));
        hits = as_list(list)
            .into_iter()
            .map(|mut h| match h.get_mut("exchange-document").map(Value::take) {
                Some(doc) => doc,
                None => h,
            })
            .collect();
        out.extend(result);
    }
    if let Some(Value::Object(mut docs)) = search.remove("reg:register-documents") {
        hits = as_list(docs.remove("reg:register-document"));
        // The DTD version and producer of the wrapper say nothing about the hits.
        docs.retain(|k, _| !k.starts_with('@'));
        out.extend(docs);
    }
    out.extend(search);
    out.insert("hits".into(), Value::Array(hits));
    *v = Value::Object(out);
}

/// Lift a retrieval (`published_retrieve` with biblio, abstract or full-cycle) out of OPS's
/// envelope (`ops:world-patent-data/exchange-documents/exchange-document`) to
///
/// ```json
/// {"records": [ … ]}
/// ```
///
/// with each record as [`compact_with`] makes it, in the order OPS sent them (a number without kind
/// code, or `full-cycle`, gives one record per publication stage). OPS sends a single record as an
/// object, which becomes a list of one. `crate::fit` lists the records it drops in `not_returned`.
/// Other results (equivalents, image inquiries) have no `exchange-documents` and are left as they
/// are, and so is anything of an unexpected shape. Call it after the record compaction.
pub fn flatten_retrieval(v: &mut Value) {
    let Some(Value::Object(w)) = v.get_mut("ops:world-patent-data") else { return };
    if !matches!(w.get("exchange-documents"), Some(Value::Object(_) | Value::Array(_))) {
        return;
    }
    let mut records = vec![];
    let mut out = Map::new();
    let docs = match w.remove("exchange-documents") {
        Some(Value::Array(a)) => a,
        Some(one) => vec![one],
        None => vec![],
    };
    for d in docs {
        let Value::Object(mut d) = d else { continue };
        match d.remove("exchange-document") {
            Some(Value::Array(a)) => records.extend(a),
            Some(Value::Null) | None => {}
            Some(one) => records.push(one),
        }
        // The DTD version and producer of the wrapper say nothing about the records.
        d.retain(|k, _| !k.starts_with('@'));
        out.extend(d);
    }
    out.extend(std::mem::take(w));
    out.insert("records".into(), Value::Array(records));
    *v = Value::Object(out);
}

/// Shorten the hits of a search without constituents (`ops:search-result` holding
/// `ops:publication-reference`s) to `{"publication": <docdb>, "family_id": …}`. Hits of another
/// shape are left as they are.
pub fn compact_references(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "ops:search-result" {
                    if let Some(refs) = child.get_mut("ops:publication-reference") {
                        match refs {
                            Value::Array(list) => list.iter_mut().for_each(compact_reference),
                            one => compact_reference(one),
                        }
                    }
                } else {
                    compact_references(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(compact_references),
        _ => {}
    }
}

/// A `publication-reference` (a search hit without constituents) as {publication, family_id}.
fn compact_reference(r: &mut Value) {
    let Some((number, _)) = docdb(r) else { return };
    let mut out = Map::new();
    put(&mut out, "publication", number);
    if let Some(f) = r.get("@family-id").and_then(text) {
        put(&mut out, "family_id", json!(f));
    }
    *r = Value::Object(out);
}

/// One `exchange-document` made a compact record (see the module docs); `opts` says which
/// languages and parts to keep.
fn compact_document(doc: &mut Value, opts: &Options) {
    let Value::Object(src) = doc else { return };
    // Leave anything that does not look like a DOCDB record (e.g. an error stub) alone.
    if !src.contains_key("bibliographic-data") && !src.contains_key("abstract") {
        return;
    }
    let mut src = std::mem::take(src);
    let mut out = Map::new();

    let attr =
        |src: &Map<String, Value>, k: &str| src.get(k).and_then(Value::as_str).map(str::to_string);
    let number = [attr(&src, "@country"), attr(&src, "@doc-number"), attr(&src, "@kind")];
    if number[1].is_some() {
        put(
            &mut out,
            "publication",
            json!(number.into_iter().flatten().collect::<Vec<_>>().join(".")),
        );
    }
    if let Some(f) = attr(&src, "@family-id") {
        put(&mut out, "family_id", json!(f));
    }
    // "not found" for a number OPS does not know (the record is then empty).
    if let Some(st) = attr(&src, "@status") {
        put(&mut out, "status", json!(st));
    }
    for k in ["@country", "@doc-number", "@kind", "@family-id", "@system", "@status"] {
        src.remove(k);
    }

    let mut rest = Map::new();
    let mut b = match src.remove("bibliographic-data") {
        Some(Value::Object(b)) => b,
        Some(other) => {
            rest.insert("bibliographic-data".into(), other);
            Map::new()
        }
        None => Map::new(),
    };
    {
        if let Some(p) = b.remove("publication-reference") {
            if let Some((_, date)) = docdb(&p) {
                put(&mut out, "publication_date", date);
            }
        }
        if let Some(a) = b.remove("application-reference") {
            if let Some((num, date)) = docdb(&a) {
                let mut app = Map::new();
                put(&mut app, "number", num);
                put(&mut app, "date", date);
                put(&mut out, "application", Value::Object(app));
            }
        }
        if let Some(p) = b.remove("priority-claims") {
            put(&mut out, "priorities", priorities(&p));
        }
        if let Some(t) = b.remove("invention-title") {
            let title = by_language(&t, |x| text(x).map(str::to_string));
            if let (Some(lang), Value::Object(m)) = (opts.language.as_deref(), &title) {
                if !m.is_empty() && !m.contains_key(lang) {
                    let langs: Vec<&String> = m.keys().collect();
                    put(
                        &mut out,
                        "title_language",
                        if langs.len() == 1 { json!(langs[0]) } else { json!(langs) },
                    );
                }
            }
            put(&mut out, "title", keep_language(title, opts));
        }
        // The abstract sits outside bibliographic-data; taken here so the keys read in a
        // natural order (title, abstract, parties).
        if let Some(a) = src.remove("abstract") {
            put(&mut out, "abstract", keep_language(by_language(&a, abstract_text), opts));
        }
        if let Some(Value::Object(mut parties)) = b.remove("parties") {
            for (group, one, name) in [
                ("applicants", "applicant", "applicant-name"),
                ("inventors", "inventor", "inventor-name"),
            ] {
                if let Some(g) = parties.remove(group) {
                    let (epodoc, original) = party_names(g.get(one).unwrap_or(&Value::Null), name);
                    put(&mut out, group, Value::Array(epodoc.iter().map(|n| party(n)).collect()));
                    if !opts.omit_original_names {
                        put(&mut out, &format!("{group}_original"), json!(original));
                    }
                }
            }
            if !parties.is_empty() {
                rest.insert("parties".into(), Value::Object(parties));
            }
        }
        let (ipcr, ipc_orig, classes) = (
            b.remove("classifications-ipcr"),
            b.remove("classification-ipc"),
            b.remove("patent-classifications"),
        );
        if !opts.omit_classifications {
            if let Some(c) = ipcr {
                let ipc: Vec<String> = items(c.get("classification-ipcr"))
                    .filter_map(|x| ipcr_symbol(text(x.get("text")?)?))
                    .collect();
                put(&mut out, "ipc", json!(dedup(ipc)));
            }
            if let Some(c) = ipc_orig {
                match original_ipc(&c) {
                    Some(list) => put(&mut out, "ipc_original", json!(list)),
                    None => {
                        rest.insert("classification-ipc".into(), c);
                    }
                }
            }
            if let Some(c) = classes {
                let (cpc, additional, other) = classifications(&c);
                put(&mut out, "cpc", json!(cpc));
                put(&mut out, "cpc_additional", json!(additional));
                put(&mut out, "other_classifications", json!(other));
            }
        }
        if let Some(c) = b.remove("references-cited") {
            if !opts.omit_citations {
                put(
                    &mut out,
                    "citations",
                    Value::Array(items(c.get("citation")).filter_map(citation).collect()),
                );
            }
        }
        rest.extend(b);
    }
    // Unknown attributes and members, kept as OPS sent them.
    for (k, v) in src.into_iter().chain(rest) {
        out.entry(k).or_insert(v);
    }
    *doc = Value::Object(out);
}

/// Insert unless the value is null, an empty string, an empty array or an empty object.
fn put(out: &mut Map<String, Value>, k: &str, v: Value) {
    let empty = match &v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    };
    if !empty {
        out.insert(k.into(), v);
    }
}

/// OPS sends a single element as an object and several as an array.
fn items(v: Option<&Value>) -> impl Iterator<Item = &Value> {
    let slice: &[Value] = match v {
        Some(Value::Array(a)) => a,
        Some(x) => std::slice::from_ref(x),
        None => &[],
    };
    slice.iter()
}

/// Text of a node: a string, or `{"$": …}` left with attributes beside it.
fn text(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.trim()),
        Value::Object(o) => o.get("$").and_then(Value::as_str).map(str::trim),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// `v` without repeats, keeping the first of each in order.
fn dedup(v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

/// A number in docdb form ("EP.1000000.A1") with its date, from a node holding `document-id`s.
/// Falls back to epodoc, then original, when there is no docdb form.
fn docdb(node: &Value) -> Option<(Value, Value)> {
    let ids: Vec<&Value> = items(node.get("document-id")).collect();
    let of = |t: &str| {
        ids.iter().find(|d| d.get("@document-id-type").and_then(Value::as_str) == Some(t)).copied()
    };
    let date =
        ids.iter().find_map(|d| d.get("date").and_then(text)).map_or(Value::Null, |d| json!(d));
    if let Some(d) = of("docdb") {
        let parts: Vec<&str> = ["country", "doc-number", "kind"]
            .iter()
            .filter_map(|k| d.get(*k).and_then(text))
            .collect();
        if !parts.is_empty() {
            return Some((json!(parts.join(".")), date));
        }
    }
    let n =
        of("epodoc").or_else(|| of("original")).and_then(|d| d.get("doc-number")).and_then(text)?;
    Some((json!(n), date))
}

/// The `priority-claims` of a record as [{number, date, active}].
fn priorities(p: &Value) -> Value {
    let list: Vec<Value> = items(p.get("priority-claim"))
        .filter_map(|c| {
            let (num, date) = docdb(c)?;
            let mut m = Map::new();
            put(&mut m, "number", num);
            put(&mut m, "date", date);
            if let Some(a) = c.get("priority-active-indicator").and_then(text) {
                put(&mut m, "active", json!(a));
            }
            Some(Value::Object(m))
        })
        .collect();
    Value::Array(list)
}

/// `{"en": …, "fr": …}` from a list of language variants; a variant without `@lang` is keyed "und".
fn by_language(v: &Value, get: impl Fn(&Value) -> Option<String>) -> Value {
    let mut m = Map::new();
    for x in items(Some(v)) {
        let Some(t) = get(x) else { continue };
        let lang = x.get("@lang").and_then(Value::as_str).unwrap_or("und").to_string();
        match m.get_mut(&lang) {
            Some(Value::String(s)) => {
                s.push('\n');
                s.push_str(&t);
            }
            _ => {
                m.insert(lang, json!(t));
            }
        }
    }
    Value::Object(m)
}

/// The paragraphs of an abstract as one text, without the paragraph numbers.
fn abstract_text(a: &Value) -> Option<String> {
    let paragraphs: Vec<&str> = items(a.get("p"))
        .filter_map(text)
        .map(strip_paragraph_number)
        .filter(|p| !p.is_empty())
        .collect();
    (!paragraphs.is_empty()).then(|| paragraphs.join("\n"))
}

/// "\[0000\]    A system …" -> "A system …": the paragraph number some offices (notably the
/// USPTO) put at the start of an abstract.
fn strip_paragraph_number(p: &str) -> &str {
    let Some(rest) = p.strip_prefix('[') else { return p };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    match rest[digits..].strip_prefix(']') {
        Some(after) if (3..=5).contains(&digits) => after.trim_start(),
        _ => p,
    }
}

/// `{"title": {"en": …, "fr": …}}` reduced to the requested language when it is there.
fn keep_language(v: Value, opts: &Options) -> Value {
    match (v, opts.language.as_deref()) {
        (Value::Object(mut m), Some(lang)) if m.contains_key(lang) => {
            let t = m.remove(lang).unwrap_or(Value::Null);
            json!({ lang: t })
        }
        (v, _) => v,
    }
}

/// The symbols of an original-IPC block (`text`, `main-classification`,
/// `further-classification`), spaces removed: "G06F  7/00" -> "G06F7/00". None if it holds
/// nothing recognisable.
fn original_ipc(c: &Value) -> Option<Vec<String>> {
    let list: Vec<String> = ["main-classification", "further-classification", "text"]
        .iter()
        .flat_map(|k| items(c.get(*k)))
        .filter_map(text)
        .map(|t| t.split_whitespace().collect::<String>())
        .collect();
    (!list.is_empty()).then(|| dedup(list))
}

/// Names in epodoc and in original format, in `@sequence` order; the original list is dropped
/// when it says nothing the epodoc one does not.
fn party_names(list: &Value, name_key: &str) -> (Vec<String>, Vec<String>) {
    let mut entries: Vec<(&str, u64, String)> = items(Some(list))
        .filter_map(|p| {
            let fmt = p.get("@data-format").and_then(Value::as_str).unwrap_or("");
            let seq = p
                .get("@sequence")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok())
                .unwrap_or(u64::MAX);
            let n = p.get(name_key)?;
            let name = text(n.get("name").unwrap_or(n))?;
            Some((fmt, seq, name.to_string()))
        })
        .collect();
    entries.sort_by_key(|e| e.1);
    let pick =
        |f: &str| dedup_names(entries.iter().filter(|e| e.0 == f).map(|e| e.2.clone()).collect());
    let (mut epodoc, original) = (pick("epodoc"), pick("original"));
    if epodoc.is_empty() {
        // Records with an unexpected or missing format: keep whatever names there are.
        epodoc = dedup_names(
            entries.iter().filter(|e| e.0 != "original").map(|e| e.2.clone()).collect(),
        );
        if epodoc.is_empty() {
            return (original, vec![]);
        }
    }
    if original == epodoc {
        return (epodoc, vec![]);
    }
    (epodoc, original)
}

/// Party names without the repeats that differ only in accents, case, spacing, the residence
/// suffix or a character that the office's data lost. Records sometimes name one person twice,
/// once spelled right and once with a letter the office could not encode replaced by a placeholder
/// (for example "MOREAU FRAN-OIS \[FR\]" and "MOREAU FRANCOIS \[FR\]"), once with and once without
/// accents, or once with and once without the country. The first position is kept, with the
/// spelling that has the fewest placeholders, then the one with a country (the first one on a tie).
fn dedup_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<(Vec<NameChar>, String)> = Vec::with_capacity(names.len());
    let has_country = |n: &str| split_country(n).1.is_some();
    for n in names {
        let key = name_key(&n);
        match out.iter_mut().find(|(k, _)| same_name(k, &key)) {
            Some(seen) => {
                let (new, old) = (placeholders(&key), placeholders(&seen.0));
                if new < old || (new == old && has_country(&n) && !has_country(&seen.1)) {
                    *seen = (key, n);
                }
            }
            None => out.push((key, n)),
        }
    }
    out.into_iter().map(|(_, n)| n).collect()
}

/// "BOESCH THOMAS \[CH\]" -> ("BOESCH THOMAS", Some("CH")); a name without the suffix has no country.
pub fn split_country(name: &str) -> (&str, Option<&str>) {
    let name = name.trim();
    match name.rsplit_once(" [") {
        Some((n, cc))
            if cc.len() == 3
                && cc.ends_with(']')
                && cc[..2].bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            (n.trim_end(), Some(&cc[..2]))
        }
        _ => (name, None),
    }
}

/// An epodoc party name as `{name, country}` (see [`split_country`]).
fn party(name: &str) -> Value {
    match split_country(name) {
        (n, Some(cc)) => json!({ "name": n, "country": cc }),
        (n, None) => json!({ "name": n }),
    }
}

/// A key that joins the spelling variants of a person's name across records: without the
/// residence suffix, upper case, accents folded, each word reduced to its letters and digits, the
/// words sorted. "PAGANI ALBERTO \[IT\]", "Alberto Pagani" and "PAGANI  ALBERTO" give "ALBERTO
/// PAGANI"; "LUAN JING-EN" and "LUAN JINGEN" give "JINGEN LUAN". A letter the office lost
/// ("MOREAU FRAN-OIS") still gives another key than the right spelling: within one record such
/// repeats are merged (see `dedup_names`), across records they are not. For company names, whose
/// word order matters and whose spacing varies, see [`company_key`].
pub fn group_key(name: &str) -> String {
    let (name, _) = split_country(name);
    let mut words: Vec<String> = Vec::new();
    // A hyphen or dot joins the parts of a word ("JING-EN", "S.R.L."); other punctuation and
    // spaces separate words.
    for w in
        name.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/' | '(' | ')' | '&'))
    {
        let w: String = w
            .chars()
            .flat_map(char::to_uppercase)
            .map(fold_accent)
            .filter(|c| c.is_alphanumeric())
            .collect();
        if !w.is_empty() {
            words.push(w);
        }
    }
    words.sort();
    words.dedup();
    words.join(" ")
}

/// A key that joins the spelling variants of a company name across records: without the
/// residence suffix, upper case, accents folded, only letters and digits, in order. "ST
/// MICROELECTRONICS SRL \[IT\]", "NORDWINDCHIPS SRL" and "Nordwind-Chips S.r.l." give
/// "NORDWINDCHIPSSRL". Legal forms are kept: "… SRL" and "… INC" are different entities.
pub fn company_key(name: &str) -> String {
    let (name, _) = split_country(name);
    name.chars()
        .flat_map(char::to_uppercase)
        .map(fold_accent)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// One character of a name compared by [`name_key`].
#[derive(Clone, Copy, PartialEq)]
enum NameChar {
    /// A known character.
    Is(char),
    /// A character standing for one the office could not encode ("FRAN-OIS", "FRAN?OIS").
    Lost,
}

/// A name for comparison: upper case, without accents, single spaces, and without the residence
/// suffix ("\[FR\]") that epodoc names carry.
fn name_key(name: &str) -> Vec<NameChar> {
    let (name, _) = split_country(name);
    let mut key = Vec::with_capacity(name.len());
    for w in name.split_whitespace() {
        if !key.is_empty() {
            key.push(NameChar::Is(' '));
        }
        for c in w.chars().flat_map(char::to_uppercase) {
            key.push(match c {
                '-' | '?' | '_' | '*' | '\u{FFFD}' => NameChar::Lost,
                c => NameChar::Is(fold_accent(c)),
            });
        }
    }
    key
}

/// Equal, where a lost character matches any letter or another lost character (not a space:
/// "JEAN-PIERRE" and "JEAN PIERRE" stay apart).
fn same_name(a: &[NameChar], b: &[NameChar]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (NameChar::Lost, NameChar::Lost) => true,
            (NameChar::Lost, NameChar::Is(c)) | (NameChar::Is(c), NameChar::Lost) => {
                c.is_alphabetic()
            }
            (NameChar::Is(x), NameChar::Is(y)) => x == y,
        })
}

/// How many characters of a name key were lost by the office.
fn placeholders(key: &[NameChar]) -> usize {
    key.iter().filter(|c| **c == NameChar::Lost).count()
}

/// The base letter of an upper-case Latin letter with a diacritic ('Ç' -> 'C').
fn fold_accent(c: char) -> char {
    match c {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => 'A',
        'Ç' | 'Ć' | 'Č' => 'C',
        'Ď' => 'D',
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ė' | 'Ę' | 'Ě' => 'E',
        'Ğ' => 'G',
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ī' | 'İ' => 'I',
        'Ł' => 'L',
        'Ñ' | 'Ń' | 'Ň' => 'N',
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ő' => 'O',
        'Ř' => 'R',
        'Ś' | 'Š' | 'Ş' => 'S',
        'Ť' | 'Ţ' => 'T',
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ū' | 'Ů' | 'Ű' => 'U',
        'Ý' | 'Ÿ' => 'Y',
        'Ź' | 'Ż' | 'Ž' => 'Z',
        c => c,
    }
}

/// "G06F  13/    28            A I" -> "G06F13/28" (the IPCR fixed-width text form).
fn ipcr_symbol(t: &str) -> Option<String> {
    let mut tok = t.split_whitespace();
    let sub = tok.next()?;
    let main = tok.next()?;
    let mut s = format!("{sub}{main}");
    if main.ends_with('/') {
        s.push_str(tok.next()?);
    }
    Some(s)
}

/// Inventive CPC symbols ("G06N3/0442"), additional-only CPC symbols, and other schemes as
/// "scheme:symbol" ("UC:706/13"), in OPS order. A CPC symbol is inventive when any office gave it
/// `classification-value` I, or gave it no value.
fn classifications(c: &Value) -> (Vec<String>, Vec<String>, Vec<String>) {
    // (symbol, inventive) in OPS order, one entry per symbol.
    let mut cpc: Vec<(String, bool)> = vec![];
    let mut other = vec![];
    for x in items(c.get("patent-classification")) {
        let scheme = x
            .get("classification-scheme")
            .and_then(|s| s.get("@scheme"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let f = |k: &str| x.get(k).and_then(text);
        if let (Some(sec), Some(cl), Some(sub), Some(main), Some(grp)) =
            (f("section"), f("class"), f("subclass"), f("main-group"), f("subgroup"))
        {
            let sym = format!("{sec}{cl}{sub}{main}/{grp}");
            if scheme.is_empty() || scheme.starts_with("CPC") {
                let inventive =
                    !f("classification-value").is_some_and(|v| v.eq_ignore_ascii_case("A"));
                match cpc.iter_mut().find(|(s, _)| *s == sym) {
                    Some(seen) => seen.1 |= inventive,
                    None => cpc.push((sym, inventive)),
                }
            } else {
                other.push(format!("{scheme}:{sym}"));
            }
        } else if let Some(sym) = f("classification-symbol") {
            other.push(if scheme.is_empty() { sym.to_string() } else { format!("{scheme}:{sym}") });
        }
    }
    let (inventive, additional): (Vec<_>, Vec<_>) = cpc.into_iter().partition(|(_, i)| *i);
    (
        inventive.into_iter().map(|(s, _)| s).collect(),
        additional.into_iter().map(|(s, _)| s).collect(),
        dedup(other),
    )
}

/// One cited document: a patent {patent, …} or a non-patent text {npl, …}, with who cited it and
/// in which phase. `None` for a citation of neither kind.
fn citation(c: &Value) -> Option<Value> {
    let mut m = Map::new();
    if let Some(p) = c.get("patcit") {
        let (num, _) = docdb(p)?;
        put(&mut m, "patent", num);
    } else {
        let n = c.get("nplcit")?;
        let t = text(n.get("text").unwrap_or(n))?;
        put(&mut m, "npl", json!(t.trim_start_matches("- ")));
    }
    let attr = |k: &str| c.get(k).and_then(text).filter(|s| *s != "undefined").map(|s| json!(s));
    for (from, to) in [
        ("@cited-by", "by"),
        ("@cited-phase", "phase"),
        ("@office", "office"),
        ("category", "category"),
        ("rel-claims", "claims"),
    ] {
        if let Some(v) = attr(from) {
            put(&mut m, to, v);
        }
    }
    let passages: Vec<&str> =
        items(c.get("rel-passage")).filter_map(|p| text(p.get("passage").unwrap_or(p))).collect();
    if !passages.is_empty() {
        put(&mut m, "passage", json!(passages.join(" ")));
    }
    Some(Value::Object(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_comes_out_of_its_envelope() {
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {
            "@publications-count": "2", "@total-result-count": "232",
            "ops:query": {"$": "pa = nordwindchips and cpc = G06N", "@syntax": "CQL"},
            "ops:range": {"@begin": "1", "@end": "2"},
            "ops:search-result": {"ops:publication-reference": [
                {"publication": "US.20260288660.A1", "family_id": "98981350"},
                {"publication": "EP.4797155.A1", "family_id": "98825253"}]}}}});
        flatten_search(&mut v);
        assert_eq!(
            v,
            json!({"query": "pa = nordwindchips and cpc = G06N", "total": 232, "range": "1-2",
            "hits": [{"publication": "US.20260288660.A1", "family_id": "98981350"},
                     {"publication": "EP.4797155.A1", "family_id": "98825253"}]})
        );

        // Records are unwrapped; one record alone is still a list; full-cycle stages stay together.
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": "2",
            "ops:search-result": {"exchange-documents": [
                {"exchange-document": {"publication": "EP.1.A1", "title": {"en": "X"}}},
                {"exchange-document": [{"publication": "EP.2.A1"}, {"publication": "EP.2.B1"}]}]}}}});
        flatten_search(&mut v);
        assert_eq!(
            v["hits"],
            json!([{"publication": "EP.1.A1", "title": {"en": "X"}},
            [{"publication": "EP.2.A1"}, {"publication": "EP.2.B1"}]])
        );
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {"ops:search-result": {
            "exchange-documents": {"exchange-document": {"publication": "EP.1.A1"}}}}}});
        flatten_search(&mut v);
        assert_eq!(v, json!({"hits": [{"publication": "EP.1.A1"}]}));

        // No hits, unknown members kept, other documents untouched.
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": "0", "ops:x": 1}}});
        flatten_search(&mut v);
        assert_eq!(v, json!({"total": 0, "ops:x": 1, "hits": []}));
        let mut v = json!({"ops:world-patent-data": {"ops:classification-search": {}}});
        let before = v.clone();
        flatten_search(&mut v);
        assert_eq!(v, before);
    }

    #[test]
    fn register_search_comes_out_of_its_envelope() {
        let doc = |n: &str| {
            json!({"@produced-by": "RO", "reg:bibliographic-data": {"reg:publication-reference":
            {"reg:document-id": {"reg:country": "EP", "reg:doc-number": n}}}})
        };
        let mut v = json!({"ops:world-patent-data": {"ops:register-search": {
            "@total-result-count": "43", "ops:query": {"$": "pa=nordwindchips and ti=neural", "@syntax": "CQL"},
            "ops:range": {"@begin": "1", "@end": "2"},
            "reg:register-documents": {"@dtd-version": "1.3.3", "@produced-by": "RO",
                "reg:register-document": [doc("2275946"), doc("4361888")]}}}});
        flatten_search(&mut v);
        assert_eq!(
            v,
            json!({"query": "pa=nordwindchips and ti=neural", "total": 43, "range": "1-2",
            "hits": [doc("2275946"), doc("4361888")]})
        );
        // One document alone is still a list.
        let mut v = json!({"ops:world-patent-data": {"ops:register-search": {"@total-result-count": "1",
            "reg:register-documents": {"reg:register-document": doc("1")}}}});
        flatten_search(&mut v);
        assert_eq!(v, json!({"total": 1, "hits": [doc("1")]}));
    }

    fn compact(v: &mut Value) {
        compact_with(v, &Options::default())
    }

    /// A record as OPS sends it (after `simplify`), shortened from US20260288660A1 and EP3346425A1.
    fn record() -> Value {
        json!({
            "@country": "US", "@doc-number": "20260288660", "@family-id": "98981350", "@kind": "A1", "@system": "ops.epo.org",
            "abstract": {"@lang": "en", "p": "[0000]    A hardware accelerator system processes recurrent neural networks."},
            "bibliographic-data": {
                "publication-reference": {"document-id": [
                    {"@document-id-type": "docdb", "country": "US", "date": "20260917", "doc-number": "20260288660", "kind": "A1"},
                    {"@document-id-type": "epodoc", "date": "20260917", "doc-number": "US20260288660"}]},
                "application-reference": {"@doc-id": "656431505", "document-id": [
                    {"@document-id-type": "docdb", "country": "US", "date": "20250324", "doc-number": "202519088308", "kind": "A"},
                    {"@document-id-type": "epodoc", "date": "20250324", "doc-number": "US202519088308"},
                    {"@document-id-type": "original", "doc-number": "19088308"}]},
                "priority-claims": {"priority-claim": [
                    {"@kind": "national", "@sequence": "1", "document-id": [
                        {"@document-id-type": "epodoc", "date": "20250324", "doc-number": "US202519088308"},
                        {"@document-id-type": "original", "doc-number": "19088308"}],
                     "priority-active-indicator": "YES"}]},
                "invention-title": [
                    {"$": "STREAMING DATAFLOW BASED RECURRENT NEURAL NETWORK ACCELERATOR", "@lang": "en"},
                    {"$": "基于流数据流的递归神经网络加速器", "@lang": "zh"}],
                "parties": {
                    "applicants": {"applicant": [
                        {"@data-format": "epodoc", "@sequence": "1", "applicant-name": {"name": "NORDWIND CHIPS INT NV [CH]"}},
                        {"@data-format": "original", "@sequence": "1", "applicant-name": {"name": "NordwindChips International N.V."}}]},
                    "inventors": {"inventor": [
                        {"@data-format": "epodoc", "@sequence": "2", "inventor-name": {"name": "BOESCH THOMAS [CH]"}},
                        {"@data-format": "epodoc", "@sequence": "1", "inventor-name": {"name": "MASSA RICCARDO [IT]"}},
                        {"@data-format": "original", "@sequence": "1", "inventor-name": {"name": "MASSA, Riccardo"}},
                        {"@data-format": "original", "@sequence": "2", "inventor-name": {"name": "BOESCH, Thomas"}}]}},
                "classifications-ipcr": {"classification-ipcr": [
                    {"@sequence": "1", "text": "G06F  13/    28            A I"},
                    {"@sequence": "2", "text": "G06N   3/063             A I"}]},
                "patent-classifications": {"patent-classification": [
                    {"@sequence": "1", "section": "G", "class": "06", "subclass": "N", "main-group": "3", "subgroup": "0442",
                     "classification-scheme": {"@office": "EP", "@scheme": "CPCI"}, "classification-value": "I", "generating-office": "EP"},
                    {"@sequence": "2", "section": "G", "class": "06", "subclass": "N", "main-group": "3", "subgroup": "0442",
                     "classification-scheme": {"@office": "US", "@scheme": "CPCI"}, "classification-value": "I", "generating-office": "US"},
                    {"@sequence": "3", "section": "G", "class": "06", "subclass": "N", "main-group": "3", "subgroup": "063",
                     "classification-scheme": {"@office": "EP", "@scheme": "CPCI"}, "classification-value": "A", "generating-office": "EP"},
                    {"@sequence": "4", "classification-scheme": {"@office": "US", "@scheme": "UC"}, "classification-symbol": "706/13"}]},
                "references-cited": {"citation": [
                    {"@cited-by": "applicant", "@cited-phase": "undefined", "@sequence": "1",
                     "patcit": {"@dnum-type": "publication number", "@num": "1", "document-id": [
                        {"@document-id-type": "epodoc", "doc-number": "US2008123747"},
                        {"@document-id-type": "docdb", "country": "US", "doc-number": "2008123747", "kind": "A1"}]}},
                    {"@cited-by": "examiner", "@cited-phase": "national-search-report", "@sequence": "2", "category": "A",
                     "nplcit": {"@num": "1", "text": "- DJARFOUR N ET AL: \"Feedback neural network\", 2008"},
                     "rel-claims": "1,9,12", "rel-passage": {"passage": "* Section 3.1 *"}}]},
                "dates-of-public-availability": {"printed-with-grant": {"document-id": {"date": "20261001"}}}
            }
        })
    }

    #[test]
    fn retrieval_comes_out_of_its_envelope() {
        let rec = |n: &str| json!({"publication": n, "title": {"en": "T"}});
        let mut v = json!({"ops:world-patent-data": {"exchange-documents": {"@dtd-version": "2.6",
            "exchange-document": [rec("EP.1278199.A2"), rec("EP.1278199.A3"), rec("EP.1278199.B1")]}}});
        flatten_retrieval(&mut v);
        assert_eq!(
            v,
            json!({"records": [rec("EP.1278199.A2"), rec("EP.1278199.A3"), rec("EP.1278199.B1")]})
        );
        // One record alone is still a list.
        let mut v = json!({"ops:world-patent-data": {"exchange-documents": {"exchange-document": rec("EP.1.A1")}}});
        flatten_retrieval(&mut v);
        assert_eq!(v, json!({"records": [rec("EP.1.A1")]}));
        // Equivalents and image inquiries have no records: left alone.
        let eq = json!({"ops:world-patent-data": {"ops:equivalents-inquiry": {"ops:inquiry-result": []}}});
        let mut v = eq.clone();
        flatten_retrieval(&mut v);
        assert_eq!(v, eq);
    }

    #[test]
    fn repeated_names_are_merged() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The same inventor with a lost 'Ç', then spelled right; the right one wins.
        assert_eq!(
            dedup_names(names(&[
                "MOREAU FRAN-OIS [FR]",
                "BIANCHI FRANCESCO [FR]",
                "MOREAU FRANCOIS [FR]"
            ])),
            names(&["MOREAU FRANCOIS [FR]", "BIANCHI FRANCESCO [FR]"])
        );
        // Accents, case, spacing and the residence suffix do not make another person.
        assert_eq!(
            dedup_names(names(&[
                "MOREAU FRANÇOIS [FR]",
                "Moreau  Francois",
                "MOREAU FRANCOIS [FR]"
            ])),
            names(&["MOREAU FRANÇOIS [FR]"])
        );
        // Different people stay apart, even with names of the same length.
        let apart = names(&[
            "MARTIN JEAN [FR]",
            "MARTIN JEAN-PIERRE [FR]",
            "MARTIN JEAN PIERRE [FR]",
            "MARTIN JOAN [FR]",
            "SMITH J.",
            "SMITH JR",
        ]);
        assert_eq!(dedup_names(apart.clone()), apart);
    }

    #[test]
    fn compacts_a_record() {
        let mut v = json!({"exchange-documents": {"exchange-document": record()}});
        compact(&mut v);
        assert_eq!(
            v,
            json!({"exchange-documents": {"exchange-document": {
                "publication": "US.20260288660.A1",
                "family_id": "98981350",
                "publication_date": "20260917",
                "application": {"number": "US.202519088308.A", "date": "20250324"},
                "priorities": [{"number": "US202519088308", "date": "20250324", "active": "YES"}],
                "title": {"en": "STREAMING DATAFLOW BASED RECURRENT NEURAL NETWORK ACCELERATOR", "zh": "基于流数据流的递归神经网络加速器"},
                "abstract": {"en": "A hardware accelerator system processes recurrent neural networks."},
                "applicants": [{"name": "NORDWIND CHIPS INT NV", "country": "CH"}],
                "applicants_original": ["NordwindChips International N.V."],
                "inventors": [{"name": "MASSA RICCARDO", "country": "IT"}, {"name": "BOESCH THOMAS", "country": "CH"}],
                "inventors_original": ["MASSA, Riccardo", "BOESCH, Thomas"],
                "ipc": ["G06F13/28", "G06N3/063"],
                "cpc": ["G06N3/0442"],
                "cpc_additional": ["G06N3/063"],
                "other_classifications": ["UC:706/13"],
                "citations": [
                    {"patent": "US.2008123747.A1", "by": "applicant"},
                    {"npl": "DJARFOUR N ET AL: \"Feedback neural network\", 2008", "by": "examiner",
                     "phase": "national-search-report", "category": "A", "claims": "1,9,12", "passage": "* Section 3.1 *"}],
                "dates-of-public-availability": {"printed-with-grant": {"document-id": {"date": "20261001"}}}
            }}})
        );
    }

    #[test]
    fn compacts_search_results_and_family_members() {
        // Search with biblio: a list of wrappers each holding one record.
        let mut search = json!({"ops:search-result": {"exchange-documents": [
            {"exchange-document": record()}, {"exchange-document": record()}]}});
        compact(&mut search);
        let docs = search["ops:search-result"]["exchange-documents"].as_array().unwrap();
        assert!(docs.iter().all(|d| d["exchange-document"]["publication"] == "US.20260288660.A1"));
        // Family with biblio: a record inside each member, beside the member's own references.
        let mut family = json!({"ops:patent-family": {"ops:family-member": [{"@family-id": "1", "exchange-document": record()}]}});
        compact(&mut family);
        let m = &family["ops:patent-family"]["ops:family-member"][0];
        assert_eq!(m["@family-id"], "1");
        assert_eq!(m["exchange-document"]["cpc"], json!(["G06N3/0442"]));
    }

    #[test]
    fn is_much_smaller() {
        let before = record().to_string().len();
        let mut v = json!({"exchange-document": record()});
        compact(&mut v);
        let after = v.to_string().len();
        assert!(after * 2 < before, "{before} -> {after}");
    }

    #[test]
    fn keeps_unknown_members_and_skips_non_records() {
        // Something with neither biblio nor abstract is not a record: left untouched.
        let stub =
            json!({"exchange-document": {"@country": "EP", "@doc-number": "1", "note": "x"}});
        let mut v = stub.clone();
        compact(&mut v);
        assert_eq!(v, stub);
        // Unknown attributes survive; identical original names are not repeated.
        let mut v = json!({"exchange-document": {"@country": "EP", "@doc-number": "1", "@kind": "A1", "@lang": "x",
            "bibliographic-data": {"parties": {"applicants": {"applicant": [
                {"@data-format": "epodoc", "@sequence": "1", "applicant-name": {"name": "ACME"}},
                {"@data-format": "original", "@sequence": "1", "applicant-name": {"name": "ACME"}}]}}}}});
        compact(&mut v);
        assert_eq!(
            v,
            json!({"exchange-document": {"publication": "EP.1.A1", "applicants": [{"name": "ACME"}], "@lang": "x"}})
        );
        // A number OPS does not know, as it really comes back.
        let mut v = json!({"exchange-document": {"@country": "EP", "@doc-number": "9999999", "@kind": "A1",
            "@status": "not found", "@system": "ops.epo.org", "bibliographic-data": {"parties": {},
            "publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": "9999999", "kind": "A1"}}}}});
        compact(&mut v);
        assert_eq!(
            v,
            json!({"exchange-document": {"publication": "EP.9999999.A1", "status": "not found"}})
        );
    }

    #[test]
    fn leaves_other_documents_alone() {
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {"ops:search-result": {"ops:publication-reference": [
            {"@family-id": "1", "document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": "1", "kind": "A1"}}]}}}});
        let before = v.clone();
        compact(&mut v);
        assert_eq!(v, before);
    }

    #[test]
    fn options_leave_parts_out() {
        let full = {
            let mut v = json!({"exchange-document": record()});
            compact(&mut v);
            v["exchange-document"].clone()
        };
        let opts = Options::new(&["citations".into(), "original_names".into()], Some("EN"));
        let mut v = json!({"exchange-document": record()});
        compact_with(&mut v, &opts);
        let r = &v["exchange-document"];
        for k in ["citations", "applicants_original", "inventors_original"] {
            assert!(r.get(k).is_none(), "{k} left out");
        }
        assert_eq!(
            r["title"],
            json!({"en": "STREAMING DATAFLOW BASED RECURRENT NEURAL NETWORK ACCELERATOR"})
        );
        assert!(r.get("title_language").is_none(), "the title has the language asked for");
        assert_eq!(r["cpc"], full["cpc"]);
        assert!(r.to_string().len() * 2 < full.to_string().len() + 400);
        // A language the record lacks keeps every language; classifications can go too.
        let mut v = json!({"exchange-document": record()});
        compact_with(&mut v, &Options::new(&["classifications".into()], Some("de")));
        let r = &v["exchange-document"];
        assert_eq!(r["title"], full["title"]);
        assert_eq!(r["title_language"], json!(["en", "zh"]), "says the title lacks German");
        for k in ["ipc", "cpc", "cpc_additional", "other_classifications"] {
            assert!(r.get(k).is_none(), "{k} left out");
        }
        // An Italian representative record asked for in English: one language, named.
        let mut rec = record();
        rec["bibliographic-data"]["invention-title"] =
            json!({"$": "DISPOSITIVO A SEMICONDUTTORE", "@lang": "it"});
        let mut v = json!({"exchange-document": rec});
        compact_with(&mut v, &Options::new(&[], Some("en")));
        assert_eq!(v["exchange-document"]["title_language"], "it");
    }

    #[test]
    fn inventive_cpc_comes_first_and_additional_apart() {
        let pc = |grp: &str, value: Option<&str>| {
            let mut x = json!({"section": "H", "class": "10", "subclass": "D", "main-group": "30", "subgroup": grp,
                "classification-scheme": {"@scheme": "CPCI"}});
            if let Some(v) = value {
                x["classification-value"] = json!(v);
            }
            x
        };
        let c = json!({"patent-classification": [pc("66", Some("A")), pc("01", Some("I")), pc("02", None),
            pc("66", Some("I")), pc("03", Some("A")), pc("03", Some("A"))]});
        let (cpc, additional, other) = classifications(&c);
        // H10D30/66 is additional for one office, inventive for another: inventive, at its first place.
        assert_eq!(cpc, ["H10D30/66", "H10D30/01", "H10D30/02"]);
        assert_eq!(additional, ["H10D30/03"]);
        assert!(other.is_empty());
    }

    #[test]
    fn names_carry_their_country_and_group_across_records() {
        assert_eq!(split_country("LUAN JING-EN [CN]"), ("LUAN JING-EN", Some("CN")));
        assert_eq!(split_country("ACME [INC]"), ("ACME [INC]", None));
        assert_eq!(party("BOESCH THOMAS [CH]"), json!({"name": "BOESCH THOMAS", "country": "CH"}));
        assert_eq!(party("ACME"), json!({"name": "ACME"}));
        // Within a record, the spelling with a country wins over the same name without one.
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            dedup_names(names(&["LUAN JING-EN", "PAGANI ALBERTO [IT]", "LUAN JING-EN [CN]"])),
            names(&["LUAN JING-EN [CN]", "PAGANI ALBERTO [IT]"])
        );
        // Across records, person keys join reversed, hyphenated and accented forms.
        for (a, b) in [
            ("ALBERTO PAGANI", "PAGANI ALBERTO [IT]"),
            ("LUAN JINGEN", "LUAN JING-EN [CN]"),
            ("Moreau François", "MOREAU FRANCOIS [FR]"),
        ] {
            assert_eq!(group_key(a), group_key(b), "{a} / {b}");
        }
        assert_ne!(group_key("MARTIN JEAN"), group_key("MARTIN JEAN PIERRE"));
        // Company keys ignore spacing and punctuation, not legal forms.
        assert_eq!(company_key("NORDWIND CHIPS SRL [IT]"), company_key("NordwindChips S.r.l."));
        assert_eq!(company_key("NORDWIND CHIPS SRL"), "NORDWINDCHIPSSRL");
        assert_ne!(company_key("NORDWIND CHIPS SRL"), company_key("NORDWIND CHIPS INC"));
    }

    #[test]
    fn original_ipc_and_paragraph_numbers() {
        let mut rec = record();
        rec["bibliographic-data"]["classification-ipc"] =
            json!({"text": ["G06F  7/00", "G06N7/02"]});
        rec["abstract"] = json!([{"@lang": "en", "p": ["[0001] First.", "[12] Kept: too short to be a number."]}]);
        let mut v = json!({"exchange-document": rec});
        compact(&mut v);
        let r = &v["exchange-document"];
        assert_eq!(r["ipc_original"], json!(["G06F7/00", "G06N7/02"]));
        assert!(r.get("classification-ipc").is_none());
        assert_eq!(r["abstract"]["en"], "First.\n[12] Kept: too short to be a number.");
        assert_eq!(strip_paragraph_number("[0000]"), "");
        assert_eq!(strip_paragraph_number("[abcd] x"), "[abcd] x");
    }

    #[test]
    fn compacts_search_references() {
        let r = |n: &str| {
            json!({"@family-id": "98981350", "@system": "ops.epo.org",
            "document-id": {"@document-id-type": "docdb", "country": "US", "doc-number": n, "kind": "A1"}})
        };
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": "232",
            "ops:search-result": {"ops:publication-reference": [r("20260288660"), r("20260252351")]}}}});
        compact_references(&mut v);
        assert_eq!(
            v["ops:world-patent-data"]["ops:biblio-search"]["ops:search-result"]
                ["ops:publication-reference"],
            json!([{"publication": "US.20260288660.A1", "family_id": "98981350"},
                   {"publication": "US.20260252351.A1", "family_id": "98981350"}])
        );
        // A single hit comes as an object.
        let mut v = json!({"ops:search-result": {"ops:publication-reference": r("1")}});
        compact_references(&mut v);
        assert_eq!(
            v["ops:search-result"]["ops:publication-reference"],
            json!({"publication": "US.1.A1", "family_id": "98981350"})
        );
    }

    #[test]
    fn ipcr_text_forms() {
        assert_eq!(ipcr_symbol("G06F  13/    28            A I").as_deref(), Some("G06F13/28"));
        assert_eq!(ipcr_symbol("H01L  21/00").as_deref(), Some("H01L21/00"));
        assert_eq!(ipcr_symbol("G06N 3/063"), Some("G06N3/063".into()));
        assert_eq!(ipcr_symbol("G06N"), None);
    }
}
