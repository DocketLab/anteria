//! Client for the EPO Open Patent Services REST API (v3.2).
//!
//! Handles the OAuth2 client-credentials token (≈20 min lifetime), records the fair-use
//! headers OPS returns with every response (`X-Throttling-Control`, quota headers), refuses to
//! call a service while OPS has it suspended ("black" traffic light), and paces requests to stay
//! under the per-service request limits OPS announces (see [`Pacer`]).

use crate::progress::HEARTBEAT;
use crate::queue::FairQueue;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::{header, Method, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Throttling buckets as named by OPS in `X-Throttling-Control`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// Bibliographic data, full text, family members as data (`published-data`).
    Retrieval,
    /// `published-data/search` and the Register search.
    Search,
    /// INPADOC families and legal events.
    Inpadoc,
    /// Page images.
    Images,
    /// Everything else (classification, number conversion, Register retrieval).
    Other,
}

impl Service {
    /// The bucket's name in `X-Throttling-Control`.
    pub fn as_str(self) -> &'static str {
        match self {
            Service::Retrieval => "retrieval",
            Service::Search => "search",
            Service::Inpadoc => "inpadoc",
            Service::Images => "images",
            Service::Other => "other",
        }
    }
}

/// One bucket's traffic light from `X-Throttling-Control`.
#[derive(Clone, Debug)]
pub struct ServiceLight {
    /// The bucket, e.g. `search`.
    pub name: String,
    /// `green`, `yellow`, `red` or `black` (suspended).
    pub color: String,
    /// Requests per minute OPS allows in this bucket now.
    pub limit: i64,
}

/// A parsed `X-Throttling-Control` header.
#[derive(Clone, Debug)]
pub struct Throttling {
    /// The overall state: `idle`, `busy` or `overloaded`.
    pub state: String,
    /// Each bucket's light.
    pub services: Vec<ServiceLight>,
}

/// Parse e.g. `idle (retrieval=green:200, search=yellow:20, inpadoc=red:30, images=green:200, other=green:1000)`.
pub fn parse_throttling(h: &str) -> Option<Throttling> {
    let h = h.trim();
    let open = h.find('(')?;
    let close = h.rfind(')')?;
    let state = h[..open].trim().to_string();
    let services = h[open + 1..close]
        .split(',')
        .filter_map(|part| {
            let (name, rest) = part.trim().split_once('=')?;
            let (color, limit) = rest.split_once(':')?;
            Some(ServiceLight {
                name: name.trim().to_string(),
                color: color.trim().to_string(),
                limit: limit.trim().parse().ok()?,
            })
        })
        .collect();
    Some(Throttling { state, services })
}

/// Keeps this server under the per-service request limits OPS announces.
///
/// OPS's `X-Throttling-Control` header gives, per service (retrieval, search, inpadoc, images,
/// other), the number of requests allowed over a 60-second window, and lowers it when OPS is busy.
/// Exceeding it gets requests refused and the service suspended for minutes. OPS runs many
/// instances that report independently, and its documentation asks clients to "moderate your
/// usage of the service over a 60 second window, according to the most negative response data
/// received". So, per service, the pacer:
///
/// - remembers when each request was sent during the last 60 s, and every limit OPS reported in
///   that time;
/// - allows [`PACE_SHARE`] of the lowest of those limits (or of [`default_limit`] before OPS
///   has reported one), at least 1;
/// - when that budget is used up, holds the call until a slot frees up, at most [`max_hold`];
///   a longer wait returns [`OpsError::Paced`] with the time to retry.
///
/// The limits apply to the OPS consumer key, so one pacer serves all users of the server. Calls
/// waiting for a service's slots line up in a [`FairQueue`]: users take turns, so one user's
/// burst of requests does not hold up the others. A waiting call tells the client how long it
/// expects to wait (see `crate::progress`).
#[derive(Default)]
pub struct Pacer {
    /// Per bucket: what was sent and the limits OPS announced, over the last [`PACE_WINDOW`].
    services: Mutex<HashMap<String, PaceWindow>>,
    /// Per bucket, the waiting line, so that calls are served fairly across users.
    lines: Mutex<HashMap<&'static str, Arc<FairQueue>>>,
}

/// One bucket's sliding window.
#[derive(Default)]
struct PaceWindow {
    /// When each request of the last window was sent.
    sent: VecDeque<Instant>,
    /// Each per-minute limit OPS announced in the last window, with when; the lowest applies.
    limits: VecDeque<(Instant, i64)>,
}

/// The window over which requests are counted against a per-minute limit.
const PACE_WINDOW: Duration = Duration::from_secs(60);
/// Share of the announced limit used, leaving room for other instances' views and for retries.
pub const PACE_SHARE: f64 = 0.8;
/// The longest a call waits for a slot when its client gets no progress messages (a plain JSON
/// response), so that the client does not give up on a silent request.
pub const MAX_HOLD: Duration = Duration::from_secs(30);
/// The longest a call waits for a slot when its client gets progress messages every
/// `progress::HEARTBEAT`: a whole pacing window and a little more, so that a slot of a full window
/// can always be waited for. With [`MAX_HOLD`] alone, a call sent right after a burst (the next
/// slot about 50 s away) was refused and the client had to wait as long before retrying.
pub const MAX_HOLD_STREAMING: Duration = Duration::from_secs(65);

/// How long the current call may wait for a slot: [`MAX_HOLD_STREAMING`] when its client gets
/// progress messages, else [`MAX_HOLD`].
pub fn max_hold() -> Duration {
    if crate::progress::listening() {
        MAX_HOLD_STREAMING
    } else {
        MAX_HOLD
    }
}

/// Limits assumed before OPS has reported any: its "busy" values from the OPS documentation.
pub fn default_limit(service: &str) -> i64 {
    match service {
        "retrieval" | "images" => 100,
        "search" => 15,
        "inpadoc" => 45,
        _ => 1000,
    }
}

impl Pacer {
    /// Record the limits from an `X-Throttling-Control` header.
    pub fn observe(&self, t: &Throttling, now: Instant) {
        let mut services = self.services.lock().unwrap_or_else(|e| e.into_inner());
        for light in &t.services {
            let w = services.entry(light.name.clone()).or_default();
            w.limits.push_back((now, light.limit));
            // Pruned here too: every response reports every service, and a service this server
            // rarely calls would otherwise keep each report forever.
            Self::prune_limits(w, now);
        }
    }

