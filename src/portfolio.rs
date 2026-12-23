//! Portfolio tools that work on many search results at once, on the server: `portfolio_stats`
//! (aggregate statistics of every family matching a query) and `applicant_variants` (how an
//! applicant is spelled in DOCDB).
//!
//! Building portfolio statistics by hand took a scripted client about 140 search pages of 100,
//! each one search request from the scarcest OPS quota (a few a minute), plus `continue_result`
//! for the records that did not fit a response: hours of calls, and hundreds of thousands of
//! characters that a model in a chat could not hold. `portfolio_stats` does the same on the server
//! and returns only the aggregates.
//!
//! # Harvest
//!
//! OPS serves at most the first 2000 results of a search, so a query with more is split by
//! publication date: one slice per year (`(<query>) and pd=2020`), from this year backwards, and a
//! year with more than 2000 families again per month. Once the slices hold as many families as the
//! query, one more count (`pd<` the last year) says whether older publications are left; when they
//! are 2000 or fewer they become the last slice, otherwise the years go on. Every slice is then
//! read in pages of 100 with bibliographic data. A family whose members were published in several
//! years appears in several slices: it is counted once, by `family_id`.
//!
//! Every count and page is a `published_search` request through the [`SearchCache`], paced like
//! any other; a job waits when this server's pacing or an OPS suspension holds it back, and stops
//! when OPS rejects the quota. Before harvesting, a job estimates the pages it needs and refuses a
//! query that would need more than its `max_searches`, or more than the daily limits leave.
//!
//! Each search sent to OPS counts as a call, with its data, toward the daily limits of the account
//! and of the token that started the job. It is written to the usage log as it is sent, so that
//! other calls see it at once; the job checks the limits before each search ([`Account`]) and
//! stops, with what it has read, when one is reached. Calls that only wait for a job count as none.
//!
//! # Jobs
//!
//! A harvest takes minutes to an hour, longer than a client waits for one call, so it runs as a
//! job ([`Jobs`]), detached from the call that started it: the call returns after up to a minute
//! with `{job, status, progress}`, and the client calls again with `job` until the result is there.
//! Jobs are kept in memory, per user (another user's job is reported as unknown), for an hour after
//! they end; a user runs one job at a time and the server at most [`MAX_RUNNING`].
//!
//! # Statistics
//!
//! Per family, from the record OPS chose to represent it: the year of its publication and of its
//! earliest priority, its main CPC subclass (the first inventive symbol, see `crate::biblio`), all
//! its CPC subclasses, its applicants (joined across spellings with `biblio::company_key`) and its
//! inventors (joined with `biblio::group_key`), and whether its title is in English. Each party's
//! countries are counted per family, so that a stray code (`NE` for `NL`) shows as a 1 next to
//! hundreds. The records themselves are kept for `continue_result` when the result cache has room.
//!
//! With `group` (names of the company's own entities), the applicants whose name starts with one
//! of them count as one "self": they are listed under `self`, and the other applicants of the
//! families they hold are its `co_applicants`, so that two entities of the same company are not
//! taken for a partnership.

use crate::biblio;
use crate::cache::SearchCache;
use crate::db::{Db, Outcome, UsageEntry};
use crate::fit::Rest;
use crate::ops::{OpsClient, OpsRequest, PaceInfo, Service};
use crate::tools::{
    self, bad, bool_arg, s, search_key, Args, Caller, Fitter, ToolError, ToolOutput, TOTAL_COUNTS,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Most results OPS serves for one query.
const OPS_MAX_POSITION: u64 = 2000;
/// Results per search page (the most OPS gives).
const PAGE: u64 = 100;
/// Most jobs running at once on the server, for all users: they share the search quota.
pub const MAX_RUNNING: usize = 4;
/// How long a job is kept after it ends.
const KEEP_DONE: Duration = Duration::from_secs(3600);
/// How long a call waits for a job to end before returning its progress.
const POLL_WAIT: Duration = Duration::from_secs(25);
/// The same for a client that gets progress messages.
const POLL_WAIT_STREAMING: Duration = Duration::from_secs(55);
/// Retries of a request that failed for a reason other than pacing or quota.
const RETRIES: u32 = 3;
/// The longest a job waits in all for OPS to lift a suspension before giving up.
const MAX_SUSPENDED: Duration = Duration::from_secs(1800);

// ----- jobs ----------------------------------------------------------------

/// The portfolio jobs of all users.
#[derive(Default)]
pub struct Jobs {
    /// Every job kept, by id; ended ones go after [`KEEP_DONE`].
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

/// One `portfolio_stats` job (see the module docs).
pub struct Job {
    /// Its id, `p_…`, which the caller passes back with `job`.
    id: String,
    /// The user who started it; nobody else sees it.
    user_id: i64,
    /// The CQL query it harvests.
    query: String,
    /// When it started.
    started: Instant,
    /// Set by a cancel request; the harvest stops at its next request.
    cancel: AtomicBool,
    /// Its progress and, once ended, its result.
    state: Mutex<JobState>,
    /// Turns `true` when the job ends, waking the calls waiting for it.
    done: tokio::sync::watch::Sender<bool>,
}

/// What a job has done so far.
#[derive(Default)]
struct JobState {
    /// What it is doing, in words.
    progress: String,
    /// Search requests used so far.
    searches: u32,
    /// Families read so far.
    families: usize,
    /// The latest pacing wait, shown with the progress.
    paced: Option<PaceInfo>,
    /// The final result, once the job has ended.
    result: Option<Value>,
    /// When the job ended; `None` while it runs.
    ended: Option<Instant>,
}

impl Job {
    /// Change the job's state under its lock (a poisoned lock is taken over: the state is plain data).
    fn set(&self, f: impl FnOnce(&mut JobState)) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// Whether the job is still running.
    fn running(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).ended.is_none()
    }

    /// The result when the job has ended, else its progress.
    fn snapshot(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = &st.result {
            let mut r = r.clone();
            r["job"] = json!(self.id);
            return r;
        }
        let mut v = json!({
            "job": self.id, "status": "running", "query": self.query, "progress": st.progress,
            "searches_used": st.searches, "families_so_far": st.families,
            "elapsed_s": self.started.elapsed().as_secs(),
            "hint": "Call portfolio_stats again with this 'job' to wait for the result.",
        });
        if let Some(p) = st.paced {
            v["paced"] = p.to_json();
        }
        v
    }
}

impl Jobs {
    /// The jobs, after forgetting those ended more than [`KEEP_DONE`] ago.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Job>>> {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|_, j| {
            j.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ended
                .is_none_or(|t| t.elapsed() < KEEP_DONE)
        });
        jobs
    }

    /// `user_id`'s job `id`, if kept.
    fn get(&self, user_id: i64, id: &str) -> Option<Arc<Job>> {
        self.lock().get(id).filter(|j| j.user_id == user_id).cloned()
    }

    /// `user_id`'s kept jobs, newest first, as `{job, query, status, elapsed_s}`.
    fn list(&self, user_id: i64) -> Vec<Value> {
        let mut mine: Vec<Arc<Job>> =
            self.lock().values().filter(|j| j.user_id == user_id).cloned().collect();
        mine.sort_by_key(|j| std::cmp::Reverse(j.started));
        mine.iter()
            .map(|j| {
                let st = j.state.lock().unwrap_or_else(|e| e.into_inner());
                let status = match &st.result {
                    None => "running",
                    Some(r) => r.get("status").and_then(Value::as_str).unwrap_or("done"),
                };
                json!({ "job": j.id, "query": j.query, "status": status,
                    "elapsed_s": j.started.elapsed().as_secs(), "families_so_far": st.families })
            })
            .collect()
    }

    /// A new job for `user_id`, unless the user or the server already runs as many as allowed.
    fn start(&self, user_id: i64, query: &str) -> Result<Arc<Job>, ToolError> {
        let mut jobs = self.lock();
        if let Some(j) = jobs.values().find(|j| j.user_id == user_id && j.running()) {
            return Err(bad(format!(
                "you already have a portfolio job running ('{}', for {}): wait for it with 'job', or stop it with 'job' and 'cancel'",
                j.id, j.query
            )));
        }
        if jobs.values().filter(|j| j.running()).count() >= MAX_RUNNING {
            return Err(ToolError::Unavailable(format!(
                "{MAX_RUNNING} portfolio jobs are already running on this server, sharing its search quota. Try again in some minutes."
            )));
        }
        let mut raw = [0u8; 12];
        rand::Rng::fill(&mut rand::thread_rng(), &mut raw);
        let id = format!("p_{}", hex::encode(raw));
        let job = Arc::new(Job {
            id: id.clone(),
            user_id,
            query: query.to_string(),
            started: Instant::now(),
            cancel: AtomicBool::new(false),
            state: Mutex::new(JobState { progress: "starting".into(), ..Default::default() }),
            done: tokio::sync::watch::Sender::new(false),
        });
        jobs.insert(id, job.clone());
        Ok(job)
    }
}

