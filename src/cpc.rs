//! Compact rendering of OPS CPC scheme responses for `cpc_retrieve`.
//!
//! OPS answers `classification/cpc/…` with XML (its JSON variant is broken, see
//! `ops::OpsClient::send`). About half of that XML is bookkeeping a model has no use for:
//! namespace declarations, a stylesheet reference, and attributes such as `sort-key`,
//! `link-file`, `date-revised`, `breakdown-code` or `c-set-subsequent-allowed`. OPS also
//! wraps some groups in title-less `classification-item` elements that repeat the symbol.
//! Deep trees (`depth: all`) therefore hit the response size limit far too early.
//!
//! [`compact`] turns the XML into this JSON, keeping only what describes the scheme:
//!
//! ```json
//! {
//!   "navigation": { "prev": "H01M8/00", "next": "H01M12/00" },      // only with navigation
//!   "items": [{
//!     "symbol": "H01M10/0525",
//!     "level": 10,                    // OPS level: 2 section … 5 subclass, 6+ groups
//!     "title": "Rocking-chair batteries, i.e. …",
//!     "notes": "This group covers …", // notes and warnings, paragraphs on separate lines
//!     "not_allocatable": true,        // flags appear only when true
//!     "additional_only": true,
//!     "has_children": true,           // only when children exist but were not requested
//!     "children": [ … ]               // same shape, nested (depth or ancestors)
//!   }]
//! }
//! ```
//!
//! Title parts are joined with "; " (CPC's own separator) and explanations are kept in
//! brackets, e.g. "Accumulators with non-aqueous electrolyte (H01M10/39 takes precedence)".
//! Title-less wrapper items are dropped and their children moved up to the parent.
//! If the XML cannot be parsed, the caller returns it unchanged.
//!
//! [`compact_search`] does the same for `cpc_search`. It too asks OPS for XML: the JSON variant
//! loses the order of mixed text, so an explanation cannot be put back in its place. It returns
//! `{"results": [{"symbol": "H01M10/00", "title": "…", "percentage": 2.14}], "tagging": […]}`:
//! main groups only (OPS's search never goes deeper), ranked by the percent of matching documents
//! classified in each. Tagging groups (section Y, indexing schemes numbered from 2000), which
//! can never be a main field, go to `tagging`: for "lithium battery cathode" OPS ranks Y02E60/00
//! first, above H01M10/00. OPS's `total-result-count` is dropped: it echoes the end of the requested range (e.g. 10
//! for the default 1-10) rather than counting results, and often exceeds the entries returned.

use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{json, Map, Value};

/// Convert an OPS `cpc_search` XML response to compact JSON. `None` if it is not one.
pub fn compact_search(xml: &[u8]) -> Option<Value> {
    let parsed = parse(xml)?;
    if !parsed.is_search {
        return None;
    }
    let results: Vec<Value> = parsed
        .stats
        .into_iter()
        .map(|item| {
            let title = item
                .title_parts
                .iter()
                .map(|p| tidy(p))
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>();
            let mut m = Map::new();
            m.insert("symbol".into(), json!(item.symbol.trim()));
            m.insert("title".into(), json!(title.join("; ")));
            if let Some(p) = item.percentage {
                m.insert("percentage".into(), json!((p * 100.0).round() / 100.0));
            }
            Value::Object(m)
        })
        .collect();
    let (tagging, results): (Vec<Value>, Vec<Value>) =
        results.into_iter().partition(|r| r["symbol"].as_str().is_some_and(is_tagging));
    let mut out = json!({ "results": results });
    if !tagging.is_empty() {
        out["tagging"] = json!(tagging);
    }
    // A strong match typically puts the top group well above 1% of matching documents.
    let all_small = results.iter().all(|r| r["percentage"].as_f64().is_some_and(|p| p < 1.0));
    if results.is_empty() && !tagging.is_empty() {
        out["note"] =
            json!("Only tagging groups were returned: try more specific technical words.");
    } else if results.is_empty() {
        out["note"] = json!("No groups returned for these words.");
    } else if all_small {
        out["note"] = json!(
            "Every group covers under 1% of the matching documents, so these words matched few \
            or unrelated documents and the groups are probably noise. Try 2-3 different concrete words, or \
            browse the area you expect instead."
        );
    }
    Some(out)
}

