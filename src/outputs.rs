//! The `outputSchema` of each tool: the shape of its result, which is also sent as
//! `structuredContent` (see `mcp::call_tool`).
//!
//! The schemas describe the top-level members of a result and leave the rest open: results are
//! compacted OPS data whose inner shape varies with what OPS has, and the server adds members
//! (`truncated`, `paced`, `from_cache`) when they apply. No member is required, so a refusal
//! with `retry_after` and the `{"text": …}` fallback for a non-JSON answer conform too.
//!
//! What a result *means* (what `total` counts, when a number is docdb) stays in the tool
//! descriptions, which every client shows the model; the field listings live here.

use serde_json::{json, Map, Value};

/// Members any result may have, added by the server rather than by the tool. They explain
/// themselves where they occur (a `truncated` note says what to call next), so the schema only
/// names them: it is repeated on every tool of the list.
fn common() -> Vec<(&'static str, Value)> {
    vec![("truncated", json!({ "type": "object" })), ("paced", json!({ "type": "object" }))]
}

/// A schema member that only has a description.
fn d(description: &str) -> Value {
    json!({ "description": description })
}

/// An object schema with the [`common`] members and the given `(name, description)` members.
fn obj(members: &[(&str, &str)]) -> Value {
    let mut props = Map::new();
    for (k, v) in common() {
        props.insert(k.into(), v);
    }
    for (k, desc) in members {
        props.insert((*k).into(), d(desc));
    }
    json!({ "type": "object", "properties": props })
}

/// What a compact bibliographic record holds, shared by the tools that return records.
const RECORD: &str =
    "Compact bibliographic records: publication, family_id, dates, application, priorities, title and \
    abstract by language, applicants and inventors as {name, country}, ipc, cpc (inventive symbols, the first being \
    the main field), cpc_additional, citations; numbers in docdb form. 'title_language' when the record lacks the \
    language asked for.";

