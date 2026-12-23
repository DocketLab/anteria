//! MCP over Streamable HTTP, served by rmcp without sessions.
//!
//! Every request must carry `Authorization: Bearer <user API key>`, checked by [`guard`]. The key
//! decides which tools the caller sees and may call, and which limits apply.
//!
//! Responses are JSON, except a `tools/call` that is still waiting after [`STREAM_AFTER`] (usually
//! for a rate limit): rmcp answers that one with an SSE stream carrying what the call waits for,
//! then its result. A client that sent `_meta.progressToken` gets `notifications/progress`;
//! another gets `notifications/message` at level `info`, unless it set a higher level with
//! `logging/setLevel`. There is no server-initiated stream (`GET /mcp` → 405).

// Logging is deprecated from protocol 2026-07-28 (SEP-2577), but clients on earlier versions
// still use it for the messages of a waiting call.
#![allow(deprecated)]

use crate::db::{self, Outcome, UsageEntry, User};
use crate::progress::{self, HEARTBEAT};
use crate::prompts;
use crate::queue::FairQueue;
use crate::skills;
use crate::tools::{self, ToolError};
use crate::AppState;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json, Router,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, GetPromptRequestParams,
    GetPromptResponse, GetPromptResult, GetSkillRequestParams, GetSkillResult, ListPromptsResult,
    ListResourcesResult, ListSkillsResult, ListToolsResult, LoggingMessageNotificationParam,
    PaginatedRequestParams, ProgressNotificationParam, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, ResultType, ServerConfig, SetLevelRequestParams,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The `instructions` of the `initialize` answer: what the server is for and how to use it well.
const INSTRUCTIONS: &str = "Anteria: tools for patent and prior-art research, through this server. \
Patent data comes from the European Patent Office's Open Patent Services (OPS): search worldwide \
patent publications and the EP Register with CQL, retrieve bibliographic data, claims, descriptions, \
images, INPADOC families and legal status, browse and search CPC classification and convert patent \
number formats (US full text comes from the USPTO when this server has a key). Prefer the epodoc \
number format (e.g. EP1000000). Searches return at most 100 hits per call and 2000 overall; request \
only the constituents you need, because data volume is limited by the EPO fair-use policy. Read the CQL \
guide before writing a non-trivial CQL query, and the glossary for the patent and OPS terms the tools \
use: read_guide 'cql' and read_guide 'glossary' (also the resources anteria://guides/cql and \
anteria://guides/glossary). For non-patent prior art: literature_search finds papers, \
proceedings, theses and preprints (OpenAlex, arXiv, Crossref, CORE); web_search searches the web \
through this server, keeping a confidential query off the client's own search; date_online_content \
shows when a web page, document or code repository was online (web archives); citations with \
resolve_npl turns the non-patent citations of a patent into DOIs and dates. Which of these tools you \
can call depends on your access: use the tool list.";

/// How long a `tools/call` may run before its response becomes an SSE stream.
pub const STREAM_AFTER: Duration = Duration::from_millis(500);

/// Sliding one-minute window per account and per token. Calls over the limit wait in line (in the order they
/// came) for up to `ops::max_hold()`, like calls held by the OPS pacer.
///
/// It also keeps the rest of the per-key call bookkeeping that lives in memory: the calls each
/// key has running (so that concurrent calls cannot all pass the daily request limit), and when
/// each key's `last_used_at` was last written.
#[derive(Default)]
pub struct RateLimiter {
    /// Each key's calls in the last minute (a sliding window of start times).
    windows: Mutex<HashMap<i64, VecDeque<Instant>>>,
    /// Each key's waiting line, so that its waiting calls are served in order.
    lines: Mutex<HashMap<i64, Arc<FairQueue>>>,
    /// How many calls each account is running now (shared with the [`Running`] guards).
    running: Arc<Mutex<HashMap<i64, i64>>>,
    /// When each key's `last_used_at` was last written (see [`RateLimiter::should_touch`]).
    touched: Mutex<HashMap<i64, Instant>>,
}

/// A hit recorded by [`RateLimiter::acquire`]. Dropped without [`Slot::keep`], it gives that
/// exact hit back: the call was refused by a later limit, or its client went away while it waited
/// (its future dropped), so it did not run.
#[must_use = "a slot dropped without `keep` is given back"]
pub struct Slot<'a> {
    /// The limiter the hit is in.
    limiter: &'a RateLimiter,
    /// The key the hit counts for (an account's id, or [`token_slot`]).
    user_id: i64,
    /// When the hit was recorded; `None` once kept.
    at: Option<Instant>,
}

impl Slot<'_> {
    /// The call goes ahead: the hit stays in the window.
    pub fn keep(mut self) {
        self.at = None;
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(at) = self.at {
            self.limiter.release(self.user_id, at);
        }
    }
}

impl std::fmt::Debug for Slot<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot").field("user_id", &self.user_id).field("at", &self.at).finish()
    }
}

/// A call counted in [`RateLimiter::start`] until it is dropped.
pub struct Running {
    /// The account the call counts for.
    user_id: i64,
    /// The limiter's running counts, to decrement on drop.
    counts: Arc<Mutex<HashMap<i64, i64>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = counts.get_mut(&self.user_id) {
            *n -= 1;
            if *n <= 0 {
                counts.remove(&self.user_id);
            }
        }
    }
}

/// The limiter's key for a token: its id negated, apart from the accounts' ids.
fn token_slot(token_id: i64) -> i64 {
    -token_id
}