/// A whole number argument within `min..=max`, `default` when absent.
fn int_arg(a: &Args, key: &str, min: u64, max: u64, default: u64) -> Result<u64, ToolError> {
    let n = match a.get(key) {
        None | Some(Value::Null) => return Ok(default),
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(v)) => v.trim().parse().ok(),
        Some(_) => None,
    };
    n.filter(|n| (min..=max).contains(n))
        .ok_or_else(|| bad(format!("'{key}' must be a whole number from {min} to {max}")))
}

/// Most names in `group`.
const MAX_GROUP: usize = 20;

/// `group`: the company's own entities, as name prefixes (compared as [`biblio::company_key`]s).
fn group_arg(a: &Args) -> Result<Vec<String>, ToolError> {
    let names = tools::str_list(a, "group", None)?;
    if names.len() > MAX_GROUP {
        return Err(bad(format!("'group' takes at most {MAX_GROUP} names")));
    }
    names
        .iter()
        .map(|n| {
            let k = biblio::company_key(n);
            if k.chars().count() < 3 {
                return Err(bad(format!(
                    "'group': \"{n}\" is too short; give at least 3 letters or digits of the entity's name"
                )));
            }
            Ok(k)
        })
        .collect()
}

/// Whether a `portfolio_stats` call only waits for (or cancels) a job: it asks nothing of OPS, so
/// it counts toward no daily limit, and is answered when one is reached.
pub fn waits_for_job(tool: &str, a: &Args) -> bool {
    tool == "portfolio_stats" && matches!(s(a, "job"), Ok(Some(_)))
}

/// `portfolio_stats`: start a job, or wait for one.
pub async fn stats(
    ops: &Arc<OpsClient>,
    titles: &crate::cpc_titles::TitleIndex,
    a: &Args,
    caller: &Caller<'_>,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let job = match s(a, "job")? {
        Some(id) => {
            if s(a, "query")?.is_some() {
                return Err(bad(
                    "pass either 'query' (to start a job) or 'job' (to wait for one), not both",
                ));
            }
            let job = caller.jobs.get(caller.user_id, id).ok_or_else(|| {
                ToolError::NotFound(format!(
                    "The job '{id}' is unknown: jobs are kept for about an hour after they end, and are lost when the server restarts. Start it again with 'query'."
                ))
            })?;
            if bool_arg(a, "cancel")? {
                job.cancel.store(true, Ordering::Relaxed);
            }
            job
        }
        None => {
            if bool_arg(a, "cancel")? {
                return Err(bad("'cancel' needs the 'job' to stop"));
            }
            let Some(query) = tools::s(a, "query")?.map(|q| tools::cql(q, "query")).transpose()?
            else {
                // Neither a query nor a job: the caller's jobs, e.g. to find a lost job id.
                let jobs = caller.jobs.list(caller.user_id);
                return Ok(ToolOutput::text(fit.json(json!({ "jobs": jobs })), 0));
            };
            let max_searches = int_arg(a, "max_searches", 1, 1000, 300)? as u32;
            let top = int_arg(a, "top", 5, 100, 25)? as usize;
            let group = group_arg(a)?;
            let job = caller.jobs.start(caller.user_id, query)?;
            let run = Harvest {
                job: job.clone(),
                ops: ops.clone(),
                searches: caller.searches.clone(),
                results: caller.results.clone(),
                max_searches,
                top,
                group,
                account: Account {
                    db: caller.db.clone(),
                    user_id: caller.user_id,
                    token_id: caller.token_id,
                    row: None,
                },
                this_year: chrono::Datelike::year(&chrono::Utc::now()),
                used: 0,
                paced: None,
            };
            // The job's requests count for the call that started it, written when the job ends.
            let ctx = crate::progress::CallContext {
                user_id: caller.user_id,
                progress: None,
                meter: crate::progress::meter(),
                // The job counts its searches itself (see [`Account`]).
                budget: None,
            };
            let task = tokio::spawn(crate::progress::scope(ctx, run.run()));
            // A job whose task failed must still end, or its user could never start another.
            let watched = job.clone();
            tokio::spawn(async move {
                if let Err(e) = task.await {
                    tracing::error!(job = %watched.id, "portfolio job failed: {e}");
                    watched.set(|st| {
                        st.result = Some(json!({ "status": "failed", "error": "the job failed on the server", "query": watched.query }));
                        st.ended = Some(Instant::now());
                    });
                    watched.done.send_replace(true);
                }
            });
            job
        }
    };
    let wait = if crate::progress::listening() { POLL_WAIT_STREAMING } else { POLL_WAIT };
    let mut done = job.done.subscribe();
    let deadline = tokio::time::Instant::now() + wait;
    let mut last_report = String::new();
    while !*done.borrow_and_update() {
        let progress = job.state.lock().unwrap_or_else(|e| e.into_inner()).progress.clone();
        if progress != last_report {
            crate::progress::report(format!("Portfolio job: {progress}"));
            last_report = progress;
        }
        let tick = tokio::time::Instant::now() + crate::progress::HEARTBEAT;
        match tokio::time::timeout_at(tick.min(deadline), done.changed()).await {
            Ok(Ok(())) => {}
            // The sender lives as long as the job: not expected, but nothing more will come.
            Ok(Err(_)) => break,
            Err(_) if tokio::time::Instant::now() >= deadline => break,
            Err(_) => {}
        }
    }
    let mut out = job.snapshot();
    add_subclass_titles(&mut out, titles);
    Ok(ToolOutput::text(fit.json(out), 0))
}

/// Name the subclasses of a finished job's `main_cpc_subclass` and `cpc_subclasses` in
/// `cpc_titles`, from the local title index (no OPS request); nothing when it is not loaded.
fn add_subclass_titles(out: &mut Value, titles: &crate::cpc_titles::TitleIndex) {
    let symbols: Vec<String> = ["main_cpc_subclass", "cpc_subclasses"]
        .iter()
        .filter_map(|k| out.get(*k).and_then(Value::as_array))
        .flatten()
        .filter_map(|e| e["subclass"].as_str().map(str::to_string))
        .collect();
    if symbols.is_empty() {
        return;
    }
    if let Some(m) = titles.describe(symbols.iter().map(String::as_str)) {
        out["cpc_titles"] = Value::Object(m);
    }
}

// ----- harvest -------------------------------------------------------------

/// A part of the query small enough for OPS to serve whole (up to 2000 families).
#[derive(Clone, Debug, PartialEq)]
struct Slice {
    /// What is joined to the query, e.g. `pd=2020`; empty for the whole query.
    clause: String,
    /// Families matching the query with this clause.
    total: u64,
    /// Families read from it (before joining families seen in other slices).
    read: u64,
}

impl Slice {
    /// The query of this slice: `q` joined with its clause.
    fn query(&self, q: &str) -> String {
        if self.clause.is_empty() {
            q.to_string()
        } else {
            format!("({q}) and {}", self.clause)
        }
    }

    /// Search requests to read it in pages of 100.
    fn pages(&self) -> u64 {
        self.total.min(OPS_MAX_POSITION).div_ceil(PAGE)
    }
}

/// Why a harvest stopped early.
enum Stop {
    /// The user cancelled the job.
    Cancelled,
    /// Over `max_searches`, or refused by OPS: the message says which.
    Failed(String),
}

/// Who a job's searches count for.
struct Account {
    /// The database, for the limits and the usage log.
    db: Db,
    /// The account that started the job.
    user_id: i64,
    /// The token it was started with.
    token_id: Option<i64>,
    /// The job's entry in the usage log, once it has sent a search.
    row: Option<i64>,
}

