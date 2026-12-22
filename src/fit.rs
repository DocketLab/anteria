//! Shrinking tool results to the response size limit (`ANTERIA_MAX_RESPONSE_CHARS`) without
//! breaking them.
//!
//! Cutting the text at the limit used to leave invalid JSON, which a model can work around but a
//! program cannot parse, and gave no idea of what was missing. [`fit_json_keep`] shrinks the value
//! itself, in steps, until its serialization fits:
//!
//! 1. Find the largest array that still has more than one element (search results, family
//!    members, legal events, CPC children, claim texts, description paragraphs, …) and drop
//!    elements from its end, just enough to get under the limit. Keeping the beginning keeps
//!    the best-ranked results and the start of a document.
//! 2. When no array can shrink further, cut the longest string (for example a description that
//!    OPS returns as a single block of text, which can be a whole patent application), keeping
//!    its beginning and marking the cut inside the text.
//!
//! What was removed is reported in a `"truncated"` member added to the top-level object (the
//! value is wrapped as `{"data": …}` if it is not an object), for example:
//!
//! ```json
//! "truncated": {
//!   "limit_chars": 100000,
//!   "removed": ["members: kept the first 12 of 40",
//!               "p: kept the first 180 of 512",
//!               "$: kept the first 20000 of 380000 characters"],
//!   "hint": "Narrow the request (smaller range, fewer numbers or constituents) to see the rest."
//! }
//! ```
//!
//! When the list cut short is the result list of a search (`published_search`,
//! `register_search`), the note also says which results are shown and gives the range that
//! fetches the rest, read from the `range` and `total` of the result (see
//! `crate::biblio::flatten_search`; OPS's own `ops:range` and `@total-result-count` are read too):
//!
//! ```json
//! "truncated": {
//!   "limit_chars": 100000,
//!   "removed": ["exchange-documents: kept the first 64 of 100"],
//!   "shown": "1-64",
//!   "next_range": "65-100",
//!   "hint": "Results 1-64 are shown. Call again with range '65-100' for the rest of this page."
//! }
//! ```
//!
//! When the cut list holds bibliographic records (`published_search` with constituents), the
//! note also lists the publications left out in `not_returned`, and the hint offers to get them
//! with `published_retrieve` instead: it returns the same records but counts against OPS's
//! retrieval quota, whereas the search service is the one OPS limits most (a few requests per
//! minute), so asking for `next_range` spends a scarce search request on results already found.
//!
//! When the list cut short is the record list of a retrieval (`published_retrieve`) or the member
//! list of a family (`family`), the note lists the publications that were left out, in the order
//! OPS sent them, so they can be asked for again:
//!
//! ```json
//! "truncated": {
//!   "limit_chars": 100000,
//!   "removed": ["records: kept the first 40 of 50"],
//!   "not_returned": ["EP.3346425.A1", "US.2020387352.A1", …],
//!   "hint": "10 publications are not returned (listed in 'not_returned'). Call again with them (format 'docdb')."
//! }
//! ```
//!
//! For a family the hint says to get the left-out members with `published_retrieve` or `legal`,
//! or to call `family` again without `include` (asking for the same family again would cut the
//! same members).
//!
//! [`fit_json_keep`] and [`fit_text_keep`] also hand what was left out to a callback, as a [`Rest`]
//! that can be shrunk and served in turn (see `crate::cache` and the `continue_result` tool). For
//! JSON this is possible when all the cutting happened in one place (one list or one string): the
//! rest is the same value with that list holding only the dropped elements, or that string only
//! its remainder. A search's rest also starts its `ops:range` where the part shown ended, so the
//! notes of later parts give the right `shown` and `next_range`. When the callback keeps the rest,
//! the note gives its `continuation` and `remaining` and the hint points to it first. Cuts in
//! several places have no such rest: the note then only has the hints below.
//!
//! [`fit_text`] does the same for plain text and XML: it cuts at the last line break (or else tag
//! end) before the limit and appends a note.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// Room kept for the `truncated` note itself (with a continuation and a long hint).
const NOTE_RESERVE: usize = 1_000;
/// Strings are never cut below this many characters.
const MIN_STRING: usize = 200;
/// The advice a note gives when nothing more can be served (no continuation token).
const HINT: &str =
    "Narrow the request (smaller range, fewer numbers or constituents) to see the rest.";

/// One step of a path into a JSON value.
#[derive(Clone, Debug, PartialEq)]
enum Seg {
    /// A member of an object.
    Key(String),
    /// An item of an array.
    Index(usize),
}

/// What a shrunk result left out, ready to be shrunk and served in turn.
#[derive(Clone, Debug, PartialEq)]
pub enum Rest {
    /// Part of a JSON result: the same shape, with only what was left out.
    Json(Value),
    /// The end of a plain-text or XML result.
    Text(String),
}

impl Rest {
    /// Size in characters, as served.
    pub fn size(&self) -> usize {
        match self {
            Rest::Json(v) => size(v),
            Rest::Text(t) => t.chars().count(),
        }
    }
}

/// Keeps a [`Rest`] and returns the continuation that gets it back and how many minutes it is
/// kept, or None when it cannot be kept (then the note has no continuation).
pub type Keep<'a> = &'a mut dyn FnMut(Rest) -> Option<(String, u64)>;

/// Serialized size of `v` in characters, as `serde_json::to_string` would produce it.
pub fn size(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => json_str_len(s),
        Value::Array(a) => 2 + a.iter().map(size).sum::<usize>() + a.len().saturating_sub(1),
        Value::Object(m) => {
            2 + m.iter().map(|(k, v)| json_str_len(k) + 1 + size(v)).sum::<usize>()
                + m.len().saturating_sub(1)
        }
    }
}

/// The length of `s` serialized as a JSON string, without serializing it.
fn json_str_len(s: &str) -> usize {
    // Quotes plus escapes; only control characters, quotes and backslashes are escaped.
    2 + s
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            c if (c as u32) < 0x20 => 6,
            _ => 1,
        })
        .sum::<usize>()
}