/// How often a key's `last_used_at` is written at most.
const TOUCH_EVERY: Duration = Duration::from_secs(60);

impl RateLimiter {
    /// Counts a call of `user_id` as running until the returned guard is dropped, and returns
    /// how many of its other calls were running already.
    pub fn start(&self, user_id: i64) -> (Running, i64) {
        let mut counts = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let n = counts.entry(user_id).or_default();
        let others = *n;
        *n += 1;
        (Running { user_id, counts: self.running.clone() }, others)
    }

    /// Whether `last_used_at` should be written for `user_id` now: at most once per
    /// [`TOUCH_EVERY`], so that a busy client does not add a database write to every call.
    fn should_touch(&self, user_id: i64, now: Instant) -> bool {
        let mut touched = self.touched.lock().unwrap_or_else(|e| e.into_inner());
        match touched.get(&user_id) {
            Some(t) if now.duration_since(*t) < TOUCH_EVERY => false,
            _ => {
                touched.insert(user_id, now);
                true
            }
        }
    }

    /// Whether a call fits within `per_minute` at `now` (recorded as a hit when `record`), or how
    /// long until a slot frees up.
    fn try_hit(
        &self,
        user_id: i64,
        per_minute: i64,
        now: Instant,
        record: bool,
    ) -> Result<(), Duration> {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.entry(user_id).or_default();
        while w.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
            w.pop_front();
        }
        let limit = per_minute.max(0) as usize;
        if w.len() >= limit {
            // The slot frees when the oldest hit that keeps the window full leaves it.
            let oldest = w.get(w.len() - limit).copied().unwrap_or(now);
            return Err((oldest + Duration::from_secs(60))
                .saturating_duration_since(now)
                .max(Duration::from_secs(1)));
        }
        if record {
            w.push_back(now);
        }
        Ok(())
    }

    /// Records a hit, after waiting for a slot if the window is full, and returns it as a [`Slot`]
    /// (given back if dropped without [`Slot::keep`]). When the wait would go past
    /// `ops::max_hold()`, returns the seconds until a slot frees up instead.
    /// Keys: an account's id, or a token's id negated ([`token_slot`]).
    pub async fn acquire(&self, user_id: i64, per_minute: i64) -> Result<Slot<'_>, u64> {
        let line = self
            .lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(user_id)
            .or_default()
            .clone();
        let mut place = line.join(user_id);
        let started = Instant::now();
        let hold = crate::ops::max_hold();
        let mut reported: Option<Instant> = None;
        loop {
            let changed = line.changed();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let now = Instant::now();
            let mut wait = Duration::ZERO;
            if place.try_serve(|| {
                self.try_hit(user_id, per_minute, now, true).map_err(|w| wait = w).is_ok()
            }) {
                return Ok(Slot { limiter: self, user_id, at: Some(now) });
            }
            let ahead = place.ahead();
            if ahead > 0 {
                // Not at the head: the head's wait, plus the calls ahead at the limit's pace.
                let head = self.try_hit(user_id, per_minute, now, false).err().unwrap_or_default();
                wait =
                    head + Duration::from_secs_f64(60.0 * ahead as f64 / per_minute.max(1) as f64);
            }
            if started.elapsed() + wait > hold {
                return Err(wait.as_secs_f64().ceil().max(1.0) as u64);
            }
            if reported.is_none_or(|t| now.duration_since(t) >= HEARTBEAT) {
                reported = Some(now);
                progress::report(format!(
                    "{} limit of {per_minute} calls per minute is reached: waiting about {} s.",
                    if user_id < 0 { "Your key's" } else { "Your account's" },
                    wait.as_secs_f64().ceil().max(1.0)
                ));
            }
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

    /// Give back the hit of `user_id` recorded `at` (see [`Slot`]), if it is still in the window:
    /// a hit already past the window counts for nothing, and the newer hits belong to calls that
    /// ran. Callers waiting for `user_id`'s slot are woken.
    fn release(&self, user_id: i64, at: Instant) {
        if let Some(w) = self.windows.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&user_id) {
            if let Some(i) = w.iter().rposition(|t| *t == at) {
                w.remove(i);
            }
        }
        if let Some(line) = self.lines.lock().unwrap_or_else(|e| e.into_inner()).get(&user_id) {
            line.wake();
        }
    }

    /// How many hits `user_id` has in its window now.
    #[cfg(test)]
    pub fn hits(&self, user_id: i64) -> usize {
        self.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&user_id)
            .map_or(0, VecDeque::len)
    }

    /// Pretend `user_id` made a call at `at`.
    #[cfg(test)]
    pub fn record(&self, user_id: i64, at: Instant) {
        self.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(user_id)
            .or_default()
            .push_back(at);
    }
}

/// MCP logging levels, least severe first.
const LOG_LEVELS: [&str; 8] =
    ["debug", "info", "notice", "warning", "error", "critical", "alert", "emergency"];

/// The logging level each user's client set with `logging/setLevel`. Kept per API key, as there
/// are no sessions, and in memory only.
#[derive(Default)]
pub struct LogLevels(Mutex<HashMap<i64, usize>>);

impl LogLevels {
    /// Set `user_id`'s level; `false` for a level MCP does not define.
    fn set(&self, user_id: i64, level: &str) -> bool {
        let Some(i) = LOG_LEVELS.iter().position(|l| *l == level) else { return false };
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(user_id, i);
        true
    }