impl Account {
    /// How many more searches the daily limits allow today, with the limit that says so (`None`:
    /// no limit on calls). An error when a limit is reached, or when the account or the token may
    /// no longer be used. The limits are read again each time, as an admin may change them.
    async fn left(&self) -> Result<Option<(i64, String)>, Stop> {
        let unread = |e| {
            tracing::error!("usage lookup failed: {e:#}");
            Stop::Failed("internal error while checking usage limits".into())
        };
        let gone = |whose| Stop::Failed(format!("stopped: your {whose} was disabled or removed"));
        let user = self.db.get_user(self.user_id).await.map_err(unread)?;
        let user = user.filter(|u| u.enabled).ok_or_else(|| gone("account"))?;
        let used = self.db.quota_usage_today(self.user_id).await.map_err(unread)?;
        let mut scopes = vec![("account", user.daily_requests, user.daily_bytes, used)];
        if let Some(id) = self.token_id {
            let token = self.db.token(self.user_id, id).await.map_err(unread)?;
            let token = token
                .filter(|t| t.enabled && !t.expired(crate::db::now()))
                .ok_or_else(|| gone("key"))?;
            let used = self.db.token_quota_usage_today(id).await.map_err(unread)?;
            scopes.push(("key", token.daily_requests, token.daily_bytes, used));
        }
        let mut left: Option<(i64, String)> = None;
        for (whose, calls, bytes, used) in scopes {
            if let Some(max) = bytes.filter(|m| used.bytes >= *m) {
                return Err(Stop::Failed(format!(
                    "stopped: the daily data limit of your {whose} is reached ({:.1} MB). It resets at 00:00 UTC",
                    max as f64 / 1_048_576.0
                )));
            }
            let Some(max) = calls else { continue };
            let n = max - used.requests;
            if n <= 0 {
                return Err(Stop::Failed(format!(
                    "stopped: the daily request limit of your {whose} is reached ({max} calls; each search of a job counts as one). It resets at 00:00 UTC"
                )));
            }
            if left.as_ref().is_none_or(|(l, _)| n < *l) {
                left = Some((n, format!("the daily request limit of your {whose} ({max} calls)")));
            }
        }
        Ok(left)
    }

    /// Count one search sent to OPS, which received `bytes`, `since` the job started.
    async fn count(&mut self, bytes: usize, since: Instant) {
        let entry = UsageEntry {
            user_id: self.user_id,
            token_id: self.token_id,
            ts: crate::db::now(),
            tool: "portfolio_stats".into(),
            outcome: Outcome::Job,
            bytes: bytes as i64,
            duration_ms: since.elapsed().as_millis() as i64,
            detail: Some("searches sent by the job, each counted as a call".into()),
            // `log_job_search` counts the search itself.
            more_calls: 0,
        };
        match self.db.log_job_search(self.row, entry).await {
            Ok(row) => self.row = Some(row),
            Err(e) => tracing::error!("failed to log a portfolio job's usage: {e:#}"),
        }
    }
}

/// A running harvest: what it needs and what it has used.
struct Harvest {
    /// The job it runs for.
    job: Arc<Job>,
    /// The OPS client.
    ops: Arc<OpsClient>,
    /// The search cache, so that a repeated count or page costs nothing.
    searches: Arc<SearchCache>,
    /// Where the harvested records are kept for `records_continuation`.
    results: Arc<crate::cache::ResultCache>,
    /// Most search requests the job may use.
    max_searches: u32,
    /// How many applicants and inventors the report lists.
    top: usize,
    /// [`biblio::company_key`]s of the names in `group`.
    group: Vec<String>,
    /// Whose limits its searches count toward.
    account: Account,
    /// The current year, where the slices by year start.
    this_year: i32,
    /// Search requests sent to OPS (not answered from the cache).
    used: u32,
    /// The latest pacing wait, passed on to the progress.
    paced: Option<PaceInfo>,
}

impl Harvest {
    /// Show `text` as the job's progress, with the searches used and the pacing.
    fn progress(&self, text: String) {
        let (used, paced) = (self.used, self.paced);
        self.job.set(|st| {
            st.progress = text;
            st.searches = used;
            st.paced = paced;
        });
    }

    /// Whether the user cancelled the job.
    fn cancelled(&self) -> bool {
        self.job.cancel.load(Ordering::Relaxed)
    }

    /// One search request, waiting through pacing and suspensions and retrying other failures a
    /// few times. `Ok(None)` when OPS has no results for it.
    async fn search(&mut self, req: &OpsRequest) -> Result<Option<tools::SearchResponse>, Stop> {
        let mut failures = 0;
        let mut suspended = Duration::ZERO;
        loop {
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            // A page from the cache is no request, so no limit applies to it.
            if self.searches.page(self.job.user_id, &search_key(req)).is_none() {
                if self.used >= self.max_searches {
                    return Err(Stop::Failed(format!(
                        "stopped after {} search requests, the job's 'max_searches': start it again with a higher one (the requests already made are cached for some minutes)",
                        self.used
                    )));
                }
                self.account.left().await?;
            }
            match tools::send_search(&self.ops, &self.searches, self.job.user_id, req).await {
                Ok(r) => {
                    if r.cached.is_none() {
                        self.used += 1;
                        self.account.count(r.body.len(), self.job.started).await;
                    }
                    self.paced = PaceInfo::add(self.paced, r.paced);
                    return Ok(Some(r));
                }
                Err(e) if tools::no_results(&e) => {
                    self.used += 1;
                    self.account.count(0, self.job.started).await;
                    return Ok(None);
                }
                Err(e) => match e.retry_after() {
                    Some((service, secs)) => {
                        let wait = Duration::from_secs(secs);
                        if matches!(e, crate::ops::OpsError::Suspended { .. }) {
                            suspended += wait;
                            if suspended > MAX_SUSPENDED {
                                return Err(Stop::Failed(format!(
                                    "OPS kept the '{service}' service suspended for over {} minutes: {e}",
                                    MAX_SUSPENDED.as_secs() / 60
                                )));
                            }
                        }
                        let before = self
                            .job
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .progress
                            .clone();
                        let before = before.split(" (waiting").next().unwrap_or("").to_string();
                        self.progress(format!(
                            "{before} (waiting {secs} s for an OPS '{service}' slot)"
                        ));
                        self.sleep(wait).await?;
                        self.paced = PaceInfo::add(
                            self.paced,
                            Some(PaceInfo {
                                service,
                                waited: wait,
                                per_minute: match e {
                                    crate::ops::OpsError::Paced { per_minute, .. } => per_minute,
                                    _ => 0,
                                },
                            }),
                        );
                    }
                    None if failures < RETRIES
                        && matches!(
                            e,
                            crate::ops::OpsError::Transport(_)
                                | crate::ops::OpsError::Api { status: 500.., .. }
                        ) =>
                    {
                        failures += 1;
                        self.sleep(Duration::from_secs(5 * failures as u64)).await?;
                    }
                    None => return Err(Stop::Failed(e.to_string())),
                },
            }
        }
    }

