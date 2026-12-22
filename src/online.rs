//! `date_online_content`: when a web page, a document online or a code repository is known to
//! have been public, from public archives.
//!
//! Prior art includes datasheets, manuals, product pages and source code, and what matters for
//! them is a date. The archives below give a capture date: it shows the address served content
//! no later than that day, not when the content first appeared. Nothing here fetches the address
//! itself: only the archives are asked, and each sees the address.
//!
//! - **Internet Archive.** The availability API (`archive.org/wayback/available`) gives the
//!   capture closest to a timestamp, so one asked for 1994 gives the earliest capture. With a
//!   cut-off date, the CDX API (`web.archive.org/cdx/search/cdx`) gives the last capture before
//!   it. The CDX host refuses many data-centre networks with 429 (checked 2026-11-27: `x-nid:
//!   Datacamp Limited`, at the first request), so after a refusal it is left alone for an hour
//!   and the last capture before the date is approached with the availability API instead.
//! - **Common Crawl.** One index per crawl (130 crawls since 2008), each answering in about 10 s
//!   and often 502/504. A call reads at most [`CC_MAX_QUERIES`] of them, starting with the crawls
//!   after the earliest Internet Archive capture: a second, independent date close to the first.
//! - **Software Heritage.** Archived source code: the first and latest visits of an origin (a
//!   repository URL). 120 requests an hour without a token, as its `X-RateLimit-*` headers say.
//!
//! Captures of the past do not change, so an answer is kept for [`CACHE_TTL`].

use crate::tools::{bad, s, str_list, Args, ToolError, ToolOutput};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long an answer is kept, for the same address, date and sources.
pub const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
/// The most answers kept; past it, the oldest goes.
const CACHE_MAX: usize = 2_000;
/// Common Crawl indexes read per call, at most.
pub const CC_MAX_QUERIES: usize = 3;
/// Rounds of availability requests used to find a capture before the date without the CDX API.
const AVAILABILITY_PROBES: usize = 3;
/// How long the CDX API is left alone after it refused this server.
const CDX_BACKOFF: Duration = Duration::from_secs(3600);
/// The earliest timestamp asked of the availability API (the Internet Archive starts in 1996).
const EARLIEST: &str = "19940101";

/// The sources a call may name in `sources`.
pub const SOURCES: &[&str] = &["internet_archive", "common_crawl", "software_heritage"];

/// Hosts whose addresses are code repositories, for which Software Heritage is asked by default.
const CODE_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "bitbucket.org",
    "codeberg.org",
    "sourceforge.net",
    "git.savannah.gnu.org",
    "sr.ht",
];

/// Base addresses of the archives (replaced by a mock server in tests).
#[derive(Clone)]
pub struct Bases {
    /// The Wayback availability API.
    pub availability: String,
    /// The Wayback CDX API.
    pub cdx: String,
    /// The Common Crawl index server.
    pub common_crawl: String,
    /// The Software Heritage API.
    pub software_heritage: String,
}

impl Default for Bases {
    fn default() -> Self {
        Bases {
            availability: "https://archive.org/wayback/available".into(),
            cdx: "https://web.archive.org/cdx/search/cdx".into(),
            common_crawl: "https://index.commoncrawl.org".into(),
            software_heritage: "https://archive.softwareheritage.org/api/1".into(),
        }
    }
}

/// One crawl of Common Crawl, from `collinfo.json`.
#[derive(Clone, Debug)]
struct Crawl {
    /// The crawl's id, e.g. `CC-MAIN-2019-13`.
    id: String,
    /// The address of its index API.
    api: String,
    /// First and last capture time of the crawl, as 14-digit timestamps.
    from: String,
    /// See `from`.
    to: String,
}

/// A source's spacing between requests, shared by every user of the server.
struct Spacing {
    /// The time between two requests.
    gap: Duration,
    /// When the next request may be sent.
    next: tokio::sync::Mutex<Instant>,
}

impl Spacing {
    /// A spacing of `gap` between requests, the first one free.
    fn new(gap: Duration) -> Self {
        Spacing { gap, next: tokio::sync::Mutex::new(Instant::now()) }
    }

    /// Wait for this source's next slot. Holding the lock while waiting keeps callers in line.
    async fn wait(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }
}

/// The `date_online_content` client: the archives' addresses, their pacing and a cache of answers.
pub struct Archives {
    /// HTTP client with this server's user agent and timeouts.
    http: reqwest::Client,
    /// The archives' addresses (replaced in tests).
    bases: Bases,
    /// Answers by request (address, cut-off, sources), with when they were stored.
    cache: Mutex<HashMap<String, (Instant, Value)>>,
    /// Common Crawl's list of crawls, with when it was read.
    crawls: Mutex<Option<(Instant, Vec<Crawl>)>>,
    /// Pacing of the Internet Archive.
    archive_org: Spacing,
    /// Pacing of Common Crawl.
    common_crawl: Spacing,
    /// Pacing of Software Heritage.
    software_heritage: Spacing,
    /// Until when the CDX API is left alone after it refused this server (see the module docs).
    cdx_refused_until: Mutex<Option<Instant>>,
    /// Until when Software Heritage is left alone after its hourly allowance ran out.
    swh_refused_until: Mutex<Option<Instant>>,
}

/// What went wrong with one request, as said in the source's `note`.
type Failure = String;