    /// Whether `user_id`'s client wants messages at `level`. Without a level set, all are sent.
    fn wants(&self, user_id: i64, level: &str) -> bool {
        let min =
            self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&user_id).copied().unwrap_or(0);
        LOG_LEVELS.iter().position(|l| *l == level).is_some_and(|i| i >= min)
    }
}

/// How a key is stored and looked up: its SHA-256 in hex.
pub fn hash_key(key: &str) -> String {
    crate::secrets::sha256_hex(key)
}

/// Returns (full key, display prefix). The key is shown to the admin once; only its hash is stored.
pub fn generate_key() -> (String, String) {
    let mut raw = [0u8; 24];
    rand::Rng::fill(&mut rand::thread_rng(), &mut raw);
    let key = format!("anteria_{}", hex::encode(raw));
    let prefix = key[..14].to_string();
    (key, prefix)
}

/// A JSON-RPC error answer sent as a plain HTTP response, before MCP handling (no request id
/// is known yet).
fn http_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32001, "message": message } })))
        .into_response()
}

/// A 401. RFC 6750 (3.1) gives the `invalid_token` error code only when a key was sent: a request
/// without one gets the bare challenge.
fn unauthorized(message: &str, key_sent: bool) -> Response {
    let mut resp = http_error(StatusCode::UNAUTHORIZED, message);
    let challenge = if key_sent {
        r#"Bearer realm="anteria", error="invalid_token""#
    } else {
        r#"Bearer realm="anteria""#
    };
    resp.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
    resp
}

/// A tool result with one text block.
fn tool_text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// An error that passes with time, as JSON a script can act on without reading the message:
/// `{"error": "…", "service": "search", "retry_after": 60}` (seconds), also given as
/// `structuredContent`.
fn retry_result(message: &str, service: &str, retry_after: u64) -> Value {
    let v = json!({ "error": message, "service": service, "retry_after": retry_after });
    json!({ "content": [{ "type": "text", "text": v.to_string() }], "structuredContent": v, "isError": true })
}

/// The key in an `Authorization: Bearer <key>` value. The scheme name is case-insensitive
/// (RFC 9110, 11.1) and may be followed by any whitespace.
fn bearer_key(value: &str) -> Option<&str> {
    let (scheme, rest) = value.trim_start().split_once(|c: char| c.is_ascii_whitespace())?;
    let key = rest.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !key.is_empty()).then_some(key)
}

/// The user a request acts as: its bearer key's account narrowed by the token, after checking that
/// both are enabled, the token has not expired and two-factor sign-in is set up where required.
// The error is the HTTP response that refuses the request, made once and sent as it is.
#[allow(clippy::result_large_err)]
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<User, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_key)
        .ok_or_else(|| {
            unauthorized("Missing API key. Send 'Authorization: Bearer <key>'.", false)
        })?;
    let (account, token) = state
        .db
        .token_by_key_hash(hash_key(token))
        .await
        .map_err(|e| {
            tracing::error!("auth lookup failed: {e:#}");
            http_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
        })?
        .ok_or_else(|| unauthorized("Invalid API key.", true))?;
    if !account.enabled {
        return Err(http_error(
            StatusCode::FORBIDDEN,
            "This account has been disabled by an administrator.",
        ));
    }
    if account.mfa_required && !account.mfa_on {
        return Err(http_error(
            StatusCode::FORBIDDEN,
            "This account must set up two-factor sign-in (Account page) before its keys work.",
        ));
    }
    if !token.enabled {
        return Err(http_error(
            StatusCode::FORBIDDEN,
            "This API key has been turned off by its owner or an administrator.",
        ));
    }
    if token.expired(db::now()) {
        return Err(unauthorized(
            "This API key has expired. Create a new one on the Tokens page.",
            true,
        ));
    }
    // What the call may do is what both the account and the token allow, less the tools turned off
    // for the server and those whose outside services are out of reach.
    let mut user = db::effective(&account, &token);
    crate::server_tools::restrict(&state.db, &state.sources, &mut user).await.map_err(|e| {
        tracing::error!("reading the tools turned off failed: {e:#}");
        http_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
    })?;
    Ok(user)
}

/// Whether the request's `Origin`, if any, is allowed (`ANTERIA_ALLOWED_ORIGINS`).
fn origin_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    // Non-browser MCP clients send no Origin. Browsers do, and must be explicitly allowed
    // (protects against DNS-rebinding attacks on a locally bound server).
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(o) => state.config.allowed_origins.iter().any(|a| a == o),
    }
}

/// Checks the Origin and the API key before rmcp sees the request, and hands the key's [`User`]
/// to the handler through the request extensions. `GET /mcp` is refused before either check, as
/// there is no server-initiated stream.
pub async fn guard(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    if req.method() == Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
    }
    if !origin_allowed(&state, req.headers()) {
        return http_error(StatusCode::FORBIDDEN, "Origin not allowed.");
    }
    let user = match authenticate(&state, req.headers()).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    req.extensions_mut().insert(user);
    let mut resp = next.run(req).await;
    let streamed = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if streamed {
        // Tells nginx not to buffer the stream until it ends.
        resp.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    resp
}

/// The `/mcp` endpoint: rmcp's Streamable HTTP service without sessions, behind [`guard`].
pub fn router(state: Arc<AppState>) -> Router<Arc<AppState>> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // Host checks guard servers on loopback against DNS rebinding; this one sits behind a
        // proxy under its own names, and [`guard`] checks the Origin and the API key instead.
        .disable_allowed_hosts();
    let handler_state = state.clone();
    let service = StreamableHttpService::new(
        move || Ok(OpsServer { state: handler_state.clone() }),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/mcp", service)
        .route_layer(axum::middleware::from_fn_with_state(state, guard))
}

