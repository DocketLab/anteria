//! `literature_search`: scientific and technical literature for prior art. Examiners cite papers, and OPS cannot search them.
//!
//! - **OpenAlex** (`api.openalex.org/works?search=`): about 250 million works of every field,
//!   searched in titles, abstracts and full texts, with abstracts and open-access links. It runs
//!   on a cost budget: without a key, $0.10 a day shared by everyone on the server's IP address
//!   (a search costs $0.001); a free key gives $1 a day. Every answer says what is left
//!   (`X-RateLimit-Remaining-USD`, `X-RateLimit-Reset`), which the tool reports.
//! - **arXiv** (`export.arxiv.org/api/query`, Atom XML): preprints in physics, computing,
//!   mathematics and engineering, with the exact date of the first version. Its terms ask for one
//!   request every 3 seconds over a single connection. The admin can instead keep a local copy of
//!   arXiv's metadata ([`crate::arxiv_local`]): arXiv is then searched on this server, and the
//!   query is never sent to arXiv (no fallback when the copy is missing).
//! - **Crossref** (`api.crossref.org/works`): DOI metadata of almost every published paper. Its
//!   relevance ranking is weak, so it is asked only when chosen, or when OpenAlex cannot answer.
//! - **CORE** (`api.core.ac.uk/v3/search/works`): open-access papers and theses aggregated from
//!   university repositories. Only when chosen: without a key it allows 100 tokens a day and 10 a
//!   minute (a search costs 1 to 5) and withholds full texts; a free personal key gives 1,000 a day.
//!   After a refusal it is left alone until its `X-RateLimit-Retry-After`.
//!
//! The query is free text that can describe an invention: the tool is labelled `content query`.
//! [`Literature::resolve_citation`] also serves `citations` with `resolve_npl`: it sends only the
//! text of a published non-patent citation to Crossref.
//! The OpenAlex and CORE keys are set on the admin Services page, encrypted like every key (see
//! [`crate::sources`]).

use crate::sources::Bases;
use crate::tools::{bad, bool_arg, s, str_list, Args, Fitter, ToolError, ToolOutput};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// The sources a call may name in `sources`.
pub const SOURCES: &[&str] = &["openalex", "arxiv", "crossref", "core"];

/// How long an answer is kept for the same query, date, sources and limit.
pub const CACHE_TTL: Duration = Duration::from_secs(3600);
/// The most answers kept; past it, the oldest goes.
const CACHE_MAX: usize = 500;
/// Longest query accepted, in characters.
const MAX_QUERY: usize = 500;
/// CORE's per-minute limit for a request without a key.
const CORE_ANONYMOUS_PER_MINUTE: u64 = 10;

/// OpenAlex's budget as its last answer gave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    /// Dollars left in today's budget.
    pub left_usd: f64,
    /// Today's budget, in dollars.
    pub of_usd: f64,
    /// When the budget resets, as a Unix time.
    pub resets_at: i64,
    /// When this was read, as a Unix time.
    pub seen_at: i64,
}

/// CORE's rate limit as its last answer gave it (`X-RateLimit-*`): tokens left in the current
/// window. A simple search costs 1 token, a complex one 3 to 5.
#[derive(Clone, Debug, PartialEq)]
pub struct CoreLimit {
    /// Tokens left in the current window.
    pub remaining: u64,
    /// The window's allowance.
    pub of: u64,
    /// After a refusal: when CORE takes requests again, as a Unix time.
    pub retry_after: Option<i64>,
    /// When this was read, as a Unix time.
    pub seen_at: i64,
}

/// A source's spacing between requests, shared by every user of the server.
pub struct Spacing {
    /// The time between two requests.
    gap: Duration,
    /// When the next request may be sent.
    next: tokio::sync::Mutex<Instant>,
}

impl Spacing {
    /// A spacing of `gap` between requests, the first one free.
    pub fn new(gap: Duration) -> Self {
        Spacing { gap, next: tokio::sync::Mutex::new(Instant::now()) }
    }

    /// Wait for this source's next slot. Holding the lock while waiting keeps callers in line.
    pub async fn wait(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }
}

/// The literature sources, with the OpenAlex and CORE keys.
pub struct Literature {
    /// HTTP client with this server's user agent and timeouts.
    http: reqwest::Client,
    /// The services' addresses.
    bases: Bases,
    /// The OpenAlex key, if set.
    key: RwLock<Option<String>>,
    /// OpenAlex's budget from its last answer.
    budget: Mutex<Option<Budget>>,
    /// The CORE key, if set.
    core_key: RwLock<Option<String>>,
    /// CORE's allowance from its last answer.
    core_limit: Mutex<Option<CoreLimit>>,
    /// The address sent to Crossref as `mailto=`, when the admin turned that on (see `crate::contact`).
    crossref_mailto: RwLock<Option<String>>,
    /// Answers by request (query, cut-off, sources, limit), with when they were stored.
    cache: Mutex<HashMap<String, (Instant, Value)>>,
    /// Pacing of OpenAlex.
    openalex: Spacing,
    /// Pacing of arXiv (one request every 3 seconds, as its terms ask), shared with the harvest
    /// of the local copy: arXiv's limit is for all of a server's requests together.
    arxiv: std::sync::Arc<Spacing>,
    /// The local copy of arXiv's metadata, when the admin chose to search arXiv locally.
    arxiv_local: RwLock<Option<std::sync::Arc<crate::arxiv_local::ArxivIndex>>>,
    /// Pacing of Crossref.
    crossref: Spacing,
    /// Pacing of CORE.
    core: Spacing,
}

/// What went wrong with a request, as the result's `sources` entry says it.
type Failure = String;

impl Literature {
    /// The sources without keys, calling them with `http`.
    pub fn new(http: reqwest::Client, bases: Bases) -> Self {
        Literature {
            key: RwLock::default(),
            budget: Mutex::default(),
            core_key: RwLock::default(),
            core_limit: Mutex::default(),
            crossref_mailto: RwLock::default(),
            cache: Mutex::default(),
            openalex: Spacing::new(Duration::from_millis(200)),
            arxiv: std::sync::Arc::new(Spacing::new(Duration::from_secs(3))),
            arxiv_local: RwLock::default(),
            crossref: Spacing::new(Duration::from_secs(1)),
            // Without a key CORE allows 10 tokens a minute, with a personal key 25.
            core: Spacing::new(Duration::from_secs(3)),
            http,
            bases,
        }
    }

    /// Replace the OpenAlex key (`None` removes it). The budget seen and the cached answers
    /// belonged to the old key and are forgotten.
    pub fn set_openalex_key(&self, key: Option<String>) {
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = key;
        // The budget seen belongs to the old key (or to the shared IP budget).
        *self.budget.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Replace the CORE key (`None` removes it). The allowance seen and the cached answers belonged
    /// to the old key and are forgotten.
    pub fn set_core_key(&self, key: Option<String>) {
        *self.core_key.write().unwrap_or_else(|e| e.into_inner()) = key;
        *self.core_limit.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Search arXiv in the local copy `index` (`Some`) or by asking arXiv (`None`). Cached answers
    /// are forgotten, as they came from the other one.
    pub fn set_arxiv_local(&self, index: Option<std::sync::Arc<crate::arxiv_local::ArxivIndex>>) {
        *self.arxiv_local.write().unwrap_or_else(|e| e.into_inner()) = index;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The local copy of arXiv's metadata, when arXiv is searched locally.
    pub fn arxiv_local(&self) -> Option<std::sync::Arc<crate::arxiv_local::ArxivIndex>> {
        self.arxiv_local.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// arXiv's pacing, for the harvest of the local copy.
    pub fn arxiv_pace(&self) -> std::sync::Arc<Spacing> {
        self.arxiv.clone()
    }

    /// Send `mailto=<address>` with every Crossref request (`Some`), or nothing (`None`).
    pub fn set_crossref_mailto(&self, mailto: Option<String>) {
        *self.crossref_mailto.write().unwrap_or_else(|e| e.into_inner()) = mailto;
    }

    /// The address sent to Crossref as `mailto=`, if any.
    pub fn crossref_mailto(&self) -> Option<String> {
        self.crossref_mailto.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Ask OpenAlex for a free key for `email` (`POST /api-keys`). OpenAlex emails a link to the
    /// address, and the key works once the link is followed. `Ok` is what OpenAlex said.
    pub async fn request_openalex_key(&self, email: &str) -> Result<String, String> {
        let resp = self
            .http
            .post(format!("{}/api-keys", self.bases.openalex))
            .json(&serde_json::json!({ "email": email }))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "OpenAlex gave no answer within 30 s".to_string()
                } else {
                    format!("OpenAlex could not be reached ({})", e.without_url())
                }
            })?;
        let status = resp.status();
        let body = crate::http::text(crate::tools::OPENALEX.name, resp, crate::http::API_MAX)
            .await
            .map_err(|e| format!("OpenAlex's {e}"))?;
        let said = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                ["message", "detail", "error"]
                    .iter()
                    .find_map(|k| v.get(*k).and_then(Value::as_str).map(str::to_string))
            })
            .map(|m| m.chars().take(300).collect::<String>().trim_end_matches('.').to_string());
        // Not recorded in `health`: a refused request says nothing about searches.
        if status.is_success() {
            Ok(said.unwrap_or_else(|| "the request was accepted".into()))
        } else {
            Err(format!(
                "OpenAlex answered HTTP {}{}",
                status.as_u16(),
                said.map(|m| format!(": {m}")).unwrap_or_default()
            ))
        }
    }

