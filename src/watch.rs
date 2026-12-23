//! Watches: a saved CQL query or list of numbers that the server reruns in the background, keeping
//! what changed since the last run, for the `watch` tool.
//!
//! # Kinds
//!
//! - **Query watch:** new publications matching a CQL query. Each run searches
//!   `(<query>) and pd>=<from>`, where `<from>` is 14 days before the last run that ended without
//!   an error (30 days before the first one), because OPS loads publications days to weeks after they appear. Publications seen
//!   in the last [`KEEP_SEEN_DAYS`] are remembered, so a publication is reported once. A run reads at
//!   most [`MAX_PAGES`] pages of 100 (one search request each, the scarcest OPS quota); `last_note`
//!   says when there were more. As in `published_search`, OPS returns one publication per simple
//!   family.
//! - **Numbers watch:** the legal status of up to [`MAX_NUMBERS`] publications. Each run fetches
//!   each number's legal events (one inpadoc request each, which does not use search quota) and
//!   compares every publication with the last run: new events, new publications under the number
//!   (e.g. the grant), a new office status, new lapsed countries, and changes of the expiry
//!   estimate (see `crate::expiry`).
//!
//! The first run of a watch takes a baseline and reports nothing.
//!
//! # Schedule and quota
//!
//! A watch runs weekly (the default) or daily, in the night window `ANTERIA_WATCH_HOURS` (server
//! local time, default 1-6), so that it does not compete with daytime use. The scheduler checks
//! every few minutes and runs due watches one at a time, each under its owner's place in the fair
//! queue, waiting through pacing like any call. An admin's "Run now" runs a watch at once, at any
//! hour. A user has at most [`MAX_WATCHES`] watches. A watch whose owner is disabled, or may no
//! longer use `watch` or the tool it relies on (`published_search` or `legal`), is skipped with an
//! error. Changes are kept [`KEEP_CHANGES_DAYS`] days.

use crate::db::{NewWatch, WatchRow, WatchRun};
use crate::ops::{OpsError, OpsRequest};
use crate::tools::{self, bad, Args, Caller, Fitter, ToolError, ToolOutput};
use crate::AppState;
use serde_json::{json, Map, Value};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Most watches per user.
pub const MAX_WATCHES: usize = 10;
/// Most numbers in a numbers watch.
pub const MAX_NUMBERS: usize = 100;
/// Most search pages (of 100) a query watch run reads.
pub const MAX_PAGES: u64 = 5;
/// A query watch's first run looks this many days back.
pub const FIRST_LOOKBACK_DAYS: i64 = 30;
/// Later runs look this many days before the last run (OPS loads publications late).
pub const LAG_DAYS: i64 = 14;
/// Publications seen are remembered this long (by publication date).
pub const KEEP_SEEN_DAYS: i64 = 90;
/// Changes are kept this long.
pub const KEEP_CHANGES_DAYS: i64 = 180;
/// Most new events reported per publication and run (the rest are counted).
const MAX_EVENTS: usize = 30;
/// Most changes returned per watch by one `changes` call.
const MAX_CHANGES_READ: i64 = 200;
/// How often the scheduler looks for due watches.
const TICK: Duration = Duration::from_secs(300);
/// Most time a run waits for OPS slots or a suspension before it gives up.
const MAX_WAIT: Duration = Duration::from_secs(1800);
/// Retries of a transport error or server error.
const RETRIES: u32 = 3;

/// One day, in seconds.
const DAY: i64 = 86_400;

/// Weekly or daily.
fn period(frequency: &str) -> i64 {
    if frequency == "daily" {
        DAY
    } else {
        7 * DAY
    }
}

/// When a watch that ran at `at` is next due: a period later, less 23 hours, so that it runs in
/// the first night window from then on. A nightly run at 01:30 is due again the next night (daily)
/// or six nights later (weekly); a "Run now" in the afternoon runs again that night (daily) or in
/// six nights (weekly), not a night later.
fn next_run(at: i64, frequency: &str) -> i64 {
    at + period(frequency) - 23 * 3600
}