/// The MCP server: `rmcp` calls its [`ServerHandler`] methods for each request.
#[derive(Clone)]
pub struct OpsServer {
    /// The server's shared state.
    state: Arc<AppState>,
}

/// The user [`guard`] authenticated for this request.
fn user_of(ctx: &RequestContext<RoleServer>) -> Result<User, McpError> {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|p| p.extensions.get::<User>())
        .cloned()
        .ok_or_else(|| McpError::internal_error("request was not authenticated", None))
}

/// Turns one of our JSON values into the rmcp type it describes.
fn typed<T: serde::de::DeserializeOwned>(what: &str, v: Value) -> Result<T, McpError> {
    serde_json::from_value(v).map_err(|e| {
        tracing::error!("could not convert {what} for rmcp: {e}");
        McpError::internal_error("Internal error", None)
    })
}

/// An unexpected failure: logged in full, reported to the client as a bare "Internal error".
fn internal(e: anyhow::Error) -> McpError {
    tracing::error!("MCP request failed: {e:#}");
    McpError::internal_error("Internal error", None)
}

impl ServerHandler for OpsServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = serde_json::from_value(json!({
            "tools": { "listChanged": false }, "prompts": { "listChanged": false },
            "resources": { "listChanged": false }, "logging": {},
            "extensions": { (rmcp::model::SKILLS_EXTENSION_ID): {} }
        }))
        .expect(
            "a fixed literal of rmcp's `ServerCapabilities` shape; every test that initializes would fail otherwise",
        );
        let info = serde_json::from_value(json!({
            "name": "anteria", "title": "Anteria: patent and prior-art research", "version": env!("CARGO_PKG_VERSION")
        }))
        .expect("a fixed literal of rmcp's `Implementation` shape; every test that initializes would fail otherwise");
        ServerConfig::new(capabilities).with_server_info(info).with_instructions(INSTRUCTIONS)
    }

    async fn set_level(
        &self,
        request: SetLevelRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let user = user_of(&ctx)?;
        let level = serde_json::to_value(request.level).ok();
        let level = level.as_ref().and_then(Value::as_str).unwrap_or_default();
        if self.state.log_levels.set(user.id, level) {
            Ok(())
        } else {
            Err(McpError::invalid_params(format!("Unknown logging level: {level}"), None))
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let user = user_of(&ctx)?;
        let state = &self.state;
        let limits = response_limits(state, &user);
        let may_use = |n: &str| user.may_use(n);
        let list = tools::catalog()
            .iter()
            .chain(tools::companions())
            .filter(|t| tools::may_call(&may_use, t, &state.results))
            .map(|t| typed("tool", t.to_mcp(&may_use, &limits)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ListToolsResult::with_all_items(list))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let user = user_of(&ctx)?;
        let name = request.name.as_ref();
        let Some(tool) = tools::find_any(name) else {
            return Err(McpError::invalid_params(format!("Unknown tool: {name}"), None));
        };
        let args = request.arguments.unwrap_or_default();
        let result = run_reporting(&self.state, user, tool, args, &ctx).await?;
        let mut result = typed::<CallToolResult>("tool result", result)?;
        // Required from 2026-07-28 (SEP-2322); rmcp drops it for clients on earlier versions.
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result.into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let user = user_of(&ctx)?;
        let overrides = self.state.db.prompt_overrides(Some(user.id)).await.map_err(internal)?;
        let list = prompts::catalog()
            .iter()
            .filter(|p| p.available(&|n| user.may_use(n)))
            .map(|p| typed("prompt", p.to_mcp(&p.resolve_for(&overrides, user.id))))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ListPromptsResult::with_all_items(list))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        let user = user_of(&ctx)?;
        let name = request.name.as_str();
        // A prompt the user may not run is reported as unknown, like an unlisted one.
        let may_use = prompts::with_services(
            |n: &str| user.may_use(n),
            |id: &str| user.may_reach(id),
            &self.state.sources,
        );
        let Some(prompt) = prompts::find(name).filter(|p| p.available(&may_use)) else {
            return Err(McpError::invalid_params(format!("Unknown prompt: {name}"), None));
        };
        let overrides = self.state.db.prompt_overrides(Some(user.id)).await.map_err(internal)?;
        let args = request.arguments.unwrap_or_default();
        match prompt.get(&prompt.resolve_for(&overrides, user.id), &args, &may_use) {
            Ok(result) => {
                let mut result = typed::<GetPromptResult>("prompt result", result)?;
                result.result_type = Some(ResultType::COMPLETE);
                Ok(result.into())
            }
            Err(e) => Err(McpError::invalid_params(e, None)),
        }
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        let user = user_of(&ctx)?;
        let overrides = self.state.db.skill_overrides(Some(user.id)).await.map_err(internal)?;
        let may_use = prompts::with_services(
            |n: &str| user.may_use(n),
            |id: &str| user.may_reach(id),
            &self.state.sources,
        );
        let viewer = skills::Viewer { may_use: &may_use, user_id: user.id, overrides: &overrides };
        let list = skills::for_user(&viewer).iter().map(skills::Rendered::entry).collect();
        Ok(ListSkillsResult::with_all_items(list))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        let user = user_of(&ctx)?;
        let overrides = self.state.db.skill_overrides(Some(user.id)).await.map_err(internal)?;
        let may_use = prompts::with_services(
            |n: &str| user.may_use(n),
            |id: &str| user.may_reach(id),
            &self.state.sources,
        );
        let viewer = skills::Viewer { may_use: &may_use, user_id: user.id, overrides: &overrides };
        // A skill the user may not run is reported as unknown, like a prompt.
        let skill = skills::get(&request.uri, &viewer).ok_or_else(|| {
            McpError::invalid_params(format!("Unknown skill: {}", request.uri), None)
        })?;
        Ok(GetSkillResult::new(skill.entry()))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = crate::guides::list_all(&self.state.db).await.map_err(internal)?;
        typed("resource list", json!({ "resources": resources }))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let contents = if skills::is_skill_uri(&request.uri) {
            let user = user_of(&ctx)?;
            let overrides = self.state.db.skill_overrides(Some(user.id)).await.map_err(internal)?;
            let may_use = prompts::with_services(
                |n: &str| user.may_use(n),
                |id: &str| user.may_reach(id),
                &self.state.sources,
            );
            skills::read(
                &request.uri,
                &skills::Viewer { may_use: &may_use, user_id: user.id, overrides: &overrides },
            )
        } else {
            crate::guides::read(&self.state.db, &request.uri).await.map_err(internal)?
        }
        .ok_or_else(|| {
            McpError::resource_not_found(format!("Unknown resource: {}", request.uri), None)
        })?;
        let mut result = typed::<ReadResourceResult>("resource", contents)?;
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result.into())
    }
}