    /// Forget limits older than the window, keeping the latest as the best estimate.
    fn prune_limits(w: &mut PaceWindow, now: Instant) {
        while w.limits.len() > 1
            && w.limits.front().is_some_and(|(t, _)| now.duration_since(*t) >= PACE_WINDOW)
        {
            w.limits.pop_front();
        }
    }

    /// The per-minute budget for `service` now.
    fn budget(w: &PaceWindow, service: &str) -> usize {
        let limit =
            w.limits.iter().map(|(_, l)| *l).min().unwrap_or_else(|| default_limit(service));
        ((limit.max(0) as f64 * PACE_SHARE).floor() as usize).max(1)
    }

    /// `service`'s window at `now`, with requests and limits older than a minute forgotten.
    fn window<'a>(
        services: &'a mut HashMap<String, PaceWindow>,
        service: &str,
        now: Instant,
    ) -> &'a mut PaceWindow {
        let w = services.entry(service.to_string()).or_default();
        while w.sent.front().is_some_and(|t| now.duration_since(*t) >= PACE_WINDOW) {
            w.sent.pop_front();
        }
        Self::prune_limits(w, now);
        w
    }

    /// Take a slot for `service` at `now`, or say how long until one frees up.
    pub fn try_acquire(&self, service: &str, now: Instant) -> Result<(), (Duration, usize)> {
        let mut services = self.services.lock().unwrap_or_else(|e| e.into_inner());
        let w = Self::window(&mut services, service, now);
        let budget = Self::budget(w, service);
        if w.sent.len() < budget {
            w.sent.push_back(now);
            return Ok(());
        }
        // `budget` is at least 1 and `sent` holds at least `budget` entries here, so this is in range.
        let oldest = w.sent[w.sent.len() - budget];
        Err(((oldest + PACE_WINDOW).saturating_duration_since(now), budget))
    }

    /// Roughly how long until the slot of the caller with `ahead` callers before it frees up,
    /// and the per-minute budget. Assumes the callers ahead take their slots as soon as they free.
    fn eta(&self, service: &str, ahead: usize, now: Instant) -> (Duration, usize) {
        let mut services = self.services.lock().unwrap_or_else(|e| e.into_inner());
        let w = Self::window(&mut services, service, now);
        let budget = Self::budget(w, service);
        let sent = w.sent.len();
        let free = budget.saturating_sub(sent);
        if ahead < free {
            return (Duration::ZERO, budget);
        }
        // Slots free up as the requests in the window turn a minute old, the oldest first; the
        // ones after those go to requests sent from now on, a minute after them.
        let n = sent.saturating_sub(budget) + (ahead - free);
        let at = match w.sent.get(n) {
            Some(t) => *t + PACE_WINDOW,
            None => now + PACE_WINDOW * (1 + ((n - sent) / budget) as u32),
        };
        (at.saturating_duration_since(now), budget)
    }

    /// `service`'s pacing now, without taking a slot: the per-minute budget, the requests sent in
    /// the last minute, how long until a slot is free (zero when one is) and the calls waiting.
    pub fn snapshot(&self, service: &'static str, now: Instant) -> PaceSnapshot {
        let (next_slot, budget) = self.eta(service, 0, now);
        let sent = {
            let mut services = self.services.lock().unwrap_or_else(|e| e.into_inner());
            Self::window(&mut services, service, now).sent.len()
        };
        PaceSnapshot { budget, sent, next_slot, waiting: self.line(service).len() }
    }

    /// The waiting line of `service`.
    fn line(&self, service: &'static str) -> Arc<FairQueue> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).entry(service).or_default().clone()
    }

    /// Wait for a slot for `service`, in turn with other users' calls, up to [`max_hold`]. Returns
    /// how long the call waited and the per-minute budget it waited under (zero and the current
    /// budget when a slot was free).
    pub async fn acquire(&self, service: &'static str) -> Result<(Duration, usize), OpsError> {
        let line = self.line(service);
        let mut place = line.join(crate::progress::user_id());
        let started = Instant::now();
        let hold = max_hold();
        let mut reported: Option<Instant> = None;
        let mut budget = 0;
        loop {
            let changed = line.changed();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let now = Instant::now();
            if place.try_serve(|| self.try_acquire(service, now).is_ok()) {
                if budget == 0 {
                    budget = self.eta(service, 0, now).1;
                }
                return Ok((started.elapsed(), budget));
            }
            let ahead = place.ahead();
            let (wait, per_minute) = self.eta(service, ahead, now);
            budget = per_minute;
            if started.elapsed() + wait > hold {
                return Err(OpsError::Paced {
                    service,
                    per_minute,
                    retry_after: wait.as_secs().max(1),
                });
            }
            if reported.is_none_or(|t| now.duration_since(t) >= HEARTBEAT) {
                reported = Some(now);
                tracing::info!(
                    service,
                    wait_ms = wait.as_millis() as u64,
                    per_minute,
                    ahead,
                    "pacing OPS request"
                );
                let queue = match ahead {
                    0 => String::new(),
                    1 => ", 1 request ahead".into(),
                    n => format!(", {n} requests ahead"),
                };
                crate::progress::report(format!(
                    "Waiting for an OPS '{service}' slot (this server may send about {per_minute} per minute{queue}): \
                     about {} s.",
                    wait.as_secs_f64().ceil().max(1.0)
                ));
            }
            // The head sleeps until its slot frees; the others until the line moves.
            let nap = if ahead == 0 {
                (wait + Duration::from_millis(20)).min(HEARTBEAT)
            } else {
                HEARTBEAT
            };
            tokio::select! {
                _ = tokio::time::sleep(nap) => {}
                _ = &mut changed => {}
            }
        }
    }
}

/// One service's pacing at a moment (see [`Pacer::snapshot`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaceSnapshot {
    /// Requests allowed in the current window (the announced limit times [`PACE_SHARE`]).
    pub budget: usize,
    /// Requests sent in the window.
    pub sent: usize,
    /// How long until a slot frees up (zero when one is free).
    pub next_slot: Duration,
    /// Calls waiting in line.
    pub waiting: usize,
}