impl Archives {
    /// A client for the archives at `bases`.
    pub fn new(bases: Bases) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Archives {
            http,
            bases,
            cache: Mutex::default(),
            crawls: Mutex::default(),
            archive_org: Spacing::new(Duration::from_secs(1)),
            common_crawl: Spacing::new(Duration::from_secs(2)),
            software_heritage: Spacing::new(Duration::from_secs(1)),
            cdx_refused_until: Mutex::default(),
            swh_refused_until: Mutex::default(),
        })
    }

    /// GET `url` with `query`, as JSON. 404 is `Ok(None)` (the archives answer it for "nothing
    /// archived"); any other failure is the note to show.
    /// The outside service an address belongs to, for [`crate::health`].
    fn service_of(&self, url: &str) -> &'static str {
        if url.starts_with(&self.bases.common_crawl) {
            crate::tools::COMMON_CRAWL.name
        } else if url.starts_with(&self.bases.software_heritage) {
            crate::tools::SOFTWARE_HERITAGE.name
        } else {
            crate::tools::INTERNET_ARCHIVE.name
        }
    }

    /// A JSON request to an archive (`None` for an empty answer) with the answer's headers, recording
    /// the outcome on the Services page.
    async fn get(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<(Option<Value>, reqwest::header::HeaderMap), Failure> {
        let r = self.get_unrecorded(url, query).await;
        crate::health::record(self.service_of(url), r.as_ref().map(|_| ()).map_err(String::as_str));
        r
    }

    /// [`Archives::get`] without recording the outcome.
    async fn get_unrecorded(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<(Option<Value>, reqwest::header::HeaderMap), Failure> {
        let resp = self.http.get(url).query(query).send().await.map_err(|e| {
            if e.is_timeout() {
                "no answer within 30 s".to_string()
            } else {
                format!("could not be reached ({})", e.without_url())
            }
        })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok((None, headers));
        }
        if !status.is_success() {
            return Err(format!("answered HTTP {}", status.as_u16()));
        }
        let body = crate::http::text(self.service_of(url), resp, crate::http::API_MAX)
            .await
            .map_err(|e| e.to_string())?;
        // The CDX APIs answer an empty body when nothing matches.
        if body.trim().is_empty() {
            return Ok((Some(Value::Array(vec![])), headers));
        }
        serde_json::from_str(&body)
            .map(|v| (Some(v), headers))
            .map_err(|_| "answered something that is not JSON".into())
    }

    /// The kept answer for `key`, if still fresh.
    fn cached(&self, key: &str) -> Option<Value> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(key).filter(|(at, _)| at.elapsed() < CACHE_TTL).map(|(_, v)| v.clone())
    }

    /// Keep an answer, dropping expired ones and, when full, the oldest.
    fn remember(&self, key: String, v: &Value) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_MAX {
            if let Some(oldest) =
                cache.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, (Instant::now(), v.clone()));
    }

    // ----- Internet Archive ------------------------------------------------------------

    /// The capture the availability API finds closest to `timestamp`.
    ///
    /// A slow lookup comes back as `{"archived_snapshots": {}, "error": {"code": "timeout",
    /// "message": "client timeout at 5.0 seconds"}}`, and the API then keeps giving that answer
    /// for the same query string, while an equivalent query (the same time written another way)
    /// is looked up afresh (seen 2026-11-27). So a timeout is asked again with the timestamp
    /// written out to 14 digits, then one second later.
    async fn closest(&self, url: &str, timestamp: &str) -> Result<Option<Capture>, Failure> {
        let full = format!("{timestamp:0<14}");
        let next = seconds_to_ts(ts_to_seconds(&full).unwrap_or(0) + 1);
        let mut variants = vec![timestamp.to_string(), full, next];
        variants.dedup();
        let mut last = String::new();
        for ts in &variants {
            self.archive_org.wait().await;
            let (v, _) =
                self.get(&self.bases.availability, &[("url", url), ("timestamp", ts)]).await?;
            match v.as_ref().and_then(availability_error) {
                Some(e) => last = e,
                None => return Ok(v.as_ref().and_then(parse_availability)),
            }
        }
        Err(format!("did not finish its lookup ({last}), {} times", variants.len()))
    }

    /// The last capture with status 200 before `before` (a 14-digit timestamp), from the CDX
    /// API. `Err` when the API could not be used, also when it is resting after a refusal.
    async fn cdx_last_before(&self, url: &str, before: &str) -> Result<Option<Capture>, Failure> {
        if self
            .cdx_refused_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| Instant::now() < t)
        {
            return Err(
                "refused this server earlier (HTTP 429); not asked again for an hour".into()
            );
        }
        // `to` is inclusive and takes a prefix: the day before the cut-off.
        let to = day_before(before);
        self.archive_org.wait().await;
        let query = [
            ("url", url),
            ("output", "json"),
            ("fl", "timestamp,original,statuscode"),
            ("filter", "statuscode:200"),
            ("to", to.as_str()),
            ("limit", "-1"),
        ];
        match self.get(&self.bases.cdx, &query).await {
            Ok((v, _)) => Ok(v.as_ref().and_then(parse_cdx_last)),
            Err(e) => {
                if e.contains("HTTP 429") || e.contains("HTTP 403") {
                    *self.cdx_refused_until.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(Instant::now() + CDX_BACKOFF);
                }
                Err(e)
            }
        }
    }

    /// The Internet Archive part of the answer, its first capture, and whether a request failed.
    async fn internet_archive(
        &self,
        url: &str,
        before: Option<&str>,
    ) -> (Value, Option<Capture>, bool) {
        let mut out = Map::new();
        let mut transient = false;
        let first = match self.closest(url, EARLIEST).await {
            Ok(c) => c,
            Err(e) => {
                out.insert("note".into(), json!(format!("The availability API {e}.")));
                return (Value::Object(out), None, true);
            }
        };
        let Some(first) = first else {
            out.insert("first".into(), Value::Null);
            out.insert("note".into(), json!("No capture of this address."));
            return (Value::Object(out), None, false);
        };
        out.insert("first".into(), first.to_json());
        if let Some(before) = before {
            if first.timestamp.as_str() < before {
                crate::progress::report(
                    "Internet Archive: looking for the last capture before the date",
                );
                let last = match self.cdx_last_before(url, before).await {
                    Ok(Some(c)) => Some(c),
                    // A capture with another status (a redirect) can be what the availability API
                    // gave as first; then the CDX filter finds none, and the first stays the answer.
                    Ok(None) => None,
                    Err(e) => {
                        out.insert(
                            "note".into(),
                            json!(format!(
                                "The CDX API, which lists every capture, {e}. The capture before the date shown \
                                 ('last_before', or 'first' when it is the only one found) is the latest that the \
                                 availability API led to, not necessarily the last one."
                            )),
                        );
                        // A refusal lasts (data-centre networks are refused for good); a timeout or
                        // a 5xx may not, so that answer is not kept.
                        if !["HTTP 429", "HTTP 403", "not asked again"]
                            .iter()
                            .any(|r| e.contains(r))
                        {
                            transient = true;
                        }
                        self.probe_before(url, before, &first).await.unwrap_or(None)
                    }
                };
                if let Some(last) = last.filter(|c| c.timestamp != first.timestamp) {
                    out.insert("last_before".into(), last.to_json());
                }
            }
        }
        (Value::Object(out), Some(first), transient)
    }

    /// Approach the last capture before `before` with the availability API alone: ask for the
    /// day before; when the closest capture is after the date, ask again as far before the date
    /// as that capture was after it.
    async fn probe_before(
        &self,
        url: &str,
        before: &str,
        first: &Capture,
    ) -> Result<Option<Capture>, Failure> {
        let mut target = ts_to_seconds(&format!("{}235959", day_before(before))).unwrap_or(0);
        let cutoff = ts_to_seconds(before).unwrap_or(0);
        let first_s = ts_to_seconds(&first.timestamp).unwrap_or(0);
        for _ in 0..AVAILABILITY_PROBES {
            let Some(c) = self.closest(url, &seconds_to_ts(target)).await? else { return Ok(None) };
            let at = ts_to_seconds(&c.timestamp).unwrap_or(i64::MAX);
            if at < cutoff {
                return Ok(Some(c));
            }
            target -= (at - target) + 86_400;
            if target <= first_s {
                break;
            }
        }
        Ok(None)
    }

    // ----- Common Crawl ----------------------------------------------------------------

    /// Common Crawl's crawls, newest first, read at most once a day.
    async fn crawls(&self) -> Result<Vec<Crawl>, Failure> {
        if let Some((at, list)) = self.crawls.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if at.elapsed() < CACHE_TTL {
                return Ok(list.clone());
            }
        }
        self.common_crawl.wait().await;
        let (v, _) = self.get(&format!("{}/collinfo.json", self.bases.common_crawl), &[]).await?;
        let list = v.as_ref().map(parse_collinfo).unwrap_or_default();
        if list.is_empty() {
            return Err("listed no crawls".into());
        }
        *self.crawls.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), list.clone()));
        Ok(list)
    }

    /// Common Crawl's part of the answer: the first capture found in at most [`CC_MAX_QUERIES`]
    /// crawls, starting after `anchor` (the Internet Archive's earliest capture) and before `before`.
    /// Also returns the capture and whether the source failed.
    async fn common_crawl(
        &self,
        url: &str,
        before: Option<&str>,
        anchor: Option<&str>,
    ) -> (Value, Option<Capture>, bool) {
        let mut out = Map::new();
        let crawls = match self.crawls().await {
            Ok(c) => c,
            Err(e) => {
                out.insert("note".into(), json!(format!("The list of crawls {e}.")));
                return (Value::Object(out), None, true);
            }
        };
        let picked = pick_crawls(&crawls, before, anchor);
        if picked.is_empty() {
            let first = crawls.first().map_or("2008", |c| &c.from[..4]);
            out.insert("first".into(), Value::Null);
            out.insert("checked".into(), json!([]));
            out.insert(
                "note".into(),
                json!(format!("Common Crawl starts in {first}: no crawl before the date.")),
            );
            return (Value::Object(out), None, false);
        }
        let mut checked = vec![];
        let mut failures = vec![];
        let mut found = None;
        for crawl in &picked {
            crate::progress::report(format!("Common Crawl: reading the index of {}", crawl.id));
            self.common_crawl.wait().await;
            let query = [
                ("url", url),
                ("output", "json"),
                ("limit", "20"),
                ("fl", "timestamp,url,status,mime"),
            ];
            checked.push(json!(crawl.id));
            match self.get_lines(&crawl.api, &query).await {
                Ok(rows) => {
                    if let Some(c) = first_cc_capture(&rows, &crawl.id) {
                        found = Some(c);
                        break;
                    }
                }
                Err(e) => failures.push(format!("{} {e}", crawl.id)),
            }
        }
        out.insert("first".into(), found.as_ref().map_or(Value::Null, Capture::to_json));
        out.insert("checked".into(), Value::Array(checked));
        let mut note = format!(
            "Each crawl has its own index, and at most {CC_MAX_QUERIES} are read per call{}.",
            match (anchor, before) {
                (Some(_), _) =>
                    ", starting with the crawls after the earliest Internet Archive capture",
                (None, Some(_)) => ", the latest ones before the date",
                (None, None) => ", the latest ones",
            }
        );
        if found.is_none() && failures.is_empty() {
            note.push_str(" None of them has the address: an earlier or later crawl may.");
        }
        if !failures.is_empty() {
            note.push_str(&format!(" Failed: {}.", failures.join("; ")));
        }
        out.insert("note".into(), json!(note));
        let transient = found.is_none() && !failures.is_empty();
        (Value::Object(out), found, transient)
    }

    /// A Common Crawl index answer: one JSON object per line.
    async fn get_lines(&self, url: &str, query: &[(&str, &str)]) -> Result<Vec<Value>, Failure> {
        let r = self.get_lines_unrecorded(url, query).await;
        crate::health::record(self.service_of(url), r.as_ref().map(|_| ()).map_err(String::as_str));
        r
    }

    /// [`Archives::get_lines`] without recording the outcome.
    async fn get_lines_unrecorded(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<Value>, Failure> {
        let resp = self.http.get(url).query(query).send().await.map_err(|e| {
            if e.is_timeout() {
                "gave no answer within 30 s".to_string()
            } else {
                format!("could not be reached ({})", e.without_url())
            }
        })?;
        // "No Captures found for: …" comes with 404.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(vec![]);
        }
        if !resp.status().is_success() {
            return Err(format!("answered HTTP {}", resp.status().as_u16()));
        }
        let body = crate::http::text(self.service_of(url), resp, crate::http::API_MAX)
            .await
            .map_err(|e| e.to_string())?;
        Ok(body.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    // ----- Software Heritage -----------------------------------------------------------

    /// Software Heritage's part of the answer: the origin's first and latest visits. Also returns the
    /// first visit and whether the source failed.
    async fn software_heritage(&self, url: &str) -> (Value, Option<Capture>, bool) {
        let origin = swh_origin(url);
        let mut out = Map::new();
        out.insert("origin".into(), json!(origin));
        if self
            .swh_refused_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| Instant::now() < t)
        {
            out.insert(
                "note".into(),
                json!("This server's hourly allowance of Software Heritage requests is used up."),
            );
            return (Value::Object(out), None, true);
        }
        let Some(path) = swh_origin_path(&origin) else {
            out.insert(
                "note".into(),
                json!("Not a repository address Software Heritage can look up."),
            );
            return (Value::Object(out), None, false);
        };
        let base = format!("{}/origin/{path}", self.bases.software_heritage);
        let visit = |n: &'static str| {
            let url = format!("{base}/visit/{n}/");
            async move {
                self.software_heritage.wait().await;
                let r = self.get(&url, &[]).await;
                if let Ok((_, h)) = &r {
                    self.note_swh_allowance(h);
                } else if r.as_ref().is_err_and(|e| e.contains("HTTP 429")) {
                    *self.swh_refused_until.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(Instant::now() + Duration::from_secs(3600));
                }
                r.map(|(v, _)| v)
            }
        };
        let latest = match visit("latest").await {
            Ok(Some(v)) => v,
            Ok(None) => {
                out.insert("note".into(), json!("Software Heritage has not archived this origin."));
                return (Value::Object(out), None, false);
            }
            Err(e) => {
                out.insert("note".into(), json!(format!("Software Heritage {e}.")));
                return (Value::Object(out), None, true);
            }
        };
        let first = match visit("1").await {
            Ok(Some(v)) => v,
            Ok(None) => Value::Null,
            Err(e) => {
                out.insert(
                    "note".into(),
                    json!(format!("The first visit could not be read: Software Heritage {e}.")),
                );
                Value::Null
            }
        };
        let visits = latest.get("visit").and_then(Value::as_i64);
        let first_c = parse_swh_visit(&first);
        out.insert("first_visit".into(), first_c.as_ref().map_or(Value::Null, Capture::to_json));
        out.insert(
            "latest_visit".into(),
            parse_swh_visit(&latest).as_ref().map_or(Value::Null, Capture::to_json),
        );
        if let Some(n) = visits {
            out.insert("visits".into(), json!(n));
        }
        out.insert(
            "link".into(),
            json!(format!(
                "https://archive.softwareheritage.org/browse/origin/visits/?origin_url={}",
                query_encode(&origin)
            )),
        );
        let transient = first.is_null() && out.contains_key("note");
        (Value::Object(out), first_c.filter(Capture::proves), transient)
    }

    /// After an answer saying the hourly allowance is used up, leave Software Heritage alone until it
    /// resets (one minute to one hour).
    fn note_swh_allowance(&self, h: &reqwest::header::HeaderMap) {
        let num = |k: &str| {
            h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok())
        };
        if let (Some(0), Some(reset)) = (num("x-ratelimit-remaining"), num("x-ratelimit-reset")) {
            let wait = (reset - chrono::Utc::now().timestamp()).clamp(60, 3600) as u64;
            *self.swh_refused_until.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Instant::now() + Duration::from_secs(wait));
        }
    }
}