/// A tagging group, which CPC allows only as an additional symbol, never as the main field: the
/// whole of section Y (e.g. Y02E60/00, climate-change mitigation) and the indexing schemes
/// numbered from 2000 (e.g. G05B2219/00, H01L2924/00).
fn is_tagging(symbol: &str) -> bool {
    if symbol.starts_with('Y') {
        return true;
    }
    let group = symbol.get(4..).and_then(|g| g.split('/').next()).unwrap_or("");
    group.parse::<u32>().is_ok_and(|n| n >= 2000)
}

/// Shorten a [`compact`] result for browsing large subtrees: drop `notes`, and remove bracketed
/// passages that refer to other groups from titles, e.g. "Error detection; Monitoring (error
/// detection in information storage G11B20/18; in static stores G11C29/00)" becomes "Error
/// detection; Monitoring". Precedence explanations such as "(H01M10/39 takes precedence)" go
/// too: they are references as well, and the full view keeps them.
pub fn brief(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("notes");
            if let Some(Value::String(t)) = m.get_mut("title") {
                *t = strip_references(t);
            }
            m.values_mut().for_each(brief);
        }
        Value::Array(a) => a.iter_mut().for_each(brief),
        _ => {}
    }
}

/// Reshape a [`compact`] result asked with `ancestors`: OPS nests the requested entry inside
/// every entry above it, down to 8 levels deep, each with its full notes (several kB for a
/// section). Put the entry first as the only item and its ancestors in a flat
/// `ancestors: [{symbol, level, title}]` list, outermost first, without notes or references to
/// other groups. Left as is if the entry is not found.
pub fn lift_entry(v: &mut Value, symbol: &str) {
    let wanted: String =
        symbol.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase();
    let Some(items) = v.get_mut("items").and_then(Value::as_array_mut) else { return };
    // Already on top: nothing above it was returned.
    if items.iter().any(|i| i["symbol"] == wanted.as_str()) {
        return;
    }
    let mut chain = Vec::new();
    let Some(entry) = find_entry(items, &wanted, &mut chain) else { return };
    chain.reverse();
    v["items"] = json!([entry]);
    v["ancestors"] = Value::Array(chain);
}

/// Take the entry for `wanted` out of `items`, adding the entries above it to `chain`, nearest
/// first.
fn find_entry(items: &mut [Value], wanted: &str, chain: &mut Vec<Value>) -> Option<Value> {
    for item in items.iter_mut() {
        if item["symbol"] == wanted {
            return Some(item.take());
        }
        let Some(children) = item.get_mut("children").and_then(Value::as_array_mut) else {
            continue;
        };
        if let Some(found) = find_entry(children, wanted, chain) {
            let mut m = Map::new();
            for k in ["symbol", "level"] {
                if let Some(x) = item.get(k) {
                    m.insert(k.into(), x.clone());
                }
            }
            let heading = item["level"].as_i64().is_some_and(|l| l <= 5);
            m.insert(
                "title".into(),
                json!(readable_title(item["title"].as_str().unwrap_or(""), heading)),
            );
            chain.push(Value::Object(m));
            return Some(found);
        }
    }
    None
}

/// True if `s` contains something shaped like a CPC symbol ("G11B", "A61K39/46").
fn mentions_symbol(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    c.windows(4).any(|w| {
        matches!(w[0], 'A'..='H' | 'Y')
            && w[1].is_ascii_digit()
            && w[2].is_ascii_digit()
            && w[3].is_ascii_uppercase()
    })
}