/// Runs a tool call and passes on what it reports while it waits: as `notifications/progress`
/// when the client sent a progress token, otherwise as `notifications/message` at level `info`
/// if the client wants those. Messages from the first [`STREAM_AFTER`] are held back, so a call
/// that finishes quickly is answered with plain JSON; rmcp switches to SSE at the first message.
/// When the client goes away, rmcp cancels `ctx.ct` and the call is dropped, which gives up its
/// place in any line it waits in.
async fn run_reporting(
    state: &AppState,
    user: User,
    tool: &'static tools::ToolDef,
    args: serde_json::Map<String, Value>,
    ctx: &RequestContext<RoleServer>,
) -> Result<Value, McpError> {
    let token = ctx.meta.get_progress_token();
    let send_log = token.is_none() && state.log_levels.wants(user.id, "info");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let listening = token.is_some() || send_log;
    // The meter writes what the call asked of each outside service once the call (and any job it
    // started) is over, also when the client cancels it.
    let meter = progress::Meter::new(
        state.db.clone(),
        user.id,
        user.token.as_ref().map(|t| t.id),
        tool.name,
    );
    let call_ctx = progress::CallContext {
        user_id: user.id,
        progress: listening.then_some(tx),
        meter: Some(meter),
        budget: Some(Default::default()),
    };
    let call = progress::scope(call_ctx, async move { call_tool(state, &user, tool, args).await });
    tokio::pin!(call);

    let stream_at = tokio::time::Instant::now() + STREAM_AFTER;
    let mut held: Vec<String> = Vec::new();
    let mut sent = 0u64;
    loop {
        let mut out = Vec::new();
        tokio::select! {
            // Messages before the result, so none sent before it is lost.
            biased;
            // rmcp drops the answer to a cancelled request (the spec says to send none), so this
            // result is never sent; a result rather than an error keeps it out of the warnings.
            _ = ctx.ct.cancelled() => return Ok(tool_text_result("Request cancelled.".into(), true)),
            Some(text) = rx.recv() => {
                if tokio::time::Instant::now() < stream_at { held.push(text) } else { out.push(text) }
            }
            _ = tokio::time::sleep_until(stream_at), if !held.is_empty() => out.append(&mut held),
            result = &mut call => return Ok(result),
        }
        for text in out {
            sent += 1;
            // A client that is gone is noticed through `ctx.ct`.
            let _ = match &token {
                Some(t) => {
                    let p =
                        ProgressNotificationParam::new(t.clone(), sent as f64).with_message(text);
                    ctx.peer.notify_progress(p).await
                }
                None => {
                    let note = typed::<LoggingMessageNotificationParam>(
                        "log message",
                        json!({ "level": "info", "logger": "anteria", "data": text }),
                    )?;
                    ctx.peer.notify_logging_message(note).await
                }
            };
        }
    }
}

/// Logs a call whose client went away while it ran (its future dropped): it may have used the
/// shared quota, so it counts toward the daily limits like any other. Disarmed once the call has
/// its result, which is logged instead.
struct Unfinished {
    /// Where the call is logged.
    db: db::Db,
    /// The log entry, but for its duration and size; `None` once disarmed.
    entry: Option<UsageEntry>,
    /// When the call started.
    started: Instant,
    /// What the call received, when it is metered.
    meter: Option<Arc<progress::Meter>>,
    /// The OPS requests it sent.
    budget: Option<Arc<progress::Budget>>,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let Some(mut entry) = self.entry.take() else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        entry.duration_ms = self.started.elapsed().as_millis() as i64;
        entry.bytes = self.meter.as_ref().map_or(0, |m| m.bytes(tools::EPO_OPS.name));
        entry.more_calls = self.budget.as_ref().map_or(0, |b| b.more_calls());
        let db = self.db.clone();
        rt.spawn(async move {
            if let Err(e) = db.log_usage(entry).await {
                tracing::error!("failed to log usage: {e:#}");
            }
        });
    }
}