    /// Sleep, waking up early when the job is cancelled.
    async fn sleep(&self, d: Duration) -> Result<(), Stop> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            tokio::time::sleep((end - Instant::now()).min(Duration::from_secs(1))).await;
        }
        Ok(())
    }

    /// The total of a query: from the cache when the user saw it recently, else one search.
    async fn count(&mut self, query: &str) -> Result<u64, Stop> {
        if let Some((n, _)) = self.searches.total(self.job.user_id, query) {
            return Ok(n);
        }
        let req = tools::get(
            "published-data/search".into(),
            vec![("q", query.to_string()), ("Range", "1-1".into())],
            Service::Search,
        );
        Ok(match self.search(&req).await? {
            Some(r) => tools::search_total(&r.body).unwrap_or(0),
            None => 0,
        })
    }

    /// Split the query into slices of at most 2000 families: see the module docs.
    async fn slices(&mut self, q: &str, total: u64) -> Result<(Vec<Slice>, Vec<String>), Stop> {
        let mut notes = vec![];
        if total <= OPS_MAX_POSITION {
            return Ok((vec![Slice { clause: String::new(), total, read: 0 }], notes));
        }
        let mut slices = vec![];
        let mut sum = 0;
        let mut year = self.this_year;
        while year >= 1900 {
            self.progress(format!(
                "splitting the query ({total} families) by publication year: {year}"
            ));
            let clause = format!("pd={year}");
            let n = self.count(&format!("({q}) and {clause}")).await?;
            if n > OPS_MAX_POSITION {
                for month in 1..=12u32 {
                    let Some(last) = last_day(year, month) else { continue };
                    let clause =
                        format!("pd within \"{year}{month:02}01 {year}{month:02}{last:02}\"");
                    self.progress(format!(
                        "splitting the query by publication year: {year} has {n} families, counting month {month}"
                    ));
                    let m = self.count(&format!("({q}) and {clause}")).await?;
                    if m > OPS_MAX_POSITION {
                        notes.push(format!("{year}-{month:02} has {m} families; OPS serves only the first {OPS_MAX_POSITION}, so the others are missing"));
                    }
                    if m > 0 {
                        slices.push(Slice { clause, total: m, read: 0 });
                    }
                }
            } else if n > 0 {
                slices.push(Slice { clause, total: n, read: 0 });
            }
            sum += n;
            if sum >= total {
                let clause = format!("pd<{year}");
                let older = self.count(&format!("({q}) and {clause}")).await?;
                if older == 0 {
                    break;
                }
                if older <= OPS_MAX_POSITION {
                    slices.push(Slice { clause, total: older, read: 0 });
                    break;
                }
            }
            year -= 1;
        }
        Ok((slices, notes))
    }

    /// Harvest, then store the report (with `status`, `complete` and the notes) as the job's result.
    async fn run(mut self) {
        let job = self.job.clone();
        let q = job.query.clone();
        let mut agg = Aggregate { group: self.group.clone(), ..Default::default() };
        let mut slices = vec![];
        let mut notes = vec![];
        let mut total = None;
        let outcome = self.harvest(&q, &mut agg, &mut slices, &mut notes, &mut total).await;
        let (status, error) = match outcome {
            Ok(()) => ("done", None),
            Err(Stop::Cancelled) => ("cancelled", None),
            Err(Stop::Failed(m)) => ("failed", Some(m)),
        };
        let mut result = agg.report(self.top);
        let complete = status == "done" && notes.is_empty();
        let r = result.as_object_mut().expect("`Aggregate::report` always builds a JSON object");
        r.insert("status".into(), json!(status));
        if let Some(e) = error {
            r.insert("error".into(), json!(e));
        }
        r.insert("query".into(), json!(q));
        if let Some(t) = total {
            r.insert("total".into(), json!(t));
            r.insert("total_counts".into(), json!(TOTAL_COUNTS));
        }
        r.insert("complete".into(), json!(complete));
        r.insert("searches_used".into(), json!(self.used));
        r.insert("elapsed_s".into(), json!(job.started.elapsed().as_secs()));
        if let Some(p) = self.paced {
            r.insert("paced".into(), p.to_json());
        }
        if slices.len() > 1 || slices.first().is_some_and(|s: &Slice| !s.clause.is_empty()) {
            r.insert(
                "slices".into(),
                json!(slices
                    .iter()
                    .map(|s| json!({ "clause": s.clause, "total": s.total, "read": s.read }))
                    .collect::<Vec<_>>()),
            );
        }
        notes.push(
            "Each family counts once, from the record OPS chose to represent it: its publication year is that \
            record's, its priority year the earliest of its priorities. A family published in several years is in \
            several year slices and is counted once."
                .into(),
        );
        r.insert("notes".into(), json!(notes));
        if !agg.records.is_empty() {
            let records = std::mem::take(&mut agg.records);
            let n = records.len();
            if let Some(token) =
                self.results.put(job.user_id, Rest::Json(json!({ "records": records })))
            {
                r.insert("records_continuation".into(), json!(token));
                r.insert("records_note".into(), json!(format!(
                    "The {n} records (compact, without citations) are kept for {} minutes: read them with continue_result.",
                    self.results.minutes()
                )));
            }
        }
        job.set(|st| {
            st.result = Some(result);
            st.ended = Some(Instant::now());
            st.families = agg.families;
        });
        job.done.send_replace(true);
        tracing::info!(job = %job.id, user = job.user_id, status, searches = self.used, families = agg.families, "portfolio job ended");
    }

    /// Count the query, plan its slices, then read every slice page by page into `agg` (see the
    /// module docs). Stops early on a cancel, a refusal by OPS or the search budget.
    async fn harvest(
        &mut self,
        q: &str,
        agg: &mut Aggregate,
        slices: &mut Vec<Slice>,
        notes: &mut Vec<String>,
        total: &mut Option<u64>,
    ) -> Result<(), Stop> {
        self.progress("counting the query".into());
        let t = self.count(q).await?;
        *total = Some(t);
        if t == 0 {
            return Ok(());
        }
        let (planned, more_notes) = self.slices(q, t).await?;
        *slices = planned;
        notes.extend(more_notes);
        // Pages a recent run already read are in the cache and cost nothing.
        let user = self.job.user_id;
        let pages = slices
            .iter()
            .flat_map(|s| {
                page_ranges(s.total).into_iter().map(move |(a, b)| page_request(&s.query(q), a, b))
            })
            .filter(|req| self.searches.page(user, &search_key(req)).is_none())
            .count() as u64;
        if self.used as u64 + pages > self.max_searches as u64 {
            return Err(Stop::Failed(format!(
                "the query has {t} families in {} slices and needs about {pages} more search requests ({} used for counting), \
                 over this job's max_searches ({}): narrow the query, or start again with a higher max_searches (at most 1000); \
                 the counts are cached for some minutes",
                slices.len(),
                self.used,
                self.max_searches
            )));
        }
        if pages > 0 {
            if let Some((left, limit)) = self.account.left().await? {
                if pages > left as u64 {
                    return Err(Stop::Failed(format!(
                        "the query has {t} families and needs about {pages} more search requests, each counted as a call, \
                         but {limit} leaves {left} today: narrow the query, or start again after 00:00 UTC"
                    )));
                }
            }
        }
        let opts = biblio::Options::new(&["citations".into(), "original_names".into()], Some("en"));
        let n_slices = slices.len();
        for i in 0..n_slices {
            let slice = slices[i].clone();
            let sq = slice.query(q);
            for (from, to) in page_ranges(slice.total) {
                let at = if slice.clause.is_empty() {
                    String::new()
                } else {
                    format!(" ({}, slice {} of {n_slices})", slice.clause, i + 1)
                };
                self.progress(format!(
                    "reading families {from}-{to} of {}{at}; {} families so far, {} search requests used of about {}",
                    slice.total,
                    agg.families,
                    self.used,
                    self.used as u64 + slices[i..].iter().map(Slice::pages).sum::<u64>() - (from - 1) / PAGE
                ));
                let req = page_request(&sq, from, to);
                let Some(resp) = self.search(&req).await? else { break };
                let hits = page_records(&resp.body, &opts);
                let read = hits.len() as u64;
                for rec in hits {
                    agg.add(rec);
                }
                slices[i].read += read;
                self.job.set(|st| st.families = agg.families);
                if read == 0 {
                    break;
                }
            }
            let (read, wanted) = (slices[i].read, slices[i].total.min(OPS_MAX_POSITION));
            if read < wanted {
                let of = if slices[i].clause.is_empty() {
                    String::new()
                } else {
                    format!(" of {}", slices[i].clause)
                };
                notes.push(format!(
                    "OPS returned {read} of the {wanted} families{of} it had announced, so the others are missing"
                ));
            }
        }
        Ok(())
    }
}

/// The pages of 100 that read `total` results, as (first, last) positions, up to OPS's 2000.
fn page_ranges(total: u64) -> Vec<(u64, u64)> {
    let last = total.min(OPS_MAX_POSITION);
    (0..last.div_ceil(PAGE)).map(|i| (i * PAGE + 1, ((i + 1) * PAGE).min(last))).collect()
}

/// The search request for one page with bibliographic data.
pub(crate) fn page_request(query: &str, from: u64, to: u64) -> OpsRequest {
    tools::get(
        "published-data/search/biblio".into(),
        vec![("q", query.to_string()), ("Range", format!("{from}-{to}"))],
        Service::Search,
    )
}

