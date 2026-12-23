//! Compact full-text results, for `published_fulltext`.
//!
//! OPS wraps claims and descriptions in an envelope (`ops:world-patent-data` >
//! `ftxt:fulltext-documents` > `ftxt:fulltext-document` > `claims` > `claim` > `claim-text`),
//! and sends every language it has in one list: a granted EP patent's claims come in EN, DE and
//! FR. Compacted, a result is
//!
//! ```json
//! {"publication": "EP.3346425.B1", "claims": {"en": ["1. A hardware …", "a plurality of …"], "de": […], "fr": […]}}
//! ```
//!
//! (`description` instead of `claims`, one item per paragraph), and with `language` only that
//! language is kept when it exists. An availability inquiry becomes
//! `{number, available: [{publication, claims: ["en", "de", "fr"], description: ["en"]}]}`.

use serde_json::{json, Map, Value};

/// The items of a field that OPS sends as one object when there is one item and as a list when
/// there are several (an absent or `null` field gives none).
fn items(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Null) | None => vec![],
        Some(one) => vec![one],
    }
}

/// The text of a node: OPS JSON puts text in a `"$"` member, or sometimes sends a bare string.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(m) => m.get("$").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// A `document-id` as `CC.number.kind` (or with fewer parts when OPS gives fewer).
fn number(d: &Value) -> Option<String> {
    let d = d.get("document-id").unwrap_or(d);
    let parts: Vec<String> =
        ["country", "doc-number", "kind"].iter().filter_map(|k| d.get(*k).and_then(text)).collect();
    (!parts.is_empty()).then(|| parts.join("."))
}

/// The lowercase language code of a `claims` or `description` part (`"text"` when OPS gives none).
fn lang(part: &Value) -> String {
    part.get("@lang")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_else(|| "text".into())
}

/// The lines of one language's claims, or the paragraphs of its description.
fn lines(part: &Value, kind: &str) -> Vec<Value> {
    let raw: Vec<&Value> = if kind == "claims" {
        items(part.get("claim")).into_iter().flat_map(|c| items(c.get("claim-text"))).collect()
    } else {
        items(part.get("p"))
    };
    raw.into_iter().filter_map(text).map(Value::String).collect()
}

/// A `published_fulltext` result (after `tools::simplify`) made compact, keeping only
/// `language` when the result has it. A value of another shape is left as it is.
pub fn compact(v: &mut Value, language: Option<&str>) {
    if let Some(inquiry) = v.pointer("/ops:world-patent-data/ops:fulltext-inquiry") {
        *v = compact_inquiry(inquiry);
        return;
    }
    let Some(doc) =
        v.pointer("/ops:world-patent-data/ftxt:fulltext-documents/ftxt:fulltext-document")
    else {
        return;
    };
    let mut out = Map::new();
    if let Some(n) = doc.pointer("/bibliographic-data/publication-reference").and_then(number) {
        out.insert("publication".into(), json!(n));
    }
    for kind in ["claims", "description"] {
        let parts = items(doc.get(kind));
        if parts.is_empty() {
            continue;
        }
        let wanted = language.map(str::to_lowercase);
        let has_wanted = wanted.as_ref().is_some_and(|w| parts.iter().any(|p| lang(p) == *w));
        let mut by_lang = Map::new();
        for p in parts {
            let l = lang(p);
            if has_wanted && Some(&l) != wanted.as_ref() {
                continue;
            }
            // A language may come in several parts: they follow each other.
            if let Value::Array(all) = by_lang.entry(l).or_insert_with(|| json!([])) {
                all.extend(lines(p, kind));
            }
        }
        if language.is_some() && !has_wanted {
            out.insert(
                "language_note".into(),
                json!(format!(
                    "not available in '{}': all the languages it has are given",
                    language.unwrap_or("")
                )),
            );
        }
        out.insert(kind.into(), Value::Object(by_lang));
    }
    *v = Value::Object(out);
}

/// An availability inquiry made compact: which publications have claims or a description, in
/// which languages.
fn compact_inquiry(q: &Value) -> Value {
    let mut out = Map::new();
    if let Some(n) = q.get("ops:publication-reference").and_then(number) {
        out.insert("number".into(), json!(n));
    }
    let available: Vec<Value> = items(q.get("ops:inquiry-result"))
        .into_iter()
        .map(|r| {
            let mut e = Map::new();
            if let Some(n) = r.get("publication-reference").and_then(number) {
                e.insert("publication".into(), json!(n));
            }
            for inst in items(r.get("ops:fulltext-instance")) {
                let (Some(desc), Some(l)) = (
                    inst.get("@desc").and_then(Value::as_str),
                    inst.get("@lang").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let list = e.entry(desc).or_insert_with(|| json!([]));
                if let Some(a) = list.as_array_mut() {
                    a.push(json!(l.to_lowercase()));
                }
            }
            Value::Object(e)
        })
        .collect();
    out.insert("available".into(), json!(available));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/fixtures/ops/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn claims_by_language() {
        let mut v = fixture("fulltext_claims_3_languages.json");
        compact(&mut v, None);
        assert_eq!(v["publication"], "EP.3346425.B1");
        let langs: Vec<&String> = v["claims"].as_object().unwrap().keys().collect();
        assert_eq!(langs, vec!["de", "en", "fr"]);
        assert!(v["claims"]["en"][0].as_str().unwrap().starts_with("1."), "{v}");

        let mut v = fixture("fulltext_claims_3_languages.json");
        compact(&mut v, Some("EN"));
        assert_eq!(v["claims"].as_object().unwrap().len(), 1);
        assert!(v.get("language_note").is_none());
        let mut v = fixture("fulltext_claims.json");
        compact(&mut v, Some("ja"));
        assert_eq!(
            (v["publication"].clone(), v["claims"]["en"].as_array().unwrap().len()),
            (json!("EP.3346425.A1"), 26)
        );
        assert!(v["language_note"].as_str().unwrap().contains("'ja'"), "{v}");
    }

    #[test]
    fn two_parts_in_one_language_are_joined() {
        let mut v = fixture("fulltext_claims.json");
        let at = "/ops:world-patent-data/ftxt:fulltext-documents/ftxt:fulltext-document/claims";
        let claims = v.pointer_mut(at).unwrap();
        *claims = json!([claims.clone(), claims.clone()]);
        compact(&mut v, None);
        assert_eq!(v["claims"]["en"].as_array().unwrap().len(), 2 * 26);
    }

    #[test]
    fn inquiry_lists_parts_and_languages() {
        let mut v = fixture("fulltext_inquiry.json");
        compact(&mut v, None);
        assert_eq!(v["number"], "EP3346425");
        let a = v["available"].as_array().unwrap();
        assert_eq!(a.len(), 2);
        let b1 = a.iter().find(|e| e["publication"] == "EP.3346425.B1").unwrap();
        assert!(b1["claims"].as_array().unwrap().contains(&json!("en")), "{v}");
        assert!(a.iter().all(|e| e.get("description").is_some()), "{v}");
    }
}