// ----- captures --------------------------------------------------------------------------

/// One capture of the address by an archive.
#[derive(Clone, Debug, PartialEq)]
struct Capture {
    /// 14-digit UTC timestamp, e.g. "19961228221718".
    timestamp: String,
    /// HTTP status of the capture, or a Software Heritage visit status ("full", "partial", …).
    status: String,
    /// A link to the capture, when the archive has one.
    link: Option<String>,
    /// Common Crawl crawl id, MIME type, or Software Heritage visit type.
    extra: Vec<(&'static str, String)>,
}

impl Capture {
    /// Whether the capture shows content: a 2xx answer, or a full or partial code archive.
    fn proves(&self) -> bool {
        self.status.starts_with('2') || matches!(self.status.as_str(), "full" | "partial")
    }

    /// The capture as the answer gives it: ISO date, status, link and extras.
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("date".into(), json!(iso(&self.timestamp)));
        m.insert(
            "status".into(),
            json!(self.status.parse::<u16>().map_or(json!(self.status), |n| json!(n))),
        );
        for (k, v) in &self.extra {
            m.insert((*k).into(), json!(v));
        }
        if let Some(l) = &self.link {
            m.insert("link".into(), json!(l));
        }
        if !self.proves() {
            m.insert("shows_content".into(), json!(false));
        }
        Value::Object(m)
    }
}