/// The throttle buckets of OPS, in the order the admin dashboard shows them.
pub const SERVICES: [&str; 5] = ["search", "retrieval", "inpadoc", "images", "other"];

/// Snapshot of what OPS last told us about fair use. Shown on the admin dashboard.
#[derive(Clone, Debug, Default)]
pub struct OpsStatus {
    /// The last `X-Throttling-Control` seen.
    pub throttling: Option<Throttling>,
    /// When it was seen, in Unix seconds.
    pub throttling_at: Option<i64>,
    /// Bytes used in the rolling hour (`X-IndividualQuotaPerHour-Used`).
    pub hour_used: Option<i64>,
    /// Bytes used this week (`X-RegisteredQuotaPerWeek-Used`).
    pub week_used: Option<i64>,
    /// Bytes used this week from the paying quota (`X-RegisteredPayingQuotaPerWeek-Used`).
    pub paying_week_used: Option<i64>,
    /// When the quota headers were seen, in Unix seconds.
    pub quota_at: Option<i64>,
    /// The last quota rejection (`X-Rejection-Reason`), with when.
    pub last_rejection: Option<(i64, String)>,
    /// The last error of any kind, with when.
    pub last_error: Option<(i64, String)>,
    /// Service name -> unix time until which OPS suspended it.
    pub suspended_until: HashMap<String, i64>,
    /// Requests sent since the start (or the last reset).
    pub requests: u64,
    /// Bytes received since the start (or the last reset).
    pub bytes: u64,
    /// When an admin last reset `requests`, `bytes` and `last_error`; `None` since the start.
    pub counted_since: Option<i64>,
    /// Seconds left on the current access token.
    pub token_expires_in: Option<u64>,
    /// When OPS last answered a request successfully.
    pub last_ok: Option<i64>,
}

/// Why an OPS request failed.
#[derive(Debug)]
pub enum OpsError {
    /// OPS put this service on "black"; retry after the given number of seconds.
    Suspended {
        /// The bucket's name.
        service: &'static str,
        /// Seconds until OPS lifts the suspension.
        retry_after: i64,
    },
    /// Fair-use quota exhausted (`X-Rejection-Reason`).
    QuotaRejected(String),
    /// The caller's daily limit of calls is reached: the request was not sent.
    DailyLimit(String),
    /// OPS answered with an error status.
    Api {
        /// HTTP status.
        status: u16,
        /// OPS's error code (e.g. `SERVER.EntityNotFound`), when it gives one.
        code: Option<String>,
        /// The message, OPS's own when it gives one.
        message: String,
    },
    /// The access token could not be obtained (wrong credentials, OAuth error).
    Auth(String),
    /// OPS could not be reached, or the answer could not be read.
    Transport(String),
    /// No consumer key/secret has been entered in the admin settings yet.
    NotConfigured,
    /// This server's own pacing: the service's per-minute allowance is used up for longer than
    /// it is worth holding the call.
    Paced {
        /// The bucket's name.
        service: &'static str,
        /// The per-minute budget the call waited under.
        per_minute: usize,
        /// Seconds until a slot frees up.
        retry_after: u64,
    },
}

impl fmt::Display for OpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpsError::Suspended { service, retry_after } => write!(
                f,
                "OPS has temporarily suspended the '{service}' service for this server (fair-use throttling). Retry in about {retry_after} s."
            ),
            OpsError::QuotaRejected(r) => write!(f, "OPS rejected the request: fair-use quota exhausted ({r})."),
            OpsError::DailyLimit(m) => f.write_str(m),
            OpsError::Api { status, code, message } => match code {
                Some(c) => write!(f, "OPS error {status} {c}: {message}"),
                None => write!(f, "OPS error {status}: {message}"),
            },
            OpsError::Auth(m) => write!(f, "OPS authentication failed: {m}"),
            OpsError::Transport(m) => write!(f, "Could not reach OPS: {m}"),
            OpsError::Paced { service, per_minute, retry_after } => write!(
                f,
                "OPS currently allows this server about {per_minute} '{service}' requests per minute and they are \
                 used up. Retry in about {retry_after} s, and space out requests to this service."
            ),
            OpsError::NotConfigured => write!(
                f,
                "This server has no OPS credentials configured yet. Ask the administrator to enter them on the Services page."
            ),
        }
    }
}

impl std::error::Error for OpsError {}

impl OpsError {
    /// For a refusal that passes with time (this server's pacing, or a suspension by OPS): the
    /// service and the seconds to wait before retrying.
    pub fn retry_after(&self) -> Option<(&'static str, u64)> {
        match self {
            OpsError::Paced { service, retry_after, .. } => Some((service, (*retry_after).max(1))),
            OpsError::Suspended { service, retry_after } => {
                Some((service, (*retry_after).max(1) as u64))
            }
            _ => None,
        }
    }
}

/// One request to OPS.
pub struct OpsRequest {
    /// GET for most services; POST for bulk number lists and the search with a large query.
    pub method: Method,
    /// Path below `/rest-services/`, already percent-encoded where needed.
    pub path: String,
    /// Query string parameters, not yet encoded.
    pub query: Vec<(&'static str, String)>,
    /// Plain-text body for POST requests (numbers separated by newlines).
    pub body: Option<String>,
    /// The `Accept` header: JSON when OPS offers it, else XML or an image type.
    pub accept: &'static str,
    /// The throttling bucket it counts against, for pacing and suspensions.
    pub service: Service,
}

/// An OPS answer.
pub struct OpsResponse {
    /// Its `Content-Type`.
    pub content_type: String,
    /// Its body.
    pub body: Vec<u8>,
    /// How long this server's pacing held the request, when it held it a second or more.
    pub paced: Option<PaceInfo>,
}

/// A wait for this server's pacing, as reported in a tool result's `paced` member.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaceInfo {
    /// The bucket.
    pub service: &'static str,
    /// How long the request was held.
    pub waited: Duration,
    /// The per-minute budget the request waited under.
    pub per_minute: usize,
}