/// Largest shrinkable array (size, path) and longest string (size, path) in `v`.
struct Candidates {
    /// The largest array with more than one item, which can lose items.
    array: Option<(usize, Vec<Seg>)>,
    /// The longest string, which can be cut.
    string: Option<(usize, Vec<Seg>)>,
}

/// Fill `c` with the largest array and longest string in `v`; `path` is where `v` is.
fn find(v: &Value, path: &mut Vec<Seg>, c: &mut Candidates) {
    match v {
        Value::Array(a) => {
            let sz = size(v);
            if a.len() > 1 && c.array.as_ref().is_none_or(|(best, _)| sz > *best) {
                c.array = Some((sz, path.clone()));
            }
            for (i, x) in a.iter().enumerate() {
                path.push(Seg::Index(i));
                find(x, path, c);
                path.pop();
            }
        }
        Value::Object(m) => {
            for (k, x) in m {
                path.push(Seg::Key(k.clone()));
                find(x, path, c);
                path.pop();
            }
        }
        Value::String(s) => {
            let sz = json_str_len(s);
            if s.chars().count() > MIN_STRING
                && c.string.as_ref().is_none_or(|(best, _)| sz > *best)
            {
                c.string = Some((sz, path.clone()));
            }
        }
        _ => {}
    }
}

/// The value at `path` in `v`, if the path still leads somewhere.
fn get_mut<'a>(mut v: &'a mut Value, path: &[Seg]) -> Option<&'a mut Value> {
    for seg in path {
        v = match (seg, v) {
            (Seg::Key(k), Value::Object(m)) => m.get_mut(k)?,
            (Seg::Index(i), Value::Array(a)) => a.get_mut(*i)?,
            _ => return None,
        };
    }
    Some(v)
}

/// Name used in notes: the nearest object key on the path.
fn label(path: &[Seg]) -> String {
    path.iter()
        .rev()
        .find_map(|s| match s {
            Seg::Key(k) => Some(k.clone()),
            Seg::Index(_) => None,
        })
        .unwrap_or_else(|| "results".into())
}

/// `path` written as `/key[0]/key`, for the notes.
fn path_key(path: &[Seg]) -> String {
    path.iter()
        .map(|s| match s {
            Seg::Key(k) => format!("/{k}"),
            Seg::Index(i) => format!("[{i}]"),
        })
        .collect()
}

/// Serialize `v`, shrinking it as described in the module docs if it exceeds `max` characters,
/// and hand what was left out to `keep` when it can be served later.
pub fn fit_json_keep(mut v: Value, max: usize, keep: Keep) -> String {
    let full = size(&v);
    if full <= max {
        return v.to_string();
    }
    let target = max.saturating_sub(NOTE_RESERVE).max(MIN_STRING * 2);
    // path -> (label, original length, kept) for arrays; strings likewise in characters.
    let mut arrays: BTreeMap<String, (String, usize, usize)> = BTreeMap::new();
    // The search result list, if one was cut: (original length, kept).
    let mut results: Option<(usize, usize)> = None;
    // Publications dropped from a retrieval's records or a family's members, last first.
    let mut not_returned: Vec<String> = Vec::new();
    let mut not_returned_kind = None;
    let mut strings: BTreeMap<String, (String, usize, usize)> = BTreeMap::new();
    // For the rest: the path of each list or string cut, the elements dropped from a list (last
    // first) and the original text of a string.
    let mut cut_paths: BTreeMap<String, Vec<Seg>> = BTreeMap::new();
    let mut dropped: Vec<Value> = Vec::new();
    let mut original_text: Option<String> = None;

    for _ in 0..200 {
        // The numbers listed in `not_returned` take room in the note too.
        let listed: usize = not_returned.iter().map(|p| json_str_len(p) + 1).sum();
        let current = size(&v) + listed;
        if current <= target {
            break;
        }
        let excess = current - target;
        let mut c = Candidates { array: None, string: None };
        find(&v, &mut Vec::new(), &mut c);

        if let Some((_, path)) = c.array {
            let key = path_key(&path);
            let Some(Value::Array(a)) = get_mut(&mut v, &path) else { break };
            let original = arrays.get(&key).map(|e| e.1).unwrap_or(a.len());
            let mut removed = 0;
            let kind = publication_list(&path);
            while a.len() > 1 && removed < excess {
                let Some(x) = a.pop() else { break };
                removed += size(&x) + 1;
                if let Some(k) = kind {
                    if let Some(p) = publication_of(&x, k) {
                        removed = removed.saturating_sub(json_str_len(&p) + 1);
                        not_returned.push(p);
                    }
                    not_returned_kind = Some(k);
                }
                dropped.push(x);
            }
            cut_paths.insert(key.clone(), path.clone());
            if is_result_list(&path) {
                results = Some((original, a.len()));
            }
            arrays.insert(key, (label(&path), original, a.len()));
        } else if let Some((_, path)) = c.string {
            let key = path_key(&path);
            let Some(Value::String(s)) = get_mut(&mut v, &path) else { break };
            let chars = s.chars().count();
            let original = strings.get(&key).map(|e| e.1).unwrap_or(chars);
            // A little extra for the cut marker; the loop repeats if escapes make it short.
            let keep = chars.saturating_sub(excess + 64).max(MIN_STRING);
            if keep >= chars {
                break;
            }
            if original_text.is_none() {
                original_text = Some(s.clone());
            }
            cut_paths.insert(key.clone(), path.clone());
            let cut: String = s.chars().take(keep).collect();
            *s = format!("{cut} […cut…]");
            strings.insert(key, (label(&path), original, keep));
        } else {
            break;
        }
    }

    let mut removed: Vec<String> = arrays
        .values()
        .map(|(l, orig, kept)| format!("{l}: kept the first {kept} of {orig}"))
        .collect();
    removed.extend(
        strings
            .values()
            .map(|(l, orig, kept)| format!("{l}: kept the first {kept} of {orig} characters")),
    );
    let mut note = json!({ "limit_chars": max, "removed": removed, "hint": HINT });
    if let Some((paging, kept)) = results.and_then(|(_, kept)| Some((search_paging(&v)?, kept))) {
        add_next_range(&mut note, paging, kept);
    }
    if not_returned_kind == Some(PubList::SearchRecords) && note.get("next_range").is_none() {
        // Without a range to give, the cut list was not the page's own result list after all.
        not_returned.clear();
    }
    if let (Some(kind), false) = (not_returned_kind, not_returned.is_empty()) {
        not_returned.reverse();
        let n = not_returned.len();
        let (verb, it) = if n == 1 { ("is", "it") } else { ("are", "them") };
        note["hint"] = json!(match kind {
            PubList::Records => format!(
                "{n} publication{} {verb} not returned (listed in 'not_returned'). Call again with {it} (format 'docdb').",
                if n == 1 { "" } else { "s" }
            ),
            PubList::FamilyMembers => format!(
                "{n} family member{} {verb} not returned (listed in 'not_returned'). Get {it} with published_retrieve \
                 or legal (format 'docdb'), or call family without 'include' for the whole member list.",
                if n == 1 { "" } else { "s" }
            ),
            PubList::SearchRecords => format!(
                "Results {} are shown. The other {n} result{} of this page {verb} listed in 'not_returned': get {it} \
                 with published_retrieve (format 'docdb', the same constituents, omit and language), which uses \
                 OPS's retrieval quota, rather than with range '{}', which uses the much smaller search quota.",
                note["shown"].as_str().unwrap_or(""),
                if n == 1 { "" } else { "s" },
                note["next_range"].as_str().unwrap_or("")
            ),
        });
        note["not_returned"] = json!(not_returned);
    }
    if let Some((rest, remaining)) =
        rest_of(&v, &cut_paths, &arrays, &strings, dropped, original_text)
    {
        if let Some((token, minutes)) = keep(Rest::Json(rest)) {
            let fallback = note["hint"].as_str().unwrap_or(HINT).to_string();
            note["continuation"] = json!(token);
            note["remaining"] = json!(remaining);
            note["hint"] = json!(format!(
                "Get the rest ({remaining}) with continue_result and this 'continuation', at no OPS cost; it is kept \
                 for about {minutes} minutes. If it has expired: {fallback}"
            ));
        }
    }
    let mut out = match v {
        Value::Object(m) => m,
        other => {
            let mut m = Map::new();
            m.insert("data".into(), other);
            m
        }
    };
    out.insert("truncated".into(), note);
    let text = Value::Object(out).to_string();
    if text.chars().count() <= max {
        text
    } else {
        // Nothing left to shrink structurally (e.g. thousands of tiny keys): fall back to text.
        fit_text(&text, max)
    }
}