/// Whether `hour` (0-23) is in the window `(start, end)` (end excluded; it may cross midnight).
pub fn in_window(hour: u32, (start, end): (u32, u32)) -> bool {
    if start < end {
        (start..end).contains(&hour)
    } else {
        hour >= start || hour < end
    }
}

/// When a watch due at `ts` runs: `ts` if it is in the window `hours`, else the window's next start,
/// as "YYYY-MM-DD HH:00 server time" ("YYYY-MM-DD HH:MM …" when `ts` is in the window).
pub fn next_window(ts: i64, hours: (u32, u32)) -> String {
    use chrono::{Local, TimeZone, Timelike};
    let Some(t) = Local.timestamp_opt(ts, 0).single() else { return String::new() };
    if in_window(t.hour(), hours) {
        return t.format("%Y-%m-%d %H:%M server time").to_string();
    }
    let mut h = t.with_minute(0).and_then(|x| x.with_second(0)).unwrap_or(t);
    for _ in 0..48 {
        h += chrono::Duration::hours(1);
        if in_window(h.hour(), hours) {
            return h.format("%Y-%m-%d %H:00 server time").to_string();
        }
    }
    t.format("%Y-%m-%d").to_string()
}

/// The scheduler's state, shared with the admin pages.
#[derive(Default)]
pub struct Scheduler {
    /// Wakes the scheduler at once (after "Run now").
    pub wake: tokio::sync::Notify,
    /// The watch running now, with what it is doing.
    running: Mutex<Option<(i64, String)>>,
}

impl Scheduler {
    /// The watch running now and its progress.
    pub fn running(&self) -> Option<(i64, String)> {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Record the watch running now and what it is doing (`None` once it is done).
    fn set(&self, v: Option<(i64, String)>) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }
}

/// Run due watches until the server stops.
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut last_prune = 0;
        loop {
            let now = crate::db::now();
            if now - last_prune > DAY {
                last_prune = now;
                if let Err(e) = state.db.prune_watch_changes(now - KEEP_CHANGES_DAYS * DAY).await {
                    tracing::warn!("pruning watch changes failed: {e:#}");
                }
            }
            let hour = chrono::Timelike::hour(&chrono::Local::now());
            match state.db.due_watches(now, in_window(hour, state.config.watch_hours)).await {
                Ok(ids) => {
                    for id in ids {
                        run(&state, id).await;
                    }
                }
                Err(e) => tracing::error!("reading due watches failed: {e:#}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = state.watches.wake.notified() => {}
            }
        }
    });
}

/// Run watch `id` once and save the outcome.
pub(crate) async fn run(state: &Arc<AppState>, id: i64) {
    let w = match state.db.watch(id).await {
        Ok(Some(w)) => w,
        Ok(None) => return,
        Err(e) => {
            tracing::error!(watch = id, "reading watch failed: {e:#}");
            return;
        }
    };
    let started_at = crate::db::now();
    let mut out = WatchRun {
        started_at,
        next_run_at: next_run(started_at, &w.frequency),
        snapshot: None,
        changes: vec![],
        requests: 0,
        error: None,
        note: None,
    };
    match state.db.get_user(w.user_id).await {
        Ok(Some(mut u)) => {
            let needs = if w.query.is_some() { "published_search" } else { "legal" };
            if let Err(e) = crate::server_tools::restrict(&state.db, &state.sources, &mut u).await {
                out.error = Some(format!("reading the tools turned off failed: {e:#}"));
            } else if !u.enabled || !u.may_use("watch") || !u.may_use(needs) {
                out.error = Some(format!(
                    "skipped: the owner is disabled, or may no longer use 'watch' or '{needs}' \
                     (admin Users page, or turned off for the server on the Tools page)"
                ));
            }
        }
        Ok(None) => return,
        Err(e) => out.error = Some(format!("reading the owner failed: {e:#}")),
    }
    if out.error.is_none() {
        state.watches.set(Some((id, "starting".into())));
        let meter = crate::progress::Meter::new(state.db.clone(), w.user_id, None, "watch");
        let ctx = crate::progress::CallContext {
            user_id: w.user_id,
            meter: Some(meter),
            ..Default::default()
        };
        let mut runner = Runner { state, watch: id, requests: 0 };
        let result = crate::progress::scope(ctx, async {
            match &w.query {
                Some(q) => runner.query(&w, q, started_at).await,
                None => runner.numbers(&w).await,
            }
        })
        .await;
        out.requests = runner.requests;
        match result {
            Ok(r) => {
                out.snapshot = Some(r.snapshot.to_string());
                out.changes = r.changes.iter().map(Value::to_string).collect();
                out.error = r.error;
                out.note = r.note;
            }
            Err(e) => out.error = Some(e),
        }
        state.watches.set(None);
    }
    let (changes, requests, error) = (out.changes.len(), out.requests, out.error.clone());
    if let Err(e) = state.db.finish_watch_run(id, out).await {
        tracing::error!(watch = id, "saving watch run failed: {e:#}");
    }
    match error {
        // The reason can name what is watched: it is on the Watches page, not in the log.
        Some(_) => {
            tracing::warn!(watch = id, requests, "watch run failed, in part or whole: see Watches")
        }
        None => tracing::info!(watch = id, requests, changes, "watch run done"),
    }
}

