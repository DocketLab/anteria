//! `web_search`: a web search through this server, for grey literature (product pages,
//! datasheets, manuals, application notes) as prior art.
//!
//! MCP clients usually have a web search of their own. This one exists for confidentiality: the
//! query goes from this server to one provider, under the server's key and contract, not tied to
//! the individual user, and the admin grants the tool per user like any other.
//!
//! The provider is the **Brave Search API** (`api.search.brave.com/res/v1/web/search`), its own
//! index, billed per request (about $5 per 1,000, with $5 of free credit a month). Its privacy
//! notice says query logs are kept up to 90 days for billing and troubleshooting, and offers Zero
//! Data Retention to enterprise clients. Without a key (admin Services page) the tool answers with an
//! error and sends nothing.
//!
//! Brave dates a page by its `page_age` (published or last modified, as the page says): a hint,
//! not evidence. The tool says so and points to `date_online_content`.

use crate::tools::{bad, s, Args, Fitter, ToolError, ToolOutput};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// Brave refuses longer queries (400 characters, 50 words).
const MAX_QUERY: usize = 400;
/// See [`MAX_QUERY`].
const MAX_WORDS: usize = 50;
/// How long an answer is kept, so that a repeated search costs no request.
const CACHE_TTL: Duration = Duration::from_secs(3600);
/// The most answers kept; past it, the cache is emptied.
const CACHE_MAX: usize = 300;

/// Brave's quotas as its last answer gave them (`X-RateLimit-*`, one value per window: the
/// per-second burst limit, then the monthly quota, 0 meaning unlimited).
#[derive(Clone, Debug, PartialEq)]
pub struct WebLimit {
    /// Requests left in the monthly quota.
    pub month_left: Option<u64>,
    /// The monthly quota; `None` when Brave reports none (0).
    pub month_of: Option<u64>,
    /// Seconds until the monthly window resets, as seen at `seen_at`.
    pub month_resets_in: Option<i64>,
    /// When these values were seen, in Unix seconds.
    pub seen_at: i64,
}

/// The `web_search` client: the Brave key, the pacing and a cache of recent answers.
pub struct WebSearch {
    /// Shared HTTP client (timeouts set by the caller).
    http: reqwest::Client,
    /// Brave's API base URL (replaced in tests).
    base: String,
    /// The Brave key from the Services page, if any.
    key: RwLock<Option<String>>,
    /// Brave's quotas from its last answer.
    limit: Mutex<Option<WebLimit>>,
    /// Answers by request (query, cut-off, count, offset), with when they were stored.
    cache: Mutex<HashMap<String, (Instant, Value)>>,
    /// Brave's free and lowest plans allow one request a second.
    next: tokio::sync::Mutex<Instant>,
    /// The time between two requests (see `next`).
    gap: Duration,
}

impl WebSearch {
    /// A client without a key, until the admin enters one.
    pub fn new(http: reqwest::Client, base: String) -> Self {
        WebSearch {
            http,
            base,
            key: RwLock::default(),
            limit: Mutex::default(),
            cache: Mutex::default(),
            next: tokio::sync::Mutex::new(Instant::now()),
            gap: Duration::from_millis(1100),
        }
    }