/// The output schema of `tool`, or None for a tool whose result is not a JSON object
/// (`published_image` returns the image itself; `continue_result` returns the rest in the
/// original's format, which may be plain text).
pub fn schema(tool: &str) -> Option<Value> {
    Some(match tool {
        "published_search" => obj(&[
            ("query", "The CQL query as sent."),
            ("total", "Matching simple families (not publications)."),
            ("total_counts", "Always 'simple families'."),
            ("range", "This page's range."),
            ("hits", &format!("One per simple family: {{publication, family_id}}, or with constituents a record. {RECORD}")),
            ("cpc_titles", "With 'cpc_titles': {symbol: title}, null for a symbol no longer in the scheme."),
            ("from_cache", "Present when answered from this server's search cache (no quota used)."),
        ]),
        "portfolio_stats" => obj(&[
            ("job", "The job id ('p_…'), to call again with."),
            ("status", "running, done, cancelled or failed."),
            ("progress", "While running: what the job is doing."),
            ("jobs", "Without 'query' or 'job': your jobs, [{job, query, status, elapsed_s, families_so_far}], newest first."),
            ("query", "The query."),
            ("total", "Families the query matches."),
            ("families", "Families harvested (each once, even when it is in several slices)."),
            ("complete", "Whether every family was read."),
            ("by_publication_year", "{year: families}, from the representative record."),
            ("by_priority_year", "{year: families}, by earliest priority."),
            ("main_cpc_subclass", "[{subclass, families, by_priority_year}] by the first inventive CPC symbol."),
            ("cpc_subclasses", "[{subclass, families}] counting every CPC subclass of a family."),
            ("cpc_titles", "{subclass: title} for the subclasses listed."),
            ("applicants", "Without 'group': top applicants, spelling variants joined, each with 'countries': {code: families}."),
            ("self", "With 'group': {families, entities} of the company's own applicants."),
            ("co_applicants", "With 'group': the other applicants of the self families."),
            ("families_with_co_applicants", "With 'group': self families with another applicant."),
            ("families_without_self", "With 'group': families of the query without a self applicant."),
            ("inventors", "Top inventors, each with 'countries'."),
            ("families_without_english_title", "Families whose record has no English title."),
            ("searches_used", "Search requests the job used."),
            ("slices", "[{clause, total, read}] when the query was split by date."),
            ("notes", "How the counts were made, and anything left out."),
            ("records_continuation", "Pass to continue_result for the harvested records (compact, without citations)."),
        ]),
        "watch" => obj(&[
            ("created", "With 'create': the new watch, as 'list' shows it."),
            ("watches", "With 'list': your watches with next_run, last_run, last_error, last_note and unseen_changes. \
                With 'changes': per watch, {watch, name, changes: [{kind, found, …}]}; kinds new_publication, \
                legal_events, office_status, lapsed, expiry_estimate."),
            ("max_watches", "With 'list': how many watches a user may have."),
            ("note", "With 'changes': how reading marks changes."),
            ("deleted", "With 'delete': the watch removed."),
        ]),
        "applicant_variants" => obj(&[
            ("query", "The query run."),
            ("total", "Families matching it."),
            ("sample", "Families read."),
            ("variants", "[{name, sample_families, spellings, countries, cql, total?}], most frequent first."),
        ]),
        "published_retrieve" => obj(&[
            ("records", &format!("One per publication, or per stage for a number without kind code. {RECORD}")),
            ("cpc_titles", "With 'cpc_titles': {symbol: title}."),
        ]),
        "published_fulltext" => obj(&[
            ("publication", "The publication whose text this is."),
            ("claims", "{<lang>: [claims]}"),
            ("description", "{<lang>: [paragraphs]}"),
            ("available", "With part 'inquiry': [{publication, claims: [langs], description: [langs]}]."),
            ("language_note", "When the language asked for does not exist."),
            ("source", "Where the text comes from, e.g. the USPTO."),
            ("from_member", "With 'from_family': the family member the text was taken from."),
            ("asked_for", "With 'from_family': the number asked for."),
        ]),
        "family" => obj(&[
            ("number", "The number asked for."),
            ("family_id", "INPADOC family id."),
            ("total", "Members."),
            ("granted_as", "The granted publications of the asked number's own application."),
            ("summary", "Member count, applications, granted_in (countries with a B, or German C, publication), members per country and kind, utility_models_in."),
            ("priorities", "The family's priorities with their dates."),
            ("members", "[{publication, publication_date, application, family_id, representative, priorities}], with 'include': biblio and/or legal, status and expiry_estimate."),
            ("results", "With 'numbers': [{number, family_id, granted_as, summary, priorities}] or {number, same_family_as}."),
            ("not_tried", "With 'numbers': numbers to send again later (with 'retry_after')."),
        ]),
        "legal" => obj(&[
            ("number", "The number asked for."),
            ("family_id", "INPADOC family id."),
            ("members", "[{publication, publication_date, application, family_id, priorities, status, expiry_estimate, legal}]. \
                'legal': events in date order, {code, desc, influence, gazette_date, details}. 'status': renewed_in, lapsed_in, \
                by_event ({event: [countries]}), office_status. 'expiry_estimate': {date, rule, term_ended, lapsed_before, \
                ended_early, spc_in, extension_events, not_included}. With 'numbers', events (a count) instead of legal."),
            ("results", "With 'numbers': one entry per number."),
            ("not_tried", "With 'numbers': numbers to send again later (with 'retry_after')."),
        ]),
        "citations" => obj(&[
            ("number", "The number asked for."),
            ("cites", "Backward citations: patents {patent, by, phase, category, claims?, stages} and non-patent {npl, …, resolved?}."),
            ("cited_by", "Families citing it: {query, total, range, hits: [{publication, family_id}]}."),
        ]),
        "register_search" => obj(&[
            ("query", "The query."),
            ("total", "All matches."),
            ("range", "This page's range."),
            ("hits", "Compact Register records, as register_retrieve gives them."),
        ]),
        "register_retrieve" => obj(&[(
            "records",
            "[{application, pct_application?, filing_date, publications, status, status_date, title, applicants, inventors, \
            representatives, priorities, designated_states, lapsed_in, ipc, cpc, citations, dates, events?, \
            procedural_steps?, …}]; the latest version of each element, without addresses ('raw' for everything).",
        )]),
        "cpc_retrieve" => obj(&[
            ("items", "[{symbol, level, title, notes?, not_allocatable?, additional_only?, has_children?, children?}]; \
                level 2 section, 3-4 class, 5 subclass, 6+ groups; children nested the same way."),
            ("ancestors", "With 'ancestors': [{symbol, level, title}], outermost first."),
            ("navigation", "With 'navigation': {prev, next}."),
            ("results", "With 'symbols': [{symbol, items, navigation?} or {symbol, error}], in the order given."),
        ]),
        "cpc_title_search" => obj(&[
            ("cpc_version", "Version of the local title list."),
            ("results", "[{symbol, kind, title, full_title?, path}], best match first; 'path' lists the symbols above, nearest last."),
            ("parent_titles", "{symbol: title} for the symbols in the paths."),
        ]),
        "cpc_search" => obj(&[
            ("results", "[{symbol, title, percentage}], best first; percentage of matching documents (0-100)."),
            ("tagging", "Groups that are never a main field (section Y, indexing schemes), same shape."),
        ]),
        "classification_map" => obj(&[("mappings", "[{cpc, ipc}]")]),
        "literature_search" => obj(&[
            ("query", "The query."),
            ("before", "The cut-off date, when given."),
            ("count", "Results returned."),
            ("results", "[{title, authors, date, venue?, type?, doi?, arxiv?, open_access?, link?, cited_by?, sources, abstract?}]."),
            ("sources", "{<source>: {returned, total?, error?, fallback?, budget?, rate_limit?}}."),
        ]),
        "web_search" => obj(&[
            ("query", "The query."),
            ("before", "The cut-off date, when given."),
            ("count", "Results returned."),
            ("results", "[{title, url, site?, page_date?, snippet?, more_snippets?}]."),
            ("more_results", "Whether Brave has another page."),
            ("quota", "{month_left, month_of, resets_in_s}."),
        ]),
        "date_online_content" => obj(&[
            ("url", "The address."),
            ("before", "The cut-off date, when given."),
            ("earliest", "{date, source} of the earliest capture found, or null."),
            ("online_before", "true, false, or null when a source failed."),
            ("proves", "A sentence to quote."),
            ("internet_archive", "{first, last_before?, note?}; a capture is {date, status, link?, mime?, shows_content}."),
            ("common_crawl", "{first, checked, note}."),
            ("software_heritage", "{origin, first_visit, latest_visit, visits, link}."),
        ]),
        "number_convert" => obj(&[
            ("input", "The number given."),
            ("output", "{country?, doc-number, kind?, date?}."),
            ("output_format", "The format converted to."),
            ("status", "An OPS warning code, when the conversion was not a plain success."),
        ]),
        "quota_status" => obj(&[
            ("services", "{<bucket>: {per_minute, used_last_minute, free_now, next_slot_s, waiting, ops_light, suspended_for_s?}}."),
            ("ops_state", "idle, busy or overloaded."),
            ("your_key", "Your account's limits, for all its keys together: {per_minute?, daily_requests?, daily_bytes?, used_today: {requests, bytes}, token: {name, per_minute?, daily_requests?, daily_bytes?, expires_at?, used_today} (this key's own)}."),
        ]),
        "read_guide" => obj(&[
            ("uri", "The guide's resource URI."),
            ("title", "Its title."),
            ("text", "The guide, in Markdown."),
            ("guides", "Without 'name': [{name, title, description}]."),
        ]),
        _ => return None,
    })
}