    /// Whether the OpenAlex key is set.
    pub fn has_openalex_key(&self) -> bool {
        self.key.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Whether the CORE key is set.
    pub fn has_core_key(&self) -> bool {
        self.core_key.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// CORE's allowance from its last answer.
    pub fn core_limit(&self) -> Option<CoreLimit> {
        self.core_limit.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// OpenAlex's budget from its last answer.
    pub fn budget(&self) -> Option<Budget> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A GET without a bearer key (see [`Literature::get_as`]).
    async fn get(
        &self,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<(String, reqwest::header::HeaderMap), Failure> {
        self.get_as(url, query, None).await
    }

    /// The name of the service `url` belongs to.
    fn service_of(&self, url: &str) -> &'static str {
        if url.starts_with(&self.bases.openalex) {
            crate::tools::OPENALEX.name
        } else if url.starts_with(&self.bases.core) {
            crate::tools::CORE.name
        } else if url.starts_with(&self.bases.arxiv) {
            crate::tools::ARXIV.name
        } else {
            crate::tools::CROSSREF.name
        }
    }

    /// A GET to a literature source, with `bearer` as its key when given: the body and headers, or
    /// why there is none. The outcome is recorded on the Services page.
    async fn get_as(
        &self,
        url: &str,
        query: &[(&str, String)],
        bearer: Option<&str>,
    ) -> Result<(String, reqwest::header::HeaderMap), Failure> {
        let r = self.get_unrecorded(url, query, bearer).await;
        let service = self.service_of(url);
        // A DOI Crossref does not know is an answer, not a failure.
        let failed = r.as_ref().err().filter(|e| !e.starts_with("answered HTTP 404"));
        crate::health::record(service, failed.map_or(Ok(()), |e| Err(e.as_str())));
        r
    }

    /// [`Literature::get_as`] without recording the outcome.
    async fn get_unrecorded(
        &self,
        url: &str,
        query: &[(&str, String)],
        bearer: Option<&str>,
    ) -> Result<(String, reqwest::header::HeaderMap), Failure> {
        let mut req = self.http.get(url).query(query);
        if url.starts_with(&self.bases.crossref) {
            if let Some(m) = self.crossref_mailto() {
                req = req.query(&[("mailto", m)]);
            }
        }
        if let Some(k) = bearer {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                "gave no answer within 30 s".to_string()
            } else {
                format!("could not be reached ({})", e.without_url())
            }
        })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        // Also on a refusal: a 429 says the budget is spent, and until when.
        if url.starts_with(&self.bases.openalex) {
            self.note_budget(&headers);
        } else if url.starts_with(&self.bases.core) {
            self.note_core_limit(&headers, status.as_u16() == 429);
        }
        let body = crate::http::text(self.service_of(url), resp, crate::http::API_MAX)
            .await
            .map_err(|e| e.to_string())?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("message").or(v.get("error")).and_then(Value::as_str).map(str::to_string)
                })
                .map(|m| {
                    format!(": {}", m.chars().take(200).collect::<String>().trim_end_matches('.'))
                })
                .unwrap_or_default();
            return Err(format!("answered HTTP {}{detail}", status.as_u16()));
        }
        Ok((body, headers))
    }

    /// Read OpenAlex's budget headers into [`Literature::budget`].
    fn note_budget(&self, h: &reqwest::header::HeaderMap) {
        let num = |k: &str| {
            h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<f64>().ok())
        };
        if let (Some(left), Some(of)) =
            (num("x-ratelimit-remaining-usd"), num("x-ratelimit-limit-usd"))
        {
            let now = chrono::Utc::now().timestamp();
            let resets_at = now + num("x-ratelimit-reset").unwrap_or(0.0) as i64;
            *self.budget.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Budget { left_usd: left, of_usd: of, resets_at, seen_at: now });
        }
    }

    /// Read CORE's allowance headers into [`Literature::core_limit`]; after a refusal, also when it
    /// takes requests again.
    fn note_core_limit(&self, h: &reqwest::header::HeaderMap, refused: bool) {
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
        let num = |k: &str| get(k).and_then(|v| v.parse::<u64>().ok());
        let (Some(of), Some(remaining)) = (num("x-ratelimit-limit"), num("x-ratelimit-remaining"))
        else {
            return;
        };
        let retry_after = get("x-ratelimit-retry-after")
            .and_then(|v| chrono::DateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S%z").ok())
            .map(|t| t.timestamp())
            .filter(|_| refused || remaining == 0);
        let seen_at = chrono::Utc::now().timestamp();
        *self.core_limit.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(CoreLimit { remaining, of, retry_after, seen_at });
    }

    /// Check an OpenAlex key with a one-result request: Ok with what OpenAlex allows it.
    pub async fn test_openalex_key(&self, key: &str) -> Result<String, String> {
        let q = [
            ("per_page", "1".to_string()),
            ("select", "id".to_string()),
            ("api_key", key.to_string()),
        ];
        let (_, h) = self
            .get(&format!("{}/works", self.bases.openalex), &q)
            .await
            .map_err(|e| format!("OpenAlex {e}"))?;
        let of = h
            .get("x-ratelimit-limit-usd")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<f64>().ok());
        let of =
            of.ok_or_else(|| "OpenAlex answered without saying the key's budget".to_string())?;
        Ok(format!("a daily budget of ${of:.2}"))
    }

    /// Check a CORE key with a one-result request: Ok with what CORE allows it.
    pub async fn test_core_key(&self, key: &str) -> Result<String, String> {
        let q = [("q", "title:\"silicon\"".to_string()), ("limit", "1".to_string())];
        let (_, h) = self
            .get_as(&format!("{}/search/works/", self.bases.core), &q, Some(key))
            .await
            .map_err(|e| format!("CORE {e}"))?;
        // CORE takes any request without a key: only a higher limit shows that it knows this one.
        let of = h
            .get("x-ratelimit-limit")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        match of {
            Some(n) if n > CORE_ANONYMOUS_PER_MINUTE => Ok(format!("{n} tokens a minute")),
            _ => {
                Err("CORE answered as it does without a key (10 tokens a minute): check the key"
                    .into())
            }
        }
    }

    /// Search OpenAlex: the works found and the total it reports.
    async fn search_openalex(
        &self,
        q: &Query,
        limit: usize,
    ) -> Result<(Vec<Work>, Option<u64>), Failure> {
        let mut query = vec![
            ("search", q.text.clone()),
            ("per_page", limit.to_string()),
            (
                "select",
                "id,doi,title,publication_date,authorships,primary_location,open_access,abstract_inverted_index,type,cited_by_count,ids".into(),
            ),
        ];
        if let Some(b) = &q.before {
            query.push(("filter", format!("to_publication_date:{}", day_before(b))));
        }
        if let Some(k) = self.key.read().unwrap_or_else(|e| e.into_inner()).clone() {
            query.push(("api_key", k));
        }
        self.openalex.wait().await;
        let (body, _) = self.get(&format!("{}/works", self.bases.openalex), &query).await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|_| "answered something that is not JSON".to_string())?;
        let total = v.pointer("/meta/count").and_then(Value::as_u64);
        Ok((
            v.get("results")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(parse_openalex)
                .collect(),
            total,
        ))
    }

    /// Search CORE (unless it refused this server recently): the works found and its total.
    async fn search_core(
        &self,
        q: &Query,
        limit: usize,
    ) -> Result<(Vec<Work>, Option<u64>), Failure> {
        let now = chrono::Utc::now().timestamp();
        if let Some(until) = self.core_limit().and_then(|l| l.retry_after).filter(|t| *t > now) {
            let at = chrono::DateTime::from_timestamp(until, 0)
                .map(|t| t.format("%H:%M UTC").to_string());
            return Err(format!(
                "refuses requests until {} (rate limit: {})",
                at.unwrap_or_default(),
                if self.has_core_key() {
                    "this server's key"
                } else {
                    "no key, 100 tokens a day for this server's IP address"
                }
            ));
        }
        // CORE compares only years in a query ('publishedDate<…' is refused as a type error): ask for
        // the years up to the cut-off and drop the later works here.
        let mut text = format!("({})", q.text);
        if let Some(b) = &q.before {
            let (year, rest) = b.split_at(4);
            if rest == "-01-01" {
                text.push_str(&format!(" AND yearPublished<{year}"));
            } else {
                text.push_str(&format!(" AND yearPublished<={year}"));
            }
        }
        let query = vec![("q", text), ("limit", limit.to_string())];
        let key = self.core_key.read().unwrap_or_else(|e| e.into_inner()).clone();
        self.core.wait().await;
        let (body, _) = self
            .get_as(&format!("{}/search/works/", self.bases.core), &query, key.as_deref())
            .await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|_| "answered something that is not JSON".to_string())?;
        let total = v.get("totalHits").and_then(Value::as_u64);
        let works =
            v.get("results").and_then(Value::as_array).into_iter().flatten().filter_map(parse_core);
        Ok((
            works
                .filter(|w| q.before.as_deref().is_none_or(|b| surely_before(&w.date, b)))
                .collect(),
            total,
        ))
    }

    /// Search arXiv: the works found and the total it reports.
    async fn search_arxiv(
        &self,
        q: &Query,
        limit: usize,
    ) -> Result<(Vec<Work>, Option<u64>), Failure> {
        if let Some(index) = self.arxiv_local() {
            return search_arxiv_local(index, q, limit).await;
        }
        let mut sq = arxiv_query(&q.text)
            .ok_or_else(|| "has nothing to search for in this query".to_string())?;
        if let Some(b) = &q.before {
            sq = format!(
                "({sq}) AND submittedDate:[199101010000 TO {}2359]",
                day_before(b).replace('-', "")
            );
        }
        let query = [
            ("search_query", sq),
            ("start", "0".into()),
            ("max_results", limit.to_string()),
            ("sortBy", "relevance".into()),
        ];
        self.arxiv.wait().await;
        let (body, _) = self.get(&self.bases.arxiv, &query).await?;
        parse_arxiv(&body).ok_or_else(|| "answered a feed that could not be read".to_string())
    }

    /// Search Crossref (bibliographic search on the plain words): the works found and its total.
    async fn search_crossref(
        &self,
        q: &Query,
        limit: usize,
    ) -> Result<(Vec<Work>, Option<u64>), Failure> {
        let words = plain_words(&q.text);
        if words.is_empty() {
            return Err("has nothing to search for in this query".into());
        }
        let mut query = vec![
            ("query.bibliographic", words),
            ("rows", limit.to_string()),
            (
                "select",
                "DOI,title,author,issued,container-title,abstract,type,URL,is-referenced-by-count"
                    .into(),
            ),
        ];
        if let Some(b) = &q.before {
            query.push(("filter", format!("until-pub-date:{}", day_before(b))));
        }
        self.crossref.wait().await;
        let (body, _) = self.get(&self.bases.crossref, &query).await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|_| "answered something that is not JSON".to_string())?;
        let total = v.pointer("/message/total-results").and_then(Value::as_u64);
        let items =
            v.pointer("/message/items").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok((items.iter().filter_map(parse_crossref).collect(), total))
    }

    /// Crossref's record for a DOI; `Ok(None)` when it has none.
    async fn crossref_doi(&self, doi: &str) -> Result<Option<Work>, Failure> {
        self.crossref.wait().await;
        // One path segment, slash included (Crossref reads `10.1037%2F…` like `10.1037/…`): a
        // DOI from citation text with `?`, `#` or `..` must not reach another path or query.
        let url = format!("{}/{}", self.bases.crossref, crate::ops::encode_segment(doi));
        match self.get(&url, &[]).await {
            Ok((body, _)) => {
                let v: Value = serde_json::from_str(&body)
                    .map_err(|_| "answered something that is not JSON".to_string())?;
                Ok(v.get("message").and_then(parse_crossref))
            }
            Err(e) if e.starts_with("answered HTTP 404") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Resolve one free-text non-patent citation, as OPS gives it, to a Crossref record:
    /// `{match, doi, title, date, …}`, or `{unresolved: why}`. Cached like searches.
    pub async fn resolve_citation(&self, text: &str) -> Value {
        let key = format!("npl:{text}");
        if let Some(v) = cached(self, &key) {
            return v;
        }
        let v = match self.resolve_uncached(text).await {
            Ok(v) => v,
            // Not cached: Crossref may answer next time.
            Err(e) => return json!({ "unresolved": format!("Crossref {e}") }),
        };
        remember(self, key, &v);
        v
    }

    /// [`Literature::resolve_citation`] without the cache: a DOI in the text is looked up, else the
    /// title, checked against the authors and year in the text.
    async fn resolve_uncached(&self, text: &str) -> Result<Value, Failure> {
        let c = Citation::parse(text);
        if let Some(doi) = &c.doi {
            if let Some(w) = self.crossref_doi(doi).await? {
                return Ok(resolved(&w, "doi"));
            }
        }
        let Some(title) = &c.title else {
            return Ok(
                json!({ "unresolved": "no quoted title or DOI to look up (often a book, standard or web page)" }),
            );
        };
        let query = vec![
            ("query.bibliographic", text.chars().take(MAX_QUERY).collect::<String>()),
            ("rows", "3".to_string()),
            (
                "select",
                "DOI,title,author,issued,container-title,type,URL,is-referenced-by-count".into(),
            ),
        ];
        self.crossref.wait().await;
        let (body, _) = self.get(&self.bases.crossref, &query).await?;
        let v: Value = serde_json::from_str(&body)
            .map_err(|_| "answered something that is not JSON".to_string())?;
        let items =
            v.pointer("/message/items").and_then(Value::as_array).cloned().unwrap_or_default();
        let found = items.iter().filter_map(parse_crossref).find(|w| c.matches(w));
        Ok(match found {
            Some(w) => resolved(&w, "title"),
            None if c.doi.is_some() => {
                json!({ "unresolved": "Crossref has no record of this DOI, and none with this title" })
            }
            None => {
                json!({ "unresolved": format!("no Crossref record with the title \"{title}\"{}",
                c.year.map(|y| format!(" from {}", y)).unwrap_or_default()) })
            }
        })
    }
}

/// A citation resolved to work `w`, with `how` it was matched.
fn resolved(w: &Work, how: &str) -> Value {
    let mut v = w.to_json();
    if let Value::Object(m) = &mut v {
        // Kept short: a publication can cite many papers; literature_search gives abstracts.
        m.remove("sources");
        m.remove("abstract");
        m.insert("match".into(), json!(how));
    }
    v
}

/// What can be read from an EPO-style citation such as
/// `ROCHE B ET AL: "Title", JOURNAL, vol. 108, 1 May 2012 (2012-05-01), pages 1 - 2, XP0…, DOI: 10.…`.
#[derive(Debug, Default, PartialEq)]
struct Citation {
    /// A DOI found in the text.
    doi: Option<String>,
    /// A title found in quotes.
    title: Option<String>,
    /// Every four-digit year in the text: the publication year is one of them.
    years: Vec<u32>,
    /// The year after the title, if any: the likeliest publication year.
    year: Option<u32>,
}

impl Citation {
    /// What a free-text citation gives away: DOI, quoted title, years.
    fn parse(text: &str) -> Citation {
        let doi = text.find("10.").and_then(|i| {
            let head = text[..i].to_ascii_lowercase();
            let tail = head.trim_end().trim_end_matches(':').trim_end();
            if !(tail.ends_with("doi") || head.ends_with("doi.org/")) {
                return None;
            }
            let d: String =
                text[i..].chars().take_while(|c| !c.is_whitespace() && *c != ',').collect();
            let d = d.trim_end_matches(['.', ';', ')']).to_string();
            (d.contains('/') && d.len() > 7).then_some(d)
        });
        let title = text
            .split_once('"')
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(t, _)| squash(t))
            .filter(|t| t.split_whitespace().count() >= 3);
        let mut years = vec![];
        let b = text.as_bytes();
        for i in 0..b.len().saturating_sub(3) {
            let edge = |j: usize| j >= b.len() || !b[j].is_ascii_digit();
            if (i == 0 || edge(i - 1)) && edge(i + 4) && b[i..i + 4].iter().all(u8::is_ascii_digit)
            {
                let y: u32 = text[i..i + 4].parse().expect("four ASCII digits");
                if (1800..=2100).contains(&y) && !years.contains(&y) {
                    years.push(y);
                }
            }
        }
        // The first year after the title is the date of the source, before page numbers and IDs.
        let after = title.as_ref().and_then(|_| text.split('"').nth(2)).unwrap_or(text);
        let year = years.iter().copied().find(|y| after.contains(&y.to_string()));
        Citation { doi, title, years, year }
    }

    /// Whether a Crossref record is this citation: the same title, and a year the text gives.
    fn matches(&self, w: &Work) -> bool {
        let Some(t) = &self.title else { return false };
        let words = |s: &str| -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        };
        let (a, b) = (words(t), words(&w.title));
        if a.is_empty() || b.is_empty() {
            return false;
        }
        let common = a.iter().filter(|x| b.contains(x)).count();
        // Titles in citations are often cut or upper-cased; most words must still agree both ways.
        let similar = common * 10 >= a.len() * 9 && common * 10 >= b.len() * 8;
        let year_ok = match w.date.get(..4).and_then(|y| y.parse::<u32>().ok()) {
            Some(y) if !self.years.is_empty() => self.years.iter().any(|c| c.abs_diff(y) <= 1),
            _ => true,
        };
        similar && year_ok
    }
}