/// Remove top-level bracketed passages that mention a CPC symbol.
pub(crate) fn strip_references(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut group = String::new();
    let mut depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' => {
                depth += 1;
                group.push(ch);
            }
            ')' if depth > 0 => {
                depth -= 1;
                group.push(ch);
                if depth == 0 {
                    if !mentions_symbol(&group) {
                        out.push_str(&group);
                    }
                    group.clear();
                }
            }
            _ if depth > 0 => group.push(ch),
            _ => out.push(ch),
        }
    }
    out.push_str(&group); // unbalanced: keep as is
    tidy(&out).replace(" ;", ";").replace(" ,", ",")
}

/// One CPC scheme item being read, before it becomes JSON.
#[derive(Default)]
struct Item {
    /// The CPC symbol, e.g. `G06N3/063`.
    symbol: String,
    /// The level in the scheme (2 section, 3-4 class, 5 subclass, 6+ groups).
    level: Option<i64>,
    /// The pieces of the title, joined with "; " (a title has several when it has references).
    title_parts: Vec<String>,
    /// The notes and warnings attached to the item, as one text.
    notes: String,
    /// OPS says documents cannot be classified here (`sort-key`-only headings).
    not_allocatable: bool,
    /// The symbol may only be given as additional information, never as the main one.
    additional_only: bool,
    /// The item has children in the scheme, even when they were not asked for.
    has_children: bool,
    /// The children read, already as JSON.
    children: Vec<Value>,
    /// cpc_search only: share of matching documents.
    percentage: Option<f64>,
}

impl Item {
    /// The item as JSON, or, for a title-less wrapper, its children to move up to the parent.
    fn into_value(self) -> Result<Value, Vec<Value>> {
        let title =
            self.title_parts.iter().map(|p| tidy(p)).filter(|p| !p.is_empty()).collect::<Vec<_>>();
        let notes = self.notes.lines().map(tidy).filter(|l| !l.is_empty()).collect::<Vec<_>>();
        if title.is_empty() && notes.is_empty() {
            return Err(self.children);
        }
        let mut m = Map::new();
        m.insert("symbol".into(), json!(self.symbol.trim()));
        if let Some(level) = self.level {
            m.insert("level".into(), json!(level));
        }
        m.insert("title".into(), json!(title.join("; ")));
        if !notes.is_empty() {
            m.insert("notes".into(), json!(notes.join("\n")));
        }
        if self.not_allocatable {
            m.insert("not_allocatable".into(), json!(true));
        }
        if self.additional_only {
            m.insert("additional_only".into(), json!(true));
        }
        if self.has_children && self.children.is_empty() {
            m.insert("has_children".into(), json!(true));
        }
        if !self.children.is_empty() {
            m.insert("children".into(), Value::Array(self.children));
        }
        Ok(Value::Object(m))
    }
}

/// Collapse runs of whitespace into single spaces, and drop the padding OPS puts inside
/// brackets ("( see H01M10/39 )" -> "(see H01M10/39)").
/// A title shown as context (ancestors, parent titles, symbol names): references to other groups
/// removed and, for a section, class or subclass (`heading`), the capitals turned to sentence
/// case, as group titles are written. "ELECTRIC DIGITAL DATA PROCESSING" becomes "Electric digital data
/// processing", and "SEMICONDUCTOR DEVICES; ELECTRIC SOLID-STATE DEVICES" becomes "Semiconductor
/// devices; Electric solid-state devices".
pub(crate) fn readable_title(title: &str, heading: bool) -> String {
    let t = strip_references(title);
    if heading {
        sentence_case(&t)
    } else {
        t
    }
}

/// Capitals that stay capitals in sentence case: abbreviations CPC titles of sections, classes and
/// subclasses use without brackets.
const KEEP_CAPS: &[&str] =
    &["AC", "DC", "ICT", "IPC", "USPC", "TV", "UV", "IR", "DNA", "RNA", "LED"];