impl PaceInfo {
    /// The shortest wait worth reporting.
    pub const NOTABLE: Duration = Duration::from_secs(1);

    /// `{"waited_s": 41, "service": "search", "budget_per_min": 12}`.
    pub fn to_json(self) -> serde_json::Value {
        serde_json::json!({ "waited_s": self.waited.as_secs_f64().round() as u64, "service": self.service,
            "budget_per_min": self.per_minute })
    }

    /// Waits for several requests added up (a batch, a portfolio harvest), under the latest budget.
    pub fn add(total: Option<PaceInfo>, one: Option<PaceInfo>) -> Option<PaceInfo> {
        match (total, one) {
            (Some(t), Some(o)) => Some(PaceInfo { waited: t.waited + o.waited, ..o }),
            (t, o) => t.or(o),
        }
    }
}

/// An OPS access token.
struct Token {
    /// The bearer value.
    value: String,
    /// When to fetch a new one (a minute before OPS's expiry).
    expires: Instant,
}

/// The OAuth answer.
#[derive(Deserialize)]
struct TokenResponse {
    /// The access token.
    access_token: String,
    /// Its lifetime in seconds, as a number or a string.
    #[serde(default)]
    expires_in: Option<serde_json::Value>,
}

/// OPS consumer key and secret (from developers.epo.org → My Apps).
#[derive(Clone, serde::Serialize, Deserialize)]
pub struct Credentials {
    /// The consumer key.
    pub consumer_key: String,
    /// The consumer secret (never logged: see the `Debug` impl).
    pub consumer_secret: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("consumer_key", &mask(&self.consumer_key))
            .finish_non_exhaustive()
    }
}

/// Show only the first and last characters of a secret-ish value.
pub fn mask(v: &str) -> String {
    let chars: Vec<char> = v.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len().max(4));
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}…{tail}")
}

/// The OPS client, shared by every call (see the module docs).
pub struct OpsClient {
    /// HTTP client with this server's user agent and timeouts.
    http: reqwest::Client,
    /// `ANTERIA_OPS_BASE_URL`, e.g. `https://ops.epo.org/3.2`.
    base: String,
    /// The consumer key and secret from the admin settings, if entered.
    credentials: RwLock<Option<Credentials>>,
    /// The current access token, behind an async lock so that one call fetches a new one for all.
    token: tokio::sync::Mutex<Option<Token>>,
    /// What OPS reported lately, for the dashboard and the tools.
    status: RwLock<OpsStatus>,
    /// This server's pacing of requests per bucket.
    pacer: Pacer,
    /// Log each request with its query (the "Query log" switch under admin Settings).
    log_requests: std::sync::atomic::AtomicBool,
}

/// Characters left unescaped in a path segment. Everything else is percent-encoded.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b',');

/// `s` percent-encoded for a path segment (number lists keep `,` `-` `.` `_`).
pub fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

/// A header's value as text, if it is text.
fn header_str(h: &header::HeaderMap, name: &str) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// A header's value as a whole number.
fn header_i64(h: &header::HeaderMap, name: &str) -> Option<i64> {
    header_str(h, name).and_then(|v| v.trim().parse().ok())
}

/// A back-end failure that the OPS gateway relayed inside a success response, e.g.
/// `{"error":{"message":"Unexpected response from remote server: GET http://<internal host>/…
/// resulted HTTP 404 Not Found","details":{"original":{"code":404,"message":"Invalid or unknown
/// class A61K39/46"}}}}`, possibly after an XML stylesheet line. Keeps the original status and
/// message; the gateway's own message is dropped because it names EPO-internal hosts.
fn relayed_error(text: &str) -> OpsError {
    let json =
        text.find('{').and_then(|i| serde_json::from_str::<serde_json::Value>(&text[i..]).ok());
    let original = json.as_ref().and_then(|v| v.pointer("/error/details/original"));
    let status = original
        .and_then(|o| o.get("code"))
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            let at = text.find("resulted HTTP ")? + "resulted HTTP ".len();
            text.get(at..at + 3)?.parse().ok()
        })
        .unwrap_or(502) as u16;
    let message = original
        .and_then(|o| o.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(|m| m.chars().take(300).collect::<String>())
        .unwrap_or_else(|| format!("the OPS back end failed (HTTP {status})"));
    OpsError::Api { status, code: None, message }
}

/// Pull `<code>`/`<message>` out of an OPS XML error body (namespace prefixes tolerated).
fn extract_tag(body: &str, tag: &str) -> Option<String> {
    let mut rest = body;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let end = rest.find(['>', ' ', '/'])?;
        let name = &rest[..end];
        let local = name.rsplit(':').next().unwrap_or(name);
        if local == tag && rest[end..].starts_with('>') {
            let content = &rest[end + 1..];
            let text = content[..content.find('<').unwrap_or(content.len())].trim();
            return (!text.is_empty()).then(|| text.to_string());
        }
    }
    None
}