// ----- works ---------------------------------------------------------------------------

/// One work, as the result lists it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Work {
    /// The sources that found it (merged when several found the same work).
    sources: Vec<&'static str>,
    /// Its title.
    title: String,
    /// The first [`MAX_AUTHORS`] authors.
    authors: Vec<String>,
    /// How many authors it has.
    authors_total: usize,
    /// "YYYY-MM-DD", "YYYY-MM" or "YYYY".
    date: String,
    /// The journal, conference or repository.
    venue: Option<String>,
    /// The kind of work (article, preprint, thesis…).
    kind: Option<String>,
    /// Its DOI, without `https://doi.org/`.
    doi: Option<String>,
    /// Its arXiv id.
    arxiv: Option<String>,
    /// Its abstract.
    abstract_: Option<String>,
    /// A link to an open-access copy.
    open_access: Option<String>,
    /// A link to the work's page.
    link: Option<String>,
    /// How many works cite it (OpenAlex).
    cited_by: Option<u64>,
}

/// Most authors listed per work.
const MAX_AUTHORS: usize = 5;

impl Work {
    /// The work as the result gives it, leaving out empty fields.
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("title".into(), json!(self.title));
        let mut authors = self.authors.clone();
        if self.authors_total > authors.len() {
            authors.push(format!("+{} more", self.authors_total - authors.len()));
        }
        m.insert("authors".into(), json!(authors));
        m.insert("date".into(), json!(self.date));
        for (k, v) in [
            ("venue", &self.venue),
            ("type", &self.kind),
            ("doi", &self.doi),
            ("arxiv", &self.arxiv),
            ("open_access", &self.open_access),
            ("link", &self.link),
        ] {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        if let Some(n) = self.cited_by {
            m.insert("cited_by".into(), json!(n));
        }
        m.insert("sources".into(), json!(self.sources));
        if let Some(a) = &self.abstract_ {
            m.insert("abstract".into(), json!(a));
        }
        Value::Object(m)
    }

    /// Key for merging the same work found in two sources.
    fn keys(&self) -> Vec<String> {
        let mut k = vec![];
        if let Some(d) = &self.doi {
            k.push(format!("doi:{}", d.to_ascii_lowercase()));
        }
        if let Some(a) = &self.arxiv {
            k.push(format!("arxiv:{a}"));
        }
        let t: String = self.title.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        if t.len() >= 20 {
            k.push(format!("title:{t}"));
        }
        k
    }

    /// Fill what `self` lacks from the same work found in another source.
    fn absorb(&mut self, o: Work) {
        for s in o.sources {
            if !self.sources.contains(&s) {
                self.sources.push(s);
            }
        }
        // arXiv's date is that of the first version: earlier than the journal's, and exact.
        if !o.date.is_empty() && (self.date.is_empty() || o.date < self.date) {
            self.date = o.date;
        }
        macro_rules! fill {
            ($($f:ident),*) => { $( if self.$f.is_none() { self.$f = o.$f; } )* };
        }
        fill!(venue, kind, doi, arxiv, abstract_, open_access, link, cited_by);
    }
}

/// A DOI without its resolver prefix (`https://doi.org/`, `doi:`).
fn bare_doi(d: &str) -> String {
    d.trim()
        .trim_start_matches("https://doi.org/")
        .trim_start_matches("http://doi.org/")
        .trim_start_matches("doi:")
        .to_string()
}