/// The rest of a value shrunk in one place only, and what it holds (for the note), e.g.
/// ("…the value with only the 28 dropped results…", "28 of 100 exchange-documents").
fn rest_of(
    shown: &Value,
    cut_paths: &BTreeMap<String, Vec<Seg>>,
    arrays: &BTreeMap<String, (String, usize, usize)>,
    strings: &BTreeMap<String, (String, usize, usize)>,
    mut dropped: Vec<Value>,
    original_text: Option<String>,
) -> Option<(Value, String)> {
    if cut_paths.len() != 1 {
        return None;
    }
    let (key, path) = cut_paths.iter().next()?;
    let mut rest = shown.clone();
    if let Some((label, original, kept)) = arrays.get(key) {
        dropped.reverse();
        let n = dropped.len();
        *get_mut(&mut rest, path)? = Value::Array(dropped);
        if is_result_list(path) {
            if let Some((first, _, _)) = search_paging(shown) {
                set_range_begin(&mut rest, first + *kept as u64);
            }
        }
        Some((rest, format!("{n} of {original} {label}")))
    } else {
        let (label, original, kept) = strings.get(key)?;
        let tail: String = original_text?.chars().skip(*kept).collect();
        *get_mut(&mut rest, path)? = json!(format!("[…continued…] {tail}"));
        Some((rest, format!("{} of {original} characters of {label}", original - kept)))
    }
}

/// Set the first position of a search's range in `v` (`range` of a flattened search, else the
/// `@begin` of the first `ops:range`): a search's rest starts after the part shown.
fn set_range_begin(v: &mut Value, begin: u64) -> bool {
    match v {
        Value::Object(m) => {
            if m.contains_key("hits") {
                if let Some(Value::String(r)) = m.get_mut("range") {
                    let end = r.split_once('-').map(|(_, e)| e.to_string()).unwrap_or_default();
                    *r = format!("{begin}-{end}");
                    return true;
                }
            }
            if let Some(Value::Object(r)) = m.get_mut("ops:range") {
                r.insert("@begin".into(), json!(begin.to_string()));
                return true;
            }
            m.values_mut().any(|x| set_range_begin(x, begin))
        }
        Value::Array(a) => a.iter_mut().any(|x| set_range_begin(x, begin)),
        _ => false,
    }
}

/// A search's result list: the top-level `hits` of a `published_search` result (see
/// `crate::biblio::flatten_search`), or an array directly under `ops:biblio-search` or
/// `ops:register-search` (not inside another array), e.g. `ops:search-result/ops:publication-reference`.
fn is_result_list(path: &[Seg]) -> bool {
    if is_hits(path) {
        return true;
    }
    let Some(start) = path.iter().position(
        |s| matches!(s, Seg::Key(k) if k == "ops:biblio-search" || k == "ops:register-search"),
    ) else {
        return false;
    };
    path[start..].iter().all(|s| matches!(s, Seg::Key(_)))
}