/// The Wayback Machine's address of a capture.
fn wayback_link(ts: &str, original: &str) -> String {
    format!("https://web.archive.org/web/{ts}/{original}")
}

/// The API's own failure, given in a 200 answer next to an empty `archived_snapshots`.
fn availability_error(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let text = e.get("message").or(e.get("code")).and_then(Value::as_str).unwrap_or("an error");
    Some(text.to_string())
}

/// The capture an availability answer gives, if it has one.
fn parse_availability(v: &Value) -> Option<Capture> {
    let c = v.get("archived_snapshots")?.get("closest")?;
    if c.get("available").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let ts = c.get("timestamp")?.as_str()?.to_string();
    let link = c
        .get("url")
        .and_then(Value::as_str)
        .map(|u| u.replacen("http://web.archive.org/", "https://web.archive.org/", 1));
    let status = c.get("status").and_then(Value::as_str).unwrap_or("").to_string();
    valid_ts(&ts).then_some(Capture { timestamp: ts, status, link, extra: vec![] })
}

/// The last row of a CDX JSON answer (`[[header…], [row…], …]`).
fn parse_cdx_last(v: &Value) -> Option<Capture> {
    let rows = v.as_array()?;
    let header: Vec<&str> = rows.first()?.as_array()?.iter().filter_map(Value::as_str).collect();
    let row = rows.iter().skip(1).last()?.as_array()?;
    let field =
        |name: &str| header.iter().position(|h| *h == name).and_then(|i| row.get(i)?.as_str());
    let ts = field("timestamp")?.to_string();
    let original = field("original").unwrap_or_default();
    valid_ts(&ts).then(|| Capture {
        link: Some(wayback_link(&ts, original)),
        status: field("statuscode").unwrap_or("").to_string(),
        timestamp: ts,
        extra: vec![],
    })
}

/// The crawls of a `collinfo.json` answer, newest first.
fn parse_collinfo(v: &Value) -> Vec<Crawl> {
    let mut list: Vec<Crawl> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(Crawl {
                id: c.get("id")?.as_str()?.to_string(),
                api: c.get("cdx-api")?.as_str()?.to_string(),
                from: iso_to_ts(c.get("from")?.as_str()?)?,
                to: iso_to_ts(c.get("to")?.as_str()?)?,
            })
        })
        .collect();
    list.sort_by(|a, b| a.from.cmp(&b.from));
    list
}

/// The crawls to read, in order: those that may hold a capture before the date, starting with
/// the first that ended after `anchor` (the earliest Internet Archive capture); without an anchor,
/// the latest ones before the date (or the latest of all).
fn pick_crawls<'a>(
    crawls: &'a [Crawl],
    before: Option<&str>,
    anchor: Option<&str>,
) -> Vec<&'a Crawl> {
    let usable: Vec<&Crawl> =
        crawls.iter().filter(|c| before.is_none_or(|b| c.from.as_str() < b)).collect();
    match anchor {
        Some(a) => usable.into_iter().filter(|c| c.to.as_str() >= a).take(CC_MAX_QUERIES).collect(),
        None => usable.into_iter().rev().take(CC_MAX_QUERIES).collect(),
    }
}

/// The first capture of a crawl's rows that shows content, else the first one.
fn first_cc_capture(rows: &[Value], crawl: &str) -> Option<Capture> {
    let caps: Vec<Capture> = rows
        .iter()
        .filter_map(|r| {
            let ts = r.get("timestamp")?.as_str()?.to_string();
            let mut extra = vec![("crawl", crawl.to_string())];
            if let Some(m) = r.get("mime").and_then(Value::as_str).filter(|m| *m != "unk") {
                extra.push(("mime", m.to_string()));
            }
            valid_ts(&ts).then(|| Capture {
                timestamp: ts,
                status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                link: None,
                extra,
            })
        })
        .collect();
    let mut caps = caps;
    caps.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    caps.iter().find(|c| c.proves()).or(caps.first()).cloned()
}

/// A Software Heritage visit as a capture.
fn parse_swh_visit(v: &Value) -> Option<Capture> {
    let ts = iso_to_ts(v.get("date")?.as_str()?)?;
    let mut extra = vec![];
    if let Some(t) = v.get("type").and_then(Value::as_str) {
        extra.push(("type", t.to_string()));
    }
    if let Some(s) = v.get("snapshot").and_then(Value::as_str) {
        extra.push(("snapshot", format!("swh:1:snp:{s}")));
    }
    Some(Capture {
        timestamp: ts,
        status: v.get("status")?.as_str()?.to_string(),
        link: None,
        extra,
    })
}

/// A Software Heritage origin from a repository address: `https://github.com/owner/repo`
/// without a trailing `.git`, path below the repository, or slash.
fn swh_origin(url: &str) -> String {
    let u = url.trim_end_matches('/');
    let (scheme, rest) = u.split_once("://").unwrap_or(("https", u));
    let mut parts: Vec<&str> = rest.split('/').collect();
    let host = parts.first().map(|h| h.to_ascii_lowercase()).unwrap_or_default();
    if ["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"].contains(&host.as_str())
        && parts.len() > 3
    {
        parts.truncate(3);
    }
    let joined = parts.join("/");
    format!("{scheme}://{}", joined.strip_suffix(".git").unwrap_or(&joined))
}