/// Permission and limit checks, the OPS call itself, and usage logging.
pub(crate) async fn call_tool(
    state: &AppState,
    user: &User,
    tool: &'static tools::ToolDef,
    args: serde_json::Map<String, Value>,
) -> Value {
    let started = Instant::now();
    let budget = progress::budget();
    let log = |outcome: Outcome, bytes: i64, detail: Option<String>| {
        let more_calls = budget.as_ref().map_or(0, |b| b.more_calls());
        let mut detail = detail.map(|d| d.chars().take(450).collect::<String>());
        if more_calls > 0 {
            let sent = format!("{} OPS requests, each counted as a call", more_calls + 1);
            detail = Some(detail.map_or(sent.clone(), |d| format!("{d}; {sent}")));
        }
        let entry = UsageEntry {
            user_id: user.id,
            token_id: user.token.as_ref().map(|t| t.id),
            ts: db::now(),
            tool: tool.name.to_string(),
            outcome,
            bytes,
            duration_ms: started.elapsed().as_millis() as i64,
            detail,
            more_calls,
        };
        let db = state.db.clone();
        async move {
            if let Err(e) = db.log_usage(entry).await {
                tracing::error!("failed to log usage: {e:#}");
            }
        }
    };

    let token = user.token.as_ref();
    if let Some(t) = token {
        if state.limiter.should_touch(token_slot(t.id), Instant::now()) {
            if let Err(e) = state.db.touch_token(t.id).await {
                tracing::warn!("failed to update last_used_at: {e:#}");
            }
        }
    }
    // Counted from here, so that calls running at the same time count against the daily limits.
    // A call that only waits for a portfolio job is none, and must reach a job that used up a limit.
    let waits = crate::portfolio::waits_for_job(tool.name, &args);
    let account_running = (!waits).then(|| state.limiter.start(user.id));
    let others_running = account_running.as_ref().map_or(0, |r| r.1);
    let token_running = token.filter(|_| !waits).map(|t| state.limiter.start(token_slot(t.id)));
    let token_others = token_running.as_ref().map_or(0, |r| r.1);

    if !tools::may_call(&|n| user.may_use(n), tool, &state.results) {
        log(Outcome::Denied, 0, None).await;
        return tool_text_result(
            format!("This key may not use '{}': its owner can add it on the Tokens page, within what an admin allows the account.", tool.name),
            true,
        );
    }

    // The account's limits count all its keys together; a key's own count only its calls.
    let scopes = [
        Some(("account", user.daily_requests, user.daily_bytes, others_running)),
        token.map(|t| ("key", t.daily_requests, t.daily_bytes, token_others)),
    ];
    // OPS requests this call may send: what the lower limit leaves.
    let mut allowed: Option<(i64, String)> = None;
    for (whose, daily_requests, daily_bytes, running) in scopes.into_iter().flatten() {
        if waits || (daily_requests.is_none() && daily_bytes.is_none()) {
            continue;
        }
        let today = match (whose, token) {
            ("key", Some(t)) => state.db.token_quota_usage_today(t.id).await,
            _ => state.db.quota_usage_today(user.id).await,
        };
        let today = match today {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("usage lookup failed: {e:#}");
                return tool_text_result(
                    "Internal error while checking usage limits.".into(),
                    true,
                );
            }
        };
        // The other running calls are not in the usage log yet.
        if let Some(max) = daily_requests.filter(|m| today.requests + running >= *m) {
            log(Outcome::Limited, 0, Some(format!("{whose} daily request limit {max}"))).await;
            return tool_text_result(
                format!("Daily request limit of your {whose} reached ({max} calls). It resets at 00:00 UTC."),
                true,
            );
        }
        if let Some(max) = daily_requests {
            let left = max - today.requests - running;
            if allowed.as_ref().is_none_or(|(l, _)| left < *l) {
                allowed = Some((left, format!("Daily request limit of your {whose} reached ({max} calls; each OPS request of a call counts as one). It resets at 00:00 UTC.")));
            }
        }
        if let Some(max) = daily_bytes.filter(|m| today.bytes >= *m) {
            log(Outcome::Limited, 0, Some(format!("{whose} daily data limit {max} bytes"))).await;
            return tool_text_result(
                format!(
                    "Daily data limit of your {whose} reached ({:.1} MB). It resets at 00:00 UTC.",
                    max as f64 / 1_048_576.0
                ),
                true,
            );
        }
    }

    if let (Some(b), Some((left, reached))) = (&budget, allowed) {
        b.allow(left, reached);
    }

    // Last of the checks: the limiter records a hit, so a call refused above must not use a slot.
    // The key's own pace first, so that a key held back does not take the account's slots.
    let rates = [
        token.and_then(|t| t.rate_per_minute.map(|l| (token_slot(t.id), l, "key"))),
        user.rate_per_minute.map(|l| (user.id, l, "account")),
    ];
    // The slots taken are given back if the account then refuses the call, or if the client goes
    // away while the call waits (this future dropped); they are kept once the call goes ahead.
    let mut taken = Vec::new();
    for (slot, limit, whose) in rates.into_iter().flatten() {
        match state.limiter.acquire(slot, limit).await {
            Ok(s) => taken.push(s),
            Err(wait) => {
                drop(taken);
                log(Outcome::Limited, 0, Some(format!("{whose} rate limit {limit}/min"))).await;
                let message =
                    format!("Rate limit reached ({limit} calls per minute for your {whose}). Retry in about {wait} s.");
                return retry_result(&message, whose, wait.max(1));
            }
        }
    }
    taken.into_iter().for_each(Slot::keep);
    let mut unfinished = Unfinished {
        db: state.db.clone(),
        entry: Some(UsageEntry {
            user_id: user.id,
            token_id: token.map(|t| t.id),
            ts: db::now(),
            tool: tool.name.to_string(),
            outcome: if waits { Outcome::Job } else { Outcome::Error },
            bytes: 0,
            duration_ms: 0,
            detail: Some("cancelled by the client".into()),
            more_calls: 0,
        }),
        budget: budget.clone(),
        started,
        // A portfolio job shares its call's meter and logs its own data.
        meter: progress::meter().filter(|_| tool.name != "portfolio_stats"),
    };

    let mut unknown_cpc = Vec::new();
    let limits = response_limits(state, user);
    let key = if tool.name == "quota_status" {
        let today = state.db.quota_usage_today(user.id).await.unwrap_or_default();
        let mut k = json!({ "used_today": { "requests": today.requests, "bytes": today.bytes } });
        for (name, v) in [
            ("per_minute", user.rate_per_minute),
            ("daily_requests", user.daily_requests),
            ("daily_bytes", user.daily_bytes),
        ] {
            if let Some(v) = v {
                k[name] = json!(v);
            }
        }
        // The key's own limits, when it has any: the lower of the two applies.
        if let Some(t) = token {
            let mine = state.db.token_quota_usage_today(t.id).await.unwrap_or_default();
            let mut own = json!({ "name": t.name, "used_today": { "requests": mine.requests, "bytes": mine.bytes } });
            for (name, v) in [
                ("per_minute", t.rate_per_minute),
                ("daily_requests", t.daily_requests),
                ("daily_bytes", t.daily_bytes),
            ] {
                if let Some(v) = v {
                    own[name] = json!(v);
                }
            }
            if let Some(e) = t.expires_at {
                own["expires_at"] =
                    json!(chrono::DateTime::from_timestamp(e, 0).map(|d| d.to_rfc3339()));
            }
            k["token"] = own;
        }
        Some(k)
    } else {
        None
    };
    let may_use_tool = |n: &str| user.may_use(n);
    let may_reach = |id: &str| user.may_reach(id);
    let caller = tools::Caller {
        user_id: user.id,
        token_id: token.map(|t| t.id),
        limits: &limits,
        results: &state.results,
        families: &state.families,
        searches: &state.searches,
        jobs: &state.jobs,
        key,
        db: &state.db,
        may_use: &may_use_tool,
        may_reach: &may_reach,
        watch_hours: state.config.watch_hours,
        archives: &state.archives,
        sources: &state.sources,
    };
    let result =
        tools::call(&state.sources.ops, &state.titles, tool, &args, &caller, &mut unknown_cpc)
            .await;
    unfinished.entry = None;
    if !unknown_cpc.is_empty() {
        let rows =
            unknown_cpc.into_iter().map(|u| (u.symbol, u.nearest, u.in_title_index)).collect();
        if let Err(e) = state.db.record_unknown_cpc(user.id, rows).await {
            tracing::error!("failed to record unknown CPC symbols: {e:#}");
        }
    }
    match result {
        Ok(out) => {
            let (outcome, detail) = match waits {
                true => (Outcome::Job, Some("waited for the job".into())),
                false => (Outcome::Ok, out.detail),
            };
            log(outcome, out.bytes, detail).await;
            let mut result = json!({ "content": out.content, "isError": false });
            // The same JSON as the text block, which stays for clients before structured output.
            if crate::outputs::schema(tool.name).is_some() {
                result["structuredContent"] = crate::outputs::structured(&out.content);
            }
            result
        }
        Err(e) => {
            let text = e.to_string();
            if let ToolError::Ops(err) = &e {
                tracing::info!(user = %user.name, tool = tool.name, "OPS call failed: {err}");
            }
            log(Outcome::Error, 0, Some(text.clone())).await;
            match e.retry_after() {
                Some((service, secs)) => retry_result(&text, service, secs),
                None => tool_text_result(text, true),
            }
        }
    }
}