/// The `hits` of a flattened search: `{query, total, range, hits}`.
fn is_hits(path: &[Seg]) -> bool {
    matches!(path, [Seg::Key(k)] if k == "hits")
}

/// A list whose dropped elements are listed in `not_returned`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PubList {
    /// A retrieval's records: the top-level `records` of a flattened retrieval, or
    /// `exchange-documents/exchange-document`.
    Records,
    /// A family's members: the top-level `members` of a flattened family, or
    /// `ops:patent-family/ops:family-member`.
    FamilyMembers,
    /// A search's records: the `hits` of a flattened search, or `ops:biblio-search/…/exchange-documents`
    /// with each element wrapped as `{"exchange-document": …}`. References (hits without
    /// constituents) are not listed: they hold nothing more than their number.
    SearchRecords,
}

/// Which kind of publication list `path` is, if any. Only top-level lists count (not inside
/// another array): a search's wrappers or a member's own record are not one.
fn publication_list(path: &[Seg]) -> Option<PubList> {
    if is_hits(path) {
        return Some(PubList::SearchRecords);
    }
    // The members of a flattened family or legal result (see `crate::family::flatten`).
    if matches!(path, [Seg::Key(k)] if k == "members") {
        return Some(PubList::FamilyMembers);
    }
    // The records of a flattened retrieval (see `crate::biblio::flatten_retrieval`).
    if matches!(path, [Seg::Key(k)] if k == "records") {
        return Some(PubList::Records);
    }
    let n = path.len();
    if n < 2 || !path.iter().all(|s| matches!(s, Seg::Key(_))) {
        return None;
    }
    let key = |i: usize| match &path[i] {
        Seg::Key(k) => k.as_str(),
        Seg::Index(_) => "",
    };
    match (key(n - 2), key(n - 1)) {
        ("exchange-documents", "exchange-document") => Some(PubList::Records),
        ("ops:patent-family", "ops:family-member") => Some(PubList::FamilyMembers),
        ("ops:search-result", "exchange-documents") if is_result_list(path) => {
            Some(PubList::SearchRecords)
        }
        _ => None,
    }
}

/// The docdb number of a dropped element, if it has one.
/// A record: `publication` once compacted (see `crate::biblio`), else OPS's `@country`,
/// `@doc-number` and `@kind`. A family member: `publication` once compacted (see
/// `crate::family`), else its `publication-reference`.
fn publication_of(x: &Value, kind: PubList) -> Option<String> {
    let joined = |o: &Value, keys: [&str; 3]| {
        let parts: Vec<&str> =
            keys.iter().filter_map(|k| o.get(*k).and_then(Value::as_str)).collect();
        (parts.len() >= 2).then(|| parts.join("."))
    };
    match kind {
        PubList::Records => x
            .get("publication")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| joined(x, ["@country", "@doc-number", "@kind"])),
        PubList::SearchRecords => match x {
            // Several stages of one publication (full-cycle): the first names it.
            Value::Array(stages) => publication_of(stages.first()?, PubList::Records),
            _ => match x.get("exchange-document") {
                Some(doc) => publication_of(doc, PubList::Records),
                None => {
                    let record =
                        x.as_object()?.keys().any(|k| k != "publication" && k != "family_id");
                    if record {
                        publication_of(x, PubList::Records)
                    } else {
                        None
                    }
                }
            },
        },
        PubList::FamilyMembers => {
            if let Some(p) = x.get("publication").and_then(Value::as_str) {
                return Some(p.to_string());
            }
            let ids = x.get("publication-reference")?.get("document-id")?;
            let list: &[Value] = match ids {
                Value::Array(a) => a,
                one => std::slice::from_ref(one),
            };
            let docdb = list
                .iter()
                .find(|d| d.get("@document-id-type").and_then(Value::as_str) == Some("docdb"))?;
            joined(docdb, ["country", "doc-number", "kind"])
        }
    }
}

/// (first, last, total) of the page a search returned, from its `ops:range` and
/// `@total-result-count`.
fn search_paging(v: &Value) -> Option<(u64, u64, Option<u64>)> {
    let num = |x: Option<&Value>| match x? {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    };
    match v {
        Value::Object(m) => {
            // A flattened search: "range": "101-200", "total": 1234.
            if let (Some(Value::String(r)), true) = (m.get("range"), m.contains_key("hits")) {
                if let Some((a, b)) = r.split_once('-') {
                    if let (Ok(first), Ok(last)) = (a.trim().parse(), b.trim().parse()) {
                        return Some((first, last, num(m.get("total"))));
                    }
                }
            }
            if let Some(r) = m.get("ops:range") {
                if let (Some(first), Some(last)) = (num(r.get("@begin")), num(r.get("@end"))) {
                    return Some((first, last, num(m.get("@total-result-count"))));
                }
            }
            m.values().find_map(search_paging)
        }
        Value::Array(a) => a.iter().find_map(search_paging),
        _ => None,
    }
}

/// Tell the caller, in `note`, which results of the page `(first, last, total)` the `kept` ones
/// are, and the range that gets the rest.
fn add_next_range(note: &mut Value, (first, last, total): (u64, u64, Option<u64>), kept: usize) {
    let end = total.map_or(last, |t| last.min(t));
    let shown_last = first + kept as u64 - 1;
    note["shown"] = json!(format!("{first}-{shown_last}"));
    if shown_last < end {
        let next = format!("{}-{end}", shown_last + 1);
        note["hint"] = json!(format!(
            "Results {first}-{shown_last} are shown. Call again with range '{next}' for the rest of this page."
        ));
        note["next_range"] = json!(next);
    }
}

/// Cut plain text or XML at the last line break or tag end before the limit (in characters),
/// with a note.
pub fn fit_text(s: &str, max: usize) -> String {
    fit_text_keep(s, max, &mut |_| None)
}