/// Whitespace runs made one space, ends trimmed.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One OpenAlex work. `None` without a title.
fn parse_openalex(v: &Value) -> Option<Work> {
    let title = squash(v.get("title").and_then(Value::as_str)?);
    let authorships = v.get("authorships").and_then(Value::as_array).cloned().unwrap_or_default();
    let authors = authorships
        .iter()
        .filter_map(|a| {
            a.pointer("/author/display_name").and_then(Value::as_str).map(str::to_string)
        })
        .take(MAX_AUTHORS)
        .collect();
    let loc = v.get("primary_location");
    let str_at = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_string);
    let arxiv = str_at("/ids/arxiv").map(|a| a.rsplit('/').next().unwrap_or(&a).to_string());
    Some(Work {
        sources: vec!["openalex"],
        title,
        authors,
        authors_total: authorships.len(),
        date: str_at("/publication_date").unwrap_or_default(),
        venue: loc
            .and_then(|l| l.pointer("/source/display_name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        kind: str_at("/type"),
        doi: str_at("/doi").map(|d| bare_doi(&d)),
        arxiv,
        abstract_: v.get("abstract_inverted_index").and_then(inverted_abstract),
        open_access: str_at("/open_access/oa_url"),
        link: loc
            .and_then(|l| l.get("landing_page_url"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(str_at("/id")),
        cited_by: v.get("cited_by_count").and_then(Value::as_u64),
    })
}

/// OpenAlex gives abstracts as {word: \[positions\]}; put the words back in order.
fn inverted_abstract(v: &Value) -> Option<String> {
    let mut words: Vec<(u64, &str)> = vec![];
    for (w, pos) in v.as_object()? {
        for p in pos.as_array()?.iter().filter_map(Value::as_u64) {
            words.push((p, w));
        }
    }
    if words.is_empty() {
        return None;
    }
    words.sort_by_key(|(p, _)| *p);
    Some(words.into_iter().map(|(_, w)| w).collect::<Vec<_>>().join(" "))
}

/// One Crossref work. `None` without a title.
fn parse_crossref(v: &Value) -> Option<Work> {
    let title = squash(v.get("title")?.as_array()?.first()?.as_str()?);
    let authors_all: Vec<String> = v
        .get("author")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let given = a.get("given").and_then(Value::as_str).unwrap_or("");
            let family = a
                .get("family")
                .and_then(Value::as_str)
                .or(a.get("name").and_then(Value::as_str))?;
            Some(squash(&format!("{given} {family}")))
        })
        .collect();
    let parts: Vec<String> = v
        .pointer("/issued/date-parts/0")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .enumerate()
        .map(|(i, n)| if i == 0 { format!("{n:04}") } else { format!("{n:02}") })
        .collect();
    let doi = v.get("DOI").and_then(Value::as_str).map(bare_doi);
    Some(Work {
        sources: vec!["crossref"],
        title,
        authors_total: authors_all.len(),
        authors: authors_all.into_iter().take(MAX_AUTHORS).collect(),
        date: parts.join("-"),
        venue: v.pointer("/container-title/0").and_then(Value::as_str).map(str::to_string),
        kind: v.get("type").and_then(Value::as_str).map(str::to_string),
        link: doi.as_ref().map(|d| format!("https://doi.org/{d}")),
        doi,
        arxiv: None,
        abstract_: v
            .get("abstract")
            .and_then(Value::as_str)
            .map(strip_tags)
            .filter(|a| !a.is_empty()),
        open_access: None,
        cited_by: v.get("is-referenced-by-count").and_then(Value::as_u64),
    })
}

/// Whether a date as precise as a source has it ("YYYY", "YYYY-MM" or "YYYY-MM-DD") is surely
/// before `before` ("YYYY-MM-DD"): a year or month is taken at its last day.
fn surely_before(date: &str, before: &str) -> bool {
    let last = match date.len() {
        4 => format!("{date}-12-31"),
        7 => format!("{date}-31"),
        10 => date.to_string(),
        _ => return false,
    };
    last.as_str() < before
}

/// One CORE work. `None` without a title.
fn parse_core(v: &Value) -> Option<Work> {
    let title = squash(v.get("title").and_then(Value::as_str)?);
    let str_at = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut authors: Vec<String> = vec![];
    for a in v.get("authors").and_then(Value::as_array).into_iter().flatten() {
        if let Some(n) = a.get("name").and_then(Value::as_str).map(squash) {
            if !authors.contains(&n) {
                authors.push(n);
            }
        }
    }
    // A date of 1 January usually stands for the year only.
    let year = v.get("yearPublished").and_then(Value::as_u64);
    let date = match (str_at("publishedDate").and_then(|d| d.get(..10).map(str::to_string)), year) {
        (Some(d), Some(y)) if d == format!("{y:04}-01-01") => format!("{y:04}"),
        (Some(d), _) => d,
        (None, Some(y)) => format!("{y:04}"),
        (None, None) => String::new(),
    };
    let id = v.get("id").map(|i| i.to_string().trim_matches('"').to_string());
    let venue = v
        .pointer("/journals/0/title")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| str_at("publisher"));
    Some(Work {
        sources: vec!["core"],
        title,
        authors_total: authors.len(),
        authors: authors.into_iter().take(MAX_AUTHORS).collect(),
        date,
        venue,
        kind: str_at("documentType"),
        doi: str_at("doi").map(|d| bare_doi(&d)),
        arxiv: str_at("arxivId"),
        abstract_: str_at("abstract").map(|a| squash(&a)),
        open_access: str_at("downloadUrl"),
        link: id.map(|i| format!("https://core.ac.uk/works/{i}")),
        cited_by: None,
    })
}

/// Crossref abstracts are JATS XML: keep the text, drop a leading "Abstract" heading.
fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let t = squash(&out);
    t.strip_prefix("Abstract ").map(str::to_string).unwrap_or(t)
}