/// Sentence case for a title written in capitals; any other title is returned as is, since a
/// capitalised word in a mixed-case title is an abbreviation ("DMOS FETs"). Each part between
/// "; " starts with a capital. Kept as written: text in brackets ("\[ICT\]", "\[IoT\]") or parentheses,
/// words with digits ("3D", "A01B"), one-letter words other than "A" ("section D"), a one-letter
/// prefix before a hyphen ("X-ray") and the abbreviations in [`KEEP_CAPS`].
pub(crate) fn sentence_case(title: &str) -> String {
    if !in_capitals(title) {
        return title.to_string();
    }
    let mut out = String::with_capacity(title.len());
    let mut depth = 0usize;
    let mut start = true; // the next letter begins a part
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String, start: &mut bool| {
        if word.is_empty() {
            return;
        }
        let letters = word.chars().filter(|c| c.is_alphabetic()).count();
        let keep = word.chars().any(|c| c.is_ascii_digit())
            || (letters == 1 && word != "A")
            || KEEP_CAPS.contains(&word.as_str());
        let mut w = if keep { word.clone() } else { lower_word(word) };
        if *start && !matches!(w.as_str(), "e.g." | "i.e.") {
            let mut c = w.chars();
            if let Some(f) = c.next() {
                w = f.to_uppercase().chain(c).collect();
            }
        }
        *start = false;
        out.push_str(&w);
        word.clear();
    };
    for ch in title.chars() {
        match ch {
            '(' | '[' => {
                flush(&mut word, &mut out, &mut start);
                depth += 1;
                start = false;
                out.push(ch);
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                out.push(ch);
            }
            _ if depth > 0 => out.push(ch),
            c if c.is_alphanumeric() || matches!(c, '-' | '.' | '\'') => word.push(c),
            c => {
                flush(&mut word, &mut out, &mut start);
                if c == ';' {
                    start = true;
                }
                out.push(c);
            }
        }
    }
    flush(&mut word, &mut out, &mut start);
    out
}

/// Lower case, except a one-letter prefix before a hyphen ("X-RAY" → "X-ray").
fn lower_word(word: &str) -> String {
    let mut chars = word.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some('-')) if a.is_alphabetic() => {
            format!("{a}-{}", chars.as_str().to_lowercase())
        }
        _ => word.to_lowercase(),
    }
}

/// True if every word of two letters or more outside brackets is in capitals, aside from the
/// ones capitalised titles write in lower case: "e.g.", "i.e.", and "or" or "and" between symbols
/// ("SUBCLASSES F21K, F21L, F21S and F21V").
fn in_capitals(title: &str) -> bool {
    let mut depth = 0usize;
    let mut outside = String::new();
    for ch in title.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => outside.push(ch),
            _ => outside.push(' '),
        }
    }
    let mut words = outside
        .split(|c: char| !(c.is_alphabetic() || c == '.'))
        .filter(|w| {
            w.chars().filter(|c| c.is_alphabetic()).count() >= 2
                && !matches!(*w, "e.g." | "i.e." | "or" | "and")
        })
        .peekable();
    words.peek().is_some() && words.all(|w| !w.chars().any(char::is_lowercase))
}

/// Whitespace runs made one space, without spaces just inside parentheses.
fn tidy(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(" )", ")")
}

/// Where text currently being read belongs.
#[derive(PartialEq)]
enum Sink {
    /// Text outside any element of interest: ignored.
    None,
    /// The symbol of the current item.
    Symbol,
    /// Its title.
    Title,
    /// Its notes.
    Notes,
    /// The previous symbol in the scheme (navigation).
    Prev,
    /// The next symbol in the scheme (navigation).
    Next,
}

/// Convert an OPS CPC scheme response to compact JSON. `None` if it is not one.
pub fn compact(xml: &[u8]) -> Option<Value> {
    let parsed = parse(xml)?;
    if parsed.roots.is_empty() {
        return None;
    }
    let mut out = Map::new();
    if !parsed.nav.is_empty() {
        out.insert("navigation".into(), Value::Object(parsed.nav));
    }
    out.insert("items".into(), Value::Array(parsed.roots));
    Some(Value::Object(out))
}