/// What a run produced.
struct Outcome {
    /// What the watch looks like now, stored to compare the next run with.
    snapshot: Value,
    /// What changed since the last run, as `changes` lists them.
    changes: Vec<Value>,
    /// Some numbers failed, or the run stopped early (the snapshot keeps what was read).
    error: Option<String>,
    /// Something to tell the user that is not an error (e.g. a first run sets the baseline).
    note: Option<String>,
}

/// One watch run: sends its OPS requests and reports its progress.
struct Runner<'a> {
    /// The server's state (OPS client, caches, scheduler).
    state: &'a Arc<AppState>,
    /// The watch being run, for the progress shown on the admin pages.
    watch: i64,
    /// OPS requests sent so far in this run.
    requests: i64,
}

impl Runner<'_> {
    /// Show `text` as what the running watch is doing.
    fn progress(&self, text: String) {
        self.state.watches.set(Some((self.watch, text)));
    }

    /// Send `req` (through the search cache when `search`), waiting through pacing and
    /// suspensions, retrying transport and server errors. `Ok(None)` when OPS has no result.
    async fn send(
        &mut self,
        req: &OpsRequest,
        search: bool,
        user_id: i64,
    ) -> Result<Option<Vec<u8>>, OpsError> {
        let (mut waited, mut failures) = (Duration::ZERO, 0);
        loop {
            let result = if search {
                tools::send_search(&self.state.sources.ops, &self.state.searches, user_id, req)
                    .await
                    .map(|r| {
                        if r.cached.is_none() {
                            self.requests += 1;
                        }
                        r.body.to_vec()
                    })
            } else {
                self.state.sources.ops.send(req).await.map(|r| {
                    self.requests += 1;
                    r.body
                })
            };
            match result {
                Ok(body) => return Ok(Some(body)),
                Err(e) if tools::no_results(&e) => {
                    self.requests += 1;
                    return Ok(None);
                }
                Err(e) => match e.retry_after() {
                    Some((_, secs)) if waited < MAX_WAIT => {
                        let wait = Duration::from_secs(secs.max(1));
                        waited += wait;
                        tokio::time::sleep(wait).await;
                    }
                    None if failures < RETRIES
                        && matches!(
                            e,
                            OpsError::Transport(_) | OpsError::Api { status: 500.., .. }
                        ) =>
                    {
                        failures += 1;
                        tokio::time::sleep(Duration::from_secs(5 * failures as u64)).await;
                    }
                    _ => return Err(e),
                },
            }
        }
    }

    /// A query watch run.
    async fn query(&mut self, w: &WatchRow, query: &str, now: i64) -> Result<Outcome, String> {
        let old: Value =
            w.snapshot.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
        let baseline = old.is_null();
        let from = ymd(search_from(w, baseline, now));
        let q = format!("({query}) and pd>={from}");
        let opts = crate::biblio::Options {
            omit_citations: true,
            omit_original_names: true,
            omit_classifications: true,
            language: Some("en".into()),
        };
        let mut records = vec![];
        let mut total = 0;
        let mut error = None;
        for page in 0..MAX_PAGES {
            let (a, b) = (page * 100 + 1, page * 100 + 100);
            if page > 0 && a > total {
                break;
            }
            self.progress(format!("searching, results {a}-{b}"));
            let req = crate::portfolio::page_request(&q, a, b);
            match self.send(&req, true, w.user_id).await {
                Ok(Some(body)) => {
                    if page == 0 {
                        total = tools::search_total(&body).unwrap_or(0);
                    }
                    records.extend(crate::portfolio::page_records(&body, &opts));
                }
                Ok(None) => break,
                Err(e) => {
                    error = Some(format!("search failed: {e}"));
                    break;
                }
            }
        }
        if error.is_some() && (records.is_empty() || baseline) {
            // Nothing read, or only part of the baseline (the rest would be reported as new next
            // time): keep the snapshot as it was.
            return Err(error.unwrap_or_default());
        }
        let mut seen: BTreeMap<String, String> = old["seen"]
            .as_object()
            .map(|m| {
                m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect()
            })
            .unwrap_or_default();
        let mut changes = vec![];
        for r in &records {
            let Some(p) = r["publication"].as_str() else { continue };
            let date = r["publication_date"].as_str().unwrap_or("").to_string();
            if seen.insert(p.to_string(), date.clone()).is_none() && !baseline {
                let mut c =
                    json!({"kind": "new_publication", "publication": p, "publication_date": date});
                for k in ["family_id", "title", "applicants"] {
                    if let Some(v) = r.get(k) {
                        c[k] = match k {
                            "applicants" => json!(v
                                .as_array()
                                .map(|a| a
                                    .iter()
                                    .filter_map(|x| x["name"].as_str())
                                    .collect::<Vec<_>>())
                                .unwrap_or_default()),
                            "title" => v
                                .get("en")
                                .or_else(|| v.as_object().and_then(|m| m.values().next()))
                                .cloned()
                                .unwrap_or(Value::Null),
                            _ => v.clone(),
                        };
                    }
                }
                changes.push(c);
            }
        }
        // Never less than what this run searched: after an error, the next one searches it again.
        let keep_from = ymd(now - KEEP_SEEN_DAYS * DAY).min(from.clone());
        seen.retain(|_, d| d.is_empty() || *d >= keep_from);
        let read = records.len() as u64;
        let note = if baseline {
            Some(format!("baseline: {total} publications since {from}"))
        } else if total > read {
            Some(format!(
                "{total} results since {from}; read the first {read} (a run reads at most {} pages of 100)",
                MAX_PAGES
            ))
        } else {
            None
        };
        Ok(Outcome { snapshot: json!({ "seen": seen, "query": q }), changes, error, note })
    }

    /// A numbers watch run.
    async fn numbers(&mut self, w: &WatchRow) -> Result<Outcome, String> {
        let old: Value =
            w.snapshot.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
        let baseline = old.is_null();
        let mut snap = old["numbers"].as_object().cloned().unwrap_or_default();
        let legal = tools::find("legal").ok_or("the legal tool is missing")?;
        let (mut changes, mut failed) = (vec![], vec![]);
        let mut stopped = None;
        for (i, n) in w.numbers.iter().enumerate() {
            self.progress(format!("legal status {} of {}: {n}", i + 1, w.numbers.len()));
            let args: Args =
                json!({"number": n, "format": w.format}).as_object().cloned().unwrap_or_default();
            let req = tools::build_request(legal, &args).map_err(|e| e.to_string())?;
            match self.send(&req, false, w.user_id).await {
                Ok(Some(body)) => {
                    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
                        failed.push(format!("{n}: OPS returned no legal data"));
                        continue;
                    };
                    let now = state_of(&tools::legal_view(v));
                    if let Some(before) = snap.get(n).filter(|_| !baseline) {
                        changes.extend(diff(n, before, &now));
                    }
                    snap.insert(n.clone(), now);
                }
                Ok(None) => failed.push(format!("{n}: not found")),
                // The quota or the credentials: the other numbers would fail the same way.
                Err(
                    e @ (OpsError::QuotaRejected(_) | OpsError::Auth(_) | OpsError::NotConfigured),
                ) => {
                    stopped =
                        Some(format!("stopped at {n} ({} of {}): {e}", i + 1, w.numbers.len()));
                    break;
                }
                Err(e) => failed.push(format!("{n}: {e}")),
            }
        }
        // Numbers no longer in the watch are forgotten.
        snap.retain(|k, _| w.numbers.contains(k));
        let error = match (stopped, failed.is_empty()) {
            (Some(s), _) => Some(s),
            (None, false) => Some(format!(
                "{} of {} numbers failed: {}",
                failed.len(),
                w.numbers.len(),
                failed.join("; ")
            )),
            (None, true) => None,
        };
        let note = baseline.then(|| format!("baseline: {} numbers read", snap.len()));
        let mut snapshot = json!({ "numbers": snap });
        strip_events(&mut snapshot);
        Ok(Outcome { snapshot, changes, error, note })
    }
}