/// The entries and total of an arXiv Atom feed.
fn parse_arxiv(xml: &str) -> Option<(Vec<Work>, Option<u64>)> {
    let mut reader = Reader::from_str(xml);
    let mut works = vec![];
    let mut total = None;
    let mut cur: Option<Work> = None;
    let mut path: Vec<String> = vec![];
    let mut text = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                if name == "entry" {
                    cur = Some(Work { sources: vec!["arxiv"], ..Default::default() });
                }
                if name == "link" {
                    link_attr(&e, cur.as_mut());
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                let name = e.name();
                if name.as_ref() == "link" {
                    link_attr(&e, cur.as_mut());
                }
            }
            Event::End(_) => {
                let name = path.pop().unwrap_or_default();
                let parent = path.last().map(String::as_str);
                let value = squash(&text);
                text.clear();
                if name == "opensearch:totalResults" {
                    total = value.parse().ok();
                }
                if let Some(w) = cur.as_mut() {
                    match (parent, name.as_str()) {
                        (Some("entry"), "id") => {
                            let id = value.rsplit("/abs/").next().unwrap_or(&value);
                            // "2410.07680v1" → "2410.07680": the version is in the link.
                            let base = id
                                .rsplit_once('v')
                                .filter(|(_, v)| v.chars().all(|c| c.is_ascii_digit()));
                            w.arxiv = Some(base.map_or(id, |(b, _)| b).to_string());
                            w.link = Some(format!("https://arxiv.org/abs/{id}"));
                        }
                        (Some("entry"), "title") => w.title = value,
                        (Some("entry"), "summary") => {
                            w.abstract_ = Some(value).filter(|a| !a.is_empty())
                        }
                        (Some("entry"), "published") => {
                            w.date = value.get(..10).unwrap_or("").to_string()
                        }
                        (Some("entry"), "arxiv:doi") => w.doi = Some(bare_doi(&value)),
                        (Some("entry"), "arxiv:journal_ref") => w.venue = Some(value),
                        (Some("author"), "name") => {
                            w.authors_total += 1;
                            if w.authors.len() < MAX_AUTHORS {
                                w.authors.push(value);
                            }
                        }
                        (_, "entry") => {
                            if let Some(mut w) = cur.take() {
                                w.kind = Some("preprint".into());
                                if !w.title.is_empty() {
                                    works.push(w);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::Eof => break,
            ev => {
                if let Some(t) = crate::xml::text(&ev) {
                    text.push_str(&t.ok()?);
                }
            }
        }
    }
    Some((works, total))
}

/// An Atom `<link>`: the abstract page goes to `link`, the PDF to `open_access`.
fn link_attr(e: &quick_xml::events::BytesStart, w: Option<&mut Work>) {
    let Some(w) = w else { return };
    let mut href = None;
    let mut is_pdf = false;
    for a in e.attributes().flatten() {
        let v = crate::xml::value(&a).unwrap_or_default();
        match a.key.as_ref() {
            "href" => href = Some(v),
            "title" => is_pdf = v == "pdf",
            _ => {}
        }
    }
    if is_pdf {
        // Every arXiv paper can be read free of charge; the authors keep the copyright.
        w.open_access = href;
    }
}

/// Search the local copy of arXiv's metadata. Never asks arXiv, even when the copy is empty.
async fn search_arxiv_local(
    index: std::sync::Arc<crate::arxiv_local::ArxivIndex>,
    q: &Query,
    limit: usize,
) -> Result<(Vec<Work>, Option<u64>), Failure> {
    use crate::arxiv_local::SearchError;
    let fts =
        fts_query(&q.text).ok_or_else(|| "has nothing to search for in this query".to_string())?;
    let before = q.before.clone();
    let found = tokio::task::spawn_blocking(move || index.search(&fts, before.as_deref(), limit))
        .await
        .map_err(|e| format!("local index failed ({e})"))?;
    match found {
        Ok((papers, total)) => Ok((papers.into_iter().map(local_work).collect(), Some(total))),
        Err(SearchError::NotLoaded) => Err("has no local copy yet: this server searches arXiv locally, and the first \
            download of arXiv's metadata has not finished (admin Settings). The query was not sent to arXiv."
            .into()),
        Err(SearchError::Internal(e)) => {
            tracing::warn!("local arXiv search failed: {e:#}");
            Err("local index failed; the query was not sent to arXiv".into())
        }
    }
}

/// A paper of the local copy as a result, with the same links as arXiv's own answers.
fn local_work(p: crate::arxiv_local::Paper) -> Work {
    Work {
        sources: vec!["arxiv"],
        link: Some(format!("https://arxiv.org/abs/{}", p.id)),
        // Every arXiv paper can be read free of charge; the authors keep the copyright.
        open_access: Some(format!("https://arxiv.org/pdf/{}", p.id)),
        authors: p.authors.into_iter().take(MAX_AUTHORS).collect(),
        authors_total: p.authors_total,
        title: p.title,
        date: p.date,
        venue: p.journal_ref,
        kind: Some("preprint".into()),
        doi: p.doi.map(|d| bare_doi(&d)),
        abstract_: Some(p.summary).filter(|a| !a.is_empty()),
        arxiv: Some(p.id),
        cited_by: None,
    }
}

// ----- queries -------------------------------------------------------------------------

/// A checked query.
struct Query {
    /// The query text, trimmed.
    text: String,
    /// "YYYY-MM-DD": published strictly before.
    before: Option<String>,
}

/// One token of a query.
#[derive(Debug, PartialEq)]
enum Token {
    /// A word.
    Word(String),
    /// A "quoted phrase", without the quotes.
    Phrase(String),
    /// `AND`, `OR` or `NOT`.
    Op(&'static str),
    /// `(`.
    Open,
    /// `)`.
    Close,
}

/// Words, "quoted phrases", AND / OR / NOT (in capitals) and parentheses, as OpenAlex reads them.
fn tokens(q: &str) -> Vec<Token> {
    let mut out = vec![];
    let mut chars = q.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let p: String = chars.by_ref().take_while(|c| *c != '"').collect();
            let p = squash(&p);
            if !p.is_empty() {
                out.push(Token::Phrase(p));
            }
        } else if c == '(' || c == ')' {
            chars.next();
            out.push(if c == '(' { Token::Open } else { Token::Close });
        } else {
            let mut w = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' || c == '(' || c == ')' {
                    break;
                }
                w.push(c);
                chars.next();
            }
            out.push(match w.as_str() {
                "AND" => Token::Op("AND"),
                "OR" => Token::Op("OR"),
                "NOT" => Token::Op("NOT"),
                _ => Token::Word(w),
            });
        }
    }
    out
}

/// Parentheses nested deeper than this are dropped (SQLite's FTS5 parser gives up near 100).
const MAX_NESTING: usize = 20;

/// A query in a boolean syntax: each word or phrase made a term by `word` or `phrase` (`None`
/// drops it), AND between terms unless an operator is given, AND binding tighter than OR, NOT
/// spelt `not`. Neither syntax can exclude without something to exclude from: an excluded term
/// follows the terms it is ANDed with (`NOT a b` is `b NOT a`), and one with none (`a OR NOT b`)
/// is dropped. Dangling operators and empty parentheses are dropped; unbalanced or very deep
/// parentheses are read as if there were none. `None` without any term to search for.
fn boolean_query(
    q: &str,
    word: impl Fn(&str) -> Option<String>,
    phrase: impl Fn(&str) -> Option<String>,
    not: &str,
) -> Option<String> {
    let mut ts = tokens(q);
    let mut depth = Some(0usize);
    let mut deepest = 0;
    for t in &ts {
        depth = match t {
            Token::Open => depth.map(|d| d + 1),
            Token::Close => depth.and_then(|d| d.checked_sub(1)),
            _ => depth,
        };
        deepest = deepest.max(depth.unwrap_or(0));
    }
    if depth != Some(0) || deepest > MAX_NESTING {
        ts.retain(|t| !matches!(t, Token::Open | Token::Close));
    }
    boolean_group(&mut ts.into_iter(), &word, &phrase, not).map(|(q, _)| q)
}

/// The tokens up to the end or the closing parenthesis as one expression (see
/// [`boolean_query`]), and whether it is more than one term, so that it needs parentheses inside
/// another.
fn boolean_group(
    ts: &mut std::vec::IntoIter<Token>,
    word: &dyn Fn(&str) -> Option<String>,
    phrase: &dyn Fn(&str) -> Option<String>,
    not: &str,
) -> Option<(String, bool)> {
    let wrap = |(e, compound): (String, bool)| if compound { format!("({e})") } else { e };
    // Alternatives (OR) of terms ANDed together, each with whether it is excluded.
    let mut alternatives: Vec<Vec<(bool, String)>> = vec![vec![]];
    let (mut or, mut excluded) = (false, false);
    while let Some(t) = ts.next() {
        let term = match t {
            Token::Op("OR") => {
                or = true;
                continue;
            }
            Token::Op("NOT") => {
                excluded = true;
                continue;
            }
            Token::Op(_) => continue,
            Token::Close => break,
            Token::Open => boolean_group(ts, word, phrase, not).map(wrap),
            Token::Word(w) => word(&w),
            Token::Phrase(p) => phrase(&p),
        };
        let excluded = std::mem::take(&mut excluded);
        let Some(term) = term else { continue };
        if std::mem::take(&mut or) {
            alternatives.push(vec![]);
        }
        alternatives.last_mut()?.push((excluded, term));
    }
    let mut out: Vec<(String, bool)> = alternatives
        .into_iter()
        .filter_map(|mut terms| {
            let first = terms.iter().position(|(excluded, _)| !excluded)?;
            terms.rotate_left(first);
            let compound = terms.len() > 1;
            let mut terms = terms.into_iter();
            let mut e = terms.next()?.1;
            for (excluded, t) in terms {
                e.push_str(&format!(" {} {t}", if excluded { not } else { "AND" }));
            }
            Some((e, compound))
        })
        .collect();
    match out.len() {
        0 => None,
        1 => out.pop(),
        _ => Some((out.into_iter().map(wrap).collect::<Vec<_>>().join(" OR "), true)),
    }
}

/// The query in arXiv's syntax: each term in all fields (`all:`), AND between terms unless an
/// operator is given, NOT as ANDNOT. Characters arXiv's parser stumbles on are dropped from words.
fn arxiv_query(q: &str) -> Option<String> {
    boolean_query(
        q,
        |w| {
            let w: String =
                w.chars().filter(|c| c.is_alphanumeric() || matches!(c, '-' | '*' | '.')).collect();
            (!w.is_empty()).then(|| format!("all:{w}"))
        },
        |p| Some(format!("all:\"{}\"", p.replace('"', ""))),
        "ANDNOT",
    )
}

/// The query as an FTS5 expression for the local arXiv copy, read like [`arxiv_query`]: every
/// term quoted (so nothing in it is syntax), `word*` kept as a prefix search, and a word with
/// punctuation such as `real-time` or `Si3N4/SiO2` made the phrase of its parts, as the index
/// splits it.
pub fn fts_query(q: &str) -> Option<String> {
    let parts = |s: &str| -> Option<String> {
        let words: Vec<&str> =
            s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        (!words.is_empty()).then(|| format!("\"{}\"", words.join(" ")))
    };
    boolean_query(
        q,
        |w| parts(w).map(|t| if w.ends_with('*') { format!("{t}*") } else { t }),
        parts,
        "NOT",
    )
}

/// The words of the query without operators or quotes, for Crossref (which has none); excluded
/// terms and groups are left out.
fn plain_words(q: &str) -> String {
    let mut words = vec![];
    let mut excluded = false;
    // Depth inside an excluded group.
    let mut skip = 0usize;
    for t in tokens(q) {
        match t {
            Token::Op("NOT") => excluded = true,
            Token::Op(_) => {}
            Token::Open if skip > 0 || std::mem::take(&mut excluded) => skip += 1,
            Token::Open => {}
            Token::Close => skip = skip.saturating_sub(1),
            Token::Word(w) | Token::Phrase(w) => {
                if !std::mem::take(&mut excluded) && skip == 0 {
                    words.push(w);
                }
            }
        }
    }
    words.join(" ")
}

/// The day before a "YYYY-MM-DD" date, in the same form (the date itself if it cannot be read).
fn day_before(date: &str) -> String {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.pred_opt())
        .map_or_else(|| date.to_string(), |d| d.format("%Y-%m-%d").to_string())
}

/// A cut-off date "2010-01-01" or "20100101" as "YYYY-MM-DD".
fn parse_before(s: &str) -> Result<String, ToolError> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(s, "%Y%m%d"))
        .map_err(|_| bad("'before' must be a date, e.g. '2010-01-01'"))?;
    Ok(d.format("%Y-%m-%d").to_string())
}

/// Merge works found in several sources, keeping the first source's order.
fn merge(lists: Vec<Vec<Work>>) -> Vec<Work> {
    let mut out: Vec<Work> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for list in lists {
        for w in list {
            match w.keys().iter().find_map(|k| index.get(k).copied()) {
                Some(i) => {
                    let keys = w.keys();
                    out[i].absorb(w);
                    for k in keys.into_iter().chain(out[i].keys()) {
                        index.entry(k).or_insert(i);
                    }
                }
                None => {
                    for k in w.keys() {
                        index.entry(k).or_insert(out.len());
                    }
                    out.push(w);
                }
            }
        }
    }
    out
}

// ----- the tool ------------------------------------------------------------------------