/// [`fit_text`], handing the text left out to `keep`.
pub fn fit_text_keep(s: &str, max: usize, keep: Keep) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    // Byte offset of the character where the cut falls, leaving room for the note.
    let keep_chars = max.saturating_sub(400).max(1);
    let cut = s.char_indices().nth(keep_chars).map_or(s.len(), |(i, _)| i);
    let head = &s[..cut];
    // Prefer a natural boundary if one is reasonably close to the limit.
    let near = |i: &usize| *i + 1 >= cut / 2;
    let boundary = head
        .rfind('\n')
        .filter(near)
        .or_else(|| head.rfind('>').filter(near))
        .map(|i| i + 1)
        .unwrap_or(cut);
    let shown = s[..boundary].chars().count();
    let hint = match keep(Rest::Text(s[boundary..].to_string())) {
        Some((token, minutes)) => format!(
            "Get the other {} characters with continue_result and continuation '{token}', at no OPS cost; it is \
             kept for about {minutes} minutes. If it has expired: {HINT}",
            total - shown
        ),
        None => HINT.to_string(),
    };
    format!("{}\n\n[Truncated: showing {shown} of {total} characters. {hint}]", &s[..boundary])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`fit_json_keep`] keeping nothing.
    fn fit_json(v: Value, max: usize) -> String {
        fit_json_keep(v, max, &mut |_| None)
    }

    #[test]
    fn flattened_search_pages_give_range_not_returned_and_rest() {
        let rec = |i: usize| json!({"publication": format!("EP.{i}.A1"), "family_id": i.to_string(), "abstract": {"en": "y".repeat(400)}});
        let v = json!({"query": "ti=x", "total": 1234, "range": "101-200", "hits": (101..=200).map(rec).collect::<Vec<_>>()});
        let mut kept = None;
        let back: Value = serde_json::from_str(&fit_json_keep(v, 20_000, &mut |r| {
            kept = Some(r);
            None
        }))
        .unwrap();
        let shown = back["hits"].as_array().unwrap().len();
        let note = &back["truncated"];
        assert_eq!(note["shown"], format!("101-{}", 100 + shown));
        assert_eq!(note["next_range"], format!("{}-200", 101 + shown));
        let nr = note["not_returned"].as_array().unwrap();
        assert_eq!(nr.len(), 100 - shown);
        assert_eq!(nr[0], format!("EP.{}.A1", 101 + shown));
        assert!(note["hint"].as_str().unwrap().contains("published_retrieve"), "{note}");
        // The rest starts where the part shown ended.
        let Some(Rest::Json(rest)) = kept else { panic!("no rest") };
        assert_eq!(rest["range"], format!("{}-200", 101 + shown));
        assert_eq!(rest["hits"][0]["publication"], format!("EP.{}.A1", 101 + shown));

        // References only: the range, but nothing listed to retrieve.
        let refs: Vec<Value> = (1..=100)
            .map(|i| json!({"publication": format!("EP.{i}.A1"), "family_id": "1".repeat(200)}))
            .collect();
        let back: Value = serde_json::from_str(&fit_json(
            json!({"total": 100, "range": "1-100", "hits": refs}),
            8_000,
        ))
        .unwrap();
        assert!(back["truncated"]["next_range"].is_string(), "{}", back["truncated"]);
        assert!(back["truncated"].get("not_returned").is_none(), "{}", back["truncated"]);

        // Register documents: the range too, and nothing listed to retrieve.
        let docs: Vec<Value> = (1..=25).map(|i| json!({"@produced-by": "RO", "reg:bibliographic-data": {"@id": format!("EP{i}P"), "x": "z".repeat(600)}})).collect();
        let back: Value = serde_json::from_str(&fit_json(
            json!({"query": "pa=x", "total": 43, "range": "1-25", "hits": docs}),
            8_000,
        ))
        .unwrap();
        let note = &back["truncated"];
        let shown = back["hits"].as_array().unwrap().len();
        assert_eq!(
            (note["shown"].clone(), note["next_range"].clone()),
            (json!(format!("1-{shown}")), json!(format!("{}-25", shown + 1)))
        );
        assert!(note.get("not_returned").is_none(), "{note}");
    }

    #[test]
    fn size_matches_serialization() {
        let v = json!({"a": [1, 2.5, null, true, false], "é\"\n": "x\u{1}y\\", "n": {"m": []}});
        assert_eq!(size(&v), v.to_string().chars().count());
    }

    #[test]
    fn small_values_are_untouched() {
        let v = json!({"results": [1, 2, 3]});
        assert_eq!(fit_json(v.clone(), 1000), v.to_string());
    }

    #[test]
    fn drops_trailing_items_of_the_largest_list() {
        let members: Vec<Value> =
            (0..40).map(|i| json!({"id": i, "text": "x".repeat(200)})).collect();
        let v = json!({"family": {"members": members, "count": 40}});
        let out = fit_json(v, 3000);
        assert!(out.len() <= 3000, "{}", out.len());
        let back: Value = serde_json::from_str(&out).expect("valid JSON");
        let kept = back["family"]["members"].as_array().unwrap();
        assert!(kept.len() < 40 && kept.len() >= 5);
        assert_eq!(kept[0]["id"], 0, "the beginning is kept");
        assert_eq!(back["family"]["count"], 40);
        let note = &back["truncated"];
        assert_eq!(note["limit_chars"], 3000);
        assert_eq!(note["removed"][0], format!("members: kept the first {} of 40", kept.len()));
    }

    #[test]
    fn whole_patent_application() {
        // A description as OPS returns it: hundreds of paragraphs, about 600 KB, plus claims.
        let paragraphs: Vec<Value> = (0..500)
            .map(|i| json!({"$": format!("[{i:04}] {}", "The invention relates to… ".repeat(48))}))
            .collect();
        let claims: Vec<Value> =
            (0..30).map(|i| json!(format!("{}. A method according to claim 1 …", i + 1))).collect();
        let v = json!({"ops:world-patent-data": {"ftxt:fulltext-documents": {"ftxt:fulltext-document": {
            "description": {"p": paragraphs}, "claims": {"claim": {"claim-text": claims}}}}}});
        assert!(v.to_string().len() > 600_000);
        let out = fit_json(v, 100_000);
        let n = out.chars().count();
        assert!(n <= 100_000, "{n}");
        let back: Value = serde_json::from_str(&out).unwrap();
        let doc =
            &back["ops:world-patent-data"]["ftxt:fulltext-documents"]["ftxt:fulltext-document"];
        let p = doc["description"]["p"].as_array().unwrap();
        assert!(p.len() > 50 && p.len() < 500);
        assert!(p[0]["$"].as_str().unwrap().starts_with("[0000]"));
        assert_eq!(
            doc["claims"]["claim"]["claim-text"].as_array().unwrap().len(),
            30,
            "the small list is untouched"
        );
        assert!(back["truncated"]["removed"][0].as_str().unwrap().starts_with("p: kept the first"));
        assert!(n > 90_000, "uses the space it has: {n}");
    }

    #[test]
    fn one_huge_string() {
        // A description delivered as a single block of text.
        let v = json!({"description": "Lorem ipsum dolor sit amet. ".repeat(20_000), "title": "T"});
        let out = fit_json(v, 50_000);
        assert!(out.len() <= 50_000, "{}", out.len());
        let back: Value = serde_json::from_str(&out).unwrap();
        let d = back["description"].as_str().unwrap();
        assert!(d.starts_with("Lorem ipsum") && d.ends_with("[…cut…]"));
        assert_eq!(back["title"], "T");
        assert!(back["truncated"]["removed"][0].as_str().unwrap().contains("of 560000 characters"));
    }

    #[test]
    fn non_ascii_and_non_object_values() {
        let v = json!(vec!["日本語のテキスト。".repeat(50); 100]);
        assert_eq!(size(&v), v.to_string().chars().count());
        let out = fit_json(v, 5_000);
        // The limit counts characters: Japanese text (3 bytes each) gets the same room as ASCII.
        let n = out.chars().count();
        assert!((3_500..=5_000).contains(&n), "{n} characters, {} bytes", out.len());
        let back: Value = serde_json::from_str(&out).unwrap();
        assert!(back["data"].as_array().unwrap().len() < 100);
        assert!(back["truncated"].is_object());
    }

    #[test]
    fn search_note_gives_the_next_range() {
        let docs: Vec<Value> = (0..100)
            .map(|i| json!({"exchange-document": {"publication": format!("EP.{i}.A1"), "abstract": "x".repeat(500)}}))
            .collect();
        let v = json!({"ops:world-patent-data": {"ops:biblio-search": {
            "@total-result-count": "530",
            "ops:range": {"@begin": "101", "@end": "200"},
            "ops:search-result": {"exchange-documents": docs}}}});
        let out = fit_json(v, 20_000);
        let back: Value = serde_json::from_str(&out).unwrap();
        let kept = back["ops:world-patent-data"]["ops:biblio-search"]["ops:search-result"]
            ["exchange-documents"]
            .as_array()
            .unwrap()
            .len();
        assert!(kept > 10 && kept < 100, "{kept}");
        let note = &back["truncated"];
        assert_eq!(note["shown"], format!("101-{}", 100 + kept));
        assert_eq!(note["next_range"], format!("{}-200", 101 + kept));
        assert!(note["hint"].as_str().unwrap().contains(&format!("range '{}-200'", 101 + kept)));
        // The records left out are listed, in page order, so published_retrieve can get them.
        let expected: Vec<String> = (kept..100).map(|i| format!("EP.{i}.A1")).collect();
        assert_eq!(note["not_returned"], json!(expected));
        let hint = note["hint"].as_str().unwrap();
        assert!(
            hint.starts_with(&format!(
                "Results 101-{} are shown. The other {} results",
                100 + kept,
                100 - kept
            )),
            "{hint}"
        );
        assert!(hint.contains("published_retrieve"), "{hint}");
    }

    #[test]
    fn a_long_not_returned_list_still_fits_as_json() {
        // 90 of 100 records dropped: their numbers alone overflow the room kept for the note.
        let recs: Vec<Value> = (0..100)
            .map(|i| json!({"publication": format!("US.2026{i:07}.A1"), "pad": "x".repeat(150)}))
            .collect();
        let v = json!({"exchange-documents": {"exchange-document": recs}});
        let out = fit_json(v, 3_000);
        assert!(out.chars().count() <= 3_000, "{}", out.len());
        let back: Value = serde_json::from_str(&out).expect("valid JSON");
        let kept = back["exchange-documents"]["exchange-document"].as_array().unwrap().len();
        assert_eq!(back["truncated"]["not_returned"].as_array().unwrap().len(), 100 - kept);
    }

    #[test]
    fn flattened_retrieval_lists_the_records_left_out() {
        let recs: Vec<Value> = (0..50)
            .map(|i| json!({"publication": format!("EP.{i}.A1"), "pad": "x".repeat(300)}))
            .collect();
        let back: Value = serde_json::from_str(&fit_json(json!({"records": recs}), 5_000)).unwrap();
        let kept = back["records"].as_array().unwrap().len();
        assert!(kept > 0 && kept < 50);
        let expected: Vec<String> = (kept..50).map(|i| format!("EP.{i}.A1")).collect();
        assert_eq!(back["truncated"]["not_returned"], json!(expected));
        assert_eq!(
            back["truncated"]["removed"],
            json!([format!("records: kept the first {kept} of 50")])
        );
    }

    #[test]
    fn last_page_stops_at_the_total() {
        let refs: Vec<Value> =
            (0..30).map(|i| json!({"@family-id": i.to_string(), "pad": "y".repeat(300)})).collect();
        let v = json!({"ops:world-patent-data": {"ops:register-search": {
            "@total-result-count": "530",
            "ops:range": {"@begin": "501", "@end": "600"},
            "reg:register-documents": {"reg:register-document": refs}}}});
        let back: Value = serde_json::from_str(&fit_json(v, 3_000)).unwrap();
        let kept = back["ops:world-patent-data"]["ops:register-search"]["reg:register-documents"]
            ["reg:register-document"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(back["truncated"]["next_range"], format!("{}-530", 501 + kept));
    }

    #[test]
    fn no_next_range_when_a_nested_list_was_cut() {
        // One search result whose own long list is what gets cut: no range to suggest.
        let v = json!({"ops:world-patent-data": {"ops:biblio-search": {
            "@total-result-count": "1", "ops:range": {"@begin": "1", "@end": "1"},
            "ops:search-result": {"exchange-documents": [{"exchange-document": {"citations": vec!["z".repeat(100); 100]}}]}}}});
        let back: Value = serde_json::from_str(&fit_json(v, 3_000)).unwrap();
        assert!(back["truncated"].get("next_range").is_none());
        assert!(back["truncated"].get("not_returned").is_none());
        assert_eq!(back["truncated"]["hint"], HINT);
    }

    #[test]
    fn retrieval_note_lists_what_was_not_returned() {
        // Compacted records (publication) and raw ones (attributes) alike.
        let mut docs: Vec<Value> = (0..30)
            .map(|i| json!({"publication": format!("EP.{i}.A1"), "abstract": "x".repeat(400)}))
            .collect();
        docs.push(json!({"@country": "US", "@doc-number": "123", "@kind": "B2", "abstract": "y".repeat(400)}));
        let v =
            json!({"ops:world-patent-data": {"exchange-documents": {"exchange-document": docs}}});
        let back: Value = serde_json::from_str(&fit_json(v, 6_000)).unwrap();
        let kept = back["ops:world-patent-data"]["exchange-documents"]["exchange-document"]
            .as_array()
            .unwrap()
            .len();
        let missing: Vec<String> = back["truncated"]["not_returned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect();
        let mut expected: Vec<String> = (kept..30).map(|i| format!("EP.{i}.A1")).collect();
        expected.push("US.123.B2".into());
        assert_eq!(missing, expected);
        assert!(back["truncated"]["hint"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{} publications are not returned", 31 - kept)));
        assert!(back["truncated"].get("next_range").is_none());
    }

    #[test]
    fn family_note_lists_members_not_returned() {
        // Members as OPS sends them: references in docdb and epodoc form, then legal events.
        let members: Vec<Value> = (0..40)
            .map(|i| json!({
                "@family-id": "60190579",
                "publication-reference": {"document-id": [
                    {"@document-id-type": "docdb", "country": "CN", "date": "20180710", "doc-number": format!("1082689{i:02}"), "kind": "A"},
                    {"@document-id-type": "epodoc", "date": "20180710", "doc-number": format!("CN1082689{i:02}")}]},
                "ops:legal": [{"code": "PB01", "desc": "PUBLICATION", "details": {"x": "w".repeat(300)}}]
            }))
            .collect();
        let v = json!({"ops:world-patent-data": {"ops:patent-family": {"@total-result-count": "40", "ops:family-member": members}}});
        let back: Value = serde_json::from_str(&fit_json(v, 8_000)).unwrap();
        let kept = back["ops:world-patent-data"]["ops:patent-family"]["ops:family-member"]
            .as_array()
            .unwrap()
            .len();
        assert!(kept > 5 && kept < 40, "{kept}");
        let expected: Vec<String> = (kept..40).map(|i| format!("CN.1082689{i:02}.A")).collect();
        assert_eq!(back["truncated"]["not_returned"], json!(expected));
        let hint = back["truncated"]["hint"].as_str().unwrap();
        assert!(
            hint.starts_with(&format!("{} family members are not returned", 40 - kept)),
            "{hint}"
        );
        assert!(hint.contains("without 'include'"), "{hint}");
    }

    #[test]
    fn no_not_returned_for_nested_lists_or_search_wrappers() {
        let wrapped: Vec<Value> = (0..40)
            .map(|i| json!({"exchange-document": {"publication": format!("EP.{i}.A1"), "pad": "z".repeat(300)}}))
            .collect();
        // One family member whose own legal events are what gets cut.
        let events: Vec<Value> =
            (0..40).map(|_| json!({"code": "PG25", "details": {"x": "z".repeat(300)}})).collect();
        let member = json!({"publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": "1", "kind": "A1"}},
                            "ops:legal": events});
        for v in [
            json!({"ops:search-result": {"exchange-documents": wrapped}}),
            json!({"ops:patent-family": {"ops:family-member": [member]}}),
        ] {
            let back: Value = serde_json::from_str(&fit_json(v, 3_000)).unwrap();
            assert!(back["truncated"].get("not_returned").is_none(), "{}", back["truncated"]);
        }
    }

    /// Fit `v`, keeping rests in `store`; returns the parsed part.
    fn part(v: Value, max: usize, store: &mut Vec<Rest>) -> Value {
        let out = fit_json_keep(v, max, &mut |r| {
            store.push(r);
            Some((format!("c_{}", store.len() - 1), 15))
        });
        assert!(out.chars().count() <= max, "{} > {max}", out.chars().count());
        serde_json::from_str(&out).expect("valid JSON")
    }

    #[test]
    fn search_rest_reads_as_the_rest_of_the_page() {
        let docs: Vec<Value> = (0..100)
            .map(|i| json!({"exchange-document": {"publication": format!("EP.{i}.A1"), "abstract": "x".repeat(500)}}))
            .collect();
        let mut v = json!({"ops:world-patent-data": {"ops:biblio-search": {
            "@total-result-count": "530",
            "ops:range": {"@begin": "101", "@end": "200"},
            "ops:search-result": {"exchange-documents": docs}}}});
        let mut store = Vec::new();
        let mut seen = Vec::new();
        for n in 0.. {
            let back = part(v, 20_000, &mut store);
            let page = &back["ops:world-patent-data"]["ops:biblio-search"];
            let docs = page["ops:search-result"]["exchange-documents"].as_array().unwrap();
            let first = 101 + seen.len();
            assert_eq!(
                page["ops:range"]["@begin"],
                first.to_string(),
                "part {n} starts where the last ended"
            );
            seen.extend(
                docs.iter()
                    .map(|d| d["exchange-document"]["publication"].as_str().unwrap().to_string()),
            );
            let Some(note) = back.get("truncated") else { break };
            assert_eq!(note["continuation"], format!("c_{n}"));
            assert_eq!(note["shown"], format!("{first}-{}", first + docs.len() - 1));
            assert_eq!(
                note["remaining"],
                format!(
                    "{} of {} exchange-documents",
                    200 - first - docs.len() + 1,
                    100 - (first - 101)
                )
            );
            let hint = note["hint"].as_str().unwrap();
            assert!(
                hint.starts_with("Get the rest (")
                    && hint.contains("about 15 minutes. If it has expired: Results"),
                "{hint}"
            );
            v = match store[n].clone() {
                Rest::Json(v) => v,
                Rest::Text(_) => unreachable!(),
            };
        }
        assert_eq!(
            seen,
            (0..100).map(|i| format!("EP.{i}.A1")).collect::<Vec<_>>(),
            "every result once, in order"
        );
        assert!(store.len() >= 3, "{}", store.len());
    }

    #[test]
    fn string_rest_continues_the_text() {
        let text: String = (0..3_000).map(|i| format!("w{i} ")).collect();
        let v = json!({"ops:world-patent-data": {"ftxt:fulltext-documents": {"description": {"p": text.clone()}}}});
        let mut store = Vec::new();
        let back = part(v, 8_000, &mut store);
        let shown = back["ops:world-patent-data"]["ftxt:fulltext-documents"]["description"]["p"]
            .as_str()
            .unwrap();
        let head = shown.strip_suffix(" […cut…]").unwrap();
        let Rest::Json(rest) = &store[0] else { panic!() };
        let tail = rest["ops:world-patent-data"]["ftxt:fulltext-documents"]["description"]["p"]
            .as_str()
            .unwrap();
        assert_eq!(format!("{head}{}", tail.strip_prefix("[…continued…] ").unwrap()), text);
        assert!(back["truncated"]["remaining"].as_str().unwrap().ends_with("characters of p"));
    }

    #[test]
    fn no_rest_when_cut_in_several_places_or_not_kept() {
        // Two lists of equal weight: both get cut, so no single rest exists.
        let v = json!({"a": vec!["x".repeat(100); 60], "b": vec!["y".repeat(100); 60]});
        let mut store = Vec::new();
        let back = part(v.clone(), 6_000, &mut store);
        assert!(
            store.is_empty() && back["truncated"].get("continuation").is_none(),
            "{}",
            back["truncated"]
        );
        // A rest the callback does not keep leaves the note as before.
        let one = json!({"a": vec!["x".repeat(100); 120]});
        let back: Value = serde_json::from_str(&fit_json_keep(one, 6_000, &mut |_| None)).unwrap();
        assert!(back["truncated"].get("continuation").is_none());
        assert_eq!(back["truncated"]["hint"], HINT);
    }

    #[test]
    fn retrieval_rest_holds_exactly_the_records_not_returned() {
        let recs: Vec<Value> = (0..50)
            .map(|i| json!({"publication": format!("EP.{i}.A1"), "pad": "z".repeat(300)}))
            .collect();
        let mut store = Vec::new();
        let back =
            part(json!({"exchange-documents": {"exchange-document": recs}}), 8_000, &mut store);
        let Rest::Json(rest) = &store[0] else { panic!() };
        let pubs: Vec<Value> = rest["exchange-documents"]["exchange-document"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["publication"].clone())
            .collect();
        assert_eq!(json!(pubs), back["truncated"]["not_returned"]);
    }

    #[test]
    fn text_rest_continues_where_the_part_ends() {
        let xml = "<a>\n".to_string() + &"<item>value</item>\n".repeat(1000);
        let mut kept = None;
        let out = fit_text_keep(&xml, 2_000, &mut |r| {
            kept = Some(r);
            Some(("c_t".into(), 15))
        });
        assert!(out.chars().count() <= 2_000);
        let (body, note) = out.split_once("\n\n[Truncated").unwrap();
        assert!(note.contains("continue_result and continuation 'c_t'"), "{note}");
        let Some(Rest::Text(rest)) = kept else { panic!() };
        assert_eq!(format!("{body}{rest}"), xml);
    }

    #[test]
    fn text_is_cut_at_a_boundary() {
        let xml = "<a>\n".to_string() + &"<item>value</item>\n".repeat(1000);
        let out = fit_text(&xml, 2000);
        assert!(out.len() <= 2000, "{}", out.len());
        let (body, note) = out.split_once("\n\n[Truncated").unwrap();
        assert!(body.ends_with("</item>\n"), "{body:?}");
        assert!(note.contains(&format!("of {} characters", xml.len())));
        assert_eq!(fit_text("short", 100), "short");
        // Counts in the note are characters, not bytes, for non-ASCII text too.
        let ja = "特許請求の範囲。\n".repeat(500); // 9 characters, 25 bytes per line
        let out = fit_text(&ja, 2000);
        let n = out.chars().count();
        assert!((1_500..=2_000).contains(&n), "{n} characters, {} bytes", out.len());
        let (body, note) = out.split_once("\n\n[Truncated").unwrap();
        assert!(
            note.contains(&format!("showing {} of 4500 characters", body.chars().count())),
            "{note}"
        );
    }
}