/// The publication date a query watch's run at `now` searches from. Counted from the last run that
/// ended without an error, not from the last one: a failed or skipped run read nothing, or not all.
fn search_from(w: &WatchRow, baseline: bool, now: i64) -> i64 {
    match w.complete_at.or(w.last_run_at) {
        Some(t) if !baseline => t - LAG_DAYS * DAY,
        _ => now - FIRST_LOOKBACK_DAYS * DAY,
    }
}

/// A Unix time as YYYYMMDD (UTC).
fn ymd(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default().format("%Y%m%d").to_string()
}

/// A short, stable key of a legal event.
fn event_key(e: &Value) -> String {
    hex::encode(&sha2::Sha256::digest(e.to_string().as_bytes())[..8])
}

/// What a numbers watch keeps of a `legal` result (see `tools::legal_view`), per publication:
/// `{events: [key], office_status, lapsed_in, expiry: {date, term_ended, ended_early}}`, and the
/// events themselves only as keys.
fn state_of(v: &Value) -> Value {
    let mut out = Map::new();
    for m in v["members"].as_array().into_iter().flatten() {
        let Some(p) = m["publication"].as_str() else { continue };
        let events: Vec<String> =
            m["legal"].as_array().into_iter().flatten().map(event_key).collect();
        let e = &m["expiry_estimate"];
        out.insert(
            p.to_string(),
            json!({
                "events": events,
                "office_status": m["status"]["office_status"],
                "lapsed_in": m["status"]["lapsed_in"],
                "expiry": {"date": e["date"], "term_ended": e["term_ended"], "ended_early": e["ended_early"]},
                // The events of this run, to report the new ones; dropped before saving.
                "_events": m["legal"],
            }),
        );
    }
    Value::Object(out)
}