/// What one pass over a scheme (`classification-item`) or search
/// (`classification-statistics`) response yields.
struct Parsed {
    /// Items at the top of the response, with their children nested.
    roots: Vec<Value>,
    /// `prev` and `next` symbols, with `navigation`.
    nav: Map<String, Value>,
    /// `cpc_search` results, in OPS's order.
    stats: Vec<Item>,
    /// Saw `<classification-search>`. Its `total-result-count` is ignored: OPS sets it to the end
    /// of the requested range, not to the number of results.
    is_search: bool,
}

/// Read an OPS classification response, streaming its XML. `None` if it is not one.
fn parse(xml: &[u8]) -> Option<Parsed> {
    let mut stats: Vec<Item> = vec![];
    let mut is_search = false;
    let mut reader = Reader::from_reader(xml);
    let mut stack: Vec<Item> = vec![];
    let mut roots: Vec<Value> = vec![];
    let mut nav = Map::new();
    let mut sink = Sink::None;
    // Nesting depth inside <class-title> / <notes-and-warnings>, which contain markup.
    let mut title_depth = 0usize;
    let mut notes_depth = 0usize;
    let mut buf = Vec::new();

    loop {
        let event = reader.read_event_into(&mut buf).ok()?;
        match event {
            Event::Start(e) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"classification-item" => {
                        let mut item = Item::default();
                        for a in e.attributes().flatten() {
                            let v = a.unescape_value().ok()?;
                            match a.key.local_name().as_ref() {
                                b"level" => item.level = v.parse().ok(),
                                b"not-allocatable" => item.not_allocatable = v == "true",
                                b"additional-only" => item.additional_only = v == "true",
                                b"has-children" => item.has_children = v == "true",
                                _ => {}
                            }
                        }
                        stack.push(item);
                    }
                    b"classification-search" => is_search = true,
                    b"classification-statistics" => {
                        let mut item = Item::default();
                        for a in e.attributes().flatten() {
                            let v = a.unescape_value().ok()?;
                            match a.key.local_name().as_ref() {
                                b"classification-symbol" => item.symbol = v.into_owned(),
                                b"percentage" => item.percentage = v.parse().ok(),
                                _ => {}
                            }
                        }
                        stack.push(item);
                    }
                    b"classification-symbol" if title_depth == 0 && notes_depth == 0 => {
                        sink = Sink::Symbol
                    }
                    b"class-title" => {
                        title_depth = 1;
                        sink = Sink::Title;
                    }
                    b"notes-and-warnings" => {
                        notes_depth = 1;
                        sink = Sink::Notes;
                    }
                    b"prev" => sink = Sink::Prev,
                    b"next" => sink = Sink::Next,
                    tag => {
                        if title_depth > 0 {
                            title_depth += 1;
                            let item = stack.last_mut()?;
                            match tag {
                                b"title-part" => item.title_parts.push(String::new()),
                                b"explanation" => push_title(item, " ("),
                                _ => {}
                            }
                        } else if notes_depth > 0 {
                            notes_depth += 1;
                            if tag == b"note-paragraph" {
                                stack.last_mut()?.notes.push('\n');
                            }
                        }
                    }
                }
            }
            Event::Empty(e) => {
                if notes_depth > 0 && e.local_name().as_ref() == b"br" {
                    stack.last_mut()?.notes.push('\n');
                }
            }
            Event::Text(t) => {
                let text = t.unescape().ok()?;
                match sink {
                    Sink::Symbol => stack.last_mut()?.symbol.push_str(&text),
                    Sink::Title => push_title(stack.last_mut()?, &text),
                    // Text nodes keep their own spacing, so concatenate them as they are.
                    Sink::Notes => stack.last_mut()?.notes.push_str(&text),
                    Sink::Prev => {
                        nav.insert("prev".into(), json!(text.trim()));
                    }
                    Sink::Next => {
                        nav.insert("next".into(), json!(text.trim()));
                    }
                    Sink::None => {}
                }
            }
            Event::End(e) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"classification-item" => {
                        let done = stack.pop()?;
                        let target = match stack.last_mut() {
                            Some(parent) => &mut parent.children,
                            None => &mut roots,
                        };
                        match done.into_value() {
                            Ok(v) => target.push(v),
                            Err(children) => target.extend(children),
                        }
                    }
                    b"classification-statistics" => stats.push(stack.pop()?),
                    b"classification-symbol" | b"prev" | b"next"
                        if title_depth == 0 && notes_depth == 0 =>
                    {
                        sink = Sink::None
                    }
                    _ if title_depth > 0 => {
                        title_depth -= 1;
                        if name.as_ref() == b"explanation" {
                            push_title(stack.last_mut()?, ")");
                        }
                        if title_depth == 0 {
                            sink = Sink::None;
                        }
                    }
                    _ if notes_depth > 0 => {
                        notes_depth -= 1;
                        if notes_depth == 0 {
                            sink = Sink::None;
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    Some(Parsed { roots, nav, stats, is_search })
}

/// Add text to the current title piece, starting one if there is none.
fn push_title(item: &mut Item, text: &str) {
    match item.title_parts.last_mut() {
        Some(last) => last.push_str(text),
        None => item.title_parts.push(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?><?xml-stylesheet type='text/xsl' href='../style/cpc.xsl' ?><ops:world-patent-data xmlns:ops="http://ops.epo.org" xmlns:cpc="http://www.epo.org/cpcexport" xmlns:xlink="http://www.w3.org/1999/xlink"><ops:classification-scheme><ops:cpc><ops:navigation><ops:prev xlink:href="classification/cpc/H01M8/00">H01M8/00</ops:prev><ops:next xlink:href="classification/cpc/H01M12/00">H01M12/00</ops:next></ops:navigation><cpc:class-scheme scheme-type="cpc" export-date="2026-08-01">
<cpc:classification-item level="5" sort-key="H01M" not-allocatable="false" link-file="classification/cpc/H01M" has-children="true"><cpc:classification-symbol>H01M</cpc:classification-symbol><cpc:class-title date-revised="2013-01-01"><cpc:title-part><cpc:text>PROCESSES OR MEANS</cpc:text></cpc:title-part><cpc:title-part><cpc:text> e.g. BATTERIES</cpc:text></cpc:title-part></cpc:class-title><cpc:notes-and-warnings><cpc:note type="note"><cpc:note-paragraph>This subclass <cpc:u>covers</cpc:u> cells.<cpc:br/>See also:</cpc:note-paragraph><cpc:note-paragraph>groups <cpc:class-ref scheme="cpc">H01G11/00</cpc:class-ref></cpc:note-paragraph></cpc:note></cpc:notes-and-warnings><cpc:meta-data>+D</cpc:meta-data>
<cpc:classification-item level="6" not-allocatable="true" has-children="true"><cpc:classification-symbol>H01M10/00</cpc:classification-symbol>
<cpc:classification-item level="7" not-allocatable="false" has-children="true"><cpc:classification-symbol>H01M10/05</cpc:classification-symbol><cpc:class-title><cpc:title-part><cpc:text>Accumulators with non-aqueous electrolyte </cpc:text><cpc:explanation><cpc:text><cpc:class-ref scheme="cpc">H01M10/39</cpc:class-ref> takes precedence</cpc:text></cpc:explanation></cpc:title-part></cpc:class-title></cpc:classification-item>
</cpc:classification-item></cpc:classification-item></cpc:class-scheme></ops:cpc></ops:classification-scheme></ops:world-patent-data>"#;

    #[test]
    fn compacts_scheme() {
        let v = compact(SAMPLE.as_bytes()).unwrap();
        assert_eq!(
            v,
            json!({
                "navigation": { "prev": "H01M8/00", "next": "H01M12/00" },
                "items": [{
                    "symbol": "H01M",
                    "level": 5,
                    "title": "PROCESSES OR MEANS; e.g. BATTERIES",
                    "notes": "This subclass covers cells.\nSee also:\ngroups H01G11/00",
                    "children": [{
                        "symbol": "H01M10/05",
                        "level": 7,
                        "title": "Accumulators with non-aqueous electrolyte (H01M10/39 takes precedence)",
                        "has_children": true
                    }]
                }]
            })
        );
    }

    #[test]
    fn compacts_search() {
        let xml = r#"<?xml version="1.0"?><ops:world-patent-data xmlns:ops="http://ops.epo.org" xmlns:cpc="http://www.epo.org/cpcexport"><ops:classification-search scheme-type="CPC" total-result-count="2"><ops:query syntax="">lithium</ops:query><ops:search-result>
<ops:classification-statistics classification-symbol="H01M10/00" percentage="2.1383162"><cpc:class-title date-revised="2013-01-01"><cpc:title-part><cpc:text>Secondary cells</cpc:text></cpc:title-part><cpc:title-part><cpc:text>Manufacture thereof</cpc:text></cpc:title-part></cpc:class-title></ops:classification-statistics>
<ops:classification-statistics classification-symbol="H01M4/00" percentage="1.5"><cpc:class-title><cpc:title-part><cpc:text>Electrodes </cpc:text><cpc:explanation><cpc:text> <cpc:class-ref scheme="cpc">H01M10/39</cpc:class-ref> takes precedence </cpc:text></cpc:explanation></cpc:title-part></cpc:class-title></ops:classification-statistics>
</ops:search-result></ops:classification-search></ops:world-patent-data>"#;
        assert_eq!(
            compact_search(xml.as_bytes()).unwrap(),
            json!({"results": [
                {"symbol": "H01M10/00", "title": "Secondary cells; Manufacture thereof", "percentage": 2.14},
                {"symbol": "H01M4/00", "title": "Electrodes (H01M10/39 takes precedence)", "percentage": 1.5}
            ]})
        );
        assert!(compact_search(SAMPLE.as_bytes()).is_none());
        let weak = xml.replace("2.1383162", "0.4").replace("\"1.5\"", "\"0.3\"");
        assert!(compact_search(weak.as_bytes()).unwrap()["note"]
            .as_str()
            .unwrap()
            .contains("under 1%"));
        assert!(compact_search(xml.as_bytes()).unwrap().get("note").is_none());

        // Tagging groups are listed apart, even when they rank first.
        let y = xml.replace("H01M10/00", "Y02E60/00");
        let v = compact_search(y.as_bytes()).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 1);
        assert_eq!(v["results"][0]["symbol"], "H01M4/00");
        assert_eq!(v["tagging"][0]["symbol"], "Y02E60/00");
        let only = y.replace("H01M4/00", "G05B2219/00");
        assert!(compact_search(only.as_bytes()).unwrap()["note"]
            .as_str()
            .unwrap()
            .contains("Only tagging"));
        assert!(["Y02E60/00", "G05B2219/00", "H01L2924/00"].iter().all(|s| is_tagging(s)));
        assert!(["H01M10/00", "G06F219/00", "H10D30/00", "Y"]
            .iter()
            .all(|s| is_tagging(s) == s.starts_with('Y')));
    }

    #[test]
    fn brief_drops_notes_and_references() {
        let mut v = compact(SAMPLE.as_bytes()).unwrap();
        brief(&mut v);
        let h01m = &v["items"][0];
        assert!(h01m.get("notes").is_none());
        assert_eq!(h01m["children"][0]["title"], "Accumulators with non-aqueous electrolyte");
        assert_eq!(
            strip_references(
                "Error detection; Monitoring (error detection in storage G11B20/18; in static stores G11C29/00)"
            ),
            "Error detection; Monitoring"
        );
        assert_eq!(
            strip_references("Rocking-chair batteries (i.e. lithium-ion)"),
            "Rocking-chair batteries (i.e. lithium-ion)"
        );
        assert_eq!(
            strip_references("Fuel cells (see H01M8/00) ; manufacture"),
            "Fuel cells; manufacture"
        );
    }

    #[test]
    fn sentence_case_for_titles_in_capitals() {
        let cases = [
            ("ELECTRIC DIGITAL DATA PROCESSING", "Electric digital data processing"),
            ("PLANTING; SOWING; FERTILISING", "Planting; Sowing; Fertilising"),
            (
                "ADDITIVE MANUFACTURING, i.e. MANUFACTURING OF THREE-DIMENSIONAL [3D] OBJECTS, e.g. BY 3D PRINTING",
                "Additive manufacturing, i.e. manufacturing of three-dimensional [3D] objects, e.g. by 3D printing",
            ),
            (
                "INFORMATION AND COMMUNICATION TECHNOLOGY SPECIALLY ADAPTED FOR THE INTERNET OF THINGS [IoT]",
                "Information and communication technology specially adapted for the internet of things [IoT]",
            ),
            ("GAMMA RAY OR X-RAY MICROSCOPES", "Gamma ray or X-ray microscopes"),
            (
                "INDEXING SCHEME ASSOCIATED WITH SUBCLASSES F21K, F21S and F21V, RELATING TO USES",
                "Indexing scheme associated with subclasses F21K, F21S and F21V, relating to uses",
            ),
            ("APPARATUS FOR CONVERSION BETWEEN AC AND DC", "Apparatus for conversion between AC and DC"),
            (
                "INDEXING SCHEME ASSOCIATED WITH SUBLASSES OF SECTION D",
                "Indexing scheme associated with sublasses of section D",
            ),
            (
                "BAKERS' OVENS; MACHINES FOR BAKING (domestic ovens)",
                "Bakers' ovens; Machines for baking (domestic ovens)",
            ),
            (
                "TECHNOLOGIES [ICT], I.E. TECHNOLOGIES AIMING AT A REDUCTION",
                "Technologies [ICT], i.e. technologies aiming at a reduction",
            ),
            // Mixed case: capitals are abbreviations and stay.
            ("Vertical DMOS [VDMOS] FETs", "Vertical DMOS [VDMOS] FETs"),
            ("Error detection; Monitoring", "Error detection; Monitoring"),
        ];
        for (title, expected) in cases {
            assert_eq!(sentence_case(title), expected, "{title}");
        }
        assert_eq!(
            readable_title(
                "PROCESSING MEAT, POULTRY, OR FISH (preserving A23B; fish preparations A23L)",
                true
            ),
            "Processing meat, poultry, or fish"
        );
        // A group title in capitals is an abbreviation.
        assert_eq!(readable_title("IGFET", false), "IGFET");
    }

    #[test]
    fn lifts_the_entry_out_of_its_ancestors() {
        let mut v = compact(SAMPLE.as_bytes()).unwrap();
        lift_entry(&mut v, "h01m 10/05");
        assert_eq!(
            v["items"],
            json!([{
                "symbol": "H01M10/05",
                "level": 7,
                "title": "Accumulators with non-aqueous electrolyte (H01M10/39 takes precedence)",
                "has_children": true
            }])
        );
        assert_eq!(
            v["ancestors"],
            json!([{"symbol": "H01M", "level": 5, "title": "Processes or means; e.g. batteries"}])
        );
        assert_eq!(v["navigation"]["prev"], "H01M8/00");

        // The top entry itself, or a symbol not in the response, leaves the result as it was.
        let before = compact(SAMPLE.as_bytes()).unwrap();
        for s in ["H01M", "H01M99/00"] {
            let mut v = before.clone();
            lift_entry(&mut v, s);
            assert_eq!(v, before, "{s}");
        }
    }

    #[test]
    fn rejects_other_documents() {
        assert!(compact(b"<fault><code>x</code></fault>").is_none());
        assert!(compact(b"not xml <<<").is_none());
    }
}