    /// Replace the key (`None` removes it). The quotas and the cached answers belonged to the old key
    /// and are forgotten.
    pub fn set_key(&self, key: Option<String>) {
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = key;
        *self.limit.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Whether a key is set.
    pub fn has_key(&self) -> bool {
        self.key.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Brave's quotas from its last answer, if it gave them.
    pub fn limit(&self) -> Option<WebLimit> {
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    fn unpaced(mut self) -> Self {
        self.gap = Duration::ZERO;
        self
    }

    /// Wait until a request may be sent, and book the next slot.
    async fn pace(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }

    /// One request to Brave: the JSON answer, or why there is none.
    async fn get(&self, key: &str, query: &[(&str, String)]) -> Result<Value, String> {
        let r = self.get_unrecorded(key, query).await;
        crate::health::record(
            crate::tools::BRAVE.name,
            r.as_ref().map(|_| ()).map_err(String::as_str),
        );
        r
    }

    /// [`WebSearch::get`] without recording the outcome on the Services page.
    async fn get_unrecorded(&self, key: &str, query: &[(&str, String)]) -> Result<Value, String> {
        self.pace().await;
        let resp = self
            .http
            .get(format!("{}/web/search", self.base))
            .query(query)
            .header("X-Subscription-Token", key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "Brave gave no answer within 30 s".to_string()
                } else {
                    format!("Brave could not be reached ({})", e.without_url())
                }
            })?;
        let status = resp.status();
        self.note_limit(resp.headers());
        let body = crate::http::text(crate::tools::BRAVE.name, resp, crate::http::API_MAX)
            .await
            .map_err(|e| format!("Brave's {e}"))?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if !status.is_success() {
            let detail = v
                .pointer("/error/detail")
                .and_then(Value::as_str)
                .map(|d| {
                    format!(": {}", d.chars().take(200).collect::<String>().trim_end_matches('.'))
                })
                .unwrap_or_default();
            // An invalid key comes back as 422 with a SUBSCRIPTION_TOKEN_INVALID code.
            let code = v.pointer("/error/code").and_then(Value::as_str).unwrap_or("");
            let what = match status.as_u16() {
                _ if code.contains("TOKEN") => "refused the key",
                401 | 403 => "refused the key",
                402 => "wants payment (credit used up)",
                429 => "refused the request (rate limit or monthly quota)",
                _ => "answered with an error",
            };
            return Err(format!("Brave {what}, HTTP {}{detail}", status.as_u16()));
        }
        if v.is_null() {
            return Err("Brave answered something that is not JSON".into());
        }
        Ok(v)
    }

    /// Read Brave's quota headers into [`WebSearch::limit`].
    fn note_limit(&self, h: &reqwest::header::HeaderMap) {
        // "1, 15000": the per-second window first, the monthly one second.
        let second = |k: &str| -> Option<i64> {
            h.get(k)?.to_str().ok()?.split(',').nth(1).and_then(|v| v.trim().parse::<i64>().ok())
        };
        let (left, of) = (second("x-ratelimit-remaining"), second("x-ratelimit-limit"));
        if left.is_none() && of.is_none() {
            return;
        }
        *self.limit.lock().unwrap_or_else(|e| e.into_inner()) = Some(WebLimit {
            month_left: left.map(|n| n.max(0) as u64),
            // 0 stands for no monthly quota.
            month_of: of.filter(|n| *n > 0).map(|n| n as u64),
            month_resets_in: second("x-ratelimit-reset"),
            seen_at: chrono::Utc::now().timestamp(),
        });
    }

    /// Check a key with a one-result search (Brave bills it as one request): Ok with its quotas.
    pub async fn test_key(&self, key: &str) -> Result<String, String> {
        self.get(key, &[("q", "patent".to_string()), ("count", "1".to_string())]).await?;
        Ok(match self.limit().and_then(|l| l.month_of) {
            Some(n) => format!("{n} requests a month"),
            None => "no monthly quota reported".to_string(),
        })
    }
}

/// Brave marks the query terms in titles and snippets with `<strong>`; keep the text.
fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One Brave result made compact: title, URL, site, page date and snippets without markup.
/// `None` for a result without a URL.
fn parse_result(r: &Value) -> Option<Value> {
    let url = r.get("url").and_then(Value::as_str)?;
    let mut m = Map::new();
    m.insert("title".into(), json!(plain(r.get("title").and_then(Value::as_str).unwrap_or(""))));
    m.insert("url".into(), json!(url));
    if let Some(site) =
        r.pointer("/profile/name").or(r.pointer("/meta_url/hostname")).and_then(Value::as_str)
    {
        m.insert("site".into(), json!(site));
    }
    // The date only: Brave gives "2019-03-12T00:00:00".
    if let Some(d) = r.get("page_age").and_then(Value::as_str).and_then(|d| d.get(..10)) {
        m.insert("page_date".into(), json!(d));
    }
    if let Some(d) =
        r.get("description").and_then(Value::as_str).map(plain).filter(|d| !d.is_empty())
    {
        m.insert("snippet".into(), json!(d));
    }
    let extra: Vec<String> = r
        .get("extra_snippets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(plain)
        .collect();
    if !extra.is_empty() {
        m.insert("more_snippets".into(), json!(extra));
    }
    Some(Value::Object(m))
}

/// "YYYY-MM-DD" or "YYYYMMDD" to "YYYY-MM-DD".
fn parse_before(v: &str) -> Result<chrono::NaiveDate, ToolError> {
    let v = v.trim();
    chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(v, "%Y%m%d"))
        .map_err(|_| bad("'before' must be a date such as '2010-01-01'"))
}

/// The whole-number argument `k`, in `range`, or `default` when absent.
fn int_arg(
    a: &Args,
    k: &str,
    range: std::ops::RangeInclusive<u64>,
    default: u64,
) -> Result<u64, ToolError> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().filter(|n| range.contains(n)).ok_or_else(|| {
            bad(format!("'{k}' must be a whole number from {} to {}", range.start(), range.end()))
        }),
    }
}