/// The response sizes `user` may get: the server's default and ceiling, and the user's own ceiling.
fn response_limits(state: &AppState, user: &db::User) -> tools::ResponseLimits {
    let c = &state.config;
    tools::ResponseLimits::new(
        c.max_response_chars,
        c.max_response_chars_ceiling,
        user.max_response_chars,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        for v in
            ["Bearer k1", "bearer k1", "BEARER k1", "BeArEr\tk1", "Bearer   k1  ", " Bearer k1"]
        {
            assert_eq!(bearer_key(v), Some("k1"), "{v:?}");
        }
        for v in ["Bearer", "Bearer ", "Basic k1", "Bearerk1", "k1", ""] {
            assert_eq!(bearer_key(v), None, "{v:?}");
        }
    }

    #[test]
    fn instructions_name_every_tool_beyond_ops() {
        // An agent reads the instructions first: a tool they leave out is easily overlooked.
        for t in crate::tools::catalog() {
            if !crate::tools::uses_ops(t.name) && !crate::tools::answered_locally(t.name) {
                assert!(
                    INSTRUCTIONS.contains(t.name),
                    "{} is not in the server instructions",
                    t.name
                );
            }
        }
        assert!(INSTRUCTIONS.contains("resolve_npl"));
    }

    #[test]
    fn keys_hash_and_prefix() {
        let (k, p) = generate_key();
        assert!(k.starts_with("anteria_") && k.len() == 8 + 48);
        assert!(k.starts_with(&p));
        assert_eq!(hash_key(&k), hash_key(&k));
        assert_ne!(hash_key(&k), hash_key(&generate_key().0));
    }

    #[test]
    fn limiter_window() {
        let l = RateLimiter::default();
        let now = Instant::now();
        assert!(l.try_hit(1, 2, now, true).is_ok());
        // Looking does not count.
        assert!(l.try_hit(1, 2, now, false).is_ok());
        assert!(l.try_hit(1, 2, now, true).is_ok());
        let wait = l.try_hit(1, 2, now, true).unwrap_err();
        assert_eq!(wait, Duration::from_secs(60));
        assert!(l.try_hit(2, 2, now, true).is_ok());
        assert!(l.try_hit(3, 0, now, true).is_err());
    }

    #[tokio::test]
    async fn limiter_holds_calls_in_order_and_refuses_long_waits() {
        let l = RateLimiter::default();
        // A full window that frees one slot in 0.3 s and the next in 30 s.
        let ago = |ms: u64| {
            Instant::now().checked_sub(Duration::from_millis(ms)).expect("uptime above 60 s")
        };
        l.record(1, ago(59_700));
        l.record(1, ago(30_000));
        // A client without progress messages: calls are held at most ops::MAX_HOLD (30 s).
        let ctx = progress::CallContext { user_id: 1, ..Default::default() };
        let started = Instant::now();
        let (first, second) =
            progress::scope(ctx, async { tokio::join!(l.acquire(1, 2), l.acquire(1, 2)) }).await;
        assert!(first.is_ok_and(|s| {
            s.keep();
            true
        }));
        assert!(started.elapsed() >= Duration::from_millis(250), "{:?}", started.elapsed());
        // The second would wait for the slot freed 30 s from now plus its turn: refused.
        assert!(second.as_ref().is_err_and(|s| *s >= 30), "{second:?}");
    }

    #[tokio::test]
    async fn limiter_holds_streamed_calls_for_a_whole_window() {
        let l = RateLimiter::default();
        let ago = |ms: u64| {
            Instant::now().checked_sub(Duration::from_millis(ms)).expect("uptime above 60 s")
        };
        // The slot frees in 0.5 s.
        l.record(1, ago(59_500));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = progress::CallContext { user_id: 1, progress: Some(tx), ..Default::default() };
        let started = Instant::now();
        progress::scope(ctx.clone(), l.acquire(1, 1)).await.unwrap().keep();
        assert!(started.elapsed() >= Duration::from_millis(450), "{:?}", started.elapsed());
        let note = rx.recv().await.unwrap();
        assert!(note.contains("1 calls per minute"), "{note}");
        // A client that streams may be held a whole window; one that does not, only 30 s.
        assert_eq!(
            progress::scope(ctx, async { crate::ops::max_hold() }).await,
            crate::ops::MAX_HOLD_STREAMING
        );
        let silent = progress::CallContext { user_id: 1, ..Default::default() };
        assert_eq!(
            progress::scope(silent, async { crate::ops::max_hold() }).await,
            crate::ops::MAX_HOLD
        );
        assert!(
            crate::ops::MAX_HOLD_STREAMING > Duration::from_secs(60),
            "covers a whole pacing window"
        );
    }

    #[tokio::test]
    async fn a_dropped_slot_gives_back_its_own_hit() {
        let l = RateLimiter::default();
        // Call A takes a slot, then waits on another limit; call B of the same key takes one and runs.
        let a = l.acquire(-1, 5).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        let b = l.acquire(-1, 5).await.unwrap();
        let b_at = b.at.unwrap();
        b.keep();
        // A is refused (or its client goes away): A's hit goes, B's stays.
        drop(a);
        assert_eq!(l.windows.lock().unwrap()[&-1], [b_at]);
        // A slot whose hit already left the window takes nothing from the calls that ran.
        let c = l.acquire(-2, 5).await.unwrap();
        let later = Instant::now() + Duration::from_secs(61);
        assert!(l.try_hit(-2, 5, later, true).is_ok(), "prunes C's hit and records a new one");
        drop(c);
        assert_eq!(l.windows.lock().unwrap()[&-2], [later]);
    }

    #[test]
    fn running_calls_are_counted_until_dropped() {
        let l = RateLimiter::default();
        let (a, before) = l.start(1);
        assert_eq!(before, 0);
        let (b, before) = l.start(1);
        assert_eq!(before, 1, "the first call is still running");
        assert_eq!(l.start(2).1, 0, "per key");
        drop(a);
        drop(b);
        assert_eq!(l.start(1).1, 0);
        assert!(l.running.lock().unwrap().get(&1).is_none_or(|n| *n <= 1));
    }

    #[test]
    fn last_used_is_written_once_a_minute() {
        let l = RateLimiter::default();
        let now = Instant::now();
        assert!(l.should_touch(1, now));
        assert!(!l.should_touch(1, now + Duration::from_secs(30)));
        assert!(l.should_touch(2, now), "per key");
        assert!(l.should_touch(1, now + TOUCH_EVERY));
    }

    #[test]
    fn log_levels() {
        let l = LogLevels::default();
        assert!(l.wants(1, "debug"));
        assert!(l.set(1, "warning") && !l.set(1, "loud"));
        assert!(!l.wants(1, "info") && l.wants(1, "error") && l.wants(2, "info"));
    }
}
