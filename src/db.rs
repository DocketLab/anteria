//! SQLite persistence: accounts, their tokens, permissions and limits, the usage log and the
//! admin audit log.
//!
//! An **account** (table `users`) is a person: they sign in to the web pages with a password and
//! optional two-factor code, and the admin sets their ceiling (the tools and outside services they
//! may use, and their limits). An account creates **tokens** (table `tokens`), the keys MCP
//! clients send; each narrows the account's ceiling. A call runs as the account, restricted to
//! what both allow (see `effective`).

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::sync::{Arc, Mutex};

/// The database handle, cheap to clone. Every query runs on a blocking thread (see `Db::call`)
/// holding the one connection.
#[derive(Clone)]
pub struct Db {
    /// The one SQLite connection, behind a lock: SQLite writes one at a time anyway.
    conn: Arc<Mutex<Connection>>,
}

/// An account, or, as an MCP call sees it, an account narrowed by the token the call came with
/// (see [`effective`]).
#[derive(Clone, Debug)]
pub struct User {
    /// Row id.
    pub id: i64,
    /// Also the sign-in name.
    pub name: String,
    /// Contact address, shown to admins only.
    pub email: Option<String>,
    /// The admin's notes about the account.
    pub notes: Option<String>,
    /// A disabled account cannot sign in, and its keys are refused.
    pub enabled: bool,
    /// May use the admin pages.
    pub is_admin: bool,
    /// Two-factor sign-in is on.
    pub mfa_on: bool,
    /// The admin requires two-factor sign-in: the account reaches nothing else until it is on.
    pub mfa_required: bool,
    /// A password is set (else the account waits for its setup link).
    pub has_password: bool,
    /// The tools it may call (an account's ceiling; narrowed by the token for a call).
    pub allowed_tools: Vec<String>,
    /// The outside services it may reach, by [`crate::tools::ExternalService::id`]; `None`: all.
    pub allowed_services: Option<Vec<String>>,
    /// Of those, only the ones marked as trusted at the time of each call (see
    /// `server_tools::restrict`): a service whose mark is removed is no longer reached.
    pub trusted_only: bool,
    /// Calls per minute, for all its keys together; `None`: no limit.
    pub rate_per_minute: Option<i64>,
    /// Calls per day (UTC), for all its keys together; `None`: no limit.
    pub daily_requests: Option<i64>,
    /// Bytes received from outside services per day (UTC); `None`: no limit.
    pub daily_bytes: Option<i64>,
    /// The longest result (in characters) this user may ask for with `max_chars`; None: the
    /// server's ceiling. See `tools::ResponseLimits`.
    pub max_response_chars: Option<i64>,
    /// When the account was created, in Unix seconds.
    pub created_at: i64,
    /// When one of its keys was last used (written at most once a minute).
    pub last_used_at: Option<i64>,
    /// For an MCP call: the token it came with, whose own limits apply on top of the account's.
    pub token: Option<Token>,
}

impl User {
    /// Whether the user may call `tool`.
    pub fn may_use(&self, tool: &str) -> bool {
        self.allowed_tools.iter().any(|t| t == tool)
    }

    /// Whether calls may send requests to the outside service `id`.
    pub fn may_reach(&self, id: &str) -> bool {
        self.allowed_services.as_ref().is_none_or(|s| s.iter().any(|x| x == id))
    }
}

/// An MCP key of an account. The tools, services and limits narrow the account's; `None` means
/// "as the account".
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    /// Row id.
    pub id: i64,
    /// The account it belongs to.
    pub user_id: i64,
    /// Its name, unique within the account.
    pub name: String,
    /// The first characters of the key, to recognise it (only the key's hash is stored).
    pub key_prefix: String,
    /// A disabled token's key is refused.
    pub enabled: bool,
    /// The tools it allows, within the account's; `None`: all of the account's.
    pub allowed_tools: Option<Vec<String>>,
    /// The services it allows, within the account's; `None`: all of the account's.
    pub allowed_services: Option<Vec<String>>,
    /// Only the services marked as trusted at the time of each call.
    pub trusted_only: bool,
    /// Its own calls per minute, on top of the account's.
    pub rate_per_minute: Option<i64>,
    /// Its own calls per day, on top of the account's.
    pub daily_requests: Option<i64>,
    /// Its own bytes per day, on top of the account's.
    pub daily_bytes: Option<i64>,
    /// Its own response size ceiling.
    pub max_response_chars: Option<i64>,
    /// Unix time after which the key is refused.
    pub expires_at: Option<i64>,
    /// When it was created, in Unix seconds.
    pub created_at: i64,
    /// When its key was last used.
    pub last_used_at: Option<i64>,
}

impl Token {
    /// Whether the key is refused at time `at` for having expired.
    pub fn expired(&self, at: i64) -> bool {
        self.expires_at.is_some_and(|e| e <= at)
    }
}

/// Editable fields of a token.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenFields {
    /// See [`Token::name`].
    pub name: String,
    /// See [`Token::enabled`].
    pub enabled: bool,
    /// See [`Token::allowed_tools`].
    pub allowed_tools: Option<Vec<String>>,
    /// See [`Token::allowed_services`].
    pub allowed_services: Option<Vec<String>>,
    /// See [`Token::trusted_only`].
    pub trusted_only: bool,
    /// See [`Token::rate_per_minute`].
    pub rate_per_minute: Option<i64>,
    /// See [`Token::daily_requests`].
    pub daily_requests: Option<i64>,
    /// See [`Token::daily_bytes`].
    pub daily_bytes: Option<i64>,
    /// See [`Token::max_response_chars`].
    pub max_response_chars: Option<i64>,
    /// See [`Token::expires_at`].
    pub expires_at: Option<i64>,
}

/// The lower of two optional limits (`None`: no limit).
fn lower(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// `account` as a call with `token` sees it: the tools and services both allow. The account's
/// limits stay on the account (all its tokens count together); the token's own are in `token`.
/// The response size is the lower of the two.
pub fn effective(account: &User, token: &Token) -> User {
    let mut u = account.clone();
    if let Some(t) = &token.allowed_tools {
        u.allowed_tools.retain(|x| t.contains(x));
    }
    u.allowed_services = match (&account.allowed_services, &token.allowed_services) {
        (None, t) => t.clone(),
        (a, None) => a.clone(),
        (Some(a), Some(t)) => Some(a.iter().filter(|x| t.contains(x)).cloned().collect()),
    };
    u.trusted_only = account.trusted_only || token.trusted_only;
    u.max_response_chars = lower(account.max_response_chars, token.max_response_chars);
    u.token = Some(token.clone());
    u
}

/// What an account signs in with. Kept apart from [`User`], which pages and calls pass around.
#[derive(Clone, Debug)]
pub struct SignIn {
    /// Row id.
    pub id: i64,
    /// The sign-in name.
    pub name: String,
    /// A disabled account cannot sign in.
    pub enabled: bool,
    /// May use the admin pages.
    pub is_admin: bool,
    /// Argon2id PHC string; `None` until the setup link is used.
    pub password_hash: Option<String>,
    /// The TOTP secret sealed with the master key, when two-factor sign-in is on.
    pub mfa: Option<String>,
    /// An admin requires two-factor sign-in for the account.
    pub mfa_required: bool,
    /// The last TOTP time step accepted, so that a code is not used twice.
    pub totp_step: i64,
}

/// Editable fields of a user, shared by "create" and "update".
#[derive(Clone, Debug, Default)]
pub struct UserFields {
    /// See [`User::name`].
    pub name: String,
    /// See [`User::email`].
    pub email: Option<String>,
    /// See [`User::notes`].
    pub notes: Option<String>,
    /// See [`User::enabled`].
    pub enabled: bool,
    /// See [`User::is_admin`].
    pub is_admin: bool,
    /// See [`User::mfa_required`].
    pub mfa_required: bool,
    /// See [`User::allowed_tools`].
    pub allowed_tools: Vec<String>,
    /// See [`User::allowed_services`].
    pub allowed_services: Option<Vec<String>>,
    /// See [`User::trusted_only`].
    pub trusted_only: bool,
    /// See [`User::rate_per_minute`].
    pub rate_per_minute: Option<i64>,
    /// See [`User::daily_requests`].
    pub daily_requests: Option<i64>,
    /// See [`User::daily_bytes`].
    pub daily_bytes: Option<i64>,
    /// See [`User::max_response_chars`].
    pub max_response_chars: Option<i64>,
}

/// Counts of calls over a period.
#[derive(Clone, Copy, Debug, Default)]
pub struct UsageSummary {
    /// Calls that reached OPS (outcome `ok` or `error`). These count against daily limits.
    pub requests: i64,
    /// Of `requests`, those that failed.
    pub errors: i64,
    /// Calls refused locally (permission denied or limit reached).
    pub refused: i64,
    /// Bytes received from outside services.
    pub bytes: i64,
}

/// One call, as written to the usage log.
#[derive(Clone, Debug)]
pub struct UsageEntry {
    /// The account the call ran as.
    pub user_id: i64,
    /// The token the call came with (`None` for a watch run, which acts as the account).
    pub token_id: Option<i64>,
    /// When the call started, in Unix seconds.
    pub ts: i64,
    /// The tool called, or `watch` for a watch run.
    pub tool: String,
    /// How it ended.
    pub outcome: Outcome,
    /// Bytes received from outside services.
    pub bytes: i64,
    /// How long it took.
    pub duration_ms: i64,
    /// A note: the error, or what part of the call failed.
    pub detail: Option<String>,
    /// Calls it counts for beyond its own: the OPS requests it sent after the first.
    pub more_calls: i64,
}

/// How a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It succeeded.
    Ok,
    /// It reached the outside service and failed.
    Error,
    /// Refused: the tool or service is not allowed.
    Denied,
    /// Refused: a limit was reached.
    Limited,
    /// What a `portfolio_stats` job sends (one entry a day, updated at each search: see
    /// `Db::log_job_search`), whose searches each count as a call; or a call that only waited for
    /// a job, which counts as none.
    Job,
}

impl Outcome {
    /// The value stored in `usage.outcome`.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Error => "error",
            Outcome::Denied => "denied",
            Outcome::Limited => "limited",
            Outcome::Job => "job",
        }
    }
}

/// A usage log entry as the dashboard lists it.
#[derive(Clone, Debug)]
pub struct UsageRow {
    /// When the call started.
    pub ts: i64,
    /// The account.
    pub user_id: i64,
    /// The account's name.
    pub user_name: String,
    /// The tool.
    pub tool: String,
    /// `ok`, `error`, `denied`, `limited` or `job`.
    pub outcome: String,
    /// Bytes received.
    pub bytes: i64,
    /// Duration.
    pub duration_ms: i64,
    /// The entry's note.
    pub detail: Option<String>,
}

/// Calls of one tool over a period.
#[derive(Clone, Debug)]
pub struct ToolBreakdown {
    /// The tool.
    pub tool: String,
    /// Calls that reached the outside service.
    pub requests: i64,
    /// Of those, the failed ones.
    pub errors: i64,
    /// Calls refused locally.
    pub refused: i64,
    /// Bytes received.
    pub bytes: i64,
}

/// One user's calls of one tool (see `Db::tool_users`).
#[derive(Clone, Debug)]
pub struct ToolUserRow {
    /// The account.
    pub user_id: i64,
    /// Its name.
    pub user_name: String,
    /// Its calls of the tool.
    pub summary: UsageSummary,
    /// Mean duration of the calls not refused (outcome ok or error), in milliseconds.
    pub avg_ms: i64,
    /// Its last call, in Unix seconds.
    pub last_ts: i64,
}

/// What one call asked of one outside service (see `crate::progress::Meter`).
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceUse {
    /// An `ExternalService::id`.
    pub service: String,
    /// Requests sent.
    pub requests: i64,
    /// Of those, the failed ones.
    pub failures: i64,
    /// Bytes received.
    pub bytes: i64,
}

/// Which calls a statistic counts: `None` counts all. `since` is a Unix time.
#[derive(Clone, Debug, Default)]
pub struct UsageFilter {
    /// Only this account.
    pub user_id: Option<i64>,
    /// Only this token.
    pub token_id: Option<i64>,
    /// Only this tool.
    pub tool: Option<String>,
    /// An `ExternalService::id`; only the per-service statistics use it.
    pub service: Option<String>,
    /// Only calls from this time on (Unix seconds).
    pub since: i64,
}

/// How a usage statistic is grouped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// By tool.
    Tool,
    /// By outside service.
    Service,
    /// By account.
    Account,
    /// By token (calls without a token per account).
    Token,
}

/// One group of calls (see [`Group`]): its key (tool name, service id, account or token id) and,
/// for accounts and tokens, a name to show.
#[derive(Clone, Debug)]
pub struct GroupRow {
    /// What identifies the group (tool name, service id, account id, token id).
    pub key: String,
    /// The name shown for it.
    pub label: String,
    /// The account of the group (for `Group::Account` and `Group::Token`).
    pub user_id: Option<i64>,
    /// Its calls.
    pub summary: UsageSummary,
    /// Mean duration of the calls not refused, in milliseconds.
    pub avg_ms: i64,
    /// Its last call, in Unix seconds.
    pub last_ts: i64,
}