/// The `structuredContent` of a successful result whose tool has an output schema: the JSON
/// object of its text block, or `{"text": …}` when the text is not one (an OPS answer that was
/// not JSON), so that the result always conforms to the schema.
pub fn structured(content: &[Value]) -> Value {
    let text = content
        .iter()
        .find_map(|c| (c["type"] == "text").then(|| c["text"].as_str()).flatten())
        .unwrap_or("");
    match serde_json::from_str::<Value>(text) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!({ "text": text }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_json_tool_has_a_schema() {
        for t in crate::tools::catalog() {
            let has = schema(t.name).is_some();
            assert_eq!(has, t.name != "published_image", "{}", t.name);
        }
        assert!(schema("continue_result").is_none());
        let s = schema("legal").unwrap();
        assert_eq!(s["type"], "object");
        assert!(s.get("required").is_none(), "nothing is required, so refusals conform");
        assert!(s["properties"]["truncated"].is_object());
    }

    #[test]
    fn structured_content_is_always_an_object() {
        let block = |t: &str| vec![json!({"type": "text", "text": t})];
        assert_eq!(structured(&block(r#"{"total": 3}"#)), json!({"total": 3}));
        assert_eq!(structured(&block("<xml/>")), json!({"text": "<xml/>"}));
        assert_eq!(structured(&block("[1]")), json!({"text": "[1]"}));
    }
}