/// `literature_search`: asks the chosen sources (by default OpenAlex and arXiv, Crossref when
/// OpenAlex cannot answer), merges the works they share, and reports each source's outcome.
pub async fn tool(
    lit: &Literature,
    a: &Args,
    fit: &Fitter<'_>,
    may_reach: &(dyn Fn(&str) -> bool + Sync),
) -> Result<ToolOutput, ToolError> {
    let text = s(a, "query")?.ok_or_else(|| bad("'query' is required"))?;
    if text.chars().count() > MAX_QUERY {
        return Err(bad(format!("'query' must be at most {MAX_QUERY} characters")));
    }
    if text.chars().any(char::is_control) {
        return Err(bad("'query' must be one line of text"));
    }
    if plain_words(text).is_empty() {
        return Err(bad("'query' has no words to search for"));
    }
    let before = s(a, "before")?.map(parse_before).transpose()?;
    let limit = match a.get("limit") {
        None | Some(Value::Null) => 10,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=25).contains(n))
            .ok_or_else(|| bad("'limit' must be from 1 to 25"))? as usize,
    };
    let mut sources = str_list(a, "sources", Some(SOURCES))?;
    let chosen = !sources.is_empty();
    // The source names are the services' ids; a key may leave some out.
    let allowed: Vec<&str> = SOURCES.iter().copied().filter(|s| may_reach(s)).collect();
    if let Some(no) = sources.iter().find(|s| !allowed.contains(&s.as_str())) {
        return Err(bad(format!(
            "this key may not send requests to '{no}'; the sources it may use: {}",
            allowed.join(", ")
        )));
    }
    if !chosen {
        sources = ["openalex", "arxiv"]
            .iter()
            .filter(|s| allowed.contains(s))
            .map(|s| s.to_string())
            .collect();
        if sources.is_empty() {
            sources = allowed.iter().take(1).map(|s| s.to_string()).collect();
        }
    }
    let abstracts = !a.contains_key("abstracts") || bool_arg(a, "abstracts")?;
    let key = format!(
        "{text}\n{}\n{}\n{limit}\n{abstracts}",
        before.as_deref().unwrap_or(""),
        sources.join(",")
    );
    if let Some(mut v) = cached(lit, &key) {
        v["from_cache"] = json!(true);
        return Ok(ToolOutput::text(fit.json(v), 0));
    }

    let q = Query { text: text.to_string(), before: before.clone() };
    let mut per_source = Map::new();
    let mut lists = vec![];
    let mut failed = false;
    let mut want_crossref = sources.iter().any(|s| s == "crossref");
    for source in ["openalex", "arxiv", "crossref", "core"] {
        let asked = sources.iter().any(|s| s == source);
        if !(asked || (source == "crossref" && want_crossref)) {
            continue;
        }
        crate::progress::report(format!("Searching {source}"));
        let r = match source {
            "openalex" => lit.search_openalex(&q, limit).await,
            "arxiv" => lit.search_arxiv(&q, limit).await,
            "core" => lit.search_core(&q, limit).await,
            _ => lit.search_crossref(&q, limit).await,
        };
        let mut info = Map::new();
        match r {
            Ok((works, total)) => {
                info.insert("returned".into(), json!(works.len()));
                if source == "arxiv" {
                    if let Some(index) = lit.arxiv_local() {
                        let st = index.status();
                        info.insert(
                            "local_copy".into(),
                            json!({ "papers": st.papers, "complete_to": st.complete_to,
                                "note": "searched on this server: the query was not sent to arXiv; papers newer than complete_to may be missing" }),
                        );
                    }
                }
                if let Some(t) = total {
                    info.insert("total".into(), json!(t));
                }
                if source == "arxiv" && works.is_empty() {
                    let searched = if lit.arxiv_local().is_some() {
                        "the local copy searches titles, abstracts and authors"
                    } else {
                        "arXiv searches titles and abstracts only"
                    };
                    info.insert(
                        "note".into(),
                        json!(format!(
                            "No preprint has all the terms: {searched}, and arXiv holds few papers in some fields. \
                             Try fewer terms, or OR between synonyms."
                        )),
                    );
                }
                lists.push(works);
            }
            Err(e) => {
                failed = true;
                info.insert("error".into(), json!(format!("{source} {e}")));
                // OpenAlex out of budget (or down): Crossref still finds published papers.
                if source == "openalex" && !want_crossref && may_reach("crossref") {
                    want_crossref = true;
                    info.insert("fallback".into(), json!("crossref"));
                }
            }
        }
        if source == "openalex" {
            if let Some(b) = lit.budget() {
                info.insert(
                    "budget".into(),
                    json!({ "left_usd": b.left_usd, "of_usd": b.of_usd,
                        "resets_in_s": (b.resets_at - chrono::Utc::now().timestamp()).max(0),
                        "key": if lit.has_openalex_key() { "this server's" } else { "none: shared by every user on this server's IP address" } }),
                );
            }
        }
        if source == "core" {
            if let Some(l) = lit.core_limit() {
                let mut m = json!({ "tokens_left": l.remaining, "per_window": l.of,
                    "key": if lit.has_core_key() { "this server's" } else { "none: 100 tokens a day for this server's IP address" } });
                if let Some(t) = l.retry_after {
                    m["retry_in_s"] = json!((t - chrono::Utc::now().timestamp()).max(0));
                }
                info.insert("rate_limit".into(), m);
            }
        }
        per_source.insert(source.into(), Value::Object(info));
    }

    let works = merge(lists);
    let mut out = Map::new();
    out.insert("query".into(), json!(text));
    if let Some(b) = &before {
        out.insert("before".into(), json!(b));
    }
    out.insert("count".into(), json!(works.len()));
    out.insert(
        "results".into(),
        Value::Array(
            works
                .iter()
                .map(|w| {
                    let mut v = w.to_json();
                    if !abstracts {
                        if let Some(m) = v.as_object_mut() {
                            m.remove("abstract");
                        }
                    }
                    v
                })
                .collect(),
        ),
    );
    out.insert("sources".into(), Value::Object(per_source));
    let v = Value::Object(out);
    if !failed {
        remember(lit, key, &v);
    }
    Ok(ToolOutput::text(fit.json(v), 0))
}

/// The kept answer for `key`, if still fresh.
fn cached(lit: &Literature, key: &str) -> Option<Value> {
    let cache = lit.cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(key).filter(|(at, _)| at.elapsed() < CACHE_TTL).map(|(_, v)| v.clone())
}