// ----- the tool ------------------------------------------------------------------------

/// `web_search`: checks the arguments, then answers from the cache or asks Brave and keeps the
/// answer (see the module docs).
pub async fn tool(web: &WebSearch, a: &Args, fit: &Fitter<'_>) -> Result<ToolOutput, ToolError> {
    let text = s(a, "query")?
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| bad("'query' is required"))?;
    if text.chars().count() > MAX_QUERY || text.split_whitespace().count() > MAX_WORDS {
        return Err(bad(format!(
            "'query' must be at most {MAX_QUERY} characters and {MAX_WORDS} words"
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(bad("'query' must be one line of text"));
    }
    let before = s(a, "before")?.map(parse_before).transpose()?;
    let count = int_arg(a, "count", 1..=20, 10)?;
    let offset = int_arg(a, "offset", 0..=9, 0)?;
    let Some(key) = web.key.read().unwrap_or_else(|e| e.into_inner()).clone() else {
        return Err(ToolError::Unavailable(
            "Web search is not set up on this server: the admin adds a Brave Search API key on the Services page. \
             Nothing was sent."
                .into(),
        ));
    };

    let cache_key = format!("{text}\n{before:?}\n{count}\n{offset}");
    let hit = web
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
        .filter(|(at, _)| at.elapsed() < CACHE_TTL)
        .map(|(_, v)| v.clone());
    if let Some(mut v) = hit {
        v["from_cache"] = json!(true);
        return Ok(ToolOutput::text(fit.json(v), 0));
    }

    let mut query = vec![
        ("q", text.to_string()),
        ("count", count.to_string()),
        ("offset", offset.to_string()),
        ("result_filter", "web".to_string()),
        ("text_decorations", "false".to_string()),
    ];
    if let Some(b) = before {
        let last = b.pred_opt().unwrap_or(b);
        query.push(("freshness", format!("1990-01-01to{}", last.format("%Y-%m-%d"))));
    }
    crate::progress::report("Searching the web (Brave)".to_string());
    let v = web.get(&key, &query).await.map_err(ToolError::Unavailable)?;
    let results: Vec<Value> = v
        .pointer("/web/results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_result)
        .collect();

    let mut out = Map::new();
    out.insert("query".into(), json!(text));
    if let Some(b) = before {
        out.insert("before".into(), json!(b.format("%Y-%m-%d").to_string()));
    }
    out.insert("count".into(), json!(results.len()));
    out.insert("results".into(), Value::Array(results));
    if let Some(more) = v.pointer("/query/more_results_available").and_then(Value::as_bool) {
        out.insert("more_results".into(), json!(more));
    }
    out.insert(
        "dates".into(),
        json!(
            "page_date is Brave's date for the page (published or last modified, as the page states it), \
             a hint only; 'before' filters on it. To show when a page was online, use date_online_content."
        ),
    );
    if let Some(l) = web.limit() {
        let mut q = Map::new();
        if let Some(n) = l.month_left {
            q.insert("month_left".into(), json!(n));
        }
        if let Some(n) = l.month_of {
            q.insert("month_of".into(), json!(n));
        }
        if let Some(r) = l.month_resets_in {
            q.insert("resets_in_s".into(), json!(r));
        }
        if !q.is_empty() {
            out.insert("quota".into(), Value::Object(q));
        }
    }
    let v = Value::Object(out);
    {
        let mut cache = web.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_MAX {
            if let Some(oldest) =
                cache.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(cache_key, (Instant::now(), v.clone()));
    }
    Ok(ToolOutput::text(fit.json(v), 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query as Q, http::HeaderMap, routing::get, Json, Router};
    use std::collections::HashMap as Map2;

    async fn mock() -> String {
        let app = Router::new().route(
            "/web/search",
            get(|Q(q): Q<Map2<String, String>>, h: HeaderMap| async move {
                let quota = [("x-ratelimit-limit", "1, 2000"), ("x-ratelimit-remaining", "0, 1987"),
                    ("x-ratelimit-reset", "1, 864000")];
                if h.get("x-subscription-token").is_none_or(|k| k != "good") {
                    return (axum::http::StatusCode::UNAUTHORIZED, quota,
                        Json(json!({"error": {"code": "SUBSCRIPTION_TOKEN_INVALID", "detail": "The provided subscription token is invalid."}})));
                }
                (axum::http::StatusCode::OK, quota, Json(json!({
                    "query": {"original": q["q"], "more_results_available": true},
                    "web": {"results": [
                        {"title": "IRF540 <strong>datasheet</strong>", "url": "https://example.com/irf540.pdf",
                         "description": "N-channel &amp; power MOSFET, freshness: ".to_string() + q.get("freshness").map(String::as_str).unwrap_or("none"),
                         "page_age": "2003-05-01T00:00:00", "profile": {"name": "Example"},
                         "extra_snippets": ["Rds(on) <strong>44</strong> mΩ"]},
                        {"title": "No date", "url": "https://example.org/", "meta_url": {"hostname": "example.org"}},
                        {"title": "No address"}
                    ]}
                })))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn args(v: Value) -> Args {
        v.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn searches_with_a_key_only() {
        let web = WebSearch::new(reqwest::Client::new(), mock().await).unpaced();
        let cache = crate::cache::ResultCache::new(1 << 20, Duration::from_secs(900));
        let fit = Fitter { max: 100_000, cache: &cache, user_id: 1 };
        let call = |v: Value| {
            let (web, fit) = (&web, &fit);
            async move {
                tool(web, &args(v), fit).await.map(|out| {
                    serde_json::from_str::<Value>(out.content[0]["text"].as_str().unwrap()).unwrap()
                })
            }
        };

        // No key: refused before anything is sent.
        assert!(call(json!({"query": "irf540 datasheet"})).await.is_err());
        assert!(web.test_key("bad").await.unwrap_err().contains("refused the key"));
        assert_eq!(web.test_key("good").await.unwrap(), "2000 requests a month");
        web.set_key(Some("good".into()));

        let v =
            call(json!({"query": "irf540 datasheet", "before": "2005-01-01"})).await.ok().unwrap();
        assert_eq!(v["count"], json!(2), "{v}");
        let r = &v["results"][0];
        assert_eq!(r["title"], json!("IRF540 datasheet"));
        assert_eq!(
            r["snippet"],
            json!("N-channel & power MOSFET, freshness: 1990-01-01to2004-12-31")
        );
        assert_eq!(
            (r["page_date"].clone(), r["site"].clone()),
            (json!("2003-05-01"), json!("Example"))
        );
        assert_eq!(r["more_snippets"], json!(["Rds(on) 44 mΩ"]));
        assert_eq!(v["results"][1]["site"], json!("example.org"));
        assert!(v["results"][1].get("page_date").is_none());
        assert_eq!(
            v["quota"],
            json!({"month_left": 1987, "month_of": 2000, "resets_in_s": 864000})
        );
        assert_eq!(v["more_results"], json!(true));
        let again =
            call(json!({"query": "irf540 datasheet", "before": "2005-01-01"})).await.ok().unwrap();
        assert_eq!(again["from_cache"], json!(true));

        for bad in [
            json!({}),
            json!({"query": "  "}),
            json!({"query": "x", "count": 21}),
            json!({"query": "x", "offset": 10}),
            json!({"query": "x", "before": "soon"}),
            json!({"query": "a\nb"}),
            json!({"query": "w ".repeat(51)}),
        ] {
            assert!(call(bad.clone()).await.is_err(), "{bad}");
        }
    }
}