/// Characters escaped in the origin when it is put in the API path: those that would end the path
/// (`?`, `#`), start an escape (`%`) or are not allowed in a URL. Its slashes stay, as the API
/// takes the origin's address as it is.
const SWH_PATH: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// `origin` as it goes in the Software Heritage API path, or `None` when it has a `.` or `..`
/// segment, which the URL parser would resolve into another API path.
fn swh_origin_path(origin: &str) -> Option<String> {
    let dot = |seg: &str| {
        let s = seg.to_ascii_lowercase().replace("%2e", ".");
        s == "." || s == ".."
    };
    if origin.split('/').any(dot) {
        return None;
    }
    Some(percent_encoding::utf8_percent_encode(origin, SWH_PATH).to_string())
}

/// Whether `url` is a code repository: on a known code host, or ending in `.git`.
fn is_code_host(url: &str) -> bool {
    let host = host_of(url);
    url.trim_end_matches('/').ends_with(".git")
        || CODE_HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// The host of `url`, lower case, without user or port.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    host.split(':').next().unwrap_or(host).to_ascii_lowercase()
}

/// `s` percent-encoded for a query string.
fn query_encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

// ----- dates -----------------------------------------------------------------------------

/// Whether `ts` is a 14-digit timestamp.
fn valid_ts(ts: &str) -> bool {
    ts.len() == 14 && ts.bytes().all(|b| b.is_ascii_digit())
}

/// "19961228221718" → "1996-12-28T22:17:18Z".
fn iso(ts: &str) -> String {
    if !valid_ts(ts) {
        return ts.to_string();
    }
    format!(
        "{}-{}-{}T{}:{}:{}Z",
        &ts[0..4],
        &ts[4..6],
        &ts[6..8],
        &ts[8..10],
        &ts[10..12],
        &ts[12..14]
    )
}

/// "2015-07-09T21:09:24+00:00", "2008-05-09T05:37:12" or "…Z" → "20150709210924" (UTC).
fn iso_to_ts(s: &str) -> Option<String> {
    let s = s.trim();
    let dt = match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(d) => d.naive_utc(),
        Err(_) => chrono::NaiveDateTime::parse_from_str(s.get(..19)?, "%Y-%m-%dT%H:%M:%S").ok()?,
    };
    Some(dt.format("%Y%m%d%H%M%S").to_string())
}

/// Unix seconds of a timestamp of up to 14 digits (padded with zeros).
fn ts_to_seconds(ts: &str) -> Option<i64> {
    let padded = format!("{ts:0<14}");
    chrono::NaiveDateTime::parse_from_str(&padded, "%Y%m%d%H%M%S")
        .ok()
        .map(|d| d.and_utc().timestamp())
}

/// Unix seconds as a 14-digit timestamp. A time before 1970 gives 1 January 1970 (19700101000000);
/// a time out of range gives [`EARLIEST`], padded to 14 digits.
fn seconds_to_ts(s: i64) -> String {
    chrono::DateTime::from_timestamp(s.max(0), 0)
        .map_or_else(|| format!("{EARLIEST:0<14}"), |d| d.format("%Y%m%d%H%M%S").to_string())
}

/// The day before a 14-digit timestamp's day, as "YYYYMMDD".
fn day_before(ts: &str) -> String {
    // `seconds_to_ts` always gives 14 ASCII digits; callers pass checked timestamps.
    seconds_to_ts(ts_to_seconds(&ts[..8.min(ts.len())]).unwrap_or(0) - 86_400)[..8].to_string()
}

/// A cut-off date "2005-01-01" or "20050101" → its first second, "20050101000000".
fn parse_before(s: &str) -> Result<String, ToolError> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(s, "%Y%m%d"))
        .map_err(|_| bad("'before' must be a date, e.g. '2005-01-01'"))?;
    if d < chrono::NaiveDate::from_ymd_opt(1990, 1, 1).expect("1 January 1990 is a valid date") {
        return Err(bad("'before' must be 1990 or later: web archives start in 1996"));
    }
    Ok(d.format("%Y%m%d000000").to_string())
}

/// Refuse an address that is not http(s), too long, holds spaces or control characters, or has no host.
fn check_url(url: &str) -> Result<(), ToolError> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(bad("'url' must start with http:// or https://"));
    }
    if url.len() > 2_000 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("'url' must be one address, without spaces, of at most 2000 characters"));
    }
    if host_of(url).is_empty() {
        return Err(bad("'url' has no host name"));
    }
    Ok(())
}

// ----- the tool --------------------------------------------------------------------------

/// `date_online_content`: asks the sources the caller chose (or the defaults for the address) and
/// gives the earliest capture, with what each source found.
pub async fn tool(
    archives: &Archives,
    a: &Args,
    may_reach: &(dyn Fn(&str) -> bool + Sync),
) -> Result<ToolOutput, ToolError> {
    let url = s(a, "url")?.ok_or_else(|| bad("'url' is required"))?;
    check_url(url)?;
    let before = s(a, "before")?.map(parse_before).transpose()?;
    let mut sources = str_list(a, "sources", Some(SOURCES))?;
    // The source names are the services' ids; a key may leave some out.
    if let Some(no) = sources.iter().find(|s| !may_reach(s)) {
        let allowed: Vec<&str> = SOURCES.iter().copied().filter(|s| may_reach(s)).collect();
        return Err(bad(format!(
            "this key may not send requests to '{no}'; the archives it may use: {}",
            allowed.join(", ")
        )));
    }
    if sources.is_empty() {
        sources = vec!["internet_archive".into(), "common_crawl".into()];
        if is_code_host(url) {
            sources.push("software_heritage".into());
        }
        sources.retain(|s| may_reach(s));
        if sources.is_empty() {
            sources =
                SOURCES.iter().filter(|s| may_reach(s)).take(1).map(|s| s.to_string()).collect();
        }
    }
    let want = |n: &str| sources.iter().any(|s| s == n);
    let key = format!("{url}\n{}\n{}", before.as_deref().unwrap_or(""), sources.join(","));
    if let Some(mut v) = archives.cached(&key) {
        v["from_cache"] = json!(true);
        return Ok(ToolOutput::text(v.to_string(), 0));
    }

    let mut out = Map::new();
    out.insert("url".into(), json!(url));
    if let Some(b) = &before {
        out.insert("before".into(), json!(&iso(b)[..10]));
    }
    let mut found: Vec<(&str, Capture)> = vec![];
    let mut transient = false;
    let mut anchor = None;
    if want("internet_archive") {
        crate::progress::report("Internet Archive: looking for the earliest capture");
        let (v, first, t) = archives.internet_archive(url, before.as_deref()).await;
        transient |= t;
        // The latest capture before the date proves as much as the earliest; the earliest stays
        // the date to quote.
        if let Some(c) = first {
            anchor = Some(c.timestamp.clone());
            if c.proves() {
                found.push(("Internet Archive", c));
            }
        }
        if let Some(last) = v.get("last_before").and_then(|l| l.get("date")).and_then(Value::as_str)
        {
            if found.is_empty() {
                if let Some(ts) = iso_to_ts(last) {
                    found.push((
                        "Internet Archive",
                        Capture { timestamp: ts, status: "200".into(), link: None, extra: vec![] },
                    ));
                }
            }
        }
        out.insert("internet_archive".into(), v);
    }
    if want("common_crawl") {
        let (v, first, t) = archives.common_crawl(url, before.as_deref(), anchor.as_deref()).await;
        transient |= t;
        if let Some(c) = first.filter(Capture::proves) {
            found.push(("Common Crawl", c));
        }
        out.insert("common_crawl".into(), v);
    }
    if want("software_heritage") {
        crate::progress::report("Software Heritage: reading the visits of the origin");
        let (v, first, t) = archives.software_heritage(url).await;
        transient |= t;
        if let Some(c) = first {
            found.push(("Software Heritage", c));
        }
        out.insert("software_heritage".into(), v);
    }

    found.sort_by(|a, b| a.1.timestamp.cmp(&b.1.timestamp));
    let earliest = found.first();
    out.insert(
        "earliest".into(),
        earliest.map_or(
            Value::Null,
            |(src, c)| json!({ "date": &iso(&c.timestamp)[..10], "source": src }),
        ),
    );
    if let Some(b) = &before {
        let any_before = found.iter().any(|(_, c)| c.timestamp.as_str() < b.as_str());
        out.insert(
            "online_before".into(),
            if any_before {
                json!(true)
            } else if transient {
                Value::Null
            } else {
                json!(false)
            },
        );
    }
    out.insert("proves".into(), json!(proves(earliest, before.as_deref(), transient)));
    let v = Value::Object(out);
    if !transient {
        archives.remember(key, &v);
    }
    Ok(ToolOutput::text(v.to_string(), 0))
}