/// The last day of a month (None for a month out of range).
fn last_day(year: i32, month: u32) -> Option<u32> {
    let (y, m) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let first_next = chrono::NaiveDate::from_ymd_opt(y, m, 1)?;
    Some(chrono::Datelike::day(&first_next.pred_opt()?))
}

/// The compact records of a search page with biblio, as `published_search` returns them.
pub(crate) fn page_records(body: &[u8], opts: &biblio::Options) -> Vec<Value> {
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return vec![] };
    let mut v = tools::simplify(v);
    biblio::compact_with(&mut v, opts);
    biblio::compact_references(&mut v);
    biblio::flatten_search(&mut v);
    match v.get_mut("hits").map(Value::take) {
        Some(Value::Array(hits)) => hits
            .into_iter()
            .filter_map(|h| match h {
                // Several stages of one publication: the first stands for it.
                Value::Array(stages) => stages.into_iter().next(),
                one => Some(one),
            })
            .collect(),
        _ => vec![],
    }
}

// ----- statistics ----------------------------------------------------------

/// A party joined across spellings.
#[derive(Clone, Default)]
struct Party {
    /// Families counted for the party.
    families: u64,
    /// Each spelling of the name, with how often it was seen.
    spellings: HashMap<String, u64>,
    /// Country -> families in which the party has it.
    countries: BTreeMap<String, u64>,
}

impl Party {
    /// Count one more occurrence of spelling `name`.
    fn add(&mut self, name: &str) {
        *self.spellings.entry(name.to_string()).or_default() += 1;
    }

    /// The most frequent spelling (the first in alphabetical order on a tie).
    fn name(&self) -> String {
        let mut v: Vec<(&String, &u64)> = self.spellings.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v.first().map(|(n, _)| (*n).clone()).unwrap_or_default()
    }

    /// Spellings other than the main one, most frequent first.
    fn variants(&self) -> Vec<String> {
        let main = self.name();
        let mut v: Vec<(&String, &u64)> =
            self.spellings.iter().filter(|(n, _)| **n != main).collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(n, _)| n.clone()).collect()
    }
}

/// The statistics of the families read so far.
#[derive(Default)]
struct Aggregate {
    /// `family_id`s already counted, so that a family in several slices counts once.
    seen: HashSet<String>,
    /// Families counted.
    families: usize,
    /// Publication year -> families.
    by_publication_year: BTreeMap<String, u64>,
    /// Earliest priority year -> families.
    by_priority_year: BTreeMap<String, u64>,
    /// Main CPC subclass -> priority year -> families.
    main_cpc: HashMap<String, BTreeMap<String, u64>>,
    /// CPC subclass -> families having it among any of their symbols.
    any_cpc: HashMap<String, u64>,
    /// Families without any CPC symbol.
    without_cpc: u64,
    /// Applicants by [`biblio::company_key`].
    applicants: HashMap<String, Party>,
    /// Inventors by [`biblio::group_key`].
    inventors: HashMap<String, Party>,
    /// Families with more than one applicant.
    several_applicants: u64,
    /// [`biblio::company_key`]s of the names in `group`: empty without one.
    group: Vec<String>,
    /// With a group: families with a self applicant, those of them with another applicant too,
    /// and the other applicants of those families and of the families without self.
    self_families: u64,
    /// See `self_families`.
    co_families: u64,
    /// See `self_families`.
    co_applicants: HashMap<String, Party>,
    /// See `self_families`.
    other_applicants: HashMap<String, Party>,
    /// Families whose record has no English title.
    without_english_title: u64,
    /// The compact records read, for `records_continuation`.
    records: Vec<Value>,
}

/// The year of a "YYYYMMDD" date.
fn year(d: &Value) -> Option<String> {
    let d = d.as_str()?;
    (d.len() >= 4 && d[..4].bytes().all(|b| b.is_ascii_digit())).then(|| d[..4].to_string())
}