impl OpsClient {
    /// A client for `base`, with credentials if they are already known.
    pub fn new(base: String, credentials: Option<Credentials>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base,
            credentials: RwLock::new(credentials),
            token: tokio::sync::Mutex::new(None),
            status: RwLock::new(OpsStatus::default()),
            pacer: Pacer::default(),
            log_requests: Default::default(),
        })
    }

    /// The credentials, if entered.
    pub fn credentials(&self) -> Option<Credentials> {
        self.credentials.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace the credentials at runtime; the cached access token is dropped.
    pub async fn set_credentials(&self, creds: Option<Credentials>) {
        let mut token = self.token.lock().await;
        *self.credentials.write().unwrap_or_else(|e| e.into_inner()) = creds;
        *token = None;
    }

    /// Fetch a fresh access token to check that the credentials work.
    pub async fn test_credentials(&self) -> Result<(), OpsError> {
        self.access_token(true).await.map(|_| ())
    }

    /// A copy of what OPS reported lately.
    pub fn status(&self) -> OpsStatus {
        self.status.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The pacing of `service` now (see [`Pacer::snapshot`]).
    pub fn pacing(&self, service: &'static str) -> PaceSnapshot {
        self.pacer.snapshot(service, Instant::now())
    }

    /// Zero the request and byte counters and forget the last error. What OPS said about fair use
    /// (throttling, quotas, suspensions, rejections) is kept, as the pacing relies on it.
    pub fn reset_counters(&self) {
        self.with_status(|s| {
            s.requests = 0;
            s.bytes = 0;
            s.last_error = None;
            s.counted_since = Some(chrono::Utc::now().timestamp());
        });
    }

    /// Change the status under its lock (a poisoned lock is taken over: the status is plain data).
    fn with_status(&self, f: impl FnOnce(&mut OpsStatus)) {
        f(&mut self.status.write().unwrap_or_else(|e| e.into_inner()));
    }

    /// A valid access token: the cached one, or a new one from OPS's OAuth endpoint when it has
    /// expired or `force_refresh` is set (after OPS refused the token).
    async fn access_token(&self, force_refresh: bool) -> Result<String, OpsError> {
        let mut guard = self.token.lock().await;
        if !force_refresh {
            if let Some(t) = guard.as_ref() {
                if t.expires > Instant::now() {
                    return Ok(t.value.clone());
                }
            }
        }
        let creds = self.credentials().ok_or(OpsError::NotConfigured)?;
        let resp = self
            .http
            .post(format!("{}/auth/accesstoken", self.base))
            .basic_auth(&creds.consumer_key, Some(&creds.consumer_secret))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body("grant_type=client_credentials")
            .send()
            .await
            .map_err(|e| OpsError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        let text = crate::http::text(crate::tools::EPO_OPS.name, resp, crate::http::OAUTH_MAX)
            .await
            .map_err(|e| OpsError::Transport(e.to_string()))?;
        if !status.is_success() {
            let msg = extract_tag(&text, "message")
                .or_else(|| extract_tag(&text, "description"))
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(OpsError::Auth(format!("{status}: {msg}")));
        }
        let parsed: TokenResponse = serde_json::from_str(&text)
            .map_err(|e| OpsError::Auth(format!("unexpected token response: {e}")))?;
        let lifetime = parsed
            .expires_in
            .and_then(|v| match v {
                serde_json::Value::Number(n) => n.as_u64(),
                serde_json::Value::String(s) => s.parse().ok(),
                _ => None,
            })
            .unwrap_or(1200);
        // Refresh a minute early so in-flight requests never carry an expired token.
        let usable = lifetime.saturating_sub(60).max(30);
        self.with_status(|s| s.token_expires_in = Some(lifetime));
        *guard = Some(Token {
            value: parsed.access_token.clone(),
            expires: Instant::now() + Duration::from_secs(usable),
        });
        Ok(parsed.access_token)
    }

    /// `Err(Suspended)` while OPS has `service` on black at unix time `now`.
    fn check_suspended(&self, service: &'static str, now: i64) -> Result<(), OpsError> {
        match self.status().suspended_until.get(service).copied() {
            Some(until) if until > now => {
                Err(OpsError::Suspended { service, retry_after: until - now })
            }
            _ => Ok(()),
        }
    }

    /// Take every slot of `service`, as if by requests sent at `at`.
    #[cfg(test)]
    pub fn fill_pacing(&self, service: &'static str, at: Instant) {
        while self.pacer.try_acquire(service, at).is_ok() {}
    }

    /// Log every request from now on with its path, query parameters (the CQL `q`, `Range`, …)
    /// and body (numbers), and how OPS answered.
    pub fn log_requests(&self, on: bool) {
        self.log_requests.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether requests are being logged (see [`Self::log_requests`]).
    pub fn logging_requests(&self) -> bool {
        self.log_requests.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Send `req` (see [`OpsClient::send_inner`]), logging it when the query log is on.
    pub async fn send(&self, req: &OpsRequest) -> Result<OpsResponse, OpsError> {
        if let Some(reached) = crate::progress::refused() {
            return Err(OpsError::DailyLimit(reached));
        }
        let result = self.send_inner(req).await;
        // Requests OPS answered, or may have: not those held back here. A renewed token or a
        // second try in XML is this server's business, so it is not counted for the caller.
        if matches!(
            result,
            Ok(_) | Err(OpsError::Api { .. } | OpsError::Transport(_) | OpsError::QuotaRejected(_))
        ) {
            crate::progress::spend();
        }
        if self.logging_requests() {
            let query =
                req.query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" & ");
            let outcome = match &result {
                Ok(r) => format!("ok, {} bytes", r.body.len()),
                Err(e) => e.to_string(),
            };
            tracing::info!(
                user_id = crate::progress::user_id(),
                service = req.service.as_str(),
                path = %req.path,
                query = %query,
                body = req.body.as_deref().unwrap_or(""),
                "OPS request: {outcome}"
            );
        }
        result
    }

    /// Send `req`: wait for a pacing slot, refuse while OPS suspends the bucket, get a token (once
    /// more if OPS refuses it), and retry once in XML when OPS cannot give JSON. Every answer's
    /// fair-use headers are recorded.
    async fn send_inner(&self, req: &OpsRequest) -> Result<OpsResponse, OpsError> {
        let service = req.service.as_str();
        self.check_suspended(service, crate::db::now())?;

        let url = format!("{}/rest-services/{}", self.base, req.path);
        // A rejected token is replaced once per call; only the attempt right after that forces
        // a new one (a later XML retry reuses it).
        let mut refreshed_token = false;
        let mut force_refresh = false;
        let mut accept = req.accept;
        let mut waited = Duration::ZERO;
        let mut per_minute;
        loop {
            // Every attempt (token retry, XML retry) is a request OPS counts.
            let (w, budget) = self.pacer.acquire(service).await?;
            waited += w;
            per_minute = budget;
            // The pacer may have held the call for up to MAX_HOLD, during which another response
            // can have put the service on black: check again, with the clock read after the wait.
            let now = crate::db::now();
            self.check_suspended(service, now)?;
            let token = self.access_token(std::mem::take(&mut force_refresh)).await?;
            let mut rb = self
                .http
                .request(req.method.clone(), &url)
                .bearer_auth(token)
                .header(header::ACCEPT, accept)
                .query(&req.query);
            if let Some(body) = &req.body {
                rb = rb.header(header::CONTENT_TYPE, "text/plain").body(body.clone());
            }
            let resp = rb.send().await.map_err(|e| {
                crate::progress::count_request(crate::tools::EPO_OPS.name, false);
                // Without the URL: it holds the query, and this text is logged and stored.
                let err = OpsError::Transport(e.without_url().to_string());
                self.with_status(|s| s.last_error = Some((now, err.to_string())));
                err
            })?;

            let status = resp.status();
            let headers = resp.headers().clone();
            let body =
                crate::http::bytes(crate::tools::EPO_OPS.name, resp, crate::http::OPS_MAX).await;
            // OPS counted the request and sent its limits even when the answer was cut off.
            self.record(&headers, body.as_ref().map_or(0, Vec::len));
            let body = body.map_err(|e| {
                crate::progress::count_request(crate::tools::EPO_OPS.name, false);
                let err = OpsError::Transport(e.to_string());
                self.with_status(|s| s.last_error = Some((now, err.to_string())));
                err
            })?;
            // A "not found" answer is a working service.
            let answered = status.is_success() || status == StatusCode::NOT_FOUND;
            crate::progress::count_request(crate::tools::EPO_OPS.name, answered);

            // Relayed back-end errors are short; skip decoding large successful bodies (images, PDFs).
            let text = if status.is_success() && body.len() >= 4096 {
                std::borrow::Cow::Borrowed("")
            } else {
                String::from_utf8_lossy(&body)
            };
            // Some OPS back ends (seen on classification/cpc) mangle the forwarded JSON media
            // type into `application/json;` and reject it with RESTEASY003515. OPS may relay
            // that as HTTP 200 with the error text as the body, or as a 400. XML still works,
            // so retry once asking for it; callers already handle non-JSON bodies as text.
            if accept == "application/json" && text.contains("RESTEASY003515") {
                tracing::warn!(path = %req.path, %status, "OPS rejected JSON media type, retrying with XML");
                accept = "application/xml";
                continue;
            }

            if status.is_success() {
                // A back-end failure relayed by the gateway with a success status: surface it as
                // an error instead of handing the error text to the model as data.
                if text.contains("Unexpected response from remote server") {
                    let err = relayed_error(&text);
                    if !matches!(err, OpsError::Api { status: 404, .. }) {
                        self.with_status(|s| s.last_error = Some((now, err.to_string())));
                    }
                    return Err(err);
                }
                self.with_status(|s| s.last_ok = Some(now));
                let content_type = header_str(&headers, "content-type").unwrap_or_default();
                let paced = (waited >= PaceInfo::NOTABLE).then_some(PaceInfo {
                    service,
                    waited,
                    per_minute,
                });
                return Ok(OpsResponse { content_type, body, paced });
            }

            let invalid_token =
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST)
                    && (text.contains("invalid_access_token") || text.contains("Access token"));
            if invalid_token && !refreshed_token {
                refreshed_token = true;
                force_refresh = true;
                continue;
            }

            let err = if let Some(reason) = header_str(&headers, "x-rejection-reason") {
                OpsError::QuotaRejected(reason)
            } else if let Err(suspended) = self.check_suspended(service, crate::db::now()) {
                // This very response may have put the service on black (see `record`).
                suspended
            } else {
                let code = extract_tag(&text, "code");
                let message = extract_tag(&text, "message")
                    .or_else(|| extract_tag(&text, "description"))
                    .unwrap_or_else(|| match status {
                        StatusCode::NOT_FOUND => "No results found".into(),
                        _ => text.chars().take(300).collect(),
                    });
                OpsError::Api { status: status.as_u16(), code, message }
            };
            if status != StatusCode::NOT_FOUND {
                self.with_status(|s| s.last_error = Some((now, err.to_string())));
            }
            return Err(err);
        }
    }

    /// Record the fair-use headers of an answer: lights (also fed to the pacer), suspensions, quota
    /// use and rejections.
    fn record(&self, h: &header::HeaderMap, bytes: usize) {
        let now = crate::db::now();
        let throttling = header_str(h, "x-throttling-control").and_then(|v| parse_throttling(&v));
        // Retry-After from OPS is in milliseconds.
        let retry_after_ms = header_i64(h, "retry-after");
        let hour = header_i64(h, "x-individualquotaperhour-used");
        let week = header_i64(h, "x-registeredquotaperweek-used");
        let paying = header_i64(h, "x-registeredpayingquotaperweek-used");
        let rejection = header_str(h, "x-rejection-reason");

        self.with_status(|s| {
            s.requests += 1;
            s.bytes += bytes as u64;
            if let Some(t) = &throttling {
                self.pacer.observe(t, Instant::now());
            }
            if let Some(t) = throttling {
                for light in &t.services {
                    if light.color.eq_ignore_ascii_case("black") {
                        let secs = retry_after_ms.map(|ms| (ms + 999) / 1000).unwrap_or(60).max(1);
                        s.suspended_until.insert(light.name.clone(), now + secs);
                    } else {
                        s.suspended_until.remove(&light.name);
                    }
                }
                s.throttling = Some(t);
                s.throttling_at = Some(now);
            }
            if hour.is_some() || week.is_some() || paying.is_some() {
                s.hour_used = hour.or(s.hour_used);
                s.week_used = week.or(s.week_used);
                s.paying_week_used = paying.or(s.paying_week_used);
                s.quota_at = Some(now);
            }
            if let Some(r) = rejection {
                s.last_rejection = Some((now, r));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relayed_errors_keep_the_original_status_without_internal_hosts() {
        let body = r#"<?xml-stylesheet type='text/xsl' href='../../../../style/cpc.xsl' ?>{"error":{"message":"Unexpected response from remote server: GET http://classification-web-green-v4.bss-cst.svc.cluster.local/x/cpc/A61K39/46?depth=2 resulted HTTP 404 Not Found","details":{"original":{"code":404,"message":"Invalid or unknown class A61K39/46"}}}}"#;
        let e = relayed_error(body);
        assert!(
            matches!(&e, OpsError::Api { status: 404, message, .. } if message == "Invalid or unknown class A61K39/46"),
            "{e:?}"
        );
        assert!(!e.to_string().contains("cluster.local"));
        // Plain text form, no JSON: status from the text, generic message.
        let e = relayed_error(
            "RESTEASY: Unexpected response from remote server:\nGET http://internal/x resulted HTTP 500 Internal",
        );
        assert!(
            matches!(&e, OpsError::Api { status: 500, .. })
                && !e.to_string().contains("internal/x"),
            "{e}"
        );
    }

    #[test]
    fn pacer_snapshot_takes_no_slot() {
        let p = Pacer::default();
        let t0 = Instant::now();
        let fresh = p.snapshot("search", t0);
        assert_eq!(
            fresh,
            PaceSnapshot { budget: 12, sent: 0, next_slot: Duration::ZERO, waiting: 0 }
        );
        for i in 0..12 {
            assert!(p.try_acquire("search", t0 + Duration::from_secs(i)).is_ok());
        }
        let full = p.snapshot("search", t0 + Duration::from_secs(12));
        assert_eq!((full.sent, full.next_slot), (12, Duration::from_secs(48)));
        // Looking did not use a slot.
        assert_eq!(p.snapshot("search", t0 + Duration::from_secs(12)).sent, 12);
    }

    #[test]
    fn pacer_follows_the_lowest_recent_limit() {
        let p = Pacer::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Before any header: the documented "busy" search limit, 15 -> 12 per minute.
        for i in 0..12 {
            assert!(p.try_acquire("search", at(i)).is_ok(), "{i}");
        }
        let (wait, budget) = p.try_acquire("search", at(12)).unwrap_err();
        assert_eq!((wait, budget), (Duration::from_secs(48), 12));
        // Another service is independent.
        assert!(p.try_acquire("retrieval", at(12)).is_ok());

        // One instance reports overload (search 5 -> budget 4); a later idle report (30) does not
        // lift it while the low value is less than 60 s old.
        p.observe(&parse_throttling("overloaded (search=red:5)").unwrap(), at(20));
        p.observe(&parse_throttling("idle (search=green:30)").unwrap(), at(21));
        let (_, budget) = p.try_acquire("search", at(30)).unwrap_err();
        assert_eq!(budget, 4);
        // 60 s after the overload report the idle limit applies: 24 per minute.
        assert!(p.try_acquire("search", at(81)).is_ok());
        let w = p.services.lock().unwrap();
        assert_eq!(Pacer::budget(&w["search"], "search"), 24);
        drop(w);
        // A black light (limit 0) still allows one request per minute, which OPS will refuse
        // with Retry-After; the suspension check, not the pacer, handles black.
        p.observe(&parse_throttling("overloaded (images=black:0)").unwrap(), at(90));
        assert!(p.try_acquire("images", at(90)).is_ok());
        assert!(p.try_acquire("images", at(91)).is_err());
    }

    #[tokio::test]
    async fn a_suspension_during_the_pacing_wait_is_honoured() {
        // No credentials: a request that got past the suspension check would fail as NotConfigured.
        let client = OpsClient::new("http://127.0.0.1:9".into(), None).unwrap();
        // Fill the search budget (12) with requests sent 59 s ago: the next slot frees in ~1 s.
        let past = Instant::now().checked_sub(Duration::from_secs(59)).expect("uptime above 59 s");
        for _ in 0..12 {
            client.pacer.try_acquire("search", past).unwrap();
        }
        let req = OpsRequest {
            method: Method::GET,
            path: "published-data/search".into(),
            query: vec![],
            body: None,
            accept: "application/json",
            service: Service::Search,
        };
        let (result, ()) = tokio::join!(client.send(&req), async {
            // While the call waits for its slot, another response puts 'search' on black.
            tokio::time::sleep(Duration::from_millis(200)).await;
            client.with_status(|s| {
                s.suspended_until.insert("search".into(), crate::db::now() + 60);
            });
        });
        assert!(
            matches!(result, Err(OpsError::Suspended { service: "search", .. })),
            "{:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_replaced_once() {
        use axum::{
            http::HeaderMap,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;
        let tokens = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (t, c) = (tokens.clone(), calls.clone());
        // The first call is refused for its token; the retry with a new token trips the JSON
        // media-type bug, so a third attempt asks for XML. Only one new token is needed.
        let app = Router::new()
            .route("/3.2/auth/accesstoken", post(move || {
                let n = t.fetch_add(1, SeqCst);
                async move { format!(r#"{{"access_token":"tok{n}","expires_in":"1199"}}"#) }
            }))
            .route("/3.2/rest-services/number-service", get(move |h: HeaderMap| {
                let n = c.fetch_add(1, SeqCst);
                async move {
                    match (n, h.get("accept").unwrap().to_str().unwrap()) {
                        (0, _) => (StatusCode::BAD_REQUEST, "<fault><code>CLIENT.InvalidAccessToken</code><message>invalid_access_token</message></fault>").into_response(),
                        (_, "application/json") => "RESTEASY003515: Malformed parameters: application/json;.".into_response(),
                        _ => "<ok/>".into_response(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let creds = Credentials { consumer_key: "k".into(), consumer_secret: "s".into() };
        let client = OpsClient::new(format!("http://{addr}/3.2"), Some(creds)).unwrap();
        let req = OpsRequest {
            method: Method::GET,
            path: "number-service".into(),
            query: vec![],
            body: None,
            accept: "application/json",
            service: Service::Other,
        };
        let resp = client.send(&req).await.map_err(|e| e.to_string()).unwrap();
        assert_eq!(resp.body, b"<ok/>");
        assert_eq!(calls.load(SeqCst), 3);
        assert_eq!(tokens.load(SeqCst), 2, "the first token, and one replacement");
    }

    #[tokio::test]
    async fn an_answer_cut_off_still_counts_with_its_limits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Gives a token, then announces 1000 bytes of answer, sends a few and hangs up.
        tokio::spawn(async move {
            loop {
                let (mut c, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).await.unwrap();
                let answer = if buf[..n].starts_with(b"POST") {
                    let t = r#"{"access_token":"tok","expires_in":"1199"}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{t}",
                        t.len()
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1000\r\n\
                     X-Throttling-Control: busy (other=yellow:50)\r\n\
                     X-IndividualQuotaPerHour-Used: 1234\r\n\r\n<cut"
                        .to_string()
                };
                c.write_all(answer.as_bytes()).await.unwrap();
                c.shutdown().await.unwrap();
            }
        });
        let creds = Credentials { consumer_key: "k".into(), consumer_secret: "s".into() };
        let client = OpsClient::new(format!("http://{addr}/3.2"), Some(creds)).unwrap();
        let req = OpsRequest {
            method: Method::GET,
            path: "number-service".into(),
            query: vec![],
            body: None,
            accept: "application/json",
            service: Service::Other,
        };
        assert!(matches!(client.send(&req).await, Err(OpsError::Transport(_))));
        let st = client.status();
        assert_eq!((st.requests, st.hour_used), (1, Some(1234)));
        assert!(st.throttling.is_some() && st.last_error.is_some());
    }

    #[tokio::test]
    async fn a_transport_error_does_not_show_the_query() {
        use axum::{routing::post, Router};
        // Gives a token, then hangs up on the search without answering it.
        async fn hang_up() -> &'static str {
            panic!("hang up")
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/3.2/auth/accesstoken",
                post(|| async { r#"{"access_token":"tok","expires_in":"1199"}"# }),
            )
            .route("/3.2/rest-services/published-data/search", axum::routing::get(hang_up));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let req = OpsRequest {
            method: Method::GET,
            path: "published-data/search".into(),
            query: vec![("q", "ti=secretinvention".into())],
            body: None,
            accept: "application/json",
            service: Service::Search,
        };
        let creds = || Credentials { consumer_key: "k".into(), consumer_secret: "s".into() };
        let client = OpsClient::new(format!("http://{addr}/3.2"), Some(creds())).unwrap();
        let err = client.send(&req).await.err().expect("no answer");
        assert!(matches!(err, OpsError::Transport(_)), "{err}");
        let kept = client.status().last_error.expect("kept for the dashboard").1;
        for text in [err.to_string(), kept] {
            assert!(!text.contains("secretinvention") && !text.contains("http://"), "{text}");
        }
    }

    #[tokio::test]
    async fn waiting_users_take_turns() {
        use std::sync::Arc;
        let p = Arc::new(Pacer::default());
        // Search budget (12) used up by requests sent ~59.6 s ago: all slots free in ~0.4 s.
        let past =
            Instant::now().checked_sub(Duration::from_millis(59_600)).expect("uptime above 60 s");
        for _ in 0..12 {
            p.try_acquire("search", past).unwrap();
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let order = Arc::new(Mutex::new(Vec::new()));
        let call = |user: i64, label: &'static str| {
            let (p, order) = (p.clone(), order.clone());
            let ctx = crate::progress::CallContext {
                user_id: user,
                progress: Some(tx.clone()),
                meter: None,
                ..Default::default()
            };
            crate::progress::scope(ctx, async move {
                p.acquire("search").await.unwrap();
                order.lock().unwrap().push(label);
            })
        };
        // User 1 queues three requests before user 2's one; join! polls them in this order.
        tokio::join!(call(1, "a1"), call(1, "a2"), call(1, "a3"), call(2, "b1"));
        assert_eq!(*order.lock().unwrap(), ["a1", "b1", "a2", "a3"]);
        drop(tx);
        let mut notes = vec![];
        while let Some(n) = rx.recv().await {
            notes.push(n);
        }
        // In joining order: user 1's third request has a1 and b1 ahead; user 2's only a1.
        assert_eq!(notes.len(), 4, "{notes:?}");
        assert!(
            notes[2].contains("2 requests ahead") && notes[3].contains("1 request ahead"),
            "{notes:?}"
        );
    }

    #[test]
    fn eta_counts_the_callers_ahead() {
        let p = Pacer::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Budget 12; 10 sent at t0, so 2 free now.
        for _ in 0..10 {
            p.try_acquire("search", at(0)).unwrap();
        }
        assert_eq!(p.eta("search", 1, at(5)).0, Duration::ZERO);
        assert_eq!(p.eta("search", 2, at(5)).0, Duration::from_secs(55));
        // Beyond a whole window's worth: another minute.
        assert_eq!(p.eta("search", 30, at(5)).0, Duration::from_secs(120));
    }

    #[test]
    fn limit_history_stays_bounded_for_unused_services() {
        let p = Pacer::default();
        let t0 = Instant::now();
        let header = parse_throttling("idle (retrieval=green:200, images=green:200)").unwrap();
        // A day of responses, one per second, while 'images' is never called.
        for s in 0..86_400 {
            p.observe(&header, t0 + Duration::from_secs(s));
        }
        let w = p.services.lock().unwrap();
        assert!(w["images"].limits.len() <= 61, "{}", w["images"].limits.len());
    }

    #[test]
    fn parses_throttling_header() {
        let t = parse_throttling(
            "overloaded (retrieval=green:50, search=green:5, inpadoc=black:0, images=green:50, other=green:1000)",
        )
        .unwrap();
        assert_eq!(t.state, "overloaded");
        assert_eq!(t.services.len(), 5);
        assert_eq!(t.services[2].name, "inpadoc");
        assert_eq!(t.services[2].color, "black");
        assert_eq!(t.services[4].limit, 1000);
    }

    #[test]
    fn extracts_error_fields() {
        let xml = r#"<?xml version="1.0"?><fault xmlns="http://ops.epo.org"><code>CLIENT.InvalidQuery</code><message>The query is invalid</message></fault>"#;
        assert_eq!(extract_tag(xml, "code").as_deref(), Some("CLIENT.InvalidQuery"));
        assert_eq!(extract_tag(xml, "message").as_deref(), Some("The query is invalid"));
        let ns =
            "<ops:error><ops:code>403</ops:code><ops:message>Rejected</ops:message></ops:error>";
        assert_eq!(extract_tag(ns, "code").as_deref(), Some("403"));
        assert_eq!(extract_tag("<moreInfo>x</moreInfo>", "code"), None);
    }

    #[test]
    fn encodes_segments() {
        assert_eq!(encode_segment("EP.1000000.A1"), "EP.1000000.A1");
        assert_eq!(encode_segment("US.(05/948,554)"), "US.%2805%2F948,554%29");
    }
}