/// The changes of number `n` from `before` (saved) to `now` (from [`state_of`]), and `now` made
/// ready to save.
fn diff(n: &str, before: &Value, now: &Value) -> Vec<Value> {
    let mut changes = vec![];
    for (p, cur) in now.as_object().into_iter().flatten() {
        let Some(old) = before.get(p) else {
            changes.push(json!({"kind": "new_publication", "number": n, "publication": p,
                                "office_status": cur["office_status"]}));
            continue;
        };
        let known: BTreeSet<&str> =
            old["events"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let new: Vec<&Value> = cur["_events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| !known.contains(event_key(e).as_str()))
            .collect();
        if !new.is_empty() {
            let shown: Vec<Value> = new.iter().take(MAX_EVENTS).map(|e| brief_event(e)).collect();
            let mut c =
                json!({"kind": "legal_events", "number": n, "publication": p, "events": shown});
            if new.len() > MAX_EVENTS {
                c["more_events"] = json!(new.len() - MAX_EVENTS);
            }
            changes.push(c);
        }
        if cur["office_status"] != old["office_status"] && !cur["office_status"].is_null() {
            changes.push(json!({"kind": "office_status", "number": n, "publication": p,
                                "before": old["office_status"], "after": cur["office_status"]}));
        }
        let was: BTreeSet<&str> =
            old["lapsed_in"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let lapsed: Vec<&str> = cur["lapsed_in"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|c| !was.contains(c))
            .collect();
        if !lapsed.is_empty() {
            changes.push(
                json!({"kind": "lapsed", "number": n, "publication": p, "countries": lapsed}),
            );
        }
        if cur["expiry"] != old["expiry"] {
            changes.push(json!({"kind": "expiry_estimate", "number": n, "publication": p,
                                "before": old["expiry"], "after": cur["expiry"]}));
        }
    }
    changes
}

/// An event as a change lists it: `{code, desc, gazette_date, country?, text?}`.
fn brief_event(e: &Value) -> Value {
    let mut b = json!({"code": e["code"], "desc": e["desc"], "gazette_date": e["gazette_date"]});
    if let Some(c) = e["details"]["Ref Country Code"].as_str() {
        b["country"] = json!(c);
    }
    if let Some(t) = e["details"]["Free Format Text"].as_str() {
        b["text"] = json!(t);
    }
    b
}

/// Strip the run-only `_events` before a numbers snapshot is saved.
fn strip_events(snapshot: &mut Value) {
    for (_, pubs) in snapshot["numbers"].as_object_mut().into_iter().flatten() {
        for (_, p) in pubs.as_object_mut().into_iter().flatten() {
            if let Some(m) = p.as_object_mut() {
                m.remove("_events");
            }
        }
    }
}

// ----- the `watch` tool ---------------------------------------------------------

/// `w12` or `12` -> 12.
fn watch_id(a: &Args) -> Result<Option<i64>, ToolError> {
    match tools::s(a, "watch")? {
        None => Ok(None),
        Some(v) => v
            .trim()
            .trim_start_matches('w')
            .parse()
            .map(Some)
            .map_err(|_| bad("'watch' is a watch id such as 'w12' (see action 'list')")),
    }
}

/// The id a user sees for watch `id`: `w<id>`.
fn label(id: i64) -> String {
    format!("w{id}")
}

/// A watch as `list` shows it.
fn summary(w: &WatchRow, hours: (u32, u32)) -> Value {
    let mut v = json!({
        "watch": label(w.id), "name": w.name, "frequency": w.frequency,
        "created": ymd(w.created_at), "next_run": next_window(w.next_run_at.max(crate::db::now()), hours),
        "unseen_changes": w.unseen,
    });
    match &w.query {
        Some(q) => v["query"] = json!(q),
        None => {
            v["numbers"] = json!(w.numbers);
            v["format"] = json!(w.format);
        }
    }
    if let Some(t) = w.last_run_at {
        v["last_run"] = json!(ymd(t));
        v["last_run_requests"] = json!(w.last_requests);
    }
    if let Some(e) = &w.last_error {
        v["last_error"] = json!(e);
    }
    if let Some(n) = &w.last_note {
        v["last_note"] = json!(n);
    }
    v
}

/// The `watch` tool: create, list, read changes, delete.
pub async fn tool(
    a: &Args,
    caller: &Caller<'_>,
    fit: &Fitter<'_>,
    hours: (u32, u32),
) -> Result<ToolOutput, ToolError> {
    let db = caller.db;
    let internal =
        |e: anyhow::Error| ToolError::Unavailable(format!("the server's database failed: {e:#}"));
    let action = tools::s(a, "action")?.unwrap_or("list");
    let out = match action {
        "create" => {
            let name = tools::s(a, "name")?
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| bad("'name' is required to create a watch"))?;
            if name.chars().count() > 100 {
                return Err(bad("'name' takes at most 100 characters"));
            }
            let frequency = tools::s(a, "frequency")?.unwrap_or("weekly");
            if !matches!(frequency, "weekly" | "daily") {
                return Err(bad("'frequency' is 'weekly' or 'daily'"));
            }
            let query = tools::s(a, "query")?.map(|q| tools::cql(q, "query")).transpose()?;
            let numbers = tools::str_list(a, "numbers", None)?;
            let format =
                tools::number_format(a, &numbers.iter().map(String::as_str).collect::<Vec<_>>())?;
            match (&query, numbers.is_empty()) {
                (Some(_), false) | (None, true) => {
                    return Err(bad("give either 'query' or 'numbers'"))
                }
                (Some(_), true) if !(caller.may_use)("published_search") => {
                    return Err(bad(
                        "a query watch needs the published_search tool, which you may not use",
                    ))
                }
                (None, false) if !(caller.may_use)("legal") => {
                    return Err(bad("a numbers watch needs the legal tool, which you may not use"))
                }
                _ => {}
            }
            if numbers.len() > MAX_NUMBERS {
                return Err(bad(format!(
                    "a watch takes at most {MAX_NUMBERS} numbers; split the list into several watches"
                )));
            }
            let mut unique: Vec<String> = vec![];
            for n in numbers {
                let n = n.trim().to_string();
                if !n.is_empty() && !unique.contains(&n) {
                    unique.push(n);
                }
            }
            let mine = db.watches(Some(caller.user_id)).await.map_err(internal)?;
            if mine.len() >= MAX_WATCHES {
                return Err(bad(format!(
                    "you have {MAX_WATCHES} watches, the most allowed: delete one first"
                )));
            }
            let id = db
                .create_watch(NewWatch {
                    user_id: caller.user_id,
                    name: name.to_string(),
                    query: query.map(str::to_string),
                    numbers: unique,
                    format: format.to_string(),
                    frequency: frequency.to_string(),
                    next_run_at: crate::db::now(),
                })
                .await
                .map_err(internal)?;
            let w = db
                .watch(id)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal(anyhow::anyhow!("the new watch is missing")))?;
            json!({ "created": summary(&w, hours),
                    "hint": "The first run, in the next night window, takes a baseline and reports nothing; later runs report changes. Read them with action 'changes'." })
        }
        "list" => {
            let mine = db.watches(Some(caller.user_id)).await.map_err(internal)?;
            json!({ "watches": mine.iter().map(|w| summary(w, hours)).collect::<Vec<_>>(), "max_watches": MAX_WATCHES })
        }
        "changes" => {
            let only = watch_id(a)?;
            let include_seen = tools::bool_arg(a, "include_seen")?;
            let mine = db.watches(Some(caller.user_id)).await.map_err(internal)?;
            if let Some(id) = only {
                if !mine.iter().any(|w| w.id == id) {
                    return Err(ToolError::NotFound(format!("you have no watch '{}'", label(id))));
                }
            }
            let mut list = vec![];
            for w in mine.iter().filter(|w| only.is_none_or(|id| id == w.id)) {
                let fresh = db
                    .watch_changes(w.id, w.seen_up_to, MAX_CHANGES_READ)
                    .await
                    .map_err(internal)?;
                let old = if include_seen {
                    db.seen_watch_changes(w.id, w.seen_up_to, 50).await.map_err(internal)?
                } else {
                    vec![]
                };
                if fresh.is_empty() && old.is_empty() && only.is_none() {
                    continue;
                }
                let render = |rows: &[(i64, i64, String)]| -> Vec<Value> {
                    rows.iter()
                        .map(|(_, at, c)| {
                            let mut v: Value = serde_json::from_str(c).unwrap_or(Value::Null);
                            v["found"] = json!(ymd(*at));
                            v
                        })
                        .collect()
                };
                let mut e =
                    json!({ "watch": label(w.id), "name": w.name, "changes": render(&fresh) });
                if fresh.len() as i64 == MAX_CHANGES_READ {
                    e["more"] = json!("more changes are waiting: call again");
                }
                if include_seen {
                    e["seen_before"] = json!(render(&old));
                }
                if let Some(t) = w.last_run_at {
                    e["last_run"] = json!(ymd(t));
                }
                if let Some(err) = &w.last_error {
                    e["last_error"] = json!(err);
                }
                if let Some((last, _, _)) = fresh.last() {
                    db.mark_watch_seen(w.id, *last).await.map_err(internal)?;
                }
                list.push(e);
            }
            json!({ "watches": list, "note": "Changes returned here are marked as read; include_seen shows the latest read ones again." })
        }
        "delete" => {
            let id = watch_id(a)?.ok_or_else(|| bad("'watch' is required to delete one"))?;
            if !db.delete_watch(id, Some(caller.user_id)).await.map_err(internal)? {
                return Err(ToolError::NotFound(format!("you have no watch '{}'", label(id))));
            }
            json!({ "deleted": label(id) })
        }
        other => {
            return Err(bad(format!(
                "unknown action '{other}': use create, list, changes or delete"
            )))
        }
    };
    Ok(ToolOutput::text(fit.json(out), 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn night_windows() {
        assert!(in_window(1, (1, 6)) && in_window(5, (1, 6)));
        assert!(!in_window(6, (1, 6)) && !in_window(0, (1, 6)));
        assert!(in_window(23, (22, 5)) && in_window(2, (22, 5)) && !in_window(12, (22, 5)));
        assert!((0..24).all(|h| in_window(h, (0, 24))));
    }

    #[test]
    fn the_next_run_falls_in_the_next_window() {
        let at = 1_000_000;
        assert_eq!(next_run(at, "daily"), at + 3600);
        assert_eq!(next_run(at, "weekly"), at + 6 * DAY + 3600);
    }

    fn legal(events: Value, office: &str, lapsed: Value, expiry: Value) -> Value {
        json!({"members": [{"publication": "EP.1.B1", "legal": events,
            "status": {"office_status": office, "lapsed_in": lapsed}, "expiry_estimate": expiry}]})
    }

    #[test]
    fn numbers_diff_reports_new_events_status_lapses_and_expiry() {
        let e1 =
            json!({"code": "26N", "gazette_date": "2024-11-27", "desc": "NO OPPOSITION FILED"});
        let e2 = json!({"code": "PG25", "gazette_date": "2025-07-15", "desc": "LAPSED IN A CONTRACTING STATE",
                        "details": {"Ref Country Code": "FR", "Free Format Text": "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"}});
        let mut before = json!({"numbers": {"EP1": state_of(&legal(json!([e1.clone()]), "20241025: no opposition", json!([]), json!({"date": "20371018"})))}});
        strip_events(&mut before);
        let now = state_of(&legal(
            json!([e1, e2]),
            "20250801: the patent has lapsed",
            json!(["FR"]),
            json!({"date": "20371018", "ended_early": "x"}),
        ));
        let ch = diff("EP1", &before["numbers"]["EP1"], &now);
        let kinds: Vec<&str> = ch.iter().map(|c| c["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["legal_events", "office_status", "lapsed", "expiry_estimate"]);
        assert_eq!(
            ch[0]["events"],
            json!([{"code": "PG25", "desc": "LAPSED IN A CONTRACTING STATE", "gazette_date": "2025-07-15",
                                             "country": "FR", "text": "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"}])
        );
        assert_eq!(ch[2]["countries"], json!(["FR"]));
        // Nothing changed: nothing reported.
        let mut same = json!({"numbers": {"EP1": now.clone()}});
        strip_events(&mut same);
        assert!(diff("EP1", &same["numbers"]["EP1"], &now).is_empty());
        // A publication not seen before (e.g. the grant).
        let grant = json!({"EP.1.B1": now["EP.1.B1"].clone(), "EP.1.B2": now["EP.1.B1"].clone()});
        let ch = diff("EP1", &same["numbers"]["EP1"], &grant);
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0]["kind"], "new_publication");
        assert_eq!(ch[0]["publication"], "EP.1.B2");
    }
}