/// `{name, country}` objects (or plain strings) of a record's `applicants` or `inventors`.
fn parties(rec: &Value, key: &str) -> Vec<(String, Option<String>)> {
    rec.get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|p| match p {
                    Value::String(n) => {
                        let (n, c) = biblio::split_country(n);
                        Some((n.to_string(), c.map(str::to_string)))
                    }
                    Value::Object(o) => Some((
                        o.get("name")?.as_str()?.to_string(),
                        o.get("country").and_then(Value::as_str).map(str::to_string),
                    )),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Add one family's applicants or inventors to `map`, joined by `key`: each party, and each of its
/// countries, counts once for the family whatever the number of spellings. Returns the keys seen.
fn add_parties(
    map: &mut HashMap<String, Party>,
    list: &[(String, Option<String>)],
    key: fn(&str) -> String,
) -> BTreeSet<String> {
    let mut seen: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (name, country) in list {
        let k = key(name);
        if k.is_empty() {
            continue;
        }
        map.entry(k.clone()).or_default().add(name);
        let countries = seen.entry(k).or_default();
        countries.extend(country.as_deref());
    }
    for (k, countries) in &seen {
        let p = map.get_mut(k).expect("the loop above inserted every key of `seen` into `map`");
        p.families += 1;
        for c in countries {
            *p.countries.entry(c.to_string()).or_default() += 1;
        }
    }
    seen.into_keys().collect()
}

impl Aggregate {
    /// Whether the applicant key `key` belongs to the `group`.
    fn is_self(&self, key: &str) -> bool {
        self.group.iter().any(|g| key.starts_with(g.as_str()))
    }

    /// Count a family's record, unless the family was counted already.
    fn add(&mut self, rec: Value) {
        let Some(fid) = rec.get("family_id").and_then(Value::as_str) else { return };
        if !self.seen.insert(fid.to_string()) {
            return;
        }
        self.families += 1;
        let pub_year = rec.get("publication_date").and_then(year);
        if let Some(y) = &pub_year {
            *self.by_publication_year.entry(y.clone()).or_default() += 1;
        }
        let prio_year = rec
            .get("priorities")
            .and_then(Value::as_array)
            .and_then(|ps| ps.iter().filter_map(|p| p.get("date").and_then(year)).min())
            .or_else(|| rec.get("application").and_then(|a| a.get("date")).and_then(year))
            .or(pub_year)
            .unwrap_or_else(|| "unknown".into());
        *self.by_priority_year.entry(prio_year.clone()).or_default() += 1;

        let cpc: Vec<&str> = rec
            .get("cpc")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let additional: Vec<&str> = rec
            .get("cpc_additional")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let subclass = |s: &str| s.chars().take(4).collect::<String>();
        match cpc.first().or(additional.first()) {
            Some(main) => {
                *self.main_cpc.entry(subclass(main)).or_default().entry(prio_year).or_default() += 1
            }
            None => self.without_cpc += 1,
        }
        let all: BTreeSet<String> = cpc.iter().chain(&additional).map(|s| subclass(s)).collect();
        for sc in all {
            *self.any_cpc.entry(sc).or_default() += 1;
        }

        let applicants = parties(&rec, "applicants");
        let keys = add_parties(&mut self.applicants, &applicants, biblio::company_key);
        let has_self = keys.iter().any(|k| self.is_self(k));
        let others: Vec<(String, Option<String>)> = applicants
            .into_iter()
            .filter(|(n, _)| !self.is_self(&biblio::company_key(n)))
            .collect();
        let other_keys = if self.group.is_empty() {
            BTreeSet::new()
        } else if has_self {
            self.self_families += 1;
            add_parties(&mut self.co_applicants, &others, biblio::company_key)
        } else {
            add_parties(&mut self.other_applicants, &others, biblio::company_key)
        };
        // The group's entities count as one applicant.
        let distinct = if self.group.is_empty() {
            keys.len()
        } else {
            other_keys.len() + usize::from(has_self)
        };
        if distinct > 1 {
            self.several_applicants += 1;
        }
        if has_self && !other_keys.is_empty() {
            self.co_families += 1;
        }
        add_parties(&mut self.inventors, &parties(&rec, "inventors"), biblio::group_key);
        if rec.get("title_language").is_some()
            || rec.get("title").is_some_and(|t| t.get("en").is_none())
        {
            self.without_english_title += 1;
        }
        self.records.push(rec);
    }

    /// The `top` parties with the most families, as `{name, families, countries, variants}`.
    fn rank(m: &HashMap<String, Party>, top: usize, with_variants: bool) -> Vec<Value> {
        let mut v: Vec<&Party> = m.values().collect();
        v.sort_by(|a, b| b.families.cmp(&a.families).then_with(|| a.name().cmp(&b.name())));
        v.into_iter()
            .take(top)
            .map(|p| {
                let mut e = json!({ "name": p.name(), "families": p.families });
                if !p.countries.is_empty() {
                    e["countries"] = json!(p.countries);
                }
                let variants = p.variants();
                if with_variants && !variants.is_empty() {
                    e["variants"] = json!(variants.into_iter().take(5).collect::<Vec<_>>());
                }
                e
            })
            .collect()
    }

    /// The `portfolio_stats` result: totals, the distributions and the top `top` parties.
    fn report(&self, top: usize) -> Value {
        let mut main: Vec<(&String, u64, &BTreeMap<String, u64>)> =
            self.main_cpc.iter().map(|(k, y)| (k, y.values().sum(), y)).collect();
        main.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let main: Vec<Value> = main
            .into_iter()
            .take(top)
            .map(|(sc, n, years)| json!({ "subclass": sc, "families": n, "by_priority_year": years }))
            .collect();
        let mut any: Vec<(&String, &u64)> = self.any_cpc.iter().collect();
        any.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let any: Vec<Value> = any
            .into_iter()
            .take(top)
            .map(|(sc, n)| json!({ "subclass": sc, "families": n }))
            .collect();
        let mut out = Map::new();
        out.insert("families".into(), json!(self.families));
        out.insert("by_publication_year".into(), json!(self.by_publication_year));
        out.insert("by_priority_year".into(), json!(self.by_priority_year));
        out.insert("main_cpc_subclass".into(), json!(main));
        out.insert("cpc_subclasses".into(), json!(any));
        if self.without_cpc > 0 {
            out.insert("families_without_cpc".into(), json!(self.without_cpc));
        }
        if self.group.is_empty() {
            out.insert("applicants".into(), json!(Self::rank(&self.applicants, top, true)));
        } else {
            let entities: HashMap<String, Party> = self
                .applicants
                .iter()
                .filter(|(k, _)| self.is_self(k))
                .map(|(k, p)| (k.clone(), p.clone()))
                .collect();
            out.insert(
                "self".into(),
                json!({ "families": self.self_families, "entities": Self::rank(&entities, top, true) }),
            );
            out.insert("co_applicants".into(), json!(Self::rank(&self.co_applicants, top, true)));
            out.insert("families_with_co_applicants".into(), json!(self.co_families));
            let without = self.families as u64 - self.self_families;
            if without > 0 {
                out.insert("families_without_self".into(), json!(without));
                out.insert(
                    "applicants_without_self".into(),
                    json!(Self::rank(&self.other_applicants, top, true)),
                );
            }
        }
        out.insert("families_with_several_applicants".into(), json!(self.several_applicants));
        out.insert("inventors".into(), json!(Self::rank(&self.inventors, top, false)));
        out.insert("families_without_english_title".into(), json!(self.without_english_title));
        Value::Object(out)
    }
}

// ----- applicant variants --------------------------------------------------

/// `applicant_variants`: the applicant names in a sample of `pa="<name>"`.
pub async fn variants(
    ops: &Arc<OpsClient>,
    a: &Args,
    caller: &Caller<'_>,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let name = tools::cql(tools::s(a, "name")?.ok_or_else(|| bad("'name' is required"))?, "name")?;
    if name.contains('"') || name.contains('\\') {
        return Err(bad("'name' must not contain quotes or backslashes"));
    }
    let and_query = s(a, "and_query")?.map(|q| tools::cql(q, "and_query")).transpose()?;
    let sample = int_arg(a, "sample", 10, 100, 100)?;
    let count = bool_arg(a, "count")?;
    let with = |clause: String| match and_query {
        Some(x) => format!("{clause} and ({x})"),
        None => clause,
    };
    let query = with(format!("pa=\"{name}\""));
    let req = tools::get(
        "published-data/search/biblio".into(),
        vec![("q", query.clone()), ("Range", format!("1-{sample}"))],
        Service::Search,
    );
    let resp = match tools::send_search(ops, caller.searches, caller.user_id, &req).await {
        Ok(r) => r,
        Err(e) if tools::no_results(&e) => {
            let out = json!({ "query": query, "total": 0, "total_counts": TOTAL_COUNTS, "variants": [],
                "hint": "No family has this applicant name: try another spelling, a shorter name, or without the legal form." });
            return Ok(ToolOutput::text(fit.json(out), 0));
        }
        Err(e) => return Err(e.into()),
    };
    let mut paced = resp.paced;
    let total = tools::search_total(&resp.body);
    let records = page_records(
        &resp.body,
        &biblio::Options::new(
            &["citations".into(), "original_names".into(), "classifications".into()],
            Some("en"),
        ),
    );
    let mut found: HashMap<String, Party> = HashMap::new();
    for rec in &records {
        add_parties(&mut found, &parties(rec, "applicants"), biblio::company_key);
    }
    let mut list: Vec<&Party> = found.values().collect();
    list.sort_by(|a, b| b.families.cmp(&a.families).then_with(|| a.name().cmp(&b.name())));
    let mut variants = vec![];
    let mut counted = 0;
    let mut stopped = None;
    for p in list {
        let main = p.name();
        let mut e = json!({ "name": main, "sample_families": p.families, "cql": format!("pa=\"{}\"", main.replace('"', "")) });
        let others = p.variants();
        if !others.is_empty() {
            e["spellings"] = json!(others);
        }
        if !p.countries.is_empty() {
            e["countries"] = json!(p.countries);
        }
        if count && counted < 10 && stopped.is_none() {
            match tools::count(
                ops,
                caller.searches,
                caller.user_id,
                &with(format!("pa=\"{}\"", main.replace('"', ""))),
            )
            .await
            {
                Ok((n, r)) => {
                    e["total"] = json!(n);
                    paced = PaceInfo::add(paced, r.paced);
                }
                Err(ToolError::Ops(err)) if tools::no_results(&err) => e["total"] = json!(0),
                Err(err) => stopped = Some(err.to_string()),
            }
            counted += 1;
        }
        variants.push(e);
    }
    let mut out = json!({
        "query": query,
        "total": total,
        "total_counts": TOTAL_COUNTS,
        "sample": records.len(),
        "variants": variants,
        "hint": "pa= matches the words of any applicant of a family, so a sample also shows co-applicants. Join the \
            variants that are the company (its subsidiaries and former names included) with 'or'.",
    });
    if let Some(e) = stopped {
        out["counts_stopped"] = json!(e);
    }
    if let Some(p) = paced.filter(|p| p.waited >= PaceInfo::NOTABLE) {
        out["paced"] = p.to_json();
    }
    if let Some(age) = resp.cached {
        out["from_cache"] = json!({ "age_s": age.as_secs() });
    }
    let bytes = if resp.cached.is_some() { 0 } else { resp.body.len() as i64 };
    Ok(ToolOutput::text(fit.json(out), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(
        fid: &str,
        pd: &str,
        prio: &str,
        cpc: &[&str],
        applicants: &[&str],
        inventors: &[&str],
    ) -> Value {
        let party = |n: &&str| {
            let (name, c) = biblio::split_country(n);
            match c {
                Some(c) => json!({"name": name, "country": c}),
                None => json!({"name": name}),
            }
        };
        json!({"family_id": fid, "publication": format!("EP.{fid}.A1"), "publication_date": pd,
            "priorities": [{"number": "X", "date": prio}], "cpc": cpc, "title": {"en": "T"},
            "applicants": applicants.iter().map(party).collect::<Vec<_>>(),
            "inventors": inventors.iter().map(party).collect::<Vec<_>>()})
    }

    #[test]
    fn families_count_once_and_names_are_joined() {
        let mut a = Aggregate::default();
        a.add(rec(
            "1",
            "20200101",
            "20180505",
            &["H10D30/66", "H01L21/02"],
            &["NORDWIND CHIPS SRL [IT]"],
            &["PAGANI ALBERTO [IT]", "LUAN JING-EN [CN]"],
        ));
        a.add(rec(
            "2",
            "20210101",
            "20190505",
            &["G06N3/063"],
            &["NORDWINDCHIPS SRL", "ACME INC [US]"],
            &["ALBERTO PAGANI", "LUAN JINGEN"],
        ));
        // The same family again, from another year slice: not counted twice.
        a.add(rec("1", "20210101", "20180505", &["H10D30/66"], &["NORDWIND CHIPS SRL [IT]"], &[]));
        let mut it = rec(
            "3",
            "20210101",
            "20190101",
            &[],
            &["NORDWIND CHIPS SRL [IT]"],
            &["MOREAU FRANCOIS [FR]"],
        );
        it["title"] = json!({"it": "DISPOSITIVO"});
        it["title_language"] = json!("it");
        a.add(it);
        let r = a.report(10);
        assert_eq!(r["families"], 3);
        assert_eq!(r["by_publication_year"], json!({"2020": 1, "2021": 2}));
        assert_eq!(r["by_priority_year"], json!({"2018": 1, "2019": 2}));
        assert_eq!(
            r["main_cpc_subclass"],
            json!([
            {"subclass": "G06N", "families": 1, "by_priority_year": {"2019": 1}},
            {"subclass": "H10D", "families": 1, "by_priority_year": {"2018": 1}}])
        );
        assert_eq!(r["cpc_subclasses"][0], json!({"subclass": "G06N", "families": 1}));
        assert_eq!(r["families_without_cpc"], 1);
        assert_eq!(
            r["applicants"][0],
            json!({"name": "NORDWIND CHIPS SRL", "families": 3, "countries": {"IT": 2},
            "variants": ["NORDWINDCHIPS SRL"]})
        );
        assert_eq!(r["families_with_several_applicants"], 1);
        let inv = r["inventors"].as_array().unwrap();
        assert_eq!(inv[0]["families"], 2);
        assert_eq!(
            inv.iter().filter(|i| i["families"] == 2).count(),
            2,
            "Pagani and Luan joined across records: {inv:?}"
        );
        assert_eq!(r["families_without_english_title"], 1);
        assert_eq!(a.records.len(), 3);
    }

    #[test]
    fn group_counts_own_entities_as_one() {
        let mut a =
            Aggregate { group: vec![biblio::company_key("nordwind chips")], ..Default::default() };
        // Two ST entities: not a partnership.
        a.add(rec(
            "1",
            "20200101",
            "20180101",
            &[],
            &["NORDWIND CHIPS SRL [IT]", "NORDWIND CHIPS INC [US]"],
            &[],
        ));
        // ST with a partner, the partner spelled twice.
        a.add(rec(
            "2",
            "20200101",
            "20180101",
            &[],
            &["NORDWINDCHIPS SA [FR]", "CEA [FR]", "C.E.A."],
            &[],
        ));
        // No ST entity: a family the query caught without the company.
        a.add(rec("3", "20200101", "20180101", &[], &["ACME INC [US]", "CEA [FR]"], &[]));
        // A stray country code shows as a small count.
        a.add(rec("4", "20200101", "20180101", &[], &["NORDWIND CHIPS INT NV [NE]"], &[]));
        a.add(rec("5", "20200101", "20180101", &[], &["NORDWIND CHIPS INT NV [NL]"], &[]));
        a.add(rec("6", "20200101", "20180101", &[], &["NORDWIND CHIPS INT NV [NL]"], &[]));
        let r = a.report(10);
        assert_eq!(r["self"]["families"], 5);
        let entities = r["self"]["entities"].as_array().unwrap();
        assert_eq!(
            entities[0],
            json!({"name": "NORDWIND CHIPS INT NV", "families": 3, "countries": {"NE": 1, "NL": 2}})
        );
        assert_eq!(entities.len(), 4);
        assert_eq!(
            r["co_applicants"],
            json!([{"name": "C.E.A.", "families": 1, "countries": {"FR": 1}, "variants": ["CEA"]}])
        );
        assert_eq!(r["families_with_co_applicants"], 1);
        assert_eq!(r["families_without_self"], 1);
        assert_eq!(r["applicants_without_self"].as_array().unwrap().len(), 2);
        // Families 2 and 3 have several applicants; family 1's two entities count as one.
        assert_eq!(r["families_with_several_applicants"], 2);
        assert!(r.get("applicants").is_none());
    }

    #[test]
    fn group_names_are_checked() {
        let args = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            group_arg(&args(json!({"group": "Nordwind Chips"}))).ok(),
            Some(vec!["NORDWINDCHIPS".to_string()])
        );
        assert!(group_arg(&args(json!({"group": ["st"]}))).is_err());
        assert!(group_arg(&args(json!({}))).is_ok_and(|g| g.is_empty()));
    }

    #[test]
    fn names_the_subclasses() {
        use crate::cpc_titles::tests::{sample_zip, temp_path};
        let path = temp_path("portfolio-titles");
        let titles = crate::cpc_titles::TitleIndex::open(&path);
        let mut out = json!({
            "main_cpc_subclass": [{"subclass": "G06F", "families": 2}],
            "cpc_subclasses": [{"subclass": "G06F", "families": 2}, {"subclass": "H10D", "families": 1}]
        });
        // No index: nothing added.
        add_subclass_titles(&mut out, &titles);
        assert!(out.get("cpc_titles").is_none());
        titles.load_zip(&sample_zip(), 1).unwrap();
        add_subclass_titles(&mut out, &titles);
        assert_eq!(
            out["cpc_titles"],
            json!({"G06F": "Electric digital data processing", "H10D": null})
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn slices_and_months() {
        let s = Slice { clause: "pd=2020".into(), total: 2_450, read: 0 };
        assert_eq!(s.query("pa=x or pa=y"), "(pa=x or pa=y) and pd=2020");
        assert_eq!(s.pages(), 20, "OPS serves only 2000");
        assert_eq!(Slice { clause: String::new(), total: 101, read: 0 }.pages(), 2);
        assert_eq!(last_day(2024, 2), Some(29));
        assert_eq!(last_day(2025, 2), Some(28));
        assert_eq!(last_day(2025, 12), Some(31));
        assert_eq!(last_day(2025, 13), None);
        assert_eq!(page_ranges(250), [(1, 100), (101, 200), (201, 250)]);
        assert_eq!(page_ranges(5_000).last(), Some(&(1901, 2000)));
        assert!(page_ranges(0).is_empty());
    }

    /// A mock OPS search: `pa=big` has 2,400 families, 1,500 published in 2026 (ids 0-1499) and
    /// 1,000 in 2025 (ids 1400-2399, so 100 families published in both years), none before.
    async fn mock_ops() -> String {
        use axum::{
            extract::Query,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        fn range(q: &HashMap<String, String>) -> (u64, u64) {
            let r = q.get("Range").map(String::as_str).unwrap_or("1-25");
            let (a, b) = r.split_once('-').unwrap();
            (a.parse().unwrap(), b.parse().unwrap())
        }
        fn ids(q: &str) -> Option<std::ops::Range<u64>> {
            Some(match q {
                "pa=big" => 0..2400,
                "(pa=big) and pd=2026" => 0..1500,
                "(pa=big) and pd=2025" => 1400..2400,
                "pa=short" => 0..250,
                _ => return None,
            })
        }
        let headers = [
            ("X-Throttling-Control", "idle (search=green:1000)"),
            ("Content-Type", "application/json"),
        ];
        let app = Router::new()
            .route("/3.2/auth/accesstoken", post(|| async { r#"{"access_token":"t","expires_in":"1199"}"# }))
            .route("/3.2/rest-services/published-data/search", get(move |Query(q): Query<HashMap<String, String>>| async move {
                match ids(&q["q"]) {
                    Some(r) => (headers, json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": (r.end - r.start).to_string(),
                        "ops:search-result": {"ops:publication-reference": []}}}}).to_string()).into_response(),
                    None => (axum::http::StatusCode::NOT_FOUND, headers, "<fault><code>SERVER.EntityNotFound</code><message>No results found</message></fault>").into_response(),
                }
            }))
            .route("/3.2/rest-services/published-data/search/biblio", get(move |Query(q): Query<HashMap<String, String>>| async move {
                let all = ids(&q["q"]).unwrap();
                let (a, b) = range(&q);
                // This one announces more than it serves.
                let served = if q["q"] == "pa=short" { all.start + 200 } else { all.end };
                let docs: Vec<Value> = (all.start + a - 1..(all.start + b).min(served)).map(|id| json!({"exchange-document": {
                    "@country": "EP", "@doc-number": id.to_string(), "@kind": "A1", "@family-id": id.to_string(),
                    "bibliographic-data": {
                        "publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": id.to_string(), "kind": "A1", "date": if id < 1400 { "20260101" } else { "20250101" }}},
                        "invention-title": {"$": "T", "@lang": "en"},
                        "parties": {"applicants": {"applicant": {"@data-format": "epodoc", "@sequence": "1", "applicant-name": {"name": "BIG CORP [FR]"}}}},
                        "patent-classifications": {"patent-classification": {"section": "H", "class": "10", "subclass": "D", "main-group": "1", "subgroup": "00", "classification-value": "I"}}}}})).collect();
                (headers, json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": (all.end - all.start).to_string(),
                    "ops:range": {"@begin": a.to_string(), "@end": b.to_string()},
                    "ops:search-result": {"exchange-documents": docs}}}}).to_string()).into_response()
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/3.2")
    }

    /// An account with these limits per day, in a database of its own.
    async fn account(daily_requests: Option<i64>, daily_bytes: Option<i64>) -> Account {
        let db = Db::open_in_memory().unwrap();
        let fields = crate::db::UserFields {
            name: "alice".into(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_required: false,
            allowed_services: None,
            trusted_only: false,
            allowed_tools: vec!["portfolio_stats".into()],
            rate_per_minute: None,
            daily_requests,
            daily_bytes,
            max_response_chars: None,
        };
        let user_id = db.create_user(fields).await.unwrap();
        Account { db, user_id, token_id: None, row: None }
    }

    #[tokio::test]
    async fn searches_count_toward_the_daily_limits() {
        let base = mock_ops().await;
        let run = |daily_requests, daily_bytes| {
            let base = base.clone();
            async move {
                let jobs = Jobs::default();
                let searches = Arc::new(SearchCache::new(100_000_000, Duration::from_secs(900)));
                let (mut h, job) = harvest(base, 300, &jobs, &searches).await;
                h.account = account(daily_requests, daily_bytes).await;
                let (db, id) = (h.account.db.clone(), h.account.user_id);
                h.run().await;
                (job.snapshot(), db.quota_usage_today(id).await.unwrap())
            }
        };
        // 4 counts and 25 pages: exactly the limit is enough.
        let (r, used) = run(Some(29), None).await;
        assert_eq!((&r["status"], used.requests), (&json!("done"), 29), "{r}");
        assert!(used.bytes > 0);

        // One less is refused once the pages are known, before reading them.
        let (r, used) = run(Some(28), None).await;
        assert_eq!((&r["status"], used.requests), (&json!("failed"), 4), "{r}");
        assert!(r["error"].as_str().unwrap().contains("leaves 24 today"), "{r}");

        // Reached while counting.
        let (r, used) = run(Some(2), None).await;
        assert_eq!((&r["status"], used.requests), (&json!("failed"), 2), "{r}");
        assert!(r["error"].as_str().unwrap().contains("daily request limit"), "{r}");

        // The data limit stops the job at the page that crosses it, keeping what was read.
        let (r, used) = run(None, Some(5_000)).await;
        assert_eq!((&r["status"], &r["complete"]), (&json!("failed"), &json!(false)), "{r}");
        assert!(r["error"].as_str().unwrap().contains("daily data limit"), "{r}");
        assert_eq!((&r["families"], used.requests), (&json!(100), 5), "{r}");
    }

    #[tokio::test]
    async fn a_job_stops_when_its_account_is_disabled() {
        let a = account(None, None).await;
        assert!(a.left().await.ok().unwrap().is_none());
        a.db.set_enabled(a.user_id, false).await.unwrap();
        assert!(
            matches!(a.left().await, Err(Stop::Failed(m)) if m.contains("account was disabled"))
        );
        // A token that is gone, too.
        let a = Account { token_id: Some(99), ..account(None, None).await };
        assert!(matches!(a.left().await, Err(Stop::Failed(m)) if m.contains("key was disabled")));
    }

    async fn harvest(
        base: String,
        max_searches: u32,
        jobs: &Jobs,
        searches: &Arc<SearchCache>,
    ) -> (Harvest, Arc<Job>) {
        let creds =
            crate::ops::Credentials { consumer_key: "k".into(), consumer_secret: "s".into() };
        let job = jobs.start(1, "pa=big").ok().unwrap();
        let h = Harvest {
            job: job.clone(),
            ops: Arc::new(OpsClient::new(base, Some(creds)).unwrap()),
            searches: searches.clone(),
            results: Arc::new(crate::cache::ResultCache::new(50_000_000, Duration::from_secs(900))),
            max_searches,
            top: 10,
            group: vec![],
            account: account(None, None).await,
            this_year: 2026,
            used: 0,
            paced: None,
        };
        (h, job)
    }

    #[tokio::test]
    async fn a_page_without_results_leaves_the_report_incomplete() {
        let jobs = Jobs::default();
        let searches = Arc::new(SearchCache::new(100_000_000, Duration::from_secs(900)));
        let (mut h, _) = harvest(mock_ops().await, 300, &jobs, &searches).await;
        let job = jobs.start(2, "pa=short").ok().unwrap();
        h.job = job.clone();
        h.run().await;
        let r = job.snapshot();
        assert_eq!((&r["status"], &r["complete"]), (&json!("done"), &json!(false)), "{r}");
        assert_eq!((&r["total"], &r["families"]), (&json!(250), &json!(200)));
        assert!(r["notes"][0].as_str().unwrap().contains("200 of the 250"), "{r}");
    }

    #[tokio::test]
    async fn harvests_a_query_over_2000_by_year() {
        let base = mock_ops().await;
        let jobs = Jobs::default();
        let searches = Arc::new(SearchCache::new(100_000_000, Duration::from_secs(900)));
        let (h, job) = harvest(base.clone(), 300, &jobs, &searches).await;
        // A user runs one job at a time.
        assert!(jobs.start(1, "pa=other").is_err());
        h.run().await;
        let r = job.snapshot();
        assert_eq!(r["status"], "done", "{r}");
        assert_eq!(
            (r["total"].clone(), r["families"].clone(), r["complete"].clone()),
            (json!(2400), json!(2400), json!(true))
        );
        assert_eq!(
            r["slices"],
            json!([{"clause": "pd=2026", "total": 1500, "read": 1500}, {"clause": "pd=2025", "total": 1000, "read": 1000}])
        );
        // Counts: the query, 2026, 2025, before 2025; pages: 15 + 10.
        assert_eq!(r["searches_used"], 4 + 25);
        assert_eq!(r["by_publication_year"], json!({"2025": 1000, "2026": 1400}));
        assert_eq!(
            r["applicants"][0],
            json!({"name": "BIG CORP", "families": 2400, "countries": {"FR": 2400}})
        );
        assert!(r["records_continuation"].as_str().unwrap().starts_with("c_"));
        // The next user's job: done, so another may start.
        assert!(!job.running());

        // The same query again within the cache's time costs no search; a small max_searches is
        // enough, since only requests sent to OPS count.
        let (h, job) = harvest(base.clone(), 1, &jobs, &searches).await;
        h.run().await;
        let r = job.snapshot();
        assert_eq!(
            (r["status"].clone(), r["searches_used"].clone(), r["families"].clone()),
            (json!("done"), json!(0), json!(2400)),
            "{r}"
        );

        // A job that would need more than its max_searches is refused after counting.
        let other = Arc::new(SearchCache::new(100_000_000, Duration::from_secs(900)));
        let (h, job) = harvest(base, 10, &jobs, &other).await;
        h.run().await;
        let r = job.snapshot();
        assert_eq!(r["status"], "failed");
        assert!(
            r["error"].as_str().unwrap().contains("needs about 25 more search requests"),
            "{r}"
        );
        assert_eq!(r["families"], 0);
    }
}