/// Keep an answer, dropping expired ones and, when full, the oldest.
fn remember(lit: &Literature, key: String, v: &Value) {
    let mut cache = lit.cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    if cache.len() >= CACHE_MAX {
        if let Some(oldest) = cache.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
            cache.remove(&oldest);
        }
    }
    cache.insert(key, (Instant::now(), v.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tool with every source in reach.
    async fn tool(lit: &Literature, a: &Args, fit: &Fitter<'_>) -> Result<ToolOutput, ToolError> {
        super::tool(lit, a, fit, &|_| true).await
    }

    use axum::{extract::Query as Q, routing::get, Json, Router};
    use std::collections::HashMap as Map2;

    const ARXIV: &str = r#"<?xml version='1.0' encoding='UTF-8'?>
<feed xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns="http://www.w3.org/2005/Atom">
  <title>arXiv Query</title>
  <opensearch:totalResults>2</opensearch:totalResults>
  <entry>
    <id>http://arxiv.org/abs/2410.07680v1</id>
    <title>Surface Structuring of Patterned
      4H-SiC Surfaces</title>
    <link href="https://arxiv.org/abs/2410.07680v1" rel="alternate" type="text/html"/>
    <link href="https://arxiv.org/pdf/2410.07680v1" rel="related" type="application/pdf" title="pdf"/>
    <summary>Mesa- and trench-patterned surfaces &amp; more.</summary>
    <published>2024-10-10T07:42:37Z</published>
    <arxiv:doi>10.4028/p-x1</arxiv:doi>
    <arxiv:journal_ref>ICSCRM 2023, pp.7-12</arxiv:journal_ref>
    <author><name>Yann Jousseaume</name><arxiv:affiliation>LMI</arxiv:affiliation></author>
    <author><name>Piyush Kumar</name></author>
  </entry>
  <entry>
    <id>http://arxiv.org/abs/cond-mat/0501001v2</id>
    <title>Old style identifier</title>
    <published>2005-01-01T00:00:00Z</published>
    <author><name>A</name></author><author><name>B</name></author><author><name>C</name></author>
    <author><name>D</name></author><author><name>E</name></author><author><name>F</name></author>
  </entry>
</feed>"#;

    #[test]
    fn reads_arxiv_feeds() {
        let (works, total) = parse_arxiv(ARXIV).unwrap();
        assert_eq!(total, Some(2));
        let w = &works[0];
        assert_eq!(w.title, "Surface Structuring of Patterned 4H-SiC Surfaces");
        assert_eq!((w.arxiv.as_deref(), w.date.as_str()), (Some("2410.07680"), "2024-10-10"));
        assert_eq!(w.open_access.as_deref(), Some("https://arxiv.org/pdf/2410.07680v1"));
        assert_eq!(w.link.as_deref(), Some("https://arxiv.org/abs/2410.07680v1"));
        assert_eq!(w.abstract_.as_deref(), Some("Mesa- and trench-patterned surfaces & more."));
        assert_eq!(
            (w.doi.as_deref(), w.venue.as_deref()),
            (Some("10.4028/p-x1"), Some("ICSCRM 2023, pp.7-12"))
        );
        assert_eq!(w.authors, ["Yann Jousseaume", "Piyush Kumar"]);
        let old = &works[1];
        assert_eq!(old.arxiv.as_deref(), Some("cond-mat/0501001"));
        assert_eq!((old.authors.len(), old.authors_total), (5, 6));
        assert_eq!(old.to_json()["authors"][5], json!("+1 more"));
    }

    #[test]
    fn reads_openalex_and_crossref() {
        let oa = json!({"id": "https://openalex.org/W1", "doi": "https://doi.org/10.1109/X.1", "title": "Trench  SiC MOSFET",
            "publication_date": "2018-06-13", "type": "article", "cited_by_count": 12,
            "authorships": [{"author": {"display_name": "S. Anwar"}}],
            "primary_location": {"landing_page_url": "https://ieeexplore.ieee.org/document/1", "source": {"display_name": "ITEC"}},
            "open_access": {"oa_url": null}, "ids": {"arxiv": "https://arxiv.org/abs/1806.00001"},
            "abstract_inverted_index": {"trench": [1], "A": [0], "MOSFET": [2]}});
        let w = parse_openalex(&oa).unwrap();
        assert_eq!(
            (w.title.as_str(), w.doi.as_deref()),
            ("Trench SiC MOSFET", Some("10.1109/X.1"))
        );
        assert_eq!(w.abstract_.as_deref(), Some("A trench MOSFET"));
        assert_eq!((w.arxiv.as_deref(), w.open_access.as_deref()), (Some("1806.00001"), None));
        assert_eq!(w.link.as_deref(), Some("https://ieeexplore.ieee.org/document/1"));

        let cr = json!({"DOI": "10.1109/itec.2018.8450223", "title": ["Characterization of Trench MOSFETs"],
            "author": [{"given": "Saeed", "family": "Anwar"}, {"name": "IEEE Group"}], "issued": {"date-parts": [[2018, 6]]},
            "container-title": ["ITEC"], "type": "proceedings-article",
            "abstract": "<jats:title>Abstract</jats:title><jats:p>Trench and planar devices.</jats:p>"});
        let w = parse_crossref(&cr).unwrap();
        assert_eq!(
            (w.date.as_str(), w.authors.clone()),
            ("2018-06", vec!["Saeed Anwar".to_string(), "IEEE Group".into()])
        );
        assert_eq!(w.abstract_.as_deref(), Some("Trench and planar devices."));
        assert_eq!(w.link.as_deref(), Some("https://doi.org/10.1109/itec.2018.8450223"));
    }

    #[test]
    fn translates_queries() {
        assert_eq!(
            arxiv_query("silicon carbide trench").unwrap(),
            "all:silicon AND all:carbide AND all:trench"
        );
        assert_eq!(
            arxiv_query("\"silicon carbide\" trench").unwrap(),
            "all:\"silicon carbide\" AND all:trench"
        );
        assert_eq!(
            arxiv_query("(SiC OR \"silicon carbide\") NOT graphene").unwrap(),
            "(all:SiC OR all:\"silicon carbide\") ANDNOT all:graphene"
        );
        assert_eq!(arxiv_query("mosfet OR").unwrap(), "all:mosfet");
        assert_eq!(arxiv_query("(sic trench").unwrap(), "all:sic AND all:trench");
        assert_eq!(arxiv_query("a:b [c]").unwrap(), "all:ab AND all:c");
        assert!(arxiv_query("\"\" OR ()").is_none());
        // The same reading for the local copy, as FTS5 syntax.
        assert_eq!(
            fts_query("(SiC OR \"silicon carbide\") NOT graphene").unwrap(),
            "(\"SiC\" OR \"silicon carbide\") NOT \"graphene\""
        );
        assert_eq!(
            fts_query("real-time mosfet* a:b").unwrap(),
            "\"real time\" AND \"mosfet\"* AND \"a b\""
        );
        // Unbalanced parentheses are read as if there were none.
        assert_eq!(fts_query("NOT (sic trench").unwrap(), "\"trench\" NOT \"sic\"");
        assert_eq!(fts_query("a) OR (b").unwrap(), "\"a\" OR \"b\"");
        assert_eq!(
            fts_query("\"NEAR(\" OR -- ^").as_deref(),
            Some("\"NEAR\""),
            "operators of FTS5 are only words here"
        );
        assert!(fts_query("--- ()").is_none());
        assert_eq!(
            plain_words("(SiC OR \"silicon carbide\") NOT graphene trench"),
            "SiC silicon carbide trench"
        );
        assert_eq!(plain_words("sic NOT (graphene OR \"carbon (x)\") trench"), "sic trench");
        assert_eq!(day_before("2010-01-01"), "2009-12-31");
    }

    #[test]
    fn exclusions_and_odd_queries_stay_valid() {
        let q = |q: &str| arxiv_query(q).unwrap_or_default();
        assert_eq!(q("a AND NOT b"), "all:a ANDNOT all:b", "the exclusion is not lost");
        assert_eq!(q("NOT a b"), "all:b ANDNOT all:a");
        assert_eq!(q("a OR NOT b"), "all:a", "an alternative that only excludes finds nothing");
        assert_eq!(q("a b OR c"), "(all:a AND all:b) OR all:c");
        assert_eq!(q("a () (OR) (((b)))"), "all:a AND all:b");
        assert_eq!(q("NOT a"), "");
        // Whatever is typed, SQLite accepts the expression.
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE VIRTUAL TABLE t USING fts5(x)").unwrap();
        let deep = format!("{}z{}", "(a ".repeat(90), ")".repeat(90));
        for text in [
            "a AND NOT b",
            "NOT a b",
            "a OR NOT b",
            "a () b",
            "(a OR) AND (NOT b c)",
            ")a(",
            "a NOT (b OR (c NOT d))",
            "a NOT ^ b",
            "\"a (b\" OR c*",
            &deep,
        ] {
            let f = fts_query(text).unwrap();
            let n = c.query_row("SELECT count(*) FROM t WHERE t MATCH ?1", [&f], |r| r.get(0));
            assert_eq!(n, Ok(0i64), "{text}: {f}");
        }
    }

    #[test]
    fn merges_across_sources() {
        let a = Work {
            sources: vec!["openalex"],
            title: "Trench gate SiC MOSFETs with low resistance".into(),
            doi: Some("10.1/A".into()),
            date: "2019-03-01".into(),
            ..Default::default()
        };
        let b = Work {
            sources: vec!["arxiv"],
            title: "Trench gate SiC MOSFETs with low resistance".into(),
            arxiv: Some("1810.1".into()),
            date: "2018-10-02".into(),
            open_access: Some("pdf".into()),
            ..Default::default()
        };
        let c = Work {
            sources: vec!["crossref"],
            title: "Other".into(),
            doi: Some("10.1/a".into()),
            ..Default::default()
        };
        let m = merge(vec![vec![a], vec![b], vec![c]]);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].sources, ["openalex", "arxiv", "crossref"]);
        assert_eq!(
            (m[0].date.as_str(), m[0].open_access.as_deref()),
            ("2018-10-02", Some("pdf")),
            "earliest date kept"
        );
    }

    #[tokio::test]
    async fn searches_core_and_respects_its_limit() {
        let mut lit = Literature::new(reqwest::Client::new(), mock().await);
        lit.core = Spacing::new(Duration::ZERO);
        let cache = crate::cache::ResultCache::new(1 << 20, Duration::from_secs(900));
        let fit = Fitter { max: 100_000, cache: &cache, user_id: 1 };
        let a =
            args(json!({"query": "SiC AND trench", "before": "2010-01-01", "sources": ["core"]}));
        let out = tool(&lit, &a, &fit).await.ok().unwrap();
        let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
        let w = &v["results"][0];
        assert_eq!(
            w["title"],
            json!("CORE hit for (SiC AND trench) AND yearPublished<2010"),
            "{v}"
        );
        // 1 January stands for the year only; duplicate authors and empty links dropped.
        assert_eq!(
            (w["date"].clone(), w["authors"].clone()),
            (json!("2001"), json!(["Harrison, HB", "Weitzel, CE"]))
        );
        assert_eq!(
            (w["link"].clone(), w.get("open_access"), w.get("venue")),
            (json!("https://core.ac.uk/works/171078188"), None, Some(&json!("IEEE")))
        );
        let rl = &v["sources"]["core"]["rate_limit"];
        assert_eq!((rl["tokens_left"].clone(), rl.get("retry_in_s")), (json!(7), None), "{v}");

        // Mid-year cut-off: the year is asked, and a work dated only "2001" is not surely before.
        let a = args(json!({"query": "SiC", "before": "2001-06-30", "sources": ["core"]}));
        let out = tool(&lit, &a, &fit).await.ok().unwrap();
        let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["count"], json!(0), "{v}");
        assert!(surely_before("2000", "2001-01-01") && surely_before("2001-05", "2001-06-01"));
        assert!(!surely_before("2001-06", "2001-06-15") && !surely_before("", "2001-01-01"));

        // A refusal: CORE is left alone until its retry time, without a request.
        let a = args(json!({"query": "busy", "sources": ["core"]}));
        let out = tool(&lit, &a, &fit).await.ok().unwrap();
        let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
        assert!(v["sources"]["core"]["error"].as_str().unwrap().contains("HTTP 429"), "{v}");
        let a = args(json!({"query": "other words", "sources": ["core"]}));
        let out = tool(&lit, &a, &fit).await.ok().unwrap();
        let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
        assert!(
            v["sources"]["core"]["error"].as_str().unwrap().contains("refuses requests until"),
            "{v}"
        );

        // Keys: CORE answers without one, so only a higher limit proves it knows the key.
        assert!(lit.test_core_key("bad").await.unwrap_err().contains("without a key"));
        assert_eq!(lit.test_core_key("good").await.unwrap(), "25 tokens a minute");
    }

    #[test]
    fn reads_and_matches_citations() {
        let c = Citation::parse(
            "YUN J ET AL: \"Efficiency analysis of AlGaN deep UV-LEDs\", CLEO-PR 2015, IEEE, vol. 2, \
            24 August 2015 (2015-08-24), pages 1 - 2, XP032840971, DOI: 10.1109/CLEOPR.2015.7376088",
        );
        assert_eq!(c.doi.as_deref(), Some("10.1109/CLEOPR.2015.7376088"));
        assert_eq!(c.title.as_deref(), Some("Efficiency analysis of AlGaN deep UV-LEDs"));
        assert_eq!(c.year, Some(2015));
        let c = Citation::parse(
            "B. ROCHE ET AL.: \"Detection of a Large Valley-Orbit Splitting in Silicon with \
            Two-Donor Spectroscopy\", PHYSICAL REVIEW LETTERS, vol. 108, 2012, pages 206812",
        );
        assert_eq!((c.doi.clone(), c.years.clone()), (None, vec![2012]));
        let w = |title: &str, date: &str| Work {
            title: title.into(),
            date: date.into(),
            ..Default::default()
        };
        assert!(c.matches(&w(
            "Detection of a Large Valley-Orbit Splitting in Silicon with Two-Donor Spectroscopy",
            "2012-05-17"
        )));
        assert!(!c.matches(&w(
            "Detection of a Large Valley-Orbit Splitting in Silicon with Two-Donor Spectroscopy",
            "2019"
        )));
        assert!(!c.matches(&w(
            "Direct Measurement of the Valley-Orbit Splitting of Shallow Donors in Silicon",
            "2012"
        )));
        // A DOI only counts after "DOI"; numbers like "10.5 V" do not.
        assert_eq!(Citation::parse("\"A b c\", operated at 10.5/2 V, 1999").doi, None);
        assert_eq!(Citation::parse("ANONYMOUS: datasheet, 2001").title, None);
    }

    async fn mock() -> Bases {
        let app = Router::new()
            .route("/oa/works", get(|Q(q): Q<Map2<String, String>>| async move {
                if q.get("search").is_some_and(|s| s.contains("broke")) {
                    return (axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("x-ratelimit-remaining-usd", "0"), ("x-ratelimit-limit-usd", "0.1"), ("x-ratelimit-reset", "600")],
                        Json(json!({"error": "Daily budget exhausted"})));
                }
                let filter = q.get("filter").cloned().unwrap_or_default();
                (axum::http::StatusCode::OK,
                    [("x-ratelimit-remaining-usd", "0.097"), ("x-ratelimit-limit-usd", "0.1"), ("x-ratelimit-reset", "600")],
                    Json(json!({"meta": {"count": 2309}, "results": [
                        {"id": "https://openalex.org/W1", "doi": "https://doi.org/10.1/a", "title": format!("Trench gate SiC MOSFETs {filter}"),
                         "publication_date": "2019-03-01", "authorships": [], "abstract_inverted_index": null}
                    ]})))
            }))
            .route("/arxiv", get(|Q(q): Q<Map2<String, String>>| async move {
                assert!(q["search_query"].starts_with("(all:"), "{q:?}");
                ARXIV.to_string()
            }))
            .route("/core/search/works/", get(|Q(q): Q<Map2<String, String>>, h: axum::http::HeaderMap| async move {
                let keyed = h.get("authorization").is_some_and(|v| v == "Bearer good");
                if q["q"].contains("busy") {
                    return (axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("x-ratelimit-limit", "10".to_string()), ("x-ratelimit-remaining", "0".to_string()),
                         ("x-ratelimit-retry-after", "2099-01-01T00:00:00+0000".to_string())],
                        Json(json!({"message": "Rate limit exceeded"})));
                }
                (axum::http::StatusCode::OK,
                    [("x-ratelimit-limit", if keyed { "25" } else { "10" }.to_string()), ("x-ratelimit-remaining", "7".to_string()),
                     ("x-ratelimit-retry-after", "2026-01-01T00:00:00+0000".to_string())],
                    Json(json!({"totalHits": 11, "results": [
                        {"id": 171078188, "title": format!("CORE hit for {}", q["q"]), "yearPublished": 2001,
                         "publishedDate": "2001-01-01T00:00:00+00:00", "doi": "10.1109/16.936693",
                         "authors": [{"name": "Harrison, HB"}, {"name": "Harrison, HB"}, {"name": "Weitzel, CE"}],
                         "abstract": "A new  structure.", "documentType": "journal article", "downloadUrl": "",
                         "publisher": "IEEE", "journals": [{"title": null, "identifiers": []}], "arxivId": null}]})))
            }))
            .route("/crossref/10.1%2Fknown", get(|| async {
                Json(json!({"message": {"DOI": "10.1/KNOWN", "title": ["Known by DOI"], "issued": {"date-parts": [[2001, 2, 3]]}}}))
            }))
            .route("/crossref/10.1%2Fodd%3Fq%23f", get(|| async {
                Json(json!({"message": {"DOI": "10.1/ODD?Q#F", "title": ["Odd characters"]}}))
            }))
            .route("/crossref/10.1%2Fgone", get(|| async { (axum::http::StatusCode::NOT_FOUND, "Resource not found.") }))
            .route("/crossref/10.1%2Fmailto", get(|Q(q): Q<Map2<String, String>>| async move {
                let m = q.get("mailto").cloned().unwrap_or("none".into());
                Json(json!({"message": {"DOI": "10.1/MAILTO", "title": [format!("mailto {m}")]}}))
            }))
            .route("/oa/api-keys", axum::routing::post(|Json(b): Json<Value>| async move {
                if b["email"].as_str().is_some_and(|e| e.contains('@')) {
                    (axum::http::StatusCode::OK, Json(json!({"message": "Check your email to activate the key."})))
                } else {
                    (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": "Invalid email."})))
                }
            }))
            .route("/crossref", get(|Q(q): Q<Map2<String, String>>| async move {
                if q["query.bibliographic"].contains("MATCH") {
                    return Json(json!({"message": {"items": [
                        {"DOI": "10.1/other", "title": ["Exactly matching title words"], "issued": {"date-parts": [[1980]]}},
                        {"DOI": "10.1/t", "title": ["Exactly Matching Title Words"], "issued": {"date-parts": [[2001, 5]]}}]}}));
                }
                Json(json!({"message": {"total-results": 7, "items": [
                    {"DOI": "10.1/b", "title": [format!("Crossref hit for {}", q["query.bibliographic"])]}]}}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let b = format!("http://{addr}");
        Bases {
            openalex: format!("{b}/oa"),
            arxiv: format!("{b}/arxiv"),
            crossref: format!("{b}/crossref"),
            core: format!("{b}/core"),
            brave: format!("{b}/brave"),
            uspto: format!("{b}/uspto"),
        }
    }

    fn args(v: Value) -> Args {
        v.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn crossref_gets_the_contact_address_and_openalex_a_key_request() {
        let mut lit = Literature::new(reqwest::Client::new(), mock().await);
        lit.crossref = Spacing::new(Duration::ZERO);
        assert_eq!(lit.crossref_doi("10.1/mailto").await.unwrap().unwrap().title, "mailto none");
        lit.set_crossref_mailto(Some("me+crossref@example.org".into()));
        assert_eq!(
            lit.crossref_doi("10.1/mailto").await.unwrap().unwrap().title,
            "mailto me+crossref@example.org"
        );
        assert_eq!(
            lit.request_openalex_key("me+openalex@example.org").await.as_deref(),
            Ok("Check your email to activate the key")
        );
        assert_eq!(
            lit.request_openalex_key("nobody").await,
            Err("OpenAlex answered HTTP 422: Invalid email".into())
        );
    }

    /// In local mode arXiv is never asked, even when the copy is empty.
    #[tokio::test]
    async fn searches_arxiv_locally_without_asking_arxiv() {
        // Nothing listens on port 9: a request to arXiv would fail, and the test with it.
        let bases = Bases { arxiv: "http://127.0.0.1:9/api/query".into(), ..Bases::default() };
        let lit = Literature::new(reqwest::Client::new(), bases);
        let path = crate::arxiv_local::tests::temp_path("lit");
        let index = std::sync::Arc::new(crate::arxiv_local::ArxivIndex::open(&path));
        lit.set_arxiv_local(Some(index.clone()));
        let cache = crate::cache::ResultCache::new(1 << 20, Duration::from_secs(900));
        let fit = Fitter { max: 100_000, cache: &cache, user_id: 1 };
        let call = |v: Value| {
            let lit = &lit;
            let fit = &fit;
            async move {
                let out = tool(lit, &args(v), fit).await.ok().unwrap();
                serde_json::from_str::<Value>(out.content[0]["text"].as_str().unwrap()).unwrap()
            }
        };

        let v = call(json!({"query": "trench mosfet", "sources": ["arxiv"]})).await;
        let err = v["sources"]["arxiv"]["error"].as_str().unwrap();
        assert!(err.contains("no local copy yet") && err.contains("not sent to arXiv"), "{v}");

        crate::arxiv_local::tests::load_sample(&path);
        let v =
            call(json!({"query": "trench mosfet NOT graphene", "sources": ["arxiv"], "before": "2010-01-01"})).await;
        assert_eq!(v["count"], json!(1), "{v}");
        let w = &v["results"][0];
        assert_eq!(
            (w["arxiv"].clone(), w["date"].clone()),
            (json!("cond-mat/0501001"), json!("2005-01-01"))
        );
        assert_eq!(w["link"], json!("https://arxiv.org/abs/cond-mat/0501001"));
        assert_eq!(w["doi"], json!("10.1000/xyz"));
        let local = &v["sources"]["arxiv"]["local_copy"];
        assert_eq!(local["papers"], json!(2), "{v}");
        assert_eq!(v["sources"]["arxiv"]["total"], json!(1));
        assert!(
            call(json!({"query": "trench", "sources": ["arxiv"], "before": "2005-01-01"})).await
                ["count"]
                == json!(0)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn searches_merges_and_falls_back() {
        let mut lit = Literature::new(reqwest::Client::new(), mock().await);
        lit.arxiv = std::sync::Arc::new(Spacing::new(Duration::ZERO));
        lit.crossref = Spacing::new(Duration::ZERO);
        let cache = crate::cache::ResultCache::new(1 << 20, Duration::from_secs(900));
        let fit = Fitter { max: 100_000, cache: &cache, user_id: 1 };
        let call = |v: Value| {
            let lit = &lit;
            let fit = &fit;
            async move {
                let out = tool(lit, &args(v), fit).await.ok().unwrap();
                serde_json::from_str::<Value>(out.content[0]["text"].as_str().unwrap()).unwrap()
            }
        };

        let v = call(json!({"query": "trench mosfet", "before": "2010-01-01"})).await;
        assert_eq!(v["count"], json!(3), "{v}");
        assert!(
            v["results"][0]["title"].as_str().unwrap().ends_with("to_publication_date:2009-12-31"),
            "{v}"
        );
        assert_eq!(v["results"][1]["arxiv"], json!("2410.07680"));
        let oa = &v["sources"]["openalex"];
        assert_eq!(
            (oa["total"].clone(), oa["budget"]["left_usd"].clone()),
            (json!(2309), json!(0.097)),
            "{v}"
        );
        assert!(oa["budget"]["key"].as_str().unwrap().starts_with("none"));
        assert!(v["sources"].get("crossref").is_none(), "not asked by default");
        assert!(v["sources"]["arxiv"].get("note").is_none(), "{v}");
        assert_eq!(
            call(json!({"query": "trench mosfet", "before": "2010-01-01"})).await["from_cache"],
            json!(true)
        );

        // OpenAlex out of budget: Crossref instead, and the answer is not kept.
        let q = json!({"query": "broke \"silicon carbide\" NOT graphene", "sources": ["openalex"], "abstracts": false});
        let v = call(q.clone()).await;
        let oa = &v["sources"]["openalex"];
        assert!(oa["error"].as_str().unwrap().contains("HTTP 429: Daily budget exhausted"), "{v}");
        assert_eq!(
            (oa["fallback"].clone(), oa["budget"]["left_usd"].clone()),
            (json!("crossref"), json!(0.0))
        );
        assert_eq!(
            v["results"][0]["title"],
            json!("Crossref hit for broke silicon carbide"),
            "{v}"
        );
        assert!(call(q).await.get("from_cache").is_none());

        // Non-patent citations: by DOI, by title, or not at all.
        let r = lit.resolve_citation("X: \"Known\", 2001, DOI: 10.1/known").await;
        assert_eq!(
            (r["match"].clone(), r["doi"].clone(), r["date"].clone()),
            (json!("doi"), json!("10.1/KNOWN"), json!("2001-02-03"))
        );
        // A DOI with `?` and `#` stays one path segment: not a query, nor a fragment.
        assert_eq!(
            lit.crossref_doi("10.1/odd?q#f").await.unwrap().unwrap().title,
            "Odd characters"
        );
        let r = lit
            .resolve_citation("X: \"EXACTLY MATCHING TITLE WORDS\", MATCH, 2001, DOI: 10.1/gone")
            .await;
        assert_eq!(
            (r["match"].clone(), r["doi"].clone()),
            (json!("title"), json!("10.1/t")),
            "{r}"
        );
        let r = lit.resolve_citation("X: \"Some other title here\", 2001").await;
        assert!(r["unresolved"].as_str().unwrap().contains("from 2001"), "{r}");
        assert!(lit.resolve_citation("ANONYMOUS: datasheet").await["unresolved"].is_string());

        for bad in [
            json!({}),
            json!({"query": "  "}),
            json!({"query": "NOT OR"}),
            json!({"query": "x", "limit": 26}),
            json!({"query": "x", "sources": ["scholar"]}),
            json!({"query": "x", "before": "last year"}),
            json!({"query": "a\nb"}),
        ] {
            assert!(tool(&lit, &args(bad.clone()), &fit).await.is_err(), "{bad}");
        }
    }
}