/// One group of requests to outside services (see [`Group`]).
#[derive(Clone, Debug)]
pub struct ServiceRow {
    /// What identifies the group.
    pub key: String,
    /// The name shown for it.
    pub label: String,
    /// The account of the group, when grouped by account or token.
    pub user_id: Option<i64>,
    /// Calls (tool calls and watch runs) that sent at least one request.
    pub calls: i64,
    /// Requests sent to the service.
    pub requests: i64,
    /// Of those, the failed ones.
    pub failures: i64,
    /// Bytes received.
    pub bytes: i64,
    /// The last request, in Unix seconds.
    pub last_ts: i64,
}

/// One call's requests to one outside service, for the latest-requests list.
#[derive(Clone, Debug)]
pub struct ServiceUseRow {
    /// When the call started.
    pub ts: i64,
    /// The account.
    pub user_id: i64,
    /// Its name.
    pub user_name: String,
    /// The token used, if any and still there.
    pub token_name: Option<String>,
    /// The tool, or `watch`.
    pub tool: String,
    /// What the call asked of the service.
    pub usage: ServiceUse,
}

/// A token offered in the dashboard's filter.
#[derive(Clone, Debug)]
pub struct TokenChoice {
    /// Token id.
    pub id: i64,
    /// Its account.
    pub user_id: i64,
    /// The account's name.
    pub user_name: String,
    /// The token's name.
    pub name: String,
}

/// The `WHERE` part for a [`UsageFilter`] on the table aliased `g`, with its parameters from ?1.
const FILTER_SQL: &str = "(?1 IS NULL OR g.user_id = ?1) AND (?2 IS NULL OR g.token_id = ?2) \
     AND (?3 IS NULL OR g.tool = ?3) AND g.ts >= ?4";
/// [`FILTER_SQL`] with the service (?5), for `service_usage`.
const SERVICE_FILTER_SQL: &str =
    "(?1 IS NULL OR g.user_id = ?1) AND (?2 IS NULL OR g.token_id = ?2) \
     AND (?3 IS NULL OR g.tool = ?3) AND g.ts >= ?4 AND (?5 IS NULL OR g.service = ?5)";
/// The name a group of calls without a token goes by.
pub const NO_TOKEN: &str = "no token (watch runs, deleted tokens)";

/// The columns and joins that group calls (`g`, joined with `users u` and `tokens t`) by `group`:
/// (key expression, label expression, account id expression).
fn group_sql(group: Group) -> (&'static str, String, &'static str) {
    match group {
        Group::Tool => ("g.tool", "g.tool".into(), "NULL"),
        Group::Service => ("g.service", "g.service".into(), "NULL"),
        Group::Account => ("CAST(g.user_id AS TEXT)", "MAX(u.name)".into(), "g.user_id"),
        Group::Token => (
            "COALESCE(CAST(g.token_id AS TEXT), 'none-' || g.user_id)",
            format!("MAX(u.name) || ' · ' || COALESCE(MAX(t.name), '{NO_TOKEN}')"),
            "g.user_id",
        ),
    }
}

/// One day of a usage chart.
#[derive(Clone, Debug)]
pub struct DayPoint {
    /// "YYYY-MM-DD" (UTC).
    pub day: String,
    /// Calls that reached an outside service.
    pub requests: i64,
    /// Bytes received.
    pub bytes: i64,
}

/// An entry of the admin audit log.
#[derive(Clone, Debug)]
pub struct AuditRow {
    /// When, in Unix seconds.
    pub ts: i64,
    /// Who: an admin's name, or `-` for the server itself.
    pub actor: String,
    /// What was done, e.g. `create token`.
    pub action: String,
    /// What it was done to.
    pub target: Option<String>,
    /// More about it.
    pub detail: Option<String>,
}

/// A CPC symbol OPS no longer knows, as requested by users (see `record_unknown_cpc`).
#[derive(Clone, Debug)]
pub struct UnknownCpcRow {
    /// The symbol.
    pub symbol: String,
    /// How many calls asked for it.
    pub hits: i64,
    /// First time, in Unix seconds.
    pub first_seen: i64,
    /// Last time, in Unix seconds.
    pub last_seen: i64,
    /// The account of the last call.
    pub last_user_id: Option<i64>,
    /// That account's name.
    pub last_user_name: Option<String>,
    /// The nearest symbol that still exists, if one was found.
    pub nearest: Option<String>,
    /// The local title index still listed it when last seen (None: no index loaded).
    pub in_title_index: Option<bool>,
}

/// An admin's override of a prompt's texts (see `prompts.rs`). `None` fields inherit.
#[derive(Clone, Debug)]
pub struct PromptOverride {
    /// The prompt's name.
    pub prompt: String,
    /// `None`: server-wide.
    pub user_id: Option<i64>,
    /// Its title, when overridden.
    pub title: Option<String>,
    /// Its description, when overridden.
    pub description: Option<String>,
    /// Its template, when overridden.
    pub template: Option<String>,
    /// When it was saved, in Unix seconds.
    pub updated_at: i64,
    /// Who saved it.
    pub updated_by: String,
}

impl PromptOverride {
    /// Whether no field is overridden.
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.description.is_none() && self.template.is_none()
    }
}

/// An admin's override of a skill's texts (see `skills.rs`). `None` fields inherit.
#[derive(Clone, Debug)]
pub struct SkillOverride {
    /// The skill's name.
    pub skill: String,
    /// `None`: server-wide.
    pub user_id: Option<i64>,
    /// Its description, when overridden.
    pub description: Option<String>,
    /// Its text, when overridden.
    pub template: Option<String>,
    /// When it was saved, in Unix seconds.
    pub updated_at: i64,
    /// Who saved it.
    pub updated_by: String,
}

impl SkillOverride {
    /// Whether no field is overridden.
    pub fn is_empty(&self) -> bool {
        self.description.is_none() && self.template.is_none()
    }
}

/// A Markdown resource added by an admin, served next to the built-in guides (see `guides.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomResource {
    /// The last segment of its URI, `anteria://guides/<name>`; fixed once created.
    pub name: String,
    /// Its title.
    pub title: String,
    /// What it holds, shown to the model to decide whether to read it.
    pub description: String,
    /// The Markdown text.
    pub text: String,
    /// When it was saved, in Unix seconds.
    pub updated_at: i64,
    /// Who saved it.
    pub updated_by: String,
}

/// Setting "on" or "off": log every OPS request with its query (admin Settings, read at startup).
pub const LOG_QUERIES: &str = "log_queries";

/// Setting "on" or "off": search arXiv in the local copy of its metadata instead of asking arXiv
/// (admin Settings, read at startup; see `crate::arxiv_local`).
pub const ARXIV_LOCAL: &str = "arxiv_local";

/// A watch (see `crate::watch`). `snapshot` is only read by [`Db::watch`].
#[derive(Clone, Debug)]
pub struct WatchRow {
    /// Row id; users see it as `w<id>`.
    pub id: i64,
    /// The owner.
    pub user_id: i64,
    /// The owner's name.
    pub user_name: String,
    /// The name the user gave it.
    pub name: String,
    /// A query watch's CQL query.
    pub query: Option<String>,
    /// A numbers watch's numbers.
    pub numbers: Vec<String>,
    /// `epodoc` or `docdb`, for the numbers.
    pub format: String,
    /// `daily` or `weekly`.
    pub frequency: String,
    /// When it was created, in Unix seconds.
    pub created_at: i64,
    /// When it last ran.
    pub last_run_at: Option<i64>,
    /// Start of its last run without an error: what came before it has been read.
    pub complete_at: Option<i64>,
    /// When it is due next (the run waits for the night window).
    pub next_run_at: i64,
    /// An admin pressed "Run now".
    pub run_now: bool,
    /// The last run's error, if it had one.
    pub last_error: Option<String>,
    /// The last run's note.
    pub last_note: Option<String>,
    /// OPS requests of the last run.
    pub last_requests: i64,
    /// OPS requests of every run.
    pub total_requests: i64,
    /// The id of the last change the user has read.
    pub seen_up_to: i64,
    /// Changes not yet read with the `watch` tool.
    pub unseen: i64,
    /// What the last run saw, as JSON (only read when needed).
    pub snapshot: Option<String>,
}

/// A new watch.
pub struct NewWatch {
    /// The owner.
    pub user_id: i64,
    /// Its name.
    pub name: String,
    /// See [`WatchRow::query`].
    pub query: Option<String>,
    /// See [`WatchRow::numbers`].
    pub numbers: Vec<String>,
    /// See [`WatchRow::format`].
    pub format: String,
    /// See [`WatchRow::frequency`].
    pub frequency: String,
    /// When it first runs.
    pub next_run_at: i64,
}

/// The outcome of a watch run, saved by [`Db::finish_watch_run`].
pub struct WatchRun {
    /// When the run started.
    pub started_at: i64,
    /// When the watch is due next.
    pub next_run_at: i64,
    /// None keeps the snapshot as it was (a run that failed before reading anything).
    pub snapshot: Option<String>,
    /// The changes found, as JSON.
    pub changes: Vec<String>,
    /// OPS requests sent.
    pub requests: i64,
    /// Why the run failed, in part or whole.
    pub error: Option<String>,
    /// A note for the user.
    pub note: Option<String>,
}

/// The columns [`watch_from_row`] reads, with the count of unread changes.
const WATCH_COLS: &str = "w.id, w.user_id, u.name, w.name, w.query, w.numbers, w.format, w.frequency, w.created_at, \
    w.last_run_at, w.next_run_at, w.run_now, w.last_error, w.last_note, w.last_requests, w.total_requests, w.seen_up_to, \
    (SELECT COUNT(*) FROM watch_changes c WHERE c.watch_id = w.id AND c.id > w.seen_up_to), w.complete_at";

/// A watch from a row of [`WATCH_COLS`] (plus `w.snapshot` when `snapshot`).
fn watch_from_row(r: &Row, snapshot: bool) -> rusqlite::Result<WatchRow> {
    let numbers: Option<String> = r.get(5)?;
    Ok(WatchRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        user_name: r.get(2)?,
        name: r.get(3)?,
        query: r.get(4)?,
        numbers: numbers.and_then(|n| serde_json::from_str(&n).ok()).unwrap_or_default(),
        format: r.get(6)?,
        frequency: r.get(7)?,
        created_at: r.get(8)?,
        last_run_at: r.get(9)?,
        next_run_at: r.get(10)?,
        run_now: r.get::<_, i64>(11)? != 0,
        last_error: r.get(12)?,
        last_note: r.get(13)?,
        last_requests: r.get(14)?,
        total_requests: r.get(15)?,
        seen_up_to: r.get(16)?,
        unseen: r.get(17)?,
        complete_at: r.get(18)?,
        snapshot: if snapshot { r.get(19)? } else { None },
    })
}

/// The tables and indexes, created when missing.
const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

-- Accounts. The ceiling (allowed_tools, allowed_services, limits) is set by an admin.
CREATE TABLE IF NOT EXISTS users (
    id               INTEGER PRIMARY KEY,
    name             TEXT NOT NULL UNIQUE,
    email            TEXT,
    notes            TEXT,
    enabled          INTEGER NOT NULL DEFAULT 1,
    is_admin         INTEGER NOT NULL DEFAULT 0,
    password_hash    TEXT,
    mfa              TEXT,
    mfa_required     INTEGER NOT NULL DEFAULT 0,
    totp_step        INTEGER NOT NULL DEFAULT 0,
    -- SHA-256 of the one-time setup link's token, and when it stops working.
    setup_hash       TEXT UNIQUE,
    setup_expires_at INTEGER,
    allowed_tools    TEXT NOT NULL DEFAULT '[]',
    allowed_services TEXT,
    rate_per_minute  INTEGER,
    daily_requests   INTEGER,
    daily_bytes      INTEGER,
    max_response_chars INTEGER,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    last_used_at     INTEGER
);

-- MCP keys of an account. NULL tools, services and limits: as the account.
CREATE TABLE IF NOT EXISTS tokens (
    id               INTEGER PRIMARY KEY,
    user_id          INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name             TEXT NOT NULL,
    key_prefix       TEXT NOT NULL,
    key_hash         TEXT NOT NULL UNIQUE,
    enabled          INTEGER NOT NULL DEFAULT 1,
    allowed_tools    TEXT,
    allowed_services TEXT,
    rate_per_minute  INTEGER,
    daily_requests   INTEGER,
    daily_bytes      INTEGER,
    max_response_chars INTEGER,
    expires_at       INTEGER,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    last_used_at     INTEGER
);
CREATE INDEX IF NOT EXISTS tokens_user ON tokens(user_id);