/// What the answer shows, in a sentence a report can quote.
fn proves(earliest: Option<&(&str, Capture)>, before: Option<&str>, transient: bool) -> String {
    let Some((src, c)) = earliest else {
        return if transient {
            "Nothing shown: no capture was found, and some sources could not be read (see their notes); try again later."
                .into()
        } else {
            "Nothing shown: the sources checked hold no capture of this address. That does not prove it was not online."
                .into()
        };
    };
    let day = &iso(&c.timestamp)[..10];
    let mut s = format!("Online no later than {day} ({src} capture).");
    if let Some(b) = before {
        let bday = &iso(b)[..10];
        if c.timestamp.as_str() < b {
            s.push_str(&format!(" That is before {bday}."));
        } else {
            s.push_str(&format!(" No capture before {bday} was found in the sources checked; that does not prove it was not online then."));
        }
    }
    s.push_str(
        " A capture dates what the archive received that day, not when the content first appeared: open the \
         archived copy to check it shows what you cite.",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tool with every archive in reach.
    async fn tool(archives: &Archives, a: &Args) -> Result<ToolOutput, ToolError> {
        super::tool(archives, a, &|_| true).await
    }

    use axum::{extract::Query, routing::get, Json, Router};
    use std::collections::HashMap as Map2;

    #[test]
    fn dates() {
        assert_eq!(iso("19961228221718"), "1996-12-28T22:17:18Z");
        assert_eq!(iso_to_ts("2015-07-09T21:09:24+00:00").as_deref(), Some("20150709210924"));
        assert_eq!(
            iso_to_ts("2026-11-27T01:39:52.701000+00:00").as_deref(),
            Some("20261127013952")
        );
        assert_eq!(iso_to_ts("2008-05-09T05:37:12").as_deref(), Some("20080509053712"));
        assert_eq!(day_before("20050101000000"), "20041231");
        assert_eq!(day_before("20240301000000"), "20240229");
        assert_eq!(parse_before("2005-01-01").ok().as_deref(), Some("20050101000000"));
        assert_eq!(parse_before("20050101").ok().as_deref(), Some("20050101000000"));
        assert!(parse_before("2005-13-01").is_err() && parse_before("1980-01-01").is_err());
        assert_eq!(seconds_to_ts(ts_to_seconds("20041231235959").unwrap()), "20041231235959");
    }

    #[test]
    fn addresses() {
        assert!(check_url("https://www.st.com/resource/en/datasheet/stm32f103c8.pdf").is_ok());
        for u in ["ftp://x.org/a", "www.st.com", "https://a b.com", "https:///path"] {
            assert!(check_url(u).is_err(), "{u}");
        }
        assert_eq!(
            swh_origin("https://github.com/torvalds/linux/tree/master/kernel"),
            "https://github.com/torvalds/linux"
        );
        assert_eq!(
            swh_origin("https://github.com/torvalds/linux.git"),
            "https://github.com/torvalds/linux"
        );
        assert_eq!(swh_origin("https://git.example.org/proj/"), "https://git.example.org/proj");
        // The origin stays readable in the API path, but cannot end it or climb out of it.
        assert_eq!(swh_origin_path("https://github.com/a/b").unwrap(), "https://github.com/a/b");
        assert_eq!(
            swh_origin_path("https://x.org/a b?c#d%").unwrap(),
            "https://x.org/a%20b%3Fc%23d%25"
        );
        assert_eq!(swh_origin_path("https://x.org/é").unwrap(), "https://x.org/%C3%A9");
        for o in [
            "https://x.org/../../stat",
            "https://x.org/a/.",
            "https://x.org/%2E%2e/x",
            "https://x.org/.%2E",
        ] {
            assert_eq!(swh_origin_path(o), None, "{o}");
        }
        assert!(is_code_host("https://github.com/a/b") && is_code_host("https://x.org/repo.git"));
        assert!(!is_code_host("https://www.st.com/") && !is_code_host("https://notgithub.com/a"));
        assert_eq!(host_of("https://user@Example.COM:8080/x?y"), "example.com");
    }

    #[test]
    fn parsing() {
        let a = json!({"url": "st.com", "archived_snapshots": {"closest": {"status": "200", "available": true,
            "url": "http://web.archive.org/web/19961228221718/http://www.st.com:80/", "timestamp": "19961228221718"}}});
        let c = parse_availability(&a).unwrap();
        assert_eq!(c.timestamp, "19961228221718");
        assert_eq!(
            c.link.as_deref(),
            Some("https://web.archive.org/web/19961228221718/http://www.st.com:80/")
        );
        assert!(c.proves());
        assert!(parse_availability(&json!({"url": "x", "archived_snapshots": {}})).is_none());

        let cdx = json!([
            ["timestamp", "original", "statuscode"],
            ["20041230120000", "http://www.st.com:80/", "200"],
            ["20041231083000", "http://www.st.com:80/", "200"]
        ]);
        let c = parse_cdx_last(&cdx).unwrap();
        assert_eq!(
            (c.timestamp.as_str(), c.link.as_deref()),
            (
                "20041231083000",
                Some("https://web.archive.org/web/20041231083000/http://www.st.com:80/")
            )
        );
        assert!(
            parse_cdx_last(&json!([])).is_none()
                && parse_cdx_last(&json!([["timestamp"]])).is_none()
        );

        let rows = vec![
            json!({"timestamp": "20240224061053", "url": "https://www.st.com/", "status": "301", "mime": "unk"}),
            json!({"timestamp": "20240221215246", "url": "https://www.st.com/", "status": "200", "mime": "text/html"}),
        ];
        let c = first_cc_capture(&rows, "CC-MAIN-2024-10").unwrap();
        assert_eq!(c.timestamp, "20240221215246");
        assert_eq!(
            c.to_json(),
            json!({"date": "2024-02-21T21:52:46Z", "status": 200, "crawl": "CC-MAIN-2024-10", "mime": "text/html"})
        );
        // Only redirects: reported, but not as content.
        let c = first_cc_capture(&rows[..1], "X").unwrap();
        assert!(!c.proves() && c.to_json()["shows_content"] == json!(false));

        let v = json!({"visit": 1, "date": "2015-07-09T21:09:24+00:00", "status": "full", "type": "git",
            "snapshot": "62841f16e8592344b51afc272b98e98108f0b5c5"});
        let c = parse_swh_visit(&v).unwrap();
        assert!(c.proves());
        assert_eq!(
            c.to_json()["snapshot"],
            json!("swh:1:snp:62841f16e8592344b51afc272b98e98108f0b5c5")
        );
        assert_eq!(c.to_json()["status"], json!("full"));

        let list = parse_collinfo(&json!([
            {"id": "CC-B", "cdx-api": "B", "from": "2013-05-01T00:00:00", "to": "2013-06-01T00:00:00"},
            {"id": "CC-A", "cdx-api": "A", "from": "2008-05-09T05:37:12", "to": "2009-01-09T20:58:29"},
            {"id": "broken"}
        ]));
        assert_eq!(
            list.iter().map(|c| (c.id.as_str(), c.from.as_str())).collect::<Vec<_>>(),
            [("CC-A", "20080509053712"), ("CC-B", "20130501000000")]
        );
    }

    fn crawl(id: &str, from: &str, to: &str) -> Crawl {
        Crawl { id: id.into(), api: String::new(), from: from.into(), to: to.into() }
    }

    #[test]
    fn crawl_choice() {
        let list = vec![
            crawl("2008", "20080509000000", "20090109000000"),
            crawl("2012", "20120101000000", "20120601000000"),
            crawl("2013", "20130501000000", "20130601000000"),
            crawl("2014", "20140101000000", "20140201000000"),
            crawl("2020", "20200101000000", "20200201000000"),
        ];
        let ids = |v: Vec<&Crawl>| v.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        // From the crawl after the earliest capture onwards.
        assert_eq!(ids(pick_crawls(&list, None, Some("20120301000000"))), ["2012", "2013", "2014"]);
        // Only crawls that started before the date.
        assert_eq!(
            ids(pick_crawls(&list, Some("20130515000000"), Some("19961228000000"))),
            ["2008", "2012", "2013"]
        );
        assert_eq!(
            ids(pick_crawls(&list, Some("20140115000000"), Some("20131001000000"))),
            ["2014"]
        );
        // Without an earlier capture: the latest ones before the date.
        assert_eq!(ids(pick_crawls(&list, Some("20140115000000"), None)), ["2014", "2013", "2012"]);
        assert_eq!(ids(pick_crawls(&list, None, None)), ["2020", "2014", "2013"]);
    }

    /// Availability requests for the addresses that time out, by the timestamp asked.
    static TIMEOUT_ASKS: Mutex<Vec<String>> = Mutex::new(vec![]);

    /// A stand-in for the four archives. The CDX API refuses, as it does from data centres.
    async fn mock() -> Bases {
        async fn available(Query(q): Query<Map2<String, String>>) -> Json<Value> {
            let ts = q.get("timestamp").cloned().unwrap_or_default();
            // Captures on 1996-12-28, 2004-06-01 and 2005-03-01: the closest to the timestamp.
            let caps = ["19961228221718", "20040601000000", "20050301000000"];
            let t = ts_to_seconds(&ts).unwrap();
            let best = caps.iter().min_by_key(|c| (ts_to_seconds(c).unwrap() - t).abs()).unwrap();
            let url = q.get("url").cloned().unwrap_or_default();
            if url.contains("nothing") {
                return Json(json!({"archived_snapshots": {}}));
            }
            // A lookup that timed out once for this exact query ("slow"), or always ("stuck").
            if (url.contains("slow") && ts == EARLIEST) || url.contains("stuck") {
                TIMEOUT_ASKS.lock().unwrap().push(ts.clone());
                return Json(json!({"archived_snapshots": {}, "timestamp": ts,
                    "error": {"code": "timeout", "message": "client timeout at 5.0 seconds"}}));
            }
            Json(
                json!({"archived_snapshots": {"closest": {"status": "200", "available": true, "timestamp": best,
                "url": format!("http://web.archive.org/web/{best}/http://www.st.com:80/")}}}),
            )
        }
        let app = Router::new()
            .route("/available", get(available))
            .route("/cdx", get(|| async { (axum::http::StatusCode::TOO_MANY_REQUESTS, "slow down") }))
            .route("/cc/a", get(|| async { (axum::http::StatusCode::NOT_FOUND, "No Captures found") }))
            .route("/cc/b", get(|| async {
                "{\"timestamp\": \"20130510000000\", \"url\": \"https://www.st.com/\", \"status\": \"200\", \"mime\": \"text/html\"}\n"
            }))
            .route("/swh/origin/{*rest}", get(|axum::extract::Path(rest): axum::extract::Path<String>| async move {
                if rest.ends_with("visit/latest/") {
                    Json(json!({"visit": 9, "date": "2026-11-27T01:39:52.701000+00:00", "status": "full", "type": "git", "snapshot": "bb"}))
                } else {
                    Json(json!({"visit": 1, "date": "2015-07-09T21:09:24+00:00", "status": "full", "type": "git", "snapshot": "aa"}))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let b = format!("http://{addr}");
        Bases {
            availability: format!("{b}/available"),
            cdx: format!("{b}/cdx"),
            common_crawl: format!("{b}/cc"),
            software_heritage: format!("{b}/swh"),
        }
    }

    fn args(v: Value) -> Args {
        v.as_object().unwrap().clone()
    }

    fn text(o: &ToolOutput) -> Value {
        serde_json::from_str(o.content[0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn dates_a_page_against_a_cut_off() {
        let bases = mock().await;
        let mut archives = Archives::new(bases).unwrap();
        // The crawl list, as `crawls` reads it from collinfo.json, with index paths on the mock.
        let list = vec![
            Crawl {
                id: "CC-A".into(),
                api: format!("{}/a", archives.bases.common_crawl),
                from: "20080509053712".into(),
                to: "20090109205829".into(),
            },
            Crawl {
                id: "CC-B".into(),
                api: format!("{}/b", archives.bases.common_crawl),
                from: "20130501000000".into(),
                to: "20130601000000".into(),
            },
        ];
        *archives.crawls.lock().unwrap() = Some((Instant::now(), list));
        for s in [&archives.archive_org, &archives.common_crawl, &archives.software_heritage] {
            assert!(s.gap >= Duration::from_secs(1));
        }
        archives.archive_org = Spacing::new(Duration::ZERO);
        archives.common_crawl = Spacing::new(Duration::ZERO);

        let out =
            tool(&archives, &args(json!({"url": "https://www.st.com/", "before": "2005-01-01"})))
                .await
                .ok()
                .unwrap();
        let v = text(&out);
        assert_eq!(
            v["earliest"],
            json!({"date": "1996-12-28", "source": "Internet Archive"}),
            "{v}"
        );
        assert_eq!(v["online_before"], json!(true));
        let ia = &v["internet_archive"];
        assert_eq!(
            ia["first"]["link"],
            json!("https://web.archive.org/web/19961228221718/http://www.st.com:80/")
        );
        // The CDX API refused: the availability API led to the 2004 capture (the 2005 one is after).
        assert_eq!(ia["last_before"]["date"], json!("2004-06-01T00:00:00Z"), "{v}");
        assert!(ia["note"].as_str().unwrap().contains("HTTP 429"), "{v}");
        // Common Crawl started after the date.
        assert_eq!(v["common_crawl"]["checked"], json!([]), "{v}");
        assert!(v["common_crawl"]["note"].as_str().unwrap().contains("starts in 2008"), "{v}");
        assert!(v.get("software_heritage").is_none(), "not a code host");
        assert!(v["proves"]
            .as_str()
            .unwrap()
            .starts_with("Online no later than 1996-12-28 (Internet Archive capture). That is before 2005-01-01."));
        // Kept: a CDX refusal lasts, so the answer would not be better soon.
        let again =
            tool(&archives, &args(json!({"url": "https://www.st.com/", "before": "2005-01-01"})))
                .await
                .ok()
                .unwrap();
        assert_eq!(text(&again)["from_cache"], json!(true));
        // Later calls do not ask the CDX API for an hour.
        let v = text(
            &tool(&archives, &args(json!({"url": "https://www.st.com/x", "before": "2005-01-01"})))
                .await
                .ok()
                .unwrap(),
        );
        assert!(v["internet_archive"]["note"].as_str().unwrap().contains("not asked again"), "{v}");

        // Before 2010: the 2008 crawl has nothing, the 2013 one started after the date.
        let v = text(
            &tool(&archives, &args(json!({"url": "https://www.st.com/", "before": "2010-01-01"})))
                .await
                .ok()
                .unwrap(),
        );
        assert_eq!(v["common_crawl"]["checked"], json!(["CC-A"]), "{v}");
        assert!(v["common_crawl"]["first"].is_null());
        assert_eq!(
            v["internet_archive"]["last_before"]["date"],
            json!("2005-03-01T00:00:00Z"),
            "{v}"
        );

        // Without a date, Common Crawl starts after the earliest capture and finds 2013.
        let v = text(
            &tool(
                &archives,
                &args(json!({"url": "https://www.st.com/", "sources": ["common_crawl"]})),
            )
            .await
            .ok()
            .unwrap(),
        );
        assert_eq!(v["common_crawl"]["first"]["date"], json!("2013-05-10T00:00:00Z"), "{v}");
        assert_eq!(v["earliest"]["source"], json!("Common Crawl"));
        assert!(v.get("online_before").is_none());

        // Nothing archived anywhere asked.
        let v = text(
            &tool(
                &archives,
                &args(
                    json!({"url": "https://nothing.example/", "sources": ["internet_archive"], "before": "2010-01-01"}),
                ),
            )
            .await
            .ok()
            .unwrap(),
        );
        assert_eq!(
            (v["earliest"].clone(), v["online_before"].clone()),
            (Value::Null, json!(false)),
            "{v}"
        );
        assert!(v["proves"].as_str().unwrap().contains("does not prove it was not online"));
        // A genuine empty answer is kept.
        let v = text(
            &tool(
                &archives,
                &args(
                    json!({"url": "https://nothing.example/", "sources": ["internet_archive"], "before": "2010-01-01"}),
                ),
            )
            .await
            .ok()
            .unwrap(),
        );
        assert_eq!(v["from_cache"], json!(true), "{v}");

        // A timeout is asked again with the same time written out: found.
        let ia = json!({"sources": ["internet_archive"], "before": "2010-01-01"});
        let with = |u: &str| {
            let mut a = ia.clone();
            a["url"] = json!(u);
            args(a)
        };
        let v = text(&tool(&archives, &with("https://slow.example/")).await.ok().unwrap());
        assert_eq!(v["earliest"]["date"], json!("1996-12-28"), "{v}");
        assert_eq!(*TIMEOUT_ASKS.lock().unwrap(), ["19940101"]);
        // Always timing out: a failure, not "no capture", and not kept.
        let v = text(&tool(&archives, &with("https://stuck.example/")).await.ok().unwrap());
        assert_eq!(
            (v["earliest"].clone(), v["online_before"].clone()),
            (Value::Null, Value::Null),
            "{v}"
        );
        let note = v["internet_archive"]["note"].as_str().unwrap();
        assert!(
            note.contains("did not finish its lookup (client timeout at 5.0 seconds), 3 times"),
            "{note}"
        );
        assert!(v["proves"].as_str().unwrap().contains("could not be read"), "{v}");
        assert_eq!(
            TIMEOUT_ASKS.lock().unwrap()[1..],
            ["19940101", "19940101000000", "19940101000001"]
        );
        let v = text(&tool(&archives, &with("https://stuck.example/")).await.ok().unwrap());
        assert!(v.get("from_cache").is_none(), "{v}");

        // A repository: Software Heritage by default.
        let v = text(
            &tool(
                &archives,
                &args(
                    json!({"url": "https://github.com/torvalds/linux/tree/master", "sources": ["software_heritage"]}),
                ),
            )
            .await
            .ok()
            .unwrap(),
        );
        let swh = &v["software_heritage"];
        assert_eq!(swh["origin"], json!("https://github.com/torvalds/linux"));
        assert_eq!(
            (swh["first_visit"]["date"].clone(), swh["visits"].clone()),
            (json!("2015-07-09T21:09:24Z"), json!(9)),
            "{v}"
        );
        assert_eq!(v["earliest"], json!({"date": "2015-07-09", "source": "Software Heritage"}));

        for bad in [
            json!({}),
            json!({"url": "st.com"}),
            json!({"url": "https://st.com", "before": "soon"}),
            json!({"url": "https://st.com", "sources": ["google"]}),
        ] {
            assert!(tool(&archives, &args(bad.clone())).await.is_err(), "{bad}");
        }
    }
}