CREATE TABLE IF NOT EXISTS usage (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_id     INTEGER REFERENCES tokens(id) ON DELETE SET NULL,
    ts           INTEGER NOT NULL,
    tool         TEXT NOT NULL,
    outcome      TEXT NOT NULL,
    bytes        INTEGER NOT NULL DEFAULT 0,
    duration_ms  INTEGER NOT NULL DEFAULT 0,
    detail       TEXT,
    -- Calls it counts for beyond the one of an 'ok' or 'error': the OPS requests a call sent after
    -- its first, or every search of a portfolio job ('job').
    more_calls   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS usage_user_ts ON usage(user_id, ts);
CREATE INDEX IF NOT EXISTS usage_token_ts ON usage(token_id, ts);
CREATE INDEX IF NOT EXISTS usage_ts ON usage(ts);

-- What each call (a tool call or a watch run) asked of each outside service: requests, failed
-- requests and bytes received (see progress::Meter). `service` is an ExternalService id; `tool`
-- is the tool called, or 'watch' for a watch run, which has no token.
CREATE TABLE IF NOT EXISTS service_usage (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_id     INTEGER REFERENCES tokens(id) ON DELETE SET NULL,
    ts           INTEGER NOT NULL,
    tool         TEXT NOT NULL,
    service      TEXT NOT NULL,
    requests     INTEGER NOT NULL,
    failures     INTEGER NOT NULL,
    bytes        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS service_usage_ts ON service_usage(ts);
CREATE INDEX IF NOT EXISTS service_usage_user_ts ON service_usage(user_id, ts);
CREATE INDEX IF NOT EXISTS service_usage_token_ts ON service_usage(token_id, ts);

-- What the usage log held for a user's UTC day when an admin cleared it, so that daily limits
-- still count those calls (see Db::clear_activity).
CREATE TABLE IF NOT EXISTS usage_carry (
    user_id   INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    day       INTEGER NOT NULL,
    requests  INTEGER NOT NULL,
    bytes     INTEGER NOT NULL,
    PRIMARY KEY (user_id, day)
);

-- The same per token, for the tokens' own daily limits.
CREATE TABLE IF NOT EXISTS token_usage_carry (
    token_id  INTEGER NOT NULL REFERENCES tokens(id) ON DELETE CASCADE,
    day       INTEGER NOT NULL,
    requests  INTEGER NOT NULL,
    bytes     INTEGER NOT NULL,
    PRIMARY KEY (token_id, day)
);

CREATE TABLE IF NOT EXISTS audit (
    id      INTEGER PRIMARY KEY,
    ts      INTEGER NOT NULL,
    actor   TEXT NOT NULL,
    action  TEXT NOT NULL,
    target  TEXT,
    detail  TEXT
);
CREATE INDEX IF NOT EXISTS audit_ts ON audit(ts);

-- CPC symbols OPS answered 404 for (retired, moved or mistyped), one row per symbol.
CREATE TABLE IF NOT EXISTS unknown_cpc (
    symbol          TEXT PRIMARY KEY,
    hits            INTEGER NOT NULL,
    first_seen      INTEGER NOT NULL,
    last_seen       INTEGER NOT NULL,
    last_user_id    INTEGER REFERENCES users(id) ON DELETE SET NULL,
    nearest         TEXT,
    in_title_index  INTEGER
);
CREATE INDEX IF NOT EXISTS unknown_cpc_last_seen ON unknown_cpc(last_seen);

-- Admin overrides of MCP prompt texts (see prompts.rs): server-wide when user_id is NULL, else
-- for one user. NULL fields inherit from the level below.
CREATE TABLE IF NOT EXISTS prompt_overrides (
    id           INTEGER PRIMARY KEY,
    prompt       TEXT NOT NULL,
    user_id      INTEGER REFERENCES users(id) ON DELETE CASCADE,
    title        TEXT,
    description  TEXT,
    template     TEXT,
    updated_at   INTEGER NOT NULL,
    updated_by   TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS prompt_overrides_key ON prompt_overrides(prompt, IFNULL(user_id, 0));

-- Admin overrides of MCP skill texts (see skills.rs), like prompt_overrides.
CREATE TABLE IF NOT EXISTS skill_overrides (
    id           INTEGER PRIMARY KEY,
    skill        TEXT NOT NULL,
    user_id      INTEGER REFERENCES users(id) ON DELETE CASCADE,
    description  TEXT,
    template     TEXT,
    updated_at   INTEGER NOT NULL,
    updated_by   TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS skill_overrides_key ON skill_overrides(skill, IFNULL(user_id, 0));

-- Markdown resources added by admins (see guides.rs), the same for every user.
CREATE TABLE IF NOT EXISTS resources (
    name         TEXT PRIMARY KEY,
    title        TEXT NOT NULL,
    description  TEXT NOT NULL,
    text         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    updated_by   TEXT NOT NULL
);

-- Server settings. Secret values are stored encrypted (see secrets.rs).
CREATE TABLE IF NOT EXISTS settings (
    name        TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
);

-- Saved searches and number lists rerun in the background (see watch.rs).
CREATE TABLE IF NOT EXISTS watches (
    id              INTEGER PRIMARY KEY,
    user_id         INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    query           TEXT,
    numbers         TEXT,
    format          TEXT NOT NULL DEFAULT 'epodoc',
    frequency       TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    last_run_at     INTEGER,
    complete_at     INTEGER,
    next_run_at     INTEGER NOT NULL,
    run_now         INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    last_note       TEXT,
    last_requests   INTEGER NOT NULL DEFAULT 0,
    total_requests  INTEGER NOT NULL DEFAULT 0,
    seen_up_to      INTEGER NOT NULL DEFAULT 0,
    snapshot        TEXT
);
CREATE INDEX IF NOT EXISTS watches_user ON watches(user_id);

-- What a watch run found, one JSON object per change.
CREATE TABLE IF NOT EXISTS watch_changes (
    id        INTEGER PRIMARY KEY,
    watch_id  INTEGER NOT NULL REFERENCES watches(id) ON DELETE CASCADE,
    found_at  INTEGER NOT NULL,
    change    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS watch_changes_watch ON watch_changes(watch_id, id);
CREATE INDEX IF NOT EXISTS watch_changes_found ON watch_changes(found_at);
"#;

/// Columns added after the first release: `CREATE TABLE IF NOT EXISTS` leaves an existing table
/// as it was, so they are added here when missing, as (table, column, type).
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("users", "max_response_chars", "INTEGER"),
    ("users", "trusted_only", "INTEGER NOT NULL DEFAULT 0"),
    ("tokens", "trusted_only", "INTEGER NOT NULL DEFAULT 0"),
    ("watches", "complete_at", "INTEGER"),
    ("usage", "more_calls", "INTEGER NOT NULL DEFAULT 0"),
];

/// Create the database file, if there is none, readable by its owner only: it holds password
/// hashes and who asked what. SQLite gives its `-wal` and `-shm` files the same permissions.
fn create_private(path: &str) -> std::io::Result<()> {
    if path.is_empty() || path.starts_with(':') || path.starts_with("file:") {
        return Ok(());
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Refuse a database from before accounts and tokens, whose users each held one key: its
/// `users` table cannot take accounts without a key. There was no deployment to carry over.
fn check_not_single_key(c: &Connection) -> anyhow::Result<()> {
    let mut stmt = c.prepare("SELECT name FROM pragma_table_info('users')")?;
    let cols =
        stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if cols.iter().any(|n| n == "key_hash") {
        anyhow::bail!(
            "this database was made by a version from before accounts and tokens (one key per user); \
             start with a new database file (ANTERIA_DATABASE)"
        );
    }
    Ok(())
}

/// Add the [`ADDED_COLUMNS`] a database from an earlier release lacks.
fn migrate(c: &Connection) -> rusqlite::Result<()> {
    for (table, column, ty) in ADDED_COLUMNS {
        let mut stmt = c.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
        let present =
            stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if !present.iter().any(|n| n == column) {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"))?;
        }
    }
    Ok(())
}

/// The columns [`user_from_row`] reads.
const USER_COLS: &str = "id, name, email, notes, enabled, allowed_tools, \
     rate_per_minute, daily_requests, daily_bytes, created_at, last_used_at, max_response_chars, \
     is_admin, mfa IS NOT NULL, mfa_required, password_hash IS NOT NULL, allowed_services, trusted_only";

/// A JSON list column as a list (`None` for NULL or unreadable text).
fn json_list(v: Option<String>) -> Option<Vec<String>> {
    v.and_then(|s| serde_json::from_str(&s).ok())
}

/// A list as a JSON list column (`None` stays NULL).
fn list_json(v: &Option<Vec<String>>) -> Option<String> {
    v.as_ref().map(|l| serde_json::to_string(l).unwrap_or_else(|_| "[]".into()))
}

/// An account from a row of [`USER_COLS`].
fn user_from_row(r: &Row) -> rusqlite::Result<User> {
    let tools: String = r.get(5)?;
    Ok(User {
        id: r.get(0)?,
        name: r.get(1)?,
        email: r.get(2)?,
        notes: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        allowed_tools: serde_json::from_str(&tools).unwrap_or_default(),
        rate_per_minute: r.get(6)?,
        daily_requests: r.get(7)?,
        daily_bytes: r.get(8)?,
        created_at: r.get(9)?,
        last_used_at: r.get(10)?,
        max_response_chars: r.get(11)?,
        is_admin: r.get::<_, i64>(12)? != 0,
        mfa_on: r.get::<_, i64>(13)? != 0,
        mfa_required: r.get::<_, i64>(14)? != 0,
        has_password: r.get::<_, i64>(15)? != 0,
        allowed_services: json_list(r.get(16)?),
        trusted_only: r.get::<_, i64>(17)? != 0,
        token: None,
    })
}

/// The columns [`token_from_row`] reads.
const TOKEN_COLS: &str = "id, user_id, name, key_prefix, enabled, allowed_tools, allowed_services, \
     rate_per_minute, daily_requests, daily_bytes, max_response_chars, expires_at, created_at, last_used_at, trusted_only";

/// A token from a row of [`TOKEN_COLS`].
fn token_from_row(r: &Row) -> rusqlite::Result<Token> {
    Ok(Token {
        id: r.get(0)?,
        user_id: r.get(1)?,
        name: r.get(2)?,
        key_prefix: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        allowed_tools: json_list(r.get(5)?),
        allowed_services: json_list(r.get(6)?),
        rate_per_minute: r.get(7)?,
        daily_requests: r.get(8)?,
        daily_bytes: r.get(9)?,
        max_response_chars: r.get(10)?,
        expires_at: r.get(11)?,
        created_at: r.get(12)?,
        last_used_at: r.get(13)?,
        trusted_only: r.get::<_, i64>(14)? != 0,
    })
}

/// The columns [`sign_in_from_row`] reads.
const SIGN_IN_COLS: &str =
    "id, name, enabled, is_admin, password_hash, mfa, mfa_required, totp_step";

/// What an account signs in with, from a row of [`SIGN_IN_COLS`].
fn sign_in_from_row(r: &Row) -> rusqlite::Result<SignIn> {
    Ok(SignIn {
        id: r.get(0)?,
        name: r.get(1)?,
        enabled: r.get::<_, i64>(2)? != 0,
        is_admin: r.get::<_, i64>(3)? != 0,
        password_hash: r.get(4)?,
        mfa: r.get(5)?,
        mfa_required: r.get::<_, i64>(6)? != 0,
        totp_step: r.get(7)?,
    })
}

/// Requests = calls that went ahead, each OPS request of a call or a portfolio job counting as one. Refused = rejected locally.
const SUMMARY_SELECT: &str = "COALESCE(SUM((outcome IN ('ok','error')) + more_calls),0), \
     COALESCE(SUM(outcome = 'error'),0), \
     COALESCE(SUM(outcome IN ('denied','limited')),0), \
     COALESCE(SUM(bytes),0)";

/// One point per day from `start` for `days` days, from (day index, requests, bytes) rows, gaps
/// filled with zeros.
fn day_points(start: i64, days: i64, rows: &[(i64, i64, i64)]) -> Vec<DayPoint> {
    (0..days)
        .map(|i| {
            let (requests, bytes) =
                rows.iter().find(|(d, _, _)| *d == i).map(|(_, r, b)| (*r, *b)).unwrap_or((0, 0));
            let day = chrono::DateTime::from_timestamp(start + i * 86_400, 0)
                .map(|d| d.format("%m-%d").to_string())
                .unwrap_or_default();
            DayPoint { day, requests, bytes }
        })
        .collect()
}

/// A [`UsageSummary`] from four columns of `SUMMARY_SELECT` starting at `offset`.
fn summary_from_row(r: &Row, offset: usize) -> rusqlite::Result<UsageSummary> {
    Ok(UsageSummary {
        requests: r.get(offset)?,
        errors: r.get(offset + 1)?,
        refused: r.get(offset + 2)?,
        bytes: r.get(offset + 3)?,
    })
}

/// The current time in Unix seconds.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Unix timestamp of today's 00:00 UTC (daily limits reset then).
pub fn start_of_utc_day() -> i64 {
    let n = now();
    n - n.rem_euclid(86_400)
}

impl Db {
    /// Open (creating it if needed) the database at `path`: refuse a pre-accounts database, create
    /// the missing tables, add missing columns.
    pub fn open(path: &str) -> Result<Self> {
        create_private(path).with_context(|| format!("creating database {path}"))?;
        let conn = Connection::open(path).with_context(|| format!("opening database {path}"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        check_not_single_key(&conn)?;
        conn.execute_batch(SCHEMA).context("applying database schema")?;
        migrate(&conn).context("upgrading database schema")?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Run a closure against the connection on the blocking thread pool.
    async fn call<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            f(&guard)
        })
        .await
        .context("database task panicked")?
        .map_err(Into::into)
    }

    // ----- users ---------------------------------------------------------

    /// A new account, without a password: it gets one through its setup link (see
    /// [`Db::set_setup`]) or [`Db::set_password`].
    pub async fn create_user(&self, f: UserFields) -> Result<i64> {
        self.call(move |c| {
            let ts = now();
            c.execute(
                "INSERT INTO users (name, email, notes, enabled, is_admin, mfa_required, allowed_tools,
                    allowed_services, rate_per_minute, daily_requests, daily_bytes, max_response_chars,
                    created_at, updated_at, trusted_only)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14)",
                params![
                    f.name,
                    f.email,
                    f.notes,
                    f.enabled as i64,
                    f.is_admin as i64,
                    f.mfa_required as i64,
                    serde_json::to_string(&f.allowed_tools).unwrap_or_else(|_| "[]".into()),
                    list_json(&f.allowed_services),
                    f.rate_per_minute,
                    f.daily_requests,
                    f.daily_bytes,
                    f.max_response_chars,
                    ts,
                    f.trusted_only as i64
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    /// Replace an account's fields; `false` when there is no such account.
    pub async fn update_user(&self, id: i64, f: UserFields) -> Result<bool> {
        self.call(move |c| {
            let n = c.execute(
                "UPDATE users SET name = ?2, email = ?3, notes = ?4, enabled = ?5, allowed_tools = ?6,
                    rate_per_minute = ?7, daily_requests = ?8, daily_bytes = ?9, max_response_chars = ?10,
                    updated_at = ?11, is_admin = ?12, mfa_required = ?13, allowed_services = ?14,
                    trusted_only = ?15
                 WHERE id = ?1",
                params![
                    id,
                    f.name,
                    f.email,
                    f.notes,
                    f.enabled as i64,
                    serde_json::to_string(&f.allowed_tools).unwrap_or_else(|_| "[]".into()),
                    f.rate_per_minute,
                    f.daily_requests,
                    f.daily_bytes,
                    f.max_response_chars,
                    now(),
                    f.is_admin as i64,
                    f.mfa_required as i64,
                    list_json(&f.allowed_services),
                    f.trusted_only as i64,
                ],
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// Enable or disable an account; `false` when there is no such account.
    pub async fn set_enabled(&self, id: i64, enabled: bool) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, enabled as i64, now()],
            )? > 0)
        })
        .await
    }

    /// Delete an account, with its tokens and history (foreign keys cascade); `false` when absent.
    pub async fn delete_user(&self, id: i64) -> Result<bool> {
        self.call(move |c| Ok(c.execute("DELETE FROM users WHERE id = ?1", params![id])? > 0)).await
    }

    /// The account `id`, if it exists.
    pub async fn get_user(&self, id: i64) -> Result<Option<User>> {
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
                params![id],
                user_from_row,
            )
            .optional()
        })
        .await
    }

    /// The token with this key hash and its account, as stored (see [`effective`]).
    pub async fn token_by_key_hash(&self, key_hash: String) -> Result<Option<(User, Token)>> {
        self.call(move |c| {
            let token = c
                .query_row(
                    &format!("SELECT {TOKEN_COLS} FROM tokens WHERE key_hash = ?1"),
                    params![key_hash],
                    token_from_row,
                )
                .optional()?;
            let Some(t) = token else { return Ok(None) };
            let u = c.query_row(
                &format!("SELECT {USER_COLS} FROM users WHERE id = ?1"),
                params![t.user_id],
                user_from_row,
            )?;
            Ok(Some((u, t)))
        })
        .await
    }

    /// Tests: an account with one token that has the account's rules, as one user with a key was.
    #[cfg(test)]
    pub async fn create_user_with_token(
        &self,
        f: UserFields,
        key_hash: String,
        key_prefix: String,
    ) -> Result<i64> {
        let id = self.create_user(f).await?;
        let t = TokenFields { name: "key".into(), enabled: true, ..Default::default() };
        self.create_token(id, t, key_hash, key_prefix).await?;
        Ok(id)
    }

    /// Tests: the account of the token with this key hash.
    #[cfg(test)]
    pub async fn user_by_key_hash(&self, key_hash: String) -> Result<Option<User>> {
        Ok(self.token_by_key_hash(key_hash).await?.map(|(u, _)| u))
    }

    /// How many enabled admin accounts there are, other than `except`.
    pub async fn other_admins(&self, except: i64) -> Result<i64> {
        self.call(move |c| {
            c.query_row(
                "SELECT COUNT(*) FROM users WHERE is_admin = 1 AND enabled = 1 AND id != ?1",
                params![except],
                |r| r.get(0),
            )
        })
        .await
    }

    /// How many enabled admin accounts there are.
    pub async fn admin_count(&self) -> Result<i64> {
        self.other_admins(0).await
    }

    // ----- sign-in -----------------------------------------------------------

    /// What the account named `name` (any case) signs in with.
    pub async fn sign_in_by_name(&self, name: String) -> Result<Option<SignIn>> {
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {SIGN_IN_COLS} FROM users WHERE name = ?1 COLLATE NOCASE"),
                params![name],
                sign_in_from_row,
            )
            .optional()
        })
        .await
    }

    /// What account `id` signs in with.
    pub async fn sign_in_by_id(&self, id: i64) -> Result<Option<SignIn>> {
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {SIGN_IN_COLS} FROM users WHERE id = ?1"),
                params![id],
                sign_in_from_row,
            )
            .optional()
        })
        .await
    }

    /// Make the account an enabled admin with two-factor sign-in off (`ANTERIA_ADMIN_PASSWORD`).
    pub async fn restore_admin(&self, id: i64) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET is_admin = 1, enabled = 1, mfa = NULL, totp_step = 0, updated_at = ?2 WHERE id = ?1",
                params![id, now()],
            )? > 0)
        })
        .await
    }

    /// Set the password; the setup link, if any, stops working.
    pub async fn set_password(&self, id: i64, hash: String) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET password_hash = ?2, setup_hash = NULL, setup_expires_at = NULL, updated_at = ?3
                 WHERE id = ?1",
                params![id, hash, now()],
            )? > 0)
        })
        .await
    }

    /// Turn two-factor sign-in on (a sealed secret) or off (`None`).
    pub async fn set_mfa(&self, id: i64, sealed: Option<String>) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET mfa = ?2, totp_step = 0, updated_at = ?3 WHERE id = ?1",
                params![id, sealed, now()],
            )? > 0)
        })
        .await
    }

    /// Record the TOTP step just accepted, if it is later than the last one. False: the code was
    /// used already (two sign-ins racing with the same code).
    pub async fn use_totp_step(&self, id: i64, step: i64) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET totp_step = ?2 WHERE id = ?1 AND totp_step < ?2",
                params![id, step],
            )? > 0)
        })
        .await
    }

    /// Give the account a one-time setup link (the SHA-256 of its token), valid until `expires_at`.
    pub async fn set_setup(&self, id: i64, hash: String, expires_at: i64) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE users SET setup_hash = ?2, setup_expires_at = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, hash, expires_at, now()],
            )? > 0)
        })
        .await
    }

    /// The account whose setup link has this hash, if the link still works.
    pub async fn user_by_setup_hash(&self, hash: String) -> Result<Option<User>> {
        self.call(move |c| {
            c.query_row(
                &format!(
                    "SELECT {USER_COLS} FROM users WHERE setup_hash = ?1 AND setup_expires_at > ?2"
                ),
                params![hash, now()],
                user_from_row,
            )
            .optional()
        })
        .await
    }

    /// When the account's setup link stops working, if it has one.
    pub async fn setup_expires_at(&self, id: i64) -> Result<Option<i64>> {
        self.call(move |c| {
            c.query_row("SELECT setup_expires_at FROM users WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()
            .map(Option::flatten)
        })
        .await
    }

    // ----- tokens ------------------------------------------------------------

    /// Create a token of `user_id` with the hash and display prefix of its key; returns its id.
    pub async fn create_token(
        &self,
        user_id: i64,
        f: TokenFields,
        key_hash: String,
        key_prefix: String,
    ) -> Result<i64> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO tokens (user_id, name, key_prefix, key_hash, enabled, allowed_tools, allowed_services,
                    rate_per_minute, daily_requests, daily_bytes, max_response_chars, expires_at, created_at, updated_at,
                    trusted_only)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14)",
                params![
                    user_id,
                    f.name,
                    key_prefix,
                    key_hash,
                    f.enabled as i64,
                    list_json(&f.allowed_tools),
                    list_json(&f.allowed_services),
                    f.rate_per_minute,
                    f.daily_requests,
                    f.daily_bytes,
                    f.max_response_chars,
                    f.expires_at,
                    now(),
                    f.trusted_only as i64
                ],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    /// Give a token another key, keeping everything else.
    pub async fn set_token_key(&self, id: i64, key_hash: String, key_prefix: String) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE tokens SET key_hash = ?2, key_prefix = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, key_hash, key_prefix, now()],
            )?;
            Ok(())
        })
        .await
    }

    /// A consistent copy of the database, taken while it is in use, into the empty file `path`.
    pub async fn copy_to(&self, path: String) -> Result<()> {
        self.call(move |c| c.execute("VACUUM INTO ?1", params![path]).map(|_| ())).await
    }

    /// Change a token of `user_id` (a token of another account is left alone: false).
    pub async fn update_token(&self, user_id: i64, id: i64, f: TokenFields) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "UPDATE tokens SET name = ?3, enabled = ?4, allowed_tools = ?5, allowed_services = ?6,
                    rate_per_minute = ?7, daily_requests = ?8, daily_bytes = ?9, max_response_chars = ?10,
                    expires_at = ?11, updated_at = ?12, trusted_only = ?13
                 WHERE id = ?2 AND user_id = ?1",
                params![
                    user_id,
                    id,
                    f.name,
                    f.enabled as i64,
                    list_json(&f.allowed_tools),
                    list_json(&f.allowed_services),
                    f.rate_per_minute,
                    f.daily_requests,
                    f.daily_bytes,
                    f.max_response_chars,
                    f.expires_at,
                    now(),
                    f.trusted_only as i64
                ],
            )? > 0)
        })
        .await
    }

    /// Revoke a token of `user_id`: it is deleted, and its usage stays with the account.
    pub async fn delete_token(&self, user_id: i64, id: i64) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute(
                "DELETE FROM tokens WHERE id = ?2 AND user_id = ?1",
                params![user_id, id],
            )? > 0)
        })
        .await
    }

    /// Token `id` if it belongs to account `user_id`.
    pub async fn token(&self, user_id: i64, id: i64) -> Result<Option<Token>> {
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {TOKEN_COLS} FROM tokens WHERE id = ?2 AND user_id = ?1"),
                params![user_id, id],
                token_from_row,
            )
            .optional()
        })
        .await
    }

    /// The tokens of an account, newest first, with their usage since `since`.
    pub async fn tokens_with_usage(
        &self,
        user_id: i64,
        since: i64,
    ) -> Result<Vec<(Token, UsageSummary)>> {
        self.call(move |c| {
            let cols = TOKEN_COLS
                .split(", ")
                .map(|col| format!("t.{}", col.trim()))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = c.prepare(&format!(
                "SELECT {cols}, {SUMMARY_SELECT}
                 FROM tokens t LEFT JOIN usage g ON g.token_id = t.id AND g.ts >= ?2
                 WHERE t.user_id = ?1 GROUP BY t.id ORDER BY t.created_at DESC, t.id DESC"
            ))?;
            let first = TOKEN_COLS.split(',').count();
            let rows = stmt.query_map(params![user_id, since], |r| {
                Ok((token_from_row(r)?, summary_from_row(r, first)?))
            })?;
            rows.collect()
        })
        .await
    }

    /// Whether `user_id` has another token (not `except_id`) with this name, in any case.
    pub async fn token_name_taken(
        &self,
        user_id: i64,
        name: String,
        except_id: Option<i64>,
    ) -> Result<bool> {
        self.call(move |c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tokens WHERE user_id = ?1 AND name = ?2 COLLATE NOCASE AND id IS NOT ?3)",
                params![user_id, name, except_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
        })
        .await
    }

    /// Record that a token's key and its account were used now.
    pub async fn touch_token(&self, id: i64) -> Result<()> {
        self.call(move |c| {
            let ts = now();
            c.execute("UPDATE tokens SET last_used_at = ?2 WHERE id = ?1", params![id, ts])?;
            c.execute(
                "UPDATE users SET last_used_at = ?2 WHERE id = (SELECT user_id FROM tokens WHERE id = ?1)",
                params![id, ts],
            )?;
            Ok(())
        })
        .await
    }

    /// A token's usage today as its own daily limits count it (see `quota_usage_today`).
    pub async fn token_quota_usage_today(&self, token_id: i64) -> Result<UsageSummary> {
        self.call(move |c| {
            let day = start_of_utc_day();
            let mut s = c.query_row(
                &format!("SELECT {SUMMARY_SELECT} FROM usage WHERE token_id = ?1 AND ts >= ?2"),
                params![token_id, day],
                |r| summary_from_row(r, 0),
            )?;
            if let Some((requests, bytes)) = c
                .query_row(
                    "SELECT requests, bytes FROM token_usage_carry WHERE token_id = ?1 AND day = ?2",
                    params![token_id, day],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?
            {
                s.requests += requests;
                s.bytes += bytes;
            }
            Ok(s)
        })
        .await
    }

    /// Whether another account (not `except_id`) has this name, in any case.
    pub async fn name_taken(&self, name: String, except_id: Option<i64>) -> Result<bool> {
        self.call(move |c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM users WHERE name = ?1 COLLATE NOCASE AND id IS NOT ?2)",
                params![name, except_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
        })
        .await
    }

    /// All users with their usage since `since`.
    pub async fn users_with_usage(&self, since: i64) -> Result<Vec<(User, UsageSummary)>> {
        self.call(move |c| {
            let cols = USER_COLS
                .split(", ")
                .map(|col| format!("u.{}", col.trim()))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = c.prepare(&format!(
                "SELECT {cols}, {SUMMARY_SELECT}
                 FROM users u LEFT JOIN usage g ON g.user_id = u.id AND g.ts >= ?1
                 GROUP BY u.id ORDER BY u.name COLLATE NOCASE"
            ))?;
            // The summary columns follow the user's.
            let first = USER_COLS.split(',').count();
            let rows = stmt.query_map(params![since], |r| {
                Ok((user_from_row(r)?, summary_from_row(r, first)?))
            })?;
            rows.collect()
        })
        .await
    }

    // ----- usage ---------------------------------------------------------

    /// Write one call to the usage log.
    pub async fn log_usage(&self, e: UsageEntry) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO usage (user_id, token_id, ts, tool, outcome, bytes, duration_ms, detail, more_calls)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![e.user_id, e.token_id, e.ts, e.tool, e.outcome.as_str(), e.bytes, e.duration_ms, e.detail, e.more_calls],
            )?;
            Ok(())
        })
        .await
    }

    /// Add a search a portfolio job sent to the job's entry `row`, `e.bytes` being what this search
    /// received; returns the entry to pass next time. A new entry is made for the first search, on
    /// a new UTC day (each day's limits count its own searches), and when the log was cleared.
    pub async fn log_job_search(&self, row: Option<i64>, e: UsageEntry) -> Result<i64> {
        self.call(move |c| {
            if let Some(id) = row {
                let updated = c.execute(
                    "UPDATE usage SET more_calls = more_calls + 1, bytes = bytes + ?4, duration_ms = ?5
                     WHERE id = ?1 AND user_id = ?2 AND outcome = 'job' AND more_calls > 0 AND ts >= ?3",
                    params![id, e.user_id, start_of_utc_day(), e.bytes, e.duration_ms],
                )?;
                if updated > 0 {
                    return Ok(id);
                }
            }
            // The token may have been revoked since the job started.
            c.execute(
                "INSERT INTO usage (user_id, token_id, ts, tool, outcome, bytes, duration_ms, detail, more_calls)
                 VALUES (?1, (SELECT id FROM tokens WHERE id = ?2), ?3, ?4, 'job', ?5, ?6, ?7, 1)",
                params![e.user_id, e.token_id, e.ts, e.tool, e.bytes, e.duration_ms, e.detail],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    /// An account's calls since `since`.
    pub async fn user_usage_since(&self, user_id: i64, since: i64) -> Result<UsageSummary> {
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {SUMMARY_SELECT} FROM usage WHERE user_id = ?1 AND ts >= ?2"),
                params![user_id, since],
                |r| summary_from_row(r, 0),
            )
        })
        .await
    }

    /// Every account's calls since `since`, and how many accounts made them.
    pub async fn total_usage_since(&self, since: i64) -> Result<(UsageSummary, i64)> {
        self.call(move |c| {
            c.query_row(
                &format!(
                    "SELECT {SUMMARY_SELECT}, COUNT(DISTINCT user_id) FROM usage WHERE ts >= ?1"
                ),
                params![since],
                |r| Ok((summary_from_row(r, 0)?, r.get(4)?)),
            )
        })
        .await
    }

    /// The latest calls, of one account or of all.
    pub async fn recent_usage(&self, user_id: Option<i64>, limit: i64) -> Result<Vec<UsageRow>> {
        self.recent_usage_of(user_id, None, limit).await
    }

    /// The latest calls of one tool, by every user.
    pub async fn recent_tool_usage(&self, tool: &str, limit: i64) -> Result<Vec<UsageRow>> {
        self.recent_usage_of(None, Some(tool.to_string()), limit).await
    }

    /// The latest calls made with one token.
    pub async fn recent_token_usage(&self, token_id: i64, limit: i64) -> Result<Vec<UsageRow>> {
        self.recent_usage_where(None, None, Some(token_id), limit).await
    }

    /// The latest calls, of one account and/or one tool.
    async fn recent_usage_of(
        &self,
        user_id: Option<i64>,
        tool: Option<String>,
        limit: i64,
    ) -> Result<Vec<UsageRow>> {
        self.recent_usage_where(user_id, tool, None, limit).await
    }

    /// The latest calls, filtered by account, tool and token (each optional), newest first.
    async fn recent_usage_where(
        &self,
        user_id: Option<i64>,
        tool: Option<String>,
        token_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<UsageRow>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT g.ts, g.user_id, u.name, g.tool, g.outcome, g.bytes, g.duration_ms, g.detail
                 FROM usage g JOIN users u ON u.id = g.user_id
                 WHERE (?1 IS NULL OR g.user_id = ?1) AND (?3 IS NULL OR g.tool = ?3) AND (?4 IS NULL OR g.token_id = ?4)
                 ORDER BY g.id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![user_id, limit, tool, token_id], |r| {
                Ok(UsageRow {
                    ts: r.get(0)?,
                    user_id: r.get(1)?,
                    user_name: r.get(2)?,
                    tool: r.get(3)?,
                    outcome: r.get(4)?,
                    bytes: r.get(5)?,
                    duration_ms: r.get(6)?,
                    detail: r.get(7)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Calls since `since` per tool, of one account or of all.
    pub async fn tool_breakdown(
        &self,
        user_id: Option<i64>,
        since: i64,
    ) -> Result<Vec<ToolBreakdown>> {
        self.call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT tool, {SUMMARY_SELECT} FROM usage
                 WHERE ts >= ?2 AND (?1 IS NULL OR user_id = ?1)
                 GROUP BY tool ORDER BY COUNT(*) DESC"
            ))?;
            let rows = stmt.query_map(params![user_id, since], |r| {
                let s = summary_from_row(r, 1)?;
                Ok(ToolBreakdown {
                    tool: r.get(0)?,
                    requests: s.requests,
                    errors: s.errors,
                    refused: s.refused,
                    bytes: s.bytes,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Who called `tool` since `since`, busiest first, with the mean duration of their calls not
    /// refused.
    pub async fn tool_users(&self, tool: &str, since: i64) -> Result<Vec<ToolUserRow>> {
        let tool = tool.to_string();
        self.call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT g.user_id, u.name, MAX(g.ts),
                        CAST(COALESCE(AVG(CASE WHEN g.outcome IN ('ok','error') THEN g.duration_ms END),0) AS INTEGER),
                        {SUMMARY_SELECT}
                 FROM usage g JOIN users u ON u.id = g.user_id
                 WHERE g.tool = ?1 AND g.ts >= ?2
                 GROUP BY g.user_id ORDER BY COUNT(*) DESC, u.name COLLATE NOCASE"
            ))?;
            let rows = stmt.query_map(params![tool, since], |r| {
                Ok(ToolUserRow {
                    user_id: r.get(0)?,
                    user_name: r.get(1)?,
                    last_ts: r.get(2)?,
                    avg_ms: r.get(3)?,
                    summary: summary_from_row(r, 4)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// One point per UTC day for the last `days` days (oldest first, gaps filled with zeros).
    pub async fn daily_series(&self, user_id: Option<i64>, days: i64) -> Result<Vec<DayPoint>> {
        self.daily_series_of(user_id, None, days).await
    }

    /// Like `daily_series`, for the calls of one tool by every user.
    pub async fn tool_daily_series(&self, tool: &str, days: i64) -> Result<Vec<DayPoint>> {
        self.daily_series_of(None, Some(tool.to_string()), days).await
    }

    /// Calls and bytes per UTC day over the last `days` days, of one account and/or one tool.
    async fn daily_series_of(
        &self,
        user_id: Option<i64>,
        tool: Option<String>,
        days: i64,
    ) -> Result<Vec<DayPoint>> {
        let start = start_of_utc_day() - (days - 1) * 86_400;
        let rows: Vec<(i64, i64, i64)> = self
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT (ts - ?2) / 86400, SUM((outcome IN ('ok','error')) + more_calls), COALESCE(SUM(bytes),0)
                     FROM usage WHERE ts >= ?2 AND (?1 IS NULL OR user_id = ?1) AND (?3 IS NULL OR tool = ?3)
                     GROUP BY 1",
                )?;
                let rows = stmt.query_map(params![user_id, start, tool], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                rows.collect()
            })
            .await?;
        Ok(day_points(start, days, &rows))
    }

    /// Delete usage entries older than `older_than` (Unix seconds); returns how many were deleted.
    pub async fn prune_usage(&self, older_than: i64) -> Result<usize> {
        self.call(move |c| {
            c.execute("DELETE FROM service_usage WHERE ts < ?1", params![older_than])?;
            c.execute("DELETE FROM usage WHERE ts < ?1", params![older_than])
        })
        .await
    }

    // ----- statistics (the dashboard) -------------------------------------

    /// Record what one call asked of the outside services (see `crate::progress::Meter`).
    pub async fn log_service_usage(
        &self,
        user_id: i64,
        token_id: Option<i64>,
        tool: String,
        rows: Vec<ServiceUse>,
    ) -> Result<()> {
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            let ts = now();
            for r in &rows {
                tx.execute(
                    "INSERT INTO service_usage (user_id, token_id, ts, tool, service, requests, failures, bytes)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![user_id, token_id, ts, tool, r.service, r.requests, r.failures, r.bytes],
                )?;
            }
            tx.commit()
        })
        .await
    }

    /// The calls `f` selects: their summary, the accounts and the tokens that made them.
    pub async fn usage_overview(&self, f: &UsageFilter) -> Result<(UsageSummary, i64, i64)> {
        let f = f.clone();
        self.call(move |c| {
            c.query_row(
                &format!(
                    "SELECT {SUMMARY_SELECT}, COUNT(DISTINCT g.user_id), COUNT(DISTINCT g.token_id)
                     FROM usage g WHERE {FILTER_SQL}"
                ),
                params![f.user_id, f.token_id, f.tool, f.since],
                |r| Ok((summary_from_row(r, 0)?, r.get(4)?, r.get(5)?)),
            )
        })
        .await
    }

    /// The calls `f` selects, grouped by `group` (not `Group::Service`), busiest first.
    pub async fn usage_grouped(&self, f: &UsageFilter, group: Group) -> Result<Vec<GroupRow>> {
        let f = f.clone();
        self.call(move |c| {
            let (key, label, uid) = group_sql(group);
            let mut stmt = c.prepare(&format!(
                "SELECT {key}, {label}, {uid}, MAX(g.ts),
                        CAST(COALESCE(AVG(CASE WHEN g.outcome IN ('ok','error') THEN g.duration_ms END),0) AS INTEGER),
                        {SUMMARY_SELECT}
                 FROM usage g JOIN users u ON u.id = g.user_id LEFT JOIN tokens t ON t.id = g.token_id
                 WHERE {FILTER_SQL}
                 GROUP BY 1 ORDER BY COUNT(*) DESC, 2 COLLATE NOCASE"
            ))?;
            let rows = stmt.query_map(params![f.user_id, f.token_id, f.tool, f.since], |r| {
                Ok(GroupRow {
                    key: r.get(0)?,
                    label: r.get(1)?,
                    user_id: r.get(2)?,
                    last_ts: r.get(3)?,
                    avg_ms: r.get(4)?,
                    summary: summary_from_row(r, 5)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// The latest calls `f` selects.
    pub async fn recent_usage_filtered(
        &self,
        f: &UsageFilter,
        limit: i64,
    ) -> Result<Vec<UsageRow>> {
        let f = f.clone();
        self.call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT g.ts, g.user_id, u.name, g.tool, g.outcome, g.bytes, g.duration_ms, g.detail
                 FROM usage g JOIN users u ON u.id = g.user_id
                 WHERE {FILTER_SQL} ORDER BY g.id DESC LIMIT ?5"
            ))?;
            let rows =
                stmt.query_map(params![f.user_id, f.token_id, f.tool, f.since, limit], |r| {
                    Ok(UsageRow {
                        ts: r.get(0)?,
                        user_id: r.get(1)?,
                        user_name: r.get(2)?,
                        tool: r.get(3)?,
                        outcome: r.get(4)?,
                        bytes: r.get(5)?,
                        duration_ms: r.get(6)?,
                        detail: r.get(7)?,
                    })
                })?;
            rows.collect()
        })
        .await
    }

    /// Calls per UTC day for the last `days` days (oldest first), of the calls `f` selects
    /// (`f.since` is not used).
    pub async fn daily_series_filtered(&self, f: &UsageFilter, days: i64) -> Result<Vec<DayPoint>> {
        let f = f.clone();
        let start = start_of_utc_day() - (days - 1) * 86_400;
        let rows: Vec<(i64, i64, i64)> = self
            .call(move |c| {
                let mut stmt = c.prepare(&format!(
                    "SELECT (g.ts - ?4) / 86400, SUM((g.outcome IN ('ok','error')) + g.more_calls), COALESCE(SUM(g.bytes),0)
                     FROM usage g WHERE {FILTER_SQL} GROUP BY 1"
                ))?;
                let rows = stmt.query_map(params![f.user_id, f.token_id, f.tool, start], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                rows.collect()
            })
            .await?;
        Ok(day_points(start, days, &rows))
    }

    /// Requests per UTC day to the outside services `f` selects, for the last `days` days.
    pub async fn service_daily_series(&self, f: &UsageFilter, days: i64) -> Result<Vec<DayPoint>> {
        let f = f.clone();
        let start = start_of_utc_day() - (days - 1) * 86_400;
        let rows: Vec<(i64, i64, i64)> = self
            .call(move |c| {
                let mut stmt = c.prepare(&format!(
                    "SELECT (g.ts - ?4) / 86400, SUM(g.requests), SUM(g.bytes)
                     FROM service_usage g WHERE {SERVICE_FILTER_SQL} GROUP BY 1"
                ))?;
                let rows = stmt
                    .query_map(params![f.user_id, f.token_id, f.tool, start, f.service], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?;
                rows.collect()
            })
            .await?;
        Ok(day_points(start, days, &rows))
    }

    /// The requests to outside services `f` selects, by service.
    pub async fn service_totals(&self, f: &UsageFilter) -> Result<Vec<ServiceRow>> {
        self.service_grouped(f, Group::Service).await
    }

    /// The requests to outside services `f` selects, grouped by `group`, busiest first.
    pub async fn service_grouped(&self, f: &UsageFilter, group: Group) -> Result<Vec<ServiceRow>> {
        let f = f.clone();
        self.call(move |c| {
            let (key, label, uid) = group_sql(group);
            let mut stmt = c.prepare(&format!(
                "SELECT {key}, {label}, {uid}, COUNT(*), SUM(g.requests), SUM(g.failures), SUM(g.bytes), MAX(g.ts)
                 FROM service_usage g JOIN users u ON u.id = g.user_id LEFT JOIN tokens t ON t.id = g.token_id
                 WHERE {SERVICE_FILTER_SQL}
                 GROUP BY 1 ORDER BY SUM(g.requests) DESC, 2 COLLATE NOCASE"
            ))?;
            let rows = stmt.query_map(params![f.user_id, f.token_id, f.tool, f.since, f.service], |r| {
                Ok(ServiceRow {
                    key: r.get(0)?,
                    label: r.get(1)?,
                    user_id: r.get(2)?,
                    calls: r.get(3)?,
                    requests: r.get(4)?,
                    failures: r.get(5)?,
                    bytes: r.get(6)?,
                    last_ts: r.get(7)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// The latest requests to outside services `f` selects, one row per call and service.
    pub async fn recent_service_usage(
        &self,
        f: &UsageFilter,
        limit: i64,
    ) -> Result<Vec<ServiceUseRow>> {
        let f = f.clone();
        self.call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT g.ts, g.user_id, u.name, t.name, g.tool, g.service, g.requests, g.failures, g.bytes
                 FROM service_usage g JOIN users u ON u.id = g.user_id LEFT JOIN tokens t ON t.id = g.token_id
                 WHERE {SERVICE_FILTER_SQL} ORDER BY g.id DESC LIMIT ?6"
            ))?;
            let rows = stmt.query_map(params![f.user_id, f.token_id, f.tool, f.since, f.service, limit], |r| {
                Ok(ServiceUseRow {
                    ts: r.get(0)?,
                    user_id: r.get(1)?,
                    user_name: r.get(2)?,
                    token_name: r.get(3)?,
                    tool: r.get(4)?,
                    usage: ServiceUse {
                        service: r.get(5)?,
                        requests: r.get(6)?,
                        failures: r.get(7)?,
                        bytes: r.get(8)?,
                    },
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// The tokens of `user_id` (`None`: of every account), by account then name.
    pub async fn token_choices(&self, user_id: Option<i64>) -> Result<Vec<TokenChoice>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT t.id, t.user_id, u.name, t.name FROM tokens t JOIN users u ON u.id = t.user_id
                 WHERE ?1 IS NULL OR t.user_id = ?1
                 ORDER BY u.name COLLATE NOCASE, t.name COLLATE NOCASE",
            )?;
            let rows = stmt.query_map(params![user_id], |r| {
                Ok(TokenChoice { id: r.get(0)?, user_id: r.get(1)?, user_name: r.get(2)?, name: r.get(3)? })
            })?;
            rows.collect()
        })
        .await
    }

    /// A user's usage today as their daily limits count it: the logged calls plus what an admin
    /// cleared from the log today.
    pub async fn quota_usage_today(&self, user_id: i64) -> Result<UsageSummary> {
        let mut s = self.user_usage_since(user_id, start_of_utc_day()).await?;
        if let Some((requests, bytes)) = self.carried_today().await?.get(&user_id) {
            s.requests += requests;
            s.bytes += bytes;
        }
        Ok(s)
    }

    /// Every user with their usage today as their daily limits count it (see `quota_usage_today`).
    pub async fn users_with_quota_usage(&self) -> Result<Vec<(User, UsageSummary)>> {
        let mut users = self.users_with_usage(start_of_utc_day()).await?;
        let carried = self.carried_today().await?;
        for (u, s) in &mut users {
            if let Some((requests, bytes)) = carried.get(&u.id) {
                s.requests += requests;
                s.bytes += bytes;
            }
        }
        Ok(users)
    }

    /// Requests and bytes carried over today, by user.
    async fn carried_today(&self) -> Result<std::collections::HashMap<i64, (i64, i64)>> {
        self.call(|c| {
            let mut stmt =
                c.prepare("SELECT user_id, requests, bytes FROM usage_carry WHERE day = ?1")?;
            let rows = stmt.query_map(params![start_of_utc_day()], |r| {
                Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
            })?;
            rows.collect()
        })
        .await
    }

    /// Empty the usage log and the list of unknown CPC symbols. Today's calls are first added up
    /// per user in `usage_carry`, so daily limits still count them. Returns the number of log
    /// entries deleted.
    pub async fn clear_activity(&self) -> Result<usize> {
        self.call(|c| {
            let today = start_of_utc_day();
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO usage_carry (user_id, day, requests, bytes)
                 SELECT user_id, ?1, SUM((outcome IN ('ok','error')) + more_calls), COALESCE(SUM(bytes),0)
                 FROM usage WHERE ts >= ?1 GROUP BY user_id
                 ON CONFLICT(user_id, day) DO UPDATE SET
                    requests = requests + excluded.requests, bytes = bytes + excluded.bytes",
                params![today],
            )?;
            tx.execute("DELETE FROM usage_carry WHERE day < ?1", params![today])?;
            tx.execute(
                "INSERT INTO token_usage_carry (token_id, day, requests, bytes)
                 SELECT token_id, ?1, SUM((outcome IN ('ok','error')) + more_calls), COALESCE(SUM(bytes),0)
                 FROM usage WHERE ts >= ?1 AND token_id IS NOT NULL GROUP BY token_id
                 ON CONFLICT(token_id, day) DO UPDATE SET
                    requests = requests + excluded.requests, bytes = bytes + excluded.bytes",
                params![today],
            )?;
            tx.execute("DELETE FROM token_usage_carry WHERE day < ?1", params![today])?;
            let n = tx.execute("DELETE FROM usage", [])?;
            tx.execute("DELETE FROM service_usage", [])?;
            tx.execute("DELETE FROM unknown_cpc", [])?;
            tx.commit()?;
            Ok(n)
        })
        .await
    }

    // ----- unknown CPC symbols ---------------------------------------------

    /// Count one request for each symbol (symbol, nearest existing group, still in the title index).
    pub async fn record_unknown_cpc(
        &self,
        user_id: i64,
        symbols: Vec<(String, Option<String>, Option<bool>)>,
    ) -> Result<()> {
        self.call(move |c| {
            let ts = now();
            let mut stmt = c.prepare(
                "INSERT INTO unknown_cpc (symbol, hits, first_seen, last_seen, last_user_id, nearest, in_title_index)
                 VALUES (?1, 1, ?2, ?2, ?3, ?4, ?5)
                 ON CONFLICT(symbol) DO UPDATE SET hits = hits + 1, last_seen = excluded.last_seen,
                    last_user_id = excluded.last_user_id, nearest = excluded.nearest,
                    in_title_index = excluded.in_title_index",
            )?;
            for (symbol, nearest, in_index) in symbols {
                stmt.execute(params![symbol, ts, user_id, nearest, in_index])?;
            }
            Ok(())
        })
        .await
    }

    /// Symbols last requested at or after `since`, most recent first.
    pub async fn unknown_cpc_since(&self, since: i64, limit: i64) -> Result<Vec<UnknownCpcRow>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT k.symbol, k.hits, k.first_seen, k.last_seen, k.last_user_id, u.name, k.nearest, k.in_title_index
                 FROM unknown_cpc k LEFT JOIN users u ON u.id = k.last_user_id
                 WHERE k.last_seen >= ?1 ORDER BY k.last_seen DESC, k.symbol LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since, limit], |r| {
                Ok(UnknownCpcRow {
                    symbol: r.get(0)?,
                    hits: r.get(1)?,
                    first_seen: r.get(2)?,
                    last_seen: r.get(3)?,
                    last_user_id: r.get(4)?,
                    last_user_name: r.get(5)?,
                    nearest: r.get(6)?,
                    in_title_index: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Forget one symbol (after the client data it came from has been fixed).
    pub async fn dismiss_unknown_cpc(&self, symbol: String) -> Result<bool> {
        self.call(move |c| {
            Ok(c.execute("DELETE FROM unknown_cpc WHERE symbol = ?1", params![symbol])? > 0)
        })
        .await
    }

    // ----- prompt overrides ----------------------------------------------

    /// The overrides that apply to a user (server-wide and theirs), all of them with `None`
    /// for every user, or only the server-wide ones with `Some(0)`.
    pub async fn prompt_overrides(&self, user_id: Option<i64>) -> Result<Vec<PromptOverride>> {
        self.call(move |c| {
            let mut st = c.prepare(
                "SELECT prompt, user_id, title, description, template, updated_at, updated_by
                 FROM prompt_overrides WHERE ?1 IS NULL OR user_id IS NULL OR user_id = ?1
                 ORDER BY prompt, user_id IS NOT NULL, user_id",
            )?;
            let rows = st.query_map(params![user_id], |r| {
                Ok(PromptOverride {
                    prompt: r.get(0)?,
                    user_id: r.get(1)?,
                    title: r.get(2)?,
                    description: r.get(3)?,
                    template: r.get(4)?,
                    updated_at: r.get(5)?,
                    updated_by: r.get(6)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Stores an override, replacing the one at the same level; an override with no field set
    /// is removed instead.
    pub async fn set_prompt_override(&self, o: PromptOverride) -> Result<()> {
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM prompt_overrides WHERE prompt = ?1 AND user_id IS ?2",
                params![o.prompt, o.user_id],
            )?;
            if !o.is_empty() {
                tx.execute(
                    "INSERT INTO prompt_overrides (prompt, user_id, title, description, template, updated_at, updated_by)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![o.prompt, o.user_id, o.title, o.description, o.template, now(), o.updated_by],
                )?;
            }
            tx.commit()
        })
        .await
    }

    /// Removes the override at one level; true when there was one.
    pub async fn delete_prompt_override(
        &self,
        prompt: String,
        user_id: Option<i64>,
    ) -> Result<bool> {
        self.call(move |c| {
            c.execute(
                "DELETE FROM prompt_overrides WHERE prompt = ?1 AND user_id IS ?2",
                params![prompt, user_id],
            )
            .map(|n| n > 0)
        })
        .await
    }

    // ----- skill overrides -----------------------------------------------

    /// Like [`Db::prompt_overrides`]: a user's and the server-wide ones, all with `None`, or
    /// only the server-wide ones with `Some(0)`.
    pub async fn skill_overrides(&self, user_id: Option<i64>) -> Result<Vec<SkillOverride>> {
        self.call(move |c| {
            let mut st = c.prepare(
                "SELECT skill, user_id, description, template, updated_at, updated_by
                 FROM skill_overrides WHERE ?1 IS NULL OR user_id IS NULL OR user_id = ?1
                 ORDER BY skill, user_id IS NOT NULL, user_id",
            )?;
            let rows = st.query_map(params![user_id], |r| {
                Ok(SkillOverride {
                    skill: r.get(0)?,
                    user_id: r.get(1)?,
                    description: r.get(2)?,
                    template: r.get(3)?,
                    updated_at: r.get(4)?,
                    updated_by: r.get(5)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Stores an override, replacing the one at the same level; one with no field set is removed.
    pub async fn set_skill_override(&self, o: SkillOverride) -> Result<()> {
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM skill_overrides WHERE skill = ?1 AND user_id IS ?2", params![o.skill, o.user_id])?;
            if !o.is_empty() {
                tx.execute(
                    "INSERT INTO skill_overrides (skill, user_id, description, template, updated_at, updated_by)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![o.skill, o.user_id, o.description, o.template, now(), o.updated_by],
                )?;
            }
            tx.commit()
        })
        .await
    }

    /// Removes the override at one level; true when there was one.
    pub async fn delete_skill_override(&self, skill: String, user_id: Option<i64>) -> Result<bool> {
        self.call(move |c| {
            c.execute(
                "DELETE FROM skill_overrides WHERE skill = ?1 AND user_id IS ?2",
                params![skill, user_id],
            )
            .map(|n| n > 0)
        })
        .await
    }

    // ----- custom resources ----------------------------------------------

    /// An admin resource from a row (name, title, description, text, updated_at, updated_by).
    fn resource_from_row(r: &Row) -> rusqlite::Result<CustomResource> {
        Ok(CustomResource {
            name: r.get(0)?,
            title: r.get(1)?,
            description: r.get(2)?,
            text: r.get(3)?,
            updated_at: r.get(4)?,
            updated_by: r.get(5)?,
        })
    }

    /// Every custom resource, by name.
    pub async fn resources(&self) -> Result<Vec<CustomResource>> {
        self.call(|c| {
            let mut st = c.prepare(
                "SELECT name, title, description, text, updated_at, updated_by FROM resources ORDER BY name",
            )?;
            let rows = st.query_map([], Self::resource_from_row)?;
            rows.collect()
        })
        .await
    }

    /// The admin resource named `name`.
    pub async fn resource(&self, name: String) -> Result<Option<CustomResource>> {
        self.call(move |c| {
            c.query_row(
                "SELECT name, title, description, text, updated_at, updated_by FROM resources WHERE name = ?1",
                params![name],
                Self::resource_from_row,
            )
            .optional()
        })
        .await
    }

    /// Adds a resource; false when one of that name exists already.
    pub async fn create_resource(&self, r: CustomResource) -> Result<bool> {
        self.call(move |c| {
            let n = c.execute(
                "INSERT INTO resources (name, title, description, text, created_at, updated_at, updated_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6) ON CONFLICT(name) DO NOTHING",
                params![r.name, r.title, r.description, r.text, now(), r.updated_by],
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// Replaces a resource's texts; false when there is none of that name.
    pub async fn update_resource(&self, r: CustomResource) -> Result<bool> {
        self.call(move |c| {
            c.execute(
                "UPDATE resources SET title = ?2, description = ?3, text = ?4, updated_at = ?5, updated_by = ?6
                 WHERE name = ?1",
                params![r.name, r.title, r.description, r.text, now(), r.updated_by],
            )
            .map(|n| n > 0)
        })
        .await
    }

    /// Delete the admin resource named `name`; `false` when there was none.
    pub async fn delete_resource(&self, name: String) -> Result<bool> {
        self.call(move |c| {
            c.execute("DELETE FROM resources WHERE name = ?1", params![name]).map(|n| n > 0)
        })
        .await
    }

    // ----- watches -------------------------------------------------------

    /// Create a watch; returns its id.
    pub async fn create_watch(&self, w: NewWatch) -> Result<i64> {
        self.call(move |c| {
            let numbers = (!w.numbers.is_empty()).then(|| serde_json::to_string(&w.numbers).unwrap_or_default());
            c.execute(
                "INSERT INTO watches (user_id, name, query, numbers, format, frequency, created_at, next_run_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![w.user_id, w.name, w.query, numbers, w.format, w.frequency, now(), w.next_run_at],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    /// The watches of `user_id`, or of every user, oldest first (without snapshots).
    pub async fn watches(&self, user_id: Option<i64>) -> Result<Vec<WatchRow>> {
        self.call(move |c| {
            let sql = format!(
                "SELECT {WATCH_COLS} FROM watches w JOIN users u ON u.id = w.user_id
                 WHERE ?1 IS NULL OR w.user_id = ?1 ORDER BY w.id"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id], |r| watch_from_row(r, false))?;
            rows.collect()
        })
        .await
    }

    /// One watch, with its snapshot.
    pub async fn watch(&self, id: i64) -> Result<Option<WatchRow>> {
        self.call(move |c| {
            let sql = format!(
                "SELECT {WATCH_COLS}, w.snapshot FROM watches w JOIN users u ON u.id = w.user_id WHERE w.id = ?1"
            );
            c.query_row(&sql, params![id], |r| watch_from_row(r, true)).optional()
        })
        .await
    }

    /// Delete watch `id` (only `user_id`'s when given) and its changes.
    pub async fn delete_watch(&self, id: i64, user_id: Option<i64>) -> Result<bool> {
        self.call(move |c| {
            c.execute(
                "DELETE FROM watches WHERE id = ?1 AND (?2 IS NULL OR user_id = ?2)",
                params![id, user_id],
            )
            .map(|n| n > 0)
        })
        .await
    }

    /// The watches to run now: those asked to run now, and, when `in_window`, those due.
    pub async fn due_watches(&self, at: i64, in_window: bool) -> Result<Vec<i64>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id FROM watches WHERE run_now = 1 OR (?2 AND next_run_at <= ?1) ORDER BY run_now DESC, next_run_at, id",
            )?;
            let rows = stmt.query_map(params![at, in_window], |r| r.get(0))?;
            rows.collect()
        })
        .await
    }

    /// Ask the scheduler to run watch `id` at its next wake-up, whatever its schedule.
    pub async fn set_watch_run_now(&self, id: i64) -> Result<bool> {
        self.call(move |c| {
            c.execute("UPDATE watches SET run_now = 1 WHERE id = ?1", params![id]).map(|n| n > 0)
        })
        .await
    }

    /// Save a run: its changes, the new snapshot and the counters, in one transaction.
    ///
    /// Only a run without an error moves `complete_at`. A watch from before that column takes its
    /// last run as the last complete one, once.
    pub async fn finish_watch_run(&self, id: i64, run: WatchRun) -> Result<()> {
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            for ch in &run.changes {
                tx.execute(
                    "INSERT INTO watch_changes (watch_id, found_at, change) VALUES (?1, ?2, ?3)",
                    params![id, run.started_at, ch],
                )?;
            }
            tx.execute(
                "UPDATE watches SET last_run_at = ?2, next_run_at = ?3, run_now = 0, last_error = ?4, last_note = ?5,
                    last_requests = ?6, total_requests = total_requests + ?6, snapshot = COALESCE(?7, snapshot),
                    complete_at = CASE WHEN ?4 IS NULL THEN ?2 ELSE COALESCE(complete_at, last_run_at) END
                 WHERE id = ?1",
                params![id, run.started_at, run.next_run_at, run.error, run.note, run.requests, run.snapshot],
            )?;
            tx.commit()
        })
        .await
    }

    /// Changes of watch `id` after change `after`, oldest first, as (id, found_at, change).
    pub async fn watch_changes(
        &self,
        id: i64,
        after: i64,
        limit: i64,
    ) -> Result<Vec<(i64, i64, String)>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, found_at, change FROM watch_changes WHERE watch_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![id, after, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .await
    }

    /// The last `limit` changes of watch `id` up to change `up_to`, oldest first.
    pub async fn seen_watch_changes(
        &self,
        id: i64,
        up_to: i64,
        limit: i64,
    ) -> Result<Vec<(i64, i64, String)>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, found_at, change FROM (SELECT * FROM watch_changes WHERE watch_id = ?1 AND id <= ?2
                 ORDER BY id DESC LIMIT ?3) ORDER BY id",
            )?;
            let rows = stmt.query_map(params![id, up_to, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .await
    }

    /// Mark the changes of watch `id` up to change id `up_to` as read.
    pub async fn mark_watch_seen(&self, id: i64, up_to: i64) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE watches SET seen_up_to = MAX(seen_up_to, ?2) WHERE id = ?1",
                params![id, up_to],
            )
            .map(|_| ())
        })
        .await
    }

    /// Delete watch changes found before `older_than`; returns how many.
    pub async fn prune_watch_changes(&self, older_than: i64) -> Result<usize> {
        self.call(move |c| {
            c.execute("DELETE FROM watch_changes WHERE found_at < ?1", params![older_than])
        })
        .await
    }

    // ----- settings ------------------------------------------------------
    // Names in use: `secrets::OPS_CREDENTIALS`, `secrets::WRAPPED_KEY`, `account::ADMIN_ACCOUNT`,
    // the literature API keys, [`LOG_QUERIES`], [`ARXIV_LOCAL`] and `trust::TRUSTED_SERVICES`.

    /// Returns (value, updated_at).
    pub async fn get_setting(&self, name: &'static str) -> Result<Option<(String, i64)>> {
        self.call(move |c| {
            c.query_row(
                "SELECT value, updated_at FROM settings WHERE name = ?1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .await
    }

    /// Store a setting, replacing its value.
    pub async fn set_setting(&self, name: &'static str, value: String) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO settings (name, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![name, value, now()],
            )?;
            Ok(())
        })
        .await
    }

    /// Delete a setting.
    pub async fn delete_setting(&self, name: &'static str) -> Result<()> {
        self.call(move |c| {
            c.execute("DELETE FROM settings WHERE name = ?1", params![name])?;
            Ok(())
        })
        .await
    }

    // ----- audit ---------------------------------------------------------

    /// Write an entry to the admin audit log.
    pub async fn audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<String>,
        detail: Option<String>,
    ) -> Result<()> {
        let actor = actor.to_string();
        let action = action.to_string();
        self.call(move |c| {
            c.execute(
                "INSERT INTO audit (ts, actor, action, target, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![now(), actor, action, target, detail],
            )?;
            Ok(())
        })
        .await
    }

    /// The latest `limit` audit log entries, newest first.
    pub async fn recent_audit(&self, limit: i64) -> Result<Vec<AuditRow>> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT ts, actor, action, target, detail FROM audit ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(AuditRow {
                    ts: r.get(0)?,
                    actor: r.get(1)?,
                    action: r.get(2)?,
                    target: r.get(3)?,
                    detail: r.get(4)?,
                })
            })?;
            rows.collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(name: &str) -> UserFields {
        UserFields {
            name: name.into(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_required: false,
            allowed_services: None,
            trusted_only: false,
            allowed_tools: vec!["published_search".into()],
            rate_per_minute: Some(10),
            daily_requests: Some(100),
            daily_bytes: None,
            max_response_chars: None,
        }
    }

    #[tokio::test]
    async fn skill_overrides_by_level() {
        let db = Db::open_in_memory().unwrap();
        let alice =
            db.create_user_with_token(fields("alice"), "h1".into(), "p1".into()).await.unwrap();
        let bob = db.create_user_with_token(fields("bob"), "h2".into(), "p2".into()).await.unwrap();
        let o = |user_id, description: Option<&str>| SkillOverride {
            skill: "prior-art-search".into(),
            user_id,
            description: description.map(Into::into),
            template: None,
            updated_at: 0,
            updated_by: "admin".into(),
        };
        db.set_skill_override(o(None, Some("server"))).await.unwrap();
        db.set_skill_override(o(Some(alice), Some("alice"))).await.unwrap();
        db.set_skill_override(o(Some(bob), Some("bob"))).await.unwrap();
        // Saving the same level again replaces it.
        db.set_skill_override(o(Some(alice), Some("alice 2"))).await.unwrap();

        let mine = db.skill_overrides(Some(alice)).await.unwrap();
        let got: Vec<_> =
            mine.iter().map(|o| (o.user_id, o.description.as_deref().unwrap())).collect();
        assert_eq!(got, vec![(None, "server"), (Some(alice), "alice 2")]);
        assert_eq!(db.skill_overrides(Some(0)).await.unwrap().len(), 1);
        assert_eq!(db.skill_overrides(None).await.unwrap().len(), 3);

        // An override with no field set is removed; so is a deleted user's.
        db.set_skill_override(o(None, None)).await.unwrap();
        assert!(db.delete_user(bob).await.unwrap());
        assert_eq!(db.skill_overrides(None).await.unwrap().len(), 1);
        assert!(db.delete_skill_override("prior-art-search".into(), Some(alice)).await.unwrap());
        assert!(!db.delete_skill_override("prior-art-search".into(), Some(alice)).await.unwrap());
    }

    #[test]
    fn databases_from_before_accounts_are_refused() {
        let path = std::env::temp_dir().join(format!("anteria-migrate-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            // A users table from when each user held one key.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, email TEXT, notes TEXT,
                    key_prefix TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE, enabled INTEGER NOT NULL DEFAULT 1,
                    allowed_tools TEXT NOT NULL DEFAULT '[]', rate_per_minute INTEGER, daily_requests INTEGER,
                    daily_bytes INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_used_at INTEGER);",
            )
            .unwrap();
        }
        let e = Db::open(path.to_str().unwrap()).err().expect("refused");
        assert!(format!("{e:#}").contains("new database file"), "{e:#}");
        let _ = std::fs::remove_file(&path);
        // A new file opens, twice.
        let p = path.to_str().unwrap();
        Db::open(p).unwrap();
        Db::open(p).unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn tokens_narrow_their_account() {
        let db = Db::open_in_memory().unwrap();
        let mut f = fields("alice");
        f.allowed_tools =
            vec!["published_search".into(), "legal".into(), "literature_search".into()];
        f.allowed_services = Some(vec!["epo_ops".into(), "arxiv".into(), "crossref".into()]);
        let id = db.create_user(f).await.unwrap();
        let t = TokenFields {
            name: "laptop".into(),
            enabled: true,
            allowed_tools: Some(vec![
                "legal".into(),
                "literature_search".into(),
                "web_search".into(),
            ]),
            allowed_services: Some(vec!["arxiv".into(), "brave".into()]),
            rate_per_minute: Some(5),
            max_response_chars: Some(20_000),
            ..Default::default()
        };
        let tid = db.create_token(id, t.clone(), "hk".into(), "anteria_x".into()).await.unwrap();
        assert!(db.token_name_taken(id, "LAPTOP".into(), None).await.unwrap());
        let (a, tok) = db.token_by_key_hash("hk".into()).await.unwrap().unwrap();
        let u = effective(&a, &tok);
        // Only what both allow: web_search and Brave are not the account's.
        assert_eq!(u.allowed_tools, vec!["legal", "literature_search"]);
        assert_eq!(u.allowed_services, Some(vec!["arxiv".into()]));
        assert!(u.may_reach("arxiv") && !u.may_reach("brave") && !u.may_reach("epo_ops"));
        // The account's limits stay; the response size is the lower one; the token's rate is its own.
        assert_eq!((u.rate_per_minute, u.max_response_chars), (Some(10), Some(20_000)));
        assert_eq!(u.token.as_ref().map(|t| t.rate_per_minute), Some(Some(5)));

        // Another account cannot change or revoke it.
        let other = db.create_user(fields("bob")).await.unwrap();
        assert!(!db.update_token(other, tid, t.clone()).await.unwrap());
        assert!(!db.delete_token(other, tid).await.unwrap());
        assert!(db.update_token(id, tid, TokenFields { enabled: false, ..t }).await.unwrap());
        assert!(!db.token(id, tid).await.unwrap().unwrap().enabled);

        // Usage counted per token, and kept with the account when the token goes.
        let entry = UsageEntry {
            user_id: id,
            token_id: Some(tid),
            ts: now(),
            tool: "legal".into(),
            outcome: Outcome::Ok,
            bytes: 10,
            duration_ms: 1,
            detail: None,
            more_calls: 0,
        };
        db.log_usage(entry).await.unwrap();
        assert_eq!(db.token_quota_usage_today(tid).await.unwrap().requests, 1);
        assert_eq!(db.clear_activity().await.unwrap(), 1);
        assert_eq!(db.token_quota_usage_today(tid).await.unwrap().requests, 1, "carried over");
        assert!(db.delete_token(id, tid).await.unwrap());
        assert_eq!(db.quota_usage_today(id).await.unwrap().requests, 1);
    }

    #[tokio::test]
    async fn sign_in_setup_links_and_admins() {
        let db = Db::open_in_memory().unwrap();
        let id = db.create_user(fields("carol")).await.unwrap();
        let u = db.get_user(id).await.unwrap().unwrap();
        assert!(!u.has_password && !u.is_admin && !u.mfa_on);
        db.set_setup(id, "sh".into(), now() + 60).await.unwrap();
        assert_eq!(db.user_by_setup_hash("sh".into()).await.unwrap().map(|u| u.id), Some(id));
        db.set_password(id, "hash".into()).await.unwrap();
        assert!(
            db.user_by_setup_hash("sh".into()).await.unwrap().is_none(),
            "used up by the password"
        );
        db.set_setup(id, "old".into(), now() - 1).await.unwrap();
        assert!(db.user_by_setup_hash("old".into()).await.unwrap().is_none(), "expired");
        let a = db.sign_in_by_name("CAROL".into()).await.unwrap().unwrap();
        assert_eq!((a.id, a.password_hash.as_deref()), (id, Some("hash")));
        // A TOTP step is accepted once.
        db.set_mfa(id, Some("sealed".into())).await.unwrap();
        assert!(db.use_totp_step(id, 100).await.unwrap());
        assert!(!db.use_totp_step(id, 100).await.unwrap());
        assert!(db.get_user(id).await.unwrap().unwrap().mfa_on);
        assert_eq!(db.admin_count().await.unwrap(), 0);
        db.restore_admin(id).await.unwrap();
        let a = db.sign_in_by_id(id).await.unwrap().unwrap();
        assert!(a.is_admin && a.mfa.is_none());
        assert_eq!((db.admin_count().await.unwrap(), db.other_admins(id).await.unwrap()), (1, 0));
    }

    #[tokio::test]
    async fn user_lifecycle_and_usage() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_user_with_token(fields("alice"), "h1".into(), "anteria_ab".into())
            .await
            .unwrap();
        assert!(db.name_taken("ALICE".into(), None).await.unwrap());
        assert!(!db.name_taken("alice".into(), Some(id)).await.unwrap());

        let u = db.user_by_key_hash("h1".into()).await.unwrap().unwrap();
        assert!(u.may_use("published_search"));
        assert!(!u.may_use("legal"));

        for outcome in [Outcome::Ok, Outcome::Error, Outcome::Limited] {
            db.log_usage(UsageEntry {
                user_id: id,
                token_id: None,
                ts: now(),
                tool: "published_search".into(),
                outcome,
                bytes: 100,
                duration_ms: 5,
                detail: None,
                more_calls: 0,
            })
            .await
            .unwrap();
        }
        let s = db.user_usage_since(id, start_of_utc_day()).await.unwrap();
        assert_eq!((s.requests, s.errors, s.refused, s.bytes), (2, 1, 1, 300));

        let list = db.users_with_usage(start_of_utc_day()).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].1.requests, 2);

        let series = db.daily_series(Some(id), 7).await.unwrap();
        assert_eq!(series.len(), 7);
        assert_eq!(series[6].requests, 2);

        let by_user = db.tool_users("published_search", start_of_utc_day()).await.unwrap();
        assert_eq!(by_user.len(), 1);
        assert_eq!(
            (by_user[0].user_id, by_user[0].summary.requests, by_user[0].summary.refused),
            (id, 2, 1)
        );
        assert_eq!(by_user[0].avg_ms, 5);
        assert!(db.tool_users("legal", start_of_utc_day()).await.unwrap().is_empty());
        assert_eq!(db.tool_daily_series("published_search", 7).await.unwrap()[6].requests, 2);
        assert_eq!(db.tool_daily_series("legal", 7).await.unwrap()[6].requests, 0);
        assert_eq!(db.recent_tool_usage("published_search", 10).await.unwrap().len(), 3);
        assert!(db.recent_tool_usage("legal", 10).await.unwrap().is_empty());

        let (t, _) = db.tokens_with_usage(id, 0).await.unwrap().remove(0);
        assert!(db.delete_token(id, t.id).await.unwrap());
        assert!(db.user_by_key_hash("h1".into()).await.unwrap().is_none());

        assert!(db.delete_user(id).await.unwrap());
        assert!(db.recent_usage(None, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn watch_lifecycle() {
        let db = Db::open_in_memory().unwrap();
        let alice = db
            .create_user_with_token(fields("alice"), "h1".into(), "anteria_ab".into())
            .await
            .unwrap();
        let bob = db
            .create_user_with_token(fields("bob"), "h2".into(), "anteria_cd".into())
            .await
            .unwrap();
        let t = now();
        let id = db
            .create_watch(NewWatch {
                user_id: alice,
                name: "ST power".into(),
                query: Some("pa=nordwindchips".into()),
                numbers: vec![],
                format: "epodoc".into(),
                frequency: "weekly".into(),
                next_run_at: t,
            })
            .await
            .unwrap();
        // Due only in the night window, unless asked to run now.
        assert!(db.due_watches(t, false).await.unwrap().is_empty());
        assert_eq!(db.due_watches(t, true).await.unwrap(), vec![id]);
        db.set_watch_run_now(id).await.unwrap();
        assert_eq!(db.due_watches(t, false).await.unwrap(), vec![id]);

        let run = |changes: Vec<&str>, snapshot: Option<&str>| WatchRun {
            started_at: t,
            next_run_at: t + 7 * 86_400,
            snapshot: snapshot.map(str::to_string),
            changes: changes.into_iter().map(str::to_string).collect(),
            requests: 3,
            error: None,
            note: Some("baseline".into()),
        };
        db.finish_watch_run(id, run(vec![], Some("{\"seen\":{}}"))).await.unwrap();
        db.finish_watch_run(id, run(vec!["{\"kind\":\"a\"}", "{\"kind\":\"b\"}"], None))
            .await
            .unwrap();
        let w = db.watch(id).await.unwrap().unwrap();
        assert_eq!((w.unseen, w.total_requests, w.run_now), (2, 6, false));
        assert_eq!(
            w.snapshot.as_deref(),
            Some("{\"seen\":{}}"),
            "a run without a snapshot keeps the last one"
        );
        assert!(db.due_watches(t, true).await.unwrap().is_empty());

        // Failed runs do not move what has been read, however many there are.
        for i in 1..=4 {
            let failed = WatchRun {
                started_at: t + i * 7 * 86_400,
                error: Some("search failed".into()),
                ..run(vec![], None)
            };
            db.finish_watch_run(id, failed).await.unwrap();
        }
        let w = db.watch(id).await.unwrap().unwrap();
        assert_eq!((w.last_run_at, w.complete_at), (Some(t + 28 * 86_400), Some(t)));

        let fresh = db.watch_changes(id, w.seen_up_to, 100).await.unwrap();
        assert_eq!(fresh.len(), 2);
        db.mark_watch_seen(id, fresh[1].0).await.unwrap();
        let w = db.watch(id).await.unwrap().unwrap();
        assert_eq!(w.unseen, 0);
        assert_eq!(
            db.seen_watch_changes(id, w.seen_up_to, 1).await.unwrap()[0].2,
            "{\"kind\":\"b\"}"
        );

        // Only the owner deletes it from the tool; the admin with None.
        assert!(!db.delete_watch(id, Some(bob)).await.unwrap());
        assert_eq!(db.watches(Some(alice)).await.unwrap().len(), 1);
        assert!(db.delete_watch(id, Some(alice)).await.unwrap());
        assert!(db.watches(None).await.unwrap().is_empty());
        assert!(
            db.watch_changes(id, 0, 100).await.unwrap().is_empty(),
            "changes go with the watch"
        );
    }

    #[tokio::test]
    async fn clearing_the_log_keeps_todays_quota_usage() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_user_with_token(fields("alice"), "h1".into(), "anteria_ab".into())
            .await
            .unwrap();
        let entry = |ts, outcome| UsageEntry {
            user_id: id,
            token_id: None,
            ts,
            tool: "published_search".into(),
            outcome,
            bytes: 100,
            duration_ms: 5,
            detail: None,
            more_calls: 0,
        };
        // Yesterday's call does not count today; the refused one never counts.
        for (ts, outcome) in [
            (start_of_utc_day() - 10, Outcome::Ok),
            (now(), Outcome::Ok),
            (now(), Outcome::Limited),
        ] {
            db.log_usage(entry(ts, outcome)).await.unwrap();
        }
        db.record_unknown_cpc(id, vec![("H01L99/99".into(), None, None)]).await.unwrap();

        // Cleared twice, with a call in between: the carry-over adds up.
        assert_eq!(db.clear_activity().await.unwrap(), 3);
        db.log_usage(entry(now(), Outcome::Error)).await.unwrap();
        assert_eq!(db.clear_activity().await.unwrap(), 1);
        db.log_usage(entry(now(), Outcome::Ok)).await.unwrap();

        assert_eq!(db.recent_usage(None, 10).await.unwrap().len(), 1);
        assert_eq!(db.user_usage_since(id, 0).await.unwrap().requests, 1);
        assert!(db.unknown_cpc_since(0, 10).await.unwrap().is_empty());
        let q = db.quota_usage_today(id).await.unwrap();
        assert_eq!((q.requests, q.bytes), (3, 400));
        let list = db.users_with_quota_usage().await.unwrap();
        assert_eq!((list[0].1.requests, list[0].1.bytes), (3, 400));
    }

    #[tokio::test]
    async fn a_jobs_searches_count_as_calls() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_user_with_token(fields("alice"), "h1".into(), "anteria_ab".into())
            .await
            .unwrap();
        let tid = db.tokens_with_usage(id, 0).await.unwrap()[0].0.id;
        let search = || UsageEntry {
            user_id: id,
            token_id: Some(tid),
            ts: now(),
            tool: "portfolio_stats".into(),
            outcome: Outcome::Job,
            bytes: 100,
            duration_ms: 5,
            detail: None,
            more_calls: 0,
        };
        // One entry, whatever the number of searches.
        let row = db.log_job_search(None, search()).await.unwrap();
        assert_eq!(db.log_job_search(Some(row), search()).await.unwrap(), row);
        assert_eq!(db.recent_usage(None, 10).await.unwrap().len(), 1);
        // A call that only waited for the job is none.
        db.log_usage(UsageEntry { bytes: 0, ..search() }).await.unwrap();
        for u in [
            db.quota_usage_today(id).await.unwrap(),
            db.token_quota_usage_today(tid).await.unwrap(),
        ] {
            assert_eq!((u.requests, u.bytes), (2, 200));
        }
        assert_eq!(db.daily_series(Some(id), 1).await.unwrap()[0].requests, 2);

        // The log cleared while the job runs: nothing is lost or counted twice.
        db.clear_activity().await.unwrap();
        let row = db.log_job_search(Some(row), search()).await.unwrap();
        let u = db.quota_usage_today(id).await.unwrap();
        assert_eq!((u.requests, u.bytes), (3, 300));

        // Past midnight, the next search goes to the new day.
        db.call(|c| c.execute_batch("UPDATE usage SET ts = ts - 86400; DELETE FROM usage_carry;"))
            .await
            .unwrap();
        let next = db.log_job_search(Some(row), search()).await.unwrap();
        assert_ne!(next, row);
        assert_eq!(db.quota_usage_today(id).await.unwrap().requests, 1);

        // A token revoked meanwhile: the search still counts for the account.
        assert!(db.delete_token(id, tid).await.unwrap());
        db.log_job_search(None, search()).await.unwrap();
        assert_eq!(db.quota_usage_today(id).await.unwrap().requests, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_database_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("anteria-db-{:x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("anteria.db");
        let db = Db::open(path.to_str().unwrap()).unwrap();
        db.set_setting("k", "v".into()).await.unwrap();
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap()).collect();
        for f in &files {
            let mode = f.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{:?}", f.file_name());
        }
        drop(db);
        // Opened again, it is left as it is.
        Db::open(path.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
