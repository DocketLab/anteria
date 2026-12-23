//! Admin web UI: sign-in, the dashboard, accounts and their tokens, tools, prompts, skills,
//! resources, watches, outside services and settings, plus the public `/doc` pages. Every page
//! is rendered on the server (`views`); the only scripts are small conveniences.

// Handlers return early with ready-made responses; boxing them would only add noise.
#![allow(clippy::result_large_err)]

mod brand;
mod doc;
mod overrides;
pub mod setup;
mod signin;
mod tokens;
mod views;

// The account and token forms' checks, which `anteria-server admin` applies too.
pub(crate) use tokens::{form_from_token, validate as validate_token};
pub(crate) use views::{TokenChoices, TokenForm};

use crate::contact::Asker;
use crate::db::{self, User, UserFields};
use crate::sources::Provider;
use crate::{tools, AppState};
use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Multipart, Path, Query, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Router,
};
use maud::Html as Markup;
use overrides::{Prompts, Skills};
use serde::Deserialize;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// Cookie holding the admin session id.
const COOKIE: &str = "anteria_session";
/// How long a session lasts.
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

/// Every route of the admin UI and `/doc` (the MCP endpoint is in `mcp::router`).
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/doc", get(doc::doc_page))
        .route("/doc/", get(|| async { Redirect::to("/doc") }))
        .route("/doc/{name}", get(doc::guide_page))
        .route("/doc/img/{file}", get(doc::image))
        .merge(brand::routes())
        .route("/admin", get(dashboard))
        .route("/admin/dashboard/live", get(dashboard_live))
        .route("/admin/", get(|| async { Redirect::to("/admin") }))
        .route("/admin/login", get(signin::login_page).post(signin::login_submit))
        .route("/admin/login/mfa", get(signin::mfa_page).post(signin::mfa_submit))
        .route("/admin/logout", post(logout))
        .route("/admin/account", get(signin::account_page))
        .route("/admin/account/password", post(signin::password_save))
        .route("/admin/account/mfa/start", post(signin::mfa_start))
        .route("/admin/account/mfa/enable", post(signin::mfa_enable))
        .route("/admin/account/mfa/disable", post(signin::mfa_disable))
        .route("/admin/settings/key/passphrase", post(signin::key_to_passphrase))
        .route("/admin/settings/key/file", post(signin::key_to_file))
        .route("/admin/users", get(users_list).post(user_create))
        .route("/admin/users/new", get(user_new))
        .route("/admin/users/{id}", get(user_detail).post(user_update))
        .route("/admin/users/{id}/toggle", post(user_toggle))
        .route("/admin/users/{id}/setup-link", post(user_setup_link))
        .route("/admin/users/{id}/mfa-off", post(user_mfa_off))
        .route("/admin/users/{id}/tokens/{token}/delete", post(user_token_delete))
        .route("/admin/welcome/{token}", get(signin::welcome_page).post(signin::welcome_submit))
        .route("/admin/tokens", get(tokens::list).post(tokens::create))
        .route("/admin/tokens/new", get(tokens::new))
        .route("/admin/tokens/{id}", get(tokens::detail).post(tokens::update))
        .route("/admin/tokens/{id}/delete", post(tokens::delete))
        .route("/admin/users/{id}/delete", post(user_delete))
        .route(
            "/admin/users/{id}/prompts/{name}",
            get(overrides::user_edit::<Prompts>).post(overrides::user_save::<Prompts>),
        )
        .route("/admin/users/{id}/prompts/{name}/reset", post(overrides::user_reset::<Prompts>))
        .route(
            "/admin/users/{id}/skills/{name}",
            get(overrides::user_edit::<Skills>).post(overrides::user_save::<Skills>),
        )
        .route("/admin/users/{id}/skills/{name}/reset", post(overrides::user_reset::<Skills>))
        .route("/admin/skills", get(skills_list))
        .route(
            "/admin/skills/{name}",
            get(overrides::edit::<Skills>).post(overrides::save::<Skills>),
        )
        .route("/admin/skills/{name}/reset", post(overrides::reset::<Skills>))
        .route("/admin/prompts", get(prompts_list))
        .route(
            "/admin/prompts/{name}",
            get(overrides::edit::<Prompts>).post(overrides::save::<Prompts>),
        )
        .route("/admin/prompts/{name}/reset", post(overrides::reset::<Prompts>))
        .route("/admin/resources", get(resources_list).post(resource_create))
        .route("/admin/resources/new", get(resource_new))
        .route("/admin/resources/{name}", get(resource_edit).post(resource_save))
        .route("/admin/resources/{name}/delete", post(resource_delete))
        .route("/admin/watches", get(watches_list))
        .route("/admin/watches/{id}/run", post(watch_run))
        .route("/admin/watches/{id}/delete", post(watch_delete))
        .route("/admin/tools", get(tools_list))
        .route("/admin/tools/{name}", get(tool_detail))
        .route("/admin/tools/{name}/server", post(tool_server_set))
        .route("/admin/activity", get(activity))
        .route("/admin/activity/clear", post(activity_clear))
        .route("/admin/unknown-cpc/dismiss", post(unknown_cpc_dismiss))
        .route("/admin/settings", get(settings_page))
        .route("/admin/settings/query-log", post(query_log_set))
        .route("/admin/settings/arxiv-local", post(arxiv_local_set))
        .route("/admin/settings/arxiv-local/update", post(arxiv_local_update))
        .route("/admin/services", get(services_page))
        .route("/admin/services/trust", post(service_trust))
        .route("/admin/services/untrust", post(service_untrust))
        .route("/admin/services/ops", post(credentials_save))
        .route("/admin/services/ops/test", post(credentials_test))
        .route("/admin/services/ops/delete", post(credentials_delete))
        .route(
            "/admin/services/openalex",
            post(|st, a, f| api_key_save(Provider::OpenAlex, st, a, f)),
        )
        .route(
            "/admin/services/openalex/delete",
            post(|st, a, f| api_key_delete(Provider::OpenAlex, st, a, f)),
        )
        .route("/admin/services/core", post(|st, a, f| api_key_save(Provider::Core, st, a, f)))
        .route(
            "/admin/services/core/delete",
            post(|st, a, f| api_key_delete(Provider::Core, st, a, f)),
        )
        .route("/admin/services/brave", post(|st, a, f| api_key_save(Provider::Brave, st, a, f)))
        .route(
            "/admin/services/brave/delete",
            post(|st, a, f| api_key_delete(Provider::Brave, st, a, f)),
        )
        .route("/admin/services/uspto", post(|st, a, f| api_key_save(Provider::Uspto, st, a, f)))
        .route(
            "/admin/services/uspto/delete",
            post(|st, a, f| api_key_delete(Provider::Uspto, st, a, f)),
        )
        .route(
            "/admin/services/openalex/test",
            post(|st, a, f| api_key_test(Provider::OpenAlex, st, a, f)),
        )
        .route("/admin/services/core/test", post(|st, a, f| api_key_test(Provider::Core, st, a, f)))
        .route(
            "/admin/services/brave/test",
            post(|st, a, f| api_key_test(Provider::Brave, st, a, f)),
        )
        .route(
            "/admin/services/uspto/test",
            post(|st, a, f| api_key_test(Provider::Uspto, st, a, f)),
        )
        .route(
            "/admin/services/openalex/contact",
            post(|st, a, f| contact_save(Asker::OpenAlex, st, a, f)),
        )
        .route(
            "/admin/services/crossref/contact",
            post(|st, a, f| contact_save(Asker::Crossref, st, a, f)),
        )
        .route("/admin/services/openalex/request-key", post(openalex_key_request))
        .route("/admin/account/contact", post(signin::contact_save))
        .route("/admin/settings/cpc-titles/download", post(titles_download))
        .route(
            "/admin/settings/cpc-titles/upload",
            // The app-wide body limit is 1 MB; the title list ZIP is about 5 MB.
            post(titles_upload)
                .layer(DefaultBodyLimit::max(crate::cpc_titles::MAX_ZIP_BYTES + 64 * 1024)),
        )
}

// ----- security headers -----------------------------------------------------------

/// The Content-Security-Policy of every page: scripts only from this server or the inline
/// scripts the pages carry (by hash, so no injected script or event handler runs), styles from
/// this server or inline (the pages use `style` attributes), nothing framed, forms posted only
/// here.
pub fn content_security_policy() -> &'static str {
    static CSP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CSP.get_or_init(|| {
        use base64::Engine;
        use sha2::Digest;
        let hashes: Vec<String> = [doc::HEAD_JS, doc::JS, views::ADMIN_JS, views::GRANT_FILTER_JS, views::DASHBOARD_JS]
            .iter()
            .map(|js| {
                let h = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(js.as_bytes()));
                format!("'sha256-{h}'")
            })
            .collect();
        format!(
            "default-src 'self'; script-src 'self' {}; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
             object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
            hashes.join(" ")
        )
    })
}

// ----- sessions ---------------------------------------------------------------

/// A signed-in browser session, kept in memory (a restart signs everyone out).
#[derive(Clone)]
pub struct Session {
    /// The signed-in account.
    pub account_id: i64,
    /// Its name.
    pub username: String,
    /// May use the admin pages (as the account was at sign-in; changing it ends the sessions).
    pub is_admin: bool,
    /// Two-factor sign-in is required and not set up yet: only the Account page opens.
    pub needs_mfa: bool,
    /// The token every form must post back (`csrf`), against cross-site requests.
    pub csrf: String,
    /// This account's password comes from `ANTERIA_ADMIN_PASSWORD`: every page says so (see
    /// `views::layout`).
    pub password_in_config: bool,
    /// When the session ends.
    expires: Instant,
}

/// A password accepted, waiting for the two-factor code.
struct Pending {
    /// The account whose password was accepted.
    account_id: i64,
    /// When the wait for the code ends (see `signin::MFA_WAIT`).
    expires: Instant,
    /// Wrong codes so far.
    tries: u32,
}

/// Everything about browser sign-in kept in memory: sessions, pending two-factor sign-ins,
/// enrolments, and the counts that slow down guessing.
pub struct Sessions {
    /// Sessions by id.
    map: Mutex<HashMap<String, Session>>,
    /// Password sign-ins waiting for their two-factor code, by the token in their cookie.
    pending: Mutex<HashMap<String, Pending>>,
    /// A two-factor secret being set up on the Account page, by session id. Kept here so that
    /// the secret turned on is the one this server made, not one the form sends back.
    enrolling: Mutex<HashMap<String, (String, Instant)>>,
    /// Current-password checks from signed-in sessions, by account: started or failed since the
    /// last success (see [`Sessions::recheck_begin`]).
    rechecks: Mutex<HashMap<i64, u32>>,
    /// Failed sign-ins, password and two-factor code together (see [`Sessions::sign_in_wait`]).
    failures: Mutex<Failures>,
    /// Password checks running at once: Argon2 is slow on purpose, so a burst of sign-ins must
    /// not take every core.
    hashing: tokio::sync::Semaphore,
}

impl Default for Sessions {
    fn default() -> Self {
        Sessions {
            map: Mutex::default(),
            pending: Mutex::default(),
            enrolling: Mutex::default(),
            rechecks: Mutex::default(),
            failures: Mutex::default(),
            hashing: tokio::sync::Semaphore::new(HASHING_AT_ONCE),
        }
    }
}

/// Failed sign-ins (password and two-factor code together), counted per account name and per
/// client address, never for the whole server: a server-wide count would let anyone lock every
/// account out by failing on purpose. The account count stops guessing at one account from many
/// addresses; the client count stops one address guessing at many accounts.
#[derive(Default)]
struct Failures {
    /// By account name (see [`failure_key`]).
    accounts: HashMap<String, Backoff>,
    /// By client address.
    clients: HashMap<IpAddr, Backoff>,
}

impl Failures {
    /// See [`Sessions::sign_in_wait`].
    fn wait(&self, name: &str, client: Option<IpAddr>) -> Option<Duration> {
        let now = Instant::now();
        let account = self.accounts.get(&failure_key(name)).and_then(|b| b.wait(now));
        let client = client.and_then(|c| self.clients.get(&c)).and_then(|b| b.wait(now));
        account.max(client)
    }

    /// One more failure for account `name` and for `client`.
    fn fail(&mut self, name: &str, client: Option<IpAddr>) {
        let now = Instant::now();
        self.accounts.retain(|_, b| now.duration_since(b.last) < FORGET_FAILURES);
        self.clients.retain(|_, b| now.duration_since(b.last) < FORGET_FAILURES);
        let fresh = || Backoff { count: 0, until: None, last: now };
        self.accounts.entry(failure_key(name)).or_insert_with(fresh).fail(FREE_FAILURES, now);
        if let Some(c) = client {
            self.clients.entry(c).or_insert_with(fresh).fail(FREE_CLIENT_FAILURES, now);
        }
    }
}

/// A password sign-in counted by [`Sessions::sign_in_begin`] and not yet checked.
pub(crate) struct Attempt {
    /// The account name, as failures are counted.
    name: String,
    /// The client's address, if known.
    client: Option<IpAddr>,
    /// The account's refusal after this attempt was counted.
    account: Option<Instant>,
    /// The client's refusal after this attempt was counted.
    client_until: Option<Instant>,
}

/// Failures of one account name or one client since its last success.
struct Backoff {
    /// Failures since the last success.
    count: u32,
    /// Refused until then, once past the free failures.
    until: Option<Instant>,
    /// The last failure, to forget the count after [`FORGET_FAILURES`].
    last: Instant,
}
/// Wrong current passwords an account's sessions may send (Account page, master key settings)
/// before the account is signed out everywhere.
const RECHECK_TRIES: u32 = 5;

/// How long a two-factor secret shown on the Account page can be turned on.
const ENROL_WAIT: Duration = Duration::from_secs(15 * 60);

impl Backoff {
    /// How long sign-ins are still refused at `now`, if they are.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.until.and_then(|u| u.checked_duration_since(now)).filter(|d| !d.is_zero())
    }

    /// One more failure; past `free`, refused for 1 s doubling up to [`MAX_SIGN_IN_WAIT`].
    fn fail(&mut self, free: u32, now: Instant) {
        self.count += 1;
        self.last = now;
        if self.count > free {
            let wait =
                Duration::from_secs(1u64 << (self.count - free - 1).min(16)).min(MAX_SIGN_IN_WAIT);
            self.until = Some(now + wait);
        }
    }

    /// Undo a [`Backoff::fail`] that left the refusal at `until`; a later one stays.
    fn take_back(&mut self, until: Option<Instant>) {
        self.count = self.count.saturating_sub(1);
        if self.until == until {
            self.until = None;
        }
    }
}

/// Failures of an account name allowed before its sign-ins are refused for a while.
const FREE_FAILURES: u32 = 5;
/// The same for a client address, higher as several people may share one (an office, a proxy).
const FREE_CLIENT_FAILURES: u32 = 20;
/// The longest wait after failures: it doubles from 1 s with each failure past the free ones.
const MAX_SIGN_IN_WAIT: Duration = Duration::from_secs(300);
/// A count with no failure for this long is forgotten (which also bounds the memory used).
const FORGET_FAILURES: Duration = Duration::from_secs(3600);
/// Most Argon2 checks running at once.
const HASHING_AT_ONCE: usize = 2;

/// The account name as failures are counted: names are matched without case.
fn failure_key(name: &str) -> String {
    name.trim().to_lowercase()
}

impl Sessions {
    /// How long sign-ins to account `name` from `client` are refused after repeated failures, if
    /// they are now.
    pub(crate) fn sign_in_wait(&self, name: &str, client: Option<IpAddr>) -> Option<Duration> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).wait(name, client)
    }

    /// Counts a password sign-in to `name` from `client` as failed before it is checked, unless
    /// sign-ins are refused now (`Err`: for how long). Counted first and in one step, so that
    /// guesses sent at once cannot all pass before the first is found wrong. A right password
    /// gives the count back with [`Sessions::sign_in_right`].
    pub(crate) fn sign_in_begin(
        &self,
        name: &str,
        client: Option<IpAddr>,
    ) -> Result<Attempt, Duration> {
        let mut f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(wait) = f.wait(name, client) {
            return Err(wait);
        }
        f.fail(name, client);
        let account = f.accounts.get(&failure_key(name)).and_then(|b| b.until);
        let client_until = client.and_then(|c| f.clients.get(&c)).and_then(|b| b.until);
        Ok(Attempt { name: failure_key(name), client, account, client_until })
    }

    /// The password of `attempt` was right: takes back its count, and the wait it set.
    pub(crate) fn sign_in_right(&self, attempt: Attempt) {
        let mut f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = f.accounts.get_mut(&attempt.name) {
            b.take_back(attempt.account);
        }
        if let Some(b) = attempt.client.and_then(|c| f.clients.get_mut(&c)) {
            b.take_back(attempt.client_until);
        }
    }

    /// Counts a wrong two-factor code for account `name` from `client`.
    pub(crate) fn sign_in_failed(&self, name: &str, client: Option<IpAddr>) {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).fail(name, client);
    }

    /// A complete sign-in: the account's count starts again. The client's does not, or a client
    /// could sign in to its own account between guesses at others.
    pub(crate) fn sign_in_succeeded(&self, name: &str) {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).accounts.remove(&failure_key(name));
    }

    /// Whether an account's session may check its current password now. Each check counts until
    /// it succeeds ([`Sessions::recheck_ok`]), so parallel guesses are counted before they are
    /// hashed. False after [`RECHECK_TRIES`]: the caller signs the account out.
    pub(crate) fn recheck_begin(&self, account_id: i64) -> bool {
        let mut m = self.rechecks.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(account_id).or_default();
        if *n >= RECHECK_TRIES {
            return false;
        }
        *n += 1;
        true
    }

    /// The right password: the count starts again.
    pub(crate) fn recheck_ok(&self, account_id: i64) {
        self.rechecks.lock().unwrap_or_else(|e| e.into_inner()).remove(&account_id);
    }

    /// Too many wrong current passwords: sign the account out everywhere and start the count again
    /// (signing in again goes through the sign-in throttle).
    pub(crate) fn recheck_exhausted(&self, account_id: i64) {
        self.rechecks.lock().unwrap_or_else(|e| e.into_inner()).remove(&account_id);
        self.end_account(account_id);
    }

    /// A permit to run one password check.
    pub(crate) async fn hashing_permit(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.hashing.acquire().await.expect("the semaphore is never closed")
    }
}

/// A new random 256-bit token in hex (session ids, CSRF tokens, cookies).
fn random_token() -> String {
    let mut raw = [0u8; 32];
    rand::Rng::fill(&mut rand::thread_rng(), &mut raw);
    hex::encode(raw)
}

impl Sessions {
    /// A session for account `a`: its id and form token.
    #[cfg(test)]
    pub(crate) fn create_for_test(&self, a: &db::SignIn) -> (String, String) {
        let (id, s) = self.create(a, false);
        (id, s.csrf)
    }

    /// Start a session for account `a`: its id and the session.
    fn create(&self, a: &db::SignIn, password_in_config: bool) -> (String, Session) {
        let id = random_token();
        let s = Session {
            account_id: a.id,
            username: a.name.clone(),
            is_admin: a.is_admin,
            needs_mfa: a.mfa_required && a.mfa.is_none(),
            csrf: random_token(),
            password_in_config,
            expires: Instant::now() + SESSION_TTL,
        };
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, s| s.expires > Instant::now());
        map.insert(id.clone(), s.clone());
        (id, s)
    }

    /// The session `id`, if it exists and has not expired.
    fn get(&self, id: &str) -> Option<Session> {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).filter(|s| s.expires > Instant::now()).cloned()
    }

    /// End the session `id`.
    fn remove(&self, id: &str) {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }

    /// Sign an account out everywhere: after an admin disabled, deleted or changed its role.
    pub(crate) fn end_account(&self, account_id: i64) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, s| s.account_id != account_id);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, p| p.account_id != account_id);
    }

    /// The account's password or two-factor sign-in changed: sign it out everywhere but the
    /// session `keep`, which gets a new id and CSRF token (returned), so that a copy of its old
    /// cookie stops working too. `None` when `keep` has ended meanwhile.
    pub(crate) fn renew(&self, account_id: i64, keep: &str) -> Option<(String, Session)> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let kept =
            map.remove(keep).filter(|s| s.account_id == account_id && s.expires > Instant::now());
        map.retain(|_, s| s.account_id != account_id);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, p| p.account_id != account_id);
        let mut s = kept?;
        s.csrf = random_token();
        let id = random_token();
        map.insert(id.clone(), s.clone());
        Some((id, s))
    }

    /// Remember `secret` as the one session `id` is setting up, for [`ENROL_WAIT`].
    pub(crate) fn start_enrolling(&self, id: &str, secret: String) {
        let mut m = self.enrolling.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, (_, t)| t.elapsed() < ENROL_WAIT);
        m.insert(id.to_string(), (secret, Instant::now()));
    }

    /// The secret session `id` is setting up, if it started less than [`ENROL_WAIT`] ago.
    pub(crate) fn enrolling(&self, id: &str) -> Option<String> {
        let m = self.enrolling.lock().unwrap_or_else(|e| e.into_inner());
        m.get(id).filter(|(_, t)| t.elapsed() < ENROL_WAIT).map(|(s, _)| s.clone())
    }

    /// Forget the two-factor secret being set up in session `id`.
    pub(crate) fn stop_enrolling(&self, id: &str) {
        self.enrolling.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }

    /// The account turned two-factor sign-in on: its sessions may leave the Account page.
    pub(crate) fn mfa_done(&self, account_id: i64) {
        for s in self.map.lock().unwrap_or_else(|e| e.into_inner()).values_mut() {
            if s.account_id == account_id {
                s.needs_mfa = false;
            }
        }
    }
}

/// The value of cookie `name` in the request's `Cookie` headers.
pub(crate) fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// The session id the browser sent, if any.
fn session_id(headers: &HeaderMap) -> Option<String> {
    cookie(headers, COOKIE)
}

/// The browser's session, or a redirect to the sign-in page.
fn current_session(parts: &Parts, state: &AppState) -> Result<Session, Response> {
    session_id(&parts.headers)
        .and_then(|id| state.sessions.get(&id))
        .ok_or_else(|| Redirect::to("/admin/login").into_response())
}

/// Extractor for a signed-in admin. Others go to the sign-in page, or to their tokens.
pub struct Admin(pub Session);

impl FromRequestParts<Arc<AppState>> for Admin {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let s = current_session(parts, state)?;
        if s.needs_mfa {
            return Err(Redirect::to("/admin/account").into_response());
        }
        if !s.is_admin {
            return Err(Redirect::to("/admin/tokens").into_response());
        }
        Ok(Admin(s))
    }
}

/// Extractor for any signed-in account that may use its tokens (two-factor sign-in set up when
/// it is required).
pub struct Member(pub Session);

impl FromRequestParts<Arc<AppState>> for Member {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let s = current_session(parts, state)?;
        if s.needs_mfa {
            return Err(Redirect::to("/admin/account").into_response());
        }
        Ok(Member(s))
    }
}

/// Extractor for any signed-in account, also one that still has to set up two-factor sign-in
/// (the Account page and signing out).
pub struct Signed(pub Session);

impl FromRequestParts<Arc<AppState>> for Signed {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        current_session(parts, state).map(Signed)
    }
}

/// The address a request came from, for counting failed sign-ins: the connection's, or with
/// `ANTERIA_TRUST_PROXY` the one the proxy in front added last to `X-Forwarded-For`. `None` when
/// neither is known (tests that call the router directly).
pub struct Client(pub Option<IpAddr>);

impl FromRequestParts<Arc<AppState>> for Client {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        Ok(Client(client_addr(parts, state.config.trust_proxy)))
    }
}

/// The client's address: the connection's, or with `trust_proxy` the last `X-Forwarded-For` entry
/// (the one the proxy in front added).
fn client_addr(parts: &Parts, trust_proxy: bool) -> Option<IpAddr> {
    let forwarded = || {
        let last =
            parts.headers.get_all("x-forwarded-for").iter().rev().find_map(|v| v.to_str().ok())?;
        last.rsplit(',').next()?.trim().parse::<IpAddr>().ok()
    };
    let socket = || parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    if trust_proxy {
        forwarded().or_else(socket)
    } else {
        socket()
    }
}

/// Refuse a form whose `csrf` field is not the session's token (compared in constant time).
fn check_csrf(s: &Session, form: &HashMap<String, String>) -> Result<(), Response> {
    let sent = form.get("csrf").map(String::as_bytes).unwrap_or_default();
    if bool::from(sent.ct_eq(s.csrf.as_bytes())) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Invalid or expired form token. Go back, reload the page and try again.",
        )
            .into_response())
    }
}

/// An HTML page response.
fn page(m: Markup) -> Response {
    Html(m.into_string()).into_response()
}

/// An unexpected failure: logged in full, a bare 500 page for the browser.
fn internal(e: anyhow::Error) -> Response {
    tracing::error!("admin error: {e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal error, see server logs.").into_response()
}

/// `POST /admin/logout`: end the session and clear its cookie.
async fn logout(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    if let Some(id) = session_id(&headers) {
        state.sessions.remove(&id);
    }
    let mut resp = Redirect::to("/admin/login").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "anteria_session=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0",
        ),
    );
    resp
}

// ----- dashboard & activity -----------------------------------------------------

/// The dashboard's query: tab (`services`, `tools`), detail (`service` id, `tool` name), and the
/// filters (`user` and `token` ids, `period`). Empty values are "all".
#[derive(Deserialize, Default)]
struct StatsQuery {
    /// `overview`, `services` or `tools`.
    tab: Option<String>,
    /// A service id, on the Services tab.
    service: Option<String>,
    /// A tool name, on the Tools tab.
    tool: Option<String>,
    /// An account id (admins only).
    user: Option<String>,
    /// A token id.
    token: Option<String>,
    /// `today`, `7d` or `30d` (see `views::PERIODS`).
    period: Option<String>,
}

/// Any signed-in account may open the dashboard: an admin sees every account and may choose one,
/// others only their own calls.
async fn dashboard(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    Query(q): Query<StatsQuery>,
) -> Response {
    match stats_page(&state, &s, &q).await {
        Ok(d) => page(views::dashboard(&s, &d)),
        Err(e) => internal(e),
    }
}

/// The dashboard below its tabs, which the page fetches every few seconds with its query. Signed
/// out, it answers 401, not a redirect to the sign-in page, so the script stops.
async fn dashboard_live(
    State(state): State<Arc<AppState>>,
    member: Result<Member, Response>,
    Query(q): Query<StatsQuery>,
) -> Response {
    let Ok(Member(s)) = member else {
        return (StatusCode::UNAUTHORIZED, "Signed out: reload the page to sign in again.")
            .into_response();
    };
    match stats_page(&state, &s, &q).await {
        Ok(d) => Html(views::dashboard_live(&s, &d).into_string()).into_response(),
        Err(e) => internal(e),
    }
}

/// Resolve the query into a scope the viewer may see: an account that is not an admin always gets
/// its own account, and only its own tokens. Unknown values are dropped.
async fn stats_scope(
    state: &AppState,
    s: &Session,
    q: &StatsQuery,
) -> anyhow::Result<(views::Scope, Vec<(i64, String)>, Vec<db::TokenChoice>)> {
    let nonempty = |v: &Option<String>| {
        v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
    };
    let accounts: Vec<(i64, String)> = if s.is_admin {
        all_users(state).await?.into_iter().map(|u| (u.id, u.name)).collect()
    } else {
        vec![]
    };
    let mut user = if s.is_admin {
        nonempty(&q.user)
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|id| accounts.iter().find(|a| a.0 == id).cloned())
    } else {
        Some((s.account_id, s.username.clone()))
    };
    let all_tokens = state.db.token_choices((!s.is_admin).then_some(s.account_id)).await?;
    let token = nonempty(&q.token)
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|id| all_tokens.iter().find(|t| t.id == id).cloned())
        .filter(|t| user.as_ref().is_none_or(|u| u.0 == t.user_id));
    if let (None, Some(t)) = (&user, &token) {
        user = Some((t.user_id, t.user_name.clone()));
    }
    let tokens = match &user {
        Some((id, _)) => all_tokens.into_iter().filter(|t| t.user_id == *id).collect(),
        None => all_tokens,
    };
    let days = views::PERIODS.iter().find(|p| q.period.as_deref() == Some(p.0)).map_or(1, |p| p.1);
    let tab = views::Tab::parse(q.tab.as_deref());
    let service = nonempty(&q.service)
        .filter(|_| tab == views::Tab::Services)
        .and_then(|id| tools::EXTERNAL_SERVICES.iter().copied().find(|svc| svc.id == id));
    let tool = nonempty(&q.tool)
        .filter(|_| tab == views::Tab::Tools)
        .filter(|t| tools::find_any(t).is_some() || t == "watch");
    let scope = views::Scope { tab, user, token, days, service, tool, admin: s.is_admin };
    Ok((scope, accounts, tokens))
}

/// The dashboard's data for the chosen tab and filters (see `stats_scope` for what an account may
/// see).
async fn stats_page(
    state: &AppState,
    s: &Session,
    q: &StatsQuery,
) -> anyhow::Result<views::StatsPage> {
    use views::{StatsBody, Tab, CHART_DAYS};
    let (scope, accounts, tokens) = stats_scope(state, s, q).await?;
    let f = scope.filter();
    let services = services_data(state).await;
    let states = services.rows.iter().map(|r| (r.svc, r.state)).collect();
    let quotas = views::Quotas {
        ops: state.sources.ops.status(),
        ops_configured: state.sources.ops.credentials().is_some(),
        openalex: services.openalex_budget.clone(),
        core: services.core_limit.clone(),
        brave: services.web_limit.clone(),
    };
    let db = &state.db;
    let body = match (scope.tab, scope.service, &scope.tool) {
        (Tab::Overview, ..) => {
            let (summary, accounts_active, tokens_active) = db.usage_overview(&f).await?;
            let accounts_count = if scope.admin && scope.user.is_none() {
                let users = all_users(state).await?;
                Some((users.len(), users.iter().filter(|u| u.enabled).count()))
            } else {
                None
            };
            StatsBody::Overview {
                summary,
                accounts_active,
                tokens_active,
                accounts: accounts_count,
                series: db.daily_series_filtered(&f, CHART_DAYS).await?,
                services: db.service_totals(&f).await?,
                tools: db.usage_grouped(&f, db::Group::Tool).await?,
                recent: db.recent_usage_filtered(&f, 12).await?,
                unknown_cpc: if scope.admin {
                    db.unknown_cpc_since(db::now() - 30 * 86_400, 50).await?
                } else {
                    vec![]
                },
            }
        }
        (Tab::Services, None, _) => StatsBody::Services { rows: db.service_totals(&f).await? },
        (Tab::Services, Some(svc), _) => StatsBody::Service {
            svc,
            series: db.service_daily_series(&f, CHART_DAYS).await?,
            total: db.service_totals(&f).await?.into_iter().next(),
            by_tool: db.service_grouped(&f, db::Group::Tool).await?,
            by_owner: match scope.owner_group() {
                Some(g) => db.service_grouped(&f, g).await?,
                None => vec![],
            },
            recent: db.recent_service_usage(&f, 25).await?,
        },
        (Tab::Tools, _, None) => {
            StatsBody::Tools { rows: db.usage_grouped(&f, db::Group::Tool).await? }
        }
        (Tab::Tools, _, Some(name)) => StatsBody::Tool {
            name: name.clone(),
            summary: db.usage_overview(&f).await?.0,
            series: db.daily_series_filtered(&f, CHART_DAYS).await?,
            by_service: db.service_grouped(&f, db::Group::Service).await?,
            by_owner: match scope.owner_group() {
                Some(g) => db.usage_grouped(&f, g).await?,
                None => vec![],
            },
            recent: db.recent_usage_filtered(&f, 25).await?,
        },
    };
    Ok(views::StatsPage { scope, accounts, tokens, quotas, states, body })
}

/// Forget a retired CPC symbol shown on the dashboard.
async fn unknown_cpc_dismiss(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    if let Some(symbol) = form.get("symbol").map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    {
        match state.db.dismiss_unknown_cpc(symbol.clone()).await {
            Ok(true) => {
                let _ = state
                    .db
                    .audit(&s.username, "dismiss unknown CPC symbol", Some(symbol), None)
                    .await;
            }
            Ok(false) => {}
            Err(e) => return internal(e),
        }
    }
    Redirect::to("/admin#unknown-cpc").into_response()
}

/// `GET /admin/activity`: the latest calls of every account and the admin audit log.
async fn activity(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Query(q): Query<FlashQuery>,
) -> Response {
    let usage = match state.db.recent_usage(None, 200).await {
        Ok(u) => u,
        Err(e) => return internal(e),
    };
    let audit = match state.db.recent_audit(100).await {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    let flash = match q.msg.as_deref() {
        Some("cleared") => {
            Some("Log and statistics cleared. Daily limits still count the calls made today.")
        }
        _ => None,
    };
    page(views::activity(&s, &usage, &audit, flash))
}

/// Empty the tool-call log and the statistics drawn from it, keeping what fair use needs: the
/// calls made today still count against daily limits (see `Db::clear_activity`), and the rate
/// limiter, the OPS pacing and what OPS reported are left alone. The audit log is kept.
async fn activity_clear(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let n = match state.db.clear_activity().await {
        Ok(n) => n,
        Err(e) => return internal(e),
    };
    state.sources.ops.reset_counters();
    let _ =
        state.db.audit(&s.username, "clear activity log", None, Some(format!("{n} calls"))).await;
    Redirect::to("/admin/activity?msg=cleared").into_response()
}

// ----- tools --------------------------------------------------------------------

/// The window of the usage figures on the tool pages.
const TOOL_DAYS: i64 = 30;

/// Every account.
async fn all_users(state: &AppState) -> anyhow::Result<Vec<User>> {
    Ok(state
        .db
        .users_with_usage(db::start_of_utc_day())
        .await?
        .into_iter()
        .map(|(u, _)| u)
        .collect())
}

/// The users as they may act: their grants less the tools turned off for the server.
async fn effective_users(
    state: &AppState,
    off: &crate::server_tools::Off,
) -> anyhow::Result<Vec<User>> {
    let mut users = all_users(state).await?;
    users.iter_mut().for_each(|u| off.restrict(u));
    Ok(users)
}

/// Turn a tool on or off for the whole server (`on` = "1" or "0"), then go back to the page the
/// form was on (`back` = "list" for the Tools page, otherwise the tool's page).
async fn tool_server_set(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let Some(def) = tools::catalog().iter().find(|t| t.name == name) else {
        return (StatusCode::NOT_FOUND, page(views::not_found(&s))).into_response();
    };
    let on = form.get("on").map(String::as_str) == Some("1");
    if let Err(e) = crate::server_tools::set(&state.db, def.name, on).await {
        return internal(e);
    }
    let action = if on { "tool on for server" } else { "tool off for server" };
    let _ = state.db.audit(&s.username, action, Some(def.name.to_string()), None).await;
    let back = if form.get("back").map(String::as_str) == Some("list") {
        format!("/admin/tools#{}", def.name)
    } else {
        format!("/admin/tools/{}", def.name)
    };
    Redirect::to(&back).into_response()
}

/// The server's response size default and ceiling.
fn server_limits(state: &AppState) -> tools::ResponseLimits {
    tools::ResponseLimits::new(
        state.config.max_response_chars,
        state.config.max_response_chars_ceiling,
        None,
    )
}

/// `GET /admin/tools`: every tool, whether it is on for the server, and its use.
async fn tools_list(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    let result: anyhow::Result<Response> = async {
        let since = db::start_of_utc_day() - (TOOL_DAYS - 1) * 86_400;
        let off = crate::server_tools::load(&state.db).await?;
        let users = effective_users(&state, &off).await?;
        let enabled: Vec<&User> = users.iter().filter(|u| u.enabled).collect();
        let allowed: Vec<usize> = views::all_tools()
            .map(|t| {
                enabled
                    .iter()
                    .filter(|u| tools::may_call(&|n| u.may_use(n), t, &state.results))
                    .count()
            })
            .collect();
        let data = views::ToolsPage {
            allowed: &allowed,
            off: &off,
            enabled_users: enabled.len(),
            usage: &state.db.tool_breakdown(None, since).await?,
            results_cache: state.results.enabled(),
            days: TOOL_DAYS,
        };
        Ok(page(views::tools_list(&s, &data)))
    }
    .await;
    result.unwrap_or_else(internal)
}

/// `GET /admin/tools/{name}`: one tool's description, schema, the accounts allowed it and its
/// recent calls.
async fn tool_detail(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
) -> Response {
    let Some(def) = tools::find_any(&name) else {
        return (StatusCode::NOT_FOUND, page(views::not_found(&s))).into_response();
    };
    let result: anyhow::Result<Response> = async {
        let since = db::start_of_utc_day() - (TOOL_DAYS - 1) * 86_400;
        let off = crate::server_tools::load(&state.db).await?;
        let granted = all_users(&state).await?;
        let users = effective_users(&state, &off).await?;
        let allowed: Vec<bool> =
            users.iter().map(|u| tools::may_call(&|t| u.may_use(t), def, &state.results)).collect();
        // Users granted the tool who cannot call it because it is off for the server.
        let held: Vec<bool> =
            granted.iter().map(|u| off.is_off(def.name) && u.may_use(def.name)).collect();
        let data = views::ToolPage {
            def,
            server_on: off.is_on(def.name),
            held: &held,
            mcp: def.to_mcp(&|_| true, &server_limits(&state)),
            users: &users,
            allowed: &allowed,
            results_cache: state.results.enabled(),
            by_user: &state.db.tool_users(def.name, since).await?,
            series: &state.db.tool_daily_series(def.name, TOOL_DAYS).await?,
            recent: &state.db.recent_tool_usage(def.name, 25).await?,
            days: TOOL_DAYS,
            marks: &crate::trust::load(&state.db).await?,
        };
        Ok(page(views::tool_detail(&s, &data)))
    }
    .await;
    result.unwrap_or_else(internal)
}

// ----- users --------------------------------------------------------------------

/// Raw form values, kept as strings so an invalid form can be re-displayed as typed.
#[derive(Clone, Debug, Default)]
pub struct UserForm {
    /// See [`User::name`].
    pub name: String,
    /// Contact address, empty for none.
    pub email: String,
    /// The admin's notes.
    pub notes: String,
    /// See [`User::enabled`].
    pub enabled: bool,
    /// See [`User::is_admin`].
    pub is_admin: bool,
    /// See [`User::mfa_required`].
    pub mfa_required: bool,
    /// The tools ticked.
    pub tools: Vec<String>,
    /// Every outside service, also those added later.
    pub all_services: bool,
    /// The services ticked, by id, when not `all_services`.
    pub services: Vec<String>,
    /// Only the services marked as trusted, at each call.
    pub trusted_only: bool,
    /// Calls per minute, as typed; empty for no limit.
    pub rate_per_minute: String,
    /// Calls per day, as typed; empty for no limit.
    pub daily_requests: String,
    /// MB per day, as typed; empty for no limit.
    pub daily_mb: String,
    /// The user's ceiling for `max_chars`, in characters; empty: the server's ceiling.
    pub max_chars: String,
    /// The server's default and ceiling, shown beside the field and checked on save; not posted.
    pub server_limits: (usize, usize),
    /// The trusted marks, for the form's "trusted services" filter; not posted.
    pub marks: crate::trust::Marks,
    /// The tools turned off for the server, which the form shows greyed out; not posted.
    pub off: crate::server_tools::Off,
}

impl UserForm {
    /// The form of a new account.
    fn defaults() -> Self {
        Self {
            enabled: true,
            // Sensible starting point: everything, with modest limits.
            tools: tools::all_names(),
            all_services: true,
            rate_per_minute: "30".into(),
            daily_requests: "1000".into(),
            daily_mb: "200".into(),
            ..Default::default()
        }
    }

    /// The server's response size settings, which the form shows and checks against.
    fn with_server(mut self, c: &crate::config::Config) -> Self {
        self.server_limits = (c.max_response_chars, c.max_response_chars_ceiling);
        self
    }

    /// The trusted marks, for the form's filter. Marks that cannot be read count as none: the
    /// filter then picks fewer tools, never more.
    async fn with_marks(mut self, db: &crate::db::Db) -> Self {
        self.marks = crate::trust::load(db).await.unwrap_or_default();
        // Display only: what a user may call is restricted again on each request, failing closed.
        self.off = crate::server_tools::load(db).await.unwrap_or_default();
        self
    }

    /// The form showing account `u`.
    pub(crate) fn from_user(u: &User) -> Self {
        Self {
            name: u.name.clone(),
            email: u.email.clone().unwrap_or_default(),
            notes: u.notes.clone().unwrap_or_default(),
            enabled: u.enabled,
            is_admin: u.is_admin,
            mfa_required: u.mfa_required,
            tools: u.allowed_tools.clone(),
            all_services: u.allowed_services.is_none(),
            services: u.allowed_services.clone().unwrap_or_default(),
            trusted_only: u.trusted_only,
            rate_per_minute: u.rate_per_minute.map(|v| v.to_string()).unwrap_or_default(),
            daily_requests: u.daily_requests.map(|v| v.to_string()).unwrap_or_default(),
            daily_mb: u
                .daily_bytes
                // Shortest decimal that reads back as the same number of bytes (b / 2^20 is
                // exact in f64), so saving the form unchanged never changes the limit.
                .map(|b| (b as f64 / 1_048_576.0).to_string())
                .unwrap_or_default(),
            max_chars: u.max_response_chars.map(|v| v.to_string()).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// The form as posted; numbers stay text until [`UserForm::validate`].
    fn from_post(form: &HashMap<String, String>) -> Self {
        let get = |k: &str| form.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
        Self {
            name: get("name"),
            email: get("email"),
            notes: get("notes"),
            enabled: form.contains_key("enabled"),
            is_admin: form.contains_key("is_admin"),
            mfa_required: form.contains_key("mfa_required"),
            tools: tools::catalog()
                .iter()
                .filter(|t| form.contains_key(&format!("tool.{}", t.name)))
                .map(|t| t.name.to_string())
                .collect(),
            all_services: form.contains_key("services_all"),
            services: tools::EXTERNAL_SERVICES
                .iter()
                .filter(|svc| form.contains_key(&format!("svc.{}", svc.id)))
                .map(|svc| svc.id.to_string())
                .collect(),
            trusted_only: form.contains_key("trusted_only"),
            rate_per_minute: get("rate_per_minute"),
            daily_requests: get("daily_requests"),
            daily_mb: get("daily_mb"),
            max_chars: get("max_chars").replace([',', '_', ' '], ""),
            ..Default::default()
        }
    }

    /// The account fields to store, or what is wrong with the form.
    pub(crate) fn validate(&self) -> Result<UserFields, Vec<String>> {
        let mut errors = vec![];
        if let Err(e) = crate::account::check_username(&self.name) {
            errors.push(format!("Name: {e}; it is also the sign-in name."));
        }
        if !self.email.is_empty() && (!self.email.contains('@') || self.email.len() > 254) {
            errors.push("Email address looks invalid.".to_string());
        }
        if self.notes.chars().count() > 1000 {
            errors.push("Notes are limited to 1000 characters.".to_string());
        }
        let mut positive = |v: &str, label: &str| -> Option<i64> {
            if v.is_empty() {
                return None;
            }
            match v.parse::<i64>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    errors.push(format!(
                        "{label} must be a whole number above 0, or empty for no limit."
                    ));
                    None
                }
            }
        };
        let rate = positive(&self.rate_per_minute, "Calls per minute");
        let daily = positive(&self.daily_requests, "Calls per day");
        let bytes = if self.daily_mb.is_empty() {
            None
        } else {
            match self.daily_mb.parse::<f64>() {
                Ok(mb) if mb > 0.0 && mb < 10_000_000.0 => Some((mb * 1_048_576.0).round() as i64),
                _ => {
                    errors.push(
                        "Data per day must be a number of MB above 0, or empty for no limit."
                            .to_string(),
                    );
                    None
                }
            }
        };
        let max_chars = if self.max_chars.is_empty() {
            None
        } else {
            let ceiling = self.server_limits.1;
            let floor = tools::MIN_RESPONSE_CHARS;
            match self.max_chars.parse::<i64>() {
                Ok(n) if n >= floor as i64 && (ceiling == 0 || n <= ceiling as i64) => Some(n),
                _ => {
                    errors.push(format!(
                        "Largest response must be a number of characters from {floor} to {ceiling} (the server's \
                         ceiling, ANTERIA_MAX_RESPONSE_CHARS_CEILING), or empty to allow up to the server's ceiling."
                    ));
                    None
                }
            }
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
        // What is stored is consistent: with "trusted only", no untrusted service in the list, and
        // no tool kept that could do nothing with the services chosen (the form's script unticks
        // them too; this covers a browser without it).
        let services = (!self.all_services).then(|| {
            let reach = tools::grant_reach(None, self.trusted_only, &self.marks);
            tools::EXTERNAL_SERVICES
                .iter()
                .filter(|svc| self.services.iter().any(|x| x == svc.id) && reach(svc))
                .map(|svc| svc.id.to_string())
                .collect::<Vec<_>>()
        });
        let reach = tools::grant_reach(services.as_deref(), self.trusted_only, &self.marks);
        Ok(UserFields {
            name: self.name.clone(),
            email: opt(&self.email),
            notes: opt(&self.notes),
            enabled: self.enabled,
            is_admin: self.is_admin,
            mfa_required: self.mfa_required,
            allowed_tools: tools::runnable_tools(&self.tools, &reach),
            allowed_services: services.clone(),
            trusted_only: self.trusted_only,
            rate_per_minute: rate,
            daily_requests: daily,
            daily_bytes: bytes,
            max_response_chars: max_chars,
        })
    }
}

/// Human-readable summary of what changed, for the audit log.
fn describe_changes(old: &User, new: &UserFields) -> String {
    let mut parts = vec![];
    if old.name != new.name {
        parts.push(format!("renamed from '{}'", old.name));
    }
    if old.enabled != new.enabled {
        parts.push(if new.enabled { "enabled".into() } else { "disabled".into() });
    }
    if old.is_admin != new.is_admin {
        parts.push(if new.is_admin { "made admin".into() } else { "no longer admin".into() });
    }
    if old.mfa_required != new.mfa_required {
        parts.push(if new.mfa_required {
            "two-factor required".into()
        } else {
            "two-factor optional".into()
        });
    }
    if old.trusted_only != new.trusted_only {
        parts
            .push(format!("trusted services only {}", if new.trusted_only { "on" } else { "off" }));
    }
    if old.allowed_services != new.allowed_services {
        let l = |v: &Option<Vec<String>>| {
            v.as_ref().map(|v| v.join(", ")).unwrap_or_else(|| "all".into())
        };
        parts.push(format!("services {} → {}", l(&old.allowed_services), l(&new.allowed_services)));
    }
    let added: Vec<_> =
        new.allowed_tools.iter().filter(|t| !old.allowed_tools.contains(t)).cloned().collect();
    let removed: Vec<_> =
        old.allowed_tools.iter().filter(|t| !new.allowed_tools.contains(t)).cloned().collect();
    if !added.is_empty() {
        parts.push(format!("granted {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("revoked {}", removed.join(", ")));
    }
    let lim = |v: Option<i64>| v.map(|v| v.to_string()).unwrap_or_else(|| "none".into());
    if old.rate_per_minute != new.rate_per_minute {
        parts.push(format!("rate/min {} → {}", lim(old.rate_per_minute), lim(new.rate_per_minute)));
    }
    if old.daily_requests != new.daily_requests {
        parts.push(format!("calls/day {} → {}", lim(old.daily_requests), lim(new.daily_requests)));
    }
    if old.daily_bytes != new.daily_bytes {
        let mb = |v: Option<i64>| v.map(views::fmt_bytes).unwrap_or_else(|| "none".into());
        parts.push(format!("data/day {} → {}", mb(old.daily_bytes), mb(new.daily_bytes)));
    }
    if old.max_response_chars != new.max_response_chars {
        let chars =
            |v: Option<i64>| v.map(|v| v.to_string()).unwrap_or_else(|| "server ceiling".into());
        parts.push(format!(
            "largest response {} → {}",
            chars(old.max_response_chars),
            chars(new.max_response_chars)
        ));
    }
    if old.email != new.email || old.notes != new.notes {
        parts.push("contact/notes edited".into());
    }
    if parts.is_empty() {
        "no changes".into()
    } else {
        parts.join("; ")
    }
}

/// `scheme://host` of this server, as the browser reached it: the `Host` header (which a proxy
/// forwards), and the scheme from `X-Forwarded-Proto`, or else `https` when the site is
/// configured as served over HTTPS (`ANTERIA_COOKIE_SECURE`).
pub(crate) fn site_root(config: &crate::config::Config, headers: &HeaderMap) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| config.bind.to_string());
    let forwarded = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"));
    let scheme = forwarded.unwrap_or(if config.cookie_secure { "https" } else { "http" });
    format!("{scheme}://{host}")
}

/// The MCP endpoint's address as clients should configure it (see [`site_root`]).
pub(crate) fn mcp_endpoint(state: &AppState, headers: &HeaderMap) -> String {
    format!("{}/mcp", site_root(&state.config, headers))
}

/// The confirmation or error a redirect after a change carries.
#[derive(Deserialize)]
struct FlashQuery {
    /// Set after a save.
    saved: Option<String>,
    /// A message code, e.g. `deleted`.
    msg: Option<String>,
    /// An error code.
    err: Option<String>,
}

/// `GET /admin/users`: every account with its use today.
async fn users_list(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Query(q): Query<FlashQuery>,
) -> Response {
    let result: anyhow::Result<Response> = async {
        let off = crate::server_tools::load(&state.db).await?;
        let mut users = state.db.users_with_quota_usage().await?;
        users.iter_mut().for_each(|(u, _)| off.restrict(u));
        let flash = match q.msg.as_deref() {
            Some("deleted") => Some("Account deleted."),
            _ => None,
        };
        Ok(page(views::users_list(&s, &users, &off, flash)))
    }
    .await;
    result.unwrap_or_else(internal)
}

/// `GET /admin/users/new`: the form of a new account.
async fn user_new(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    let mut f = UserForm::defaults().with_server(&state.config).with_marks(&state.db).await;
    // A new user starts with the tools that are on for the server.
    let off = f.off.clone();
    f.tools.retain(|t| off.is_on(t));
    page(views::user_new(&s, &f, &[]))
}

/// `POST /admin/users`: create an account and show its setup link (once).
async fn user_create(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let f = UserForm::from_post(&form).with_server(&state.config).with_marks(&state.db).await;
    let fields = match f.validate() {
        Ok(v) => v,
        Err(errors) => {
            return (StatusCode::UNPROCESSABLE_ENTITY, page(views::user_new(&s, &f, &errors)))
                .into_response()
        }
    };
    match state.db.name_taken(fields.name.clone(), None).await {
        Ok(true) => {
            let errors = vec![format!("An account named '{}' already exists.", fields.name)];
            return (StatusCode::UNPROCESSABLE_ENTITY, page(views::user_new(&s, &f, &errors)))
                .into_response();
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    if fields.is_admin {
        match signin::confirmed(&state, &s, &form).await {
            Ok(true) => {}
            Ok(false) => {
                let errors = vec![NOT_CONFIRMED.to_string()];
                return (StatusCode::UNPROCESSABLE_ENTITY, page(views::user_new(&s, &f, &errors)))
                    .into_response();
            }
            Err(r) => return r,
        }
    }
    let id = match state.db.create_user(fields.clone()).await {
        Ok(id) => id,
        Err(e) => return internal(e),
    };
    let _ = state
        .db
        .audit(
            &s.username,
            "create account",
            Some(fields.name.clone()),
            Some(format!(
                "{}tools: {}",
                if fields.is_admin { "admin; " } else { "" },
                fields.allowed_tools.join(", ")
            )),
        )
        .await;
    setup_link_page(&state, &s, id, &headers, true).await
}

/// Give the account a new setup link and show it.
async fn setup_link_page(
    state: &AppState,
    s: &Session,
    id: i64,
    headers: &HeaderMap,
    created: bool,
) -> Response {
    let (token, hash) = signin::new_setup_token();
    let expires = db::now() + signin::SETUP_LINK_TTL;
    if let Err(e) = state.db.set_setup(id, hash, expires).await {
        return internal(e);
    }
    let link = format!("{}/admin/welcome/{token}", site_root(&state.config, headers));
    match state.db.get_user(id).await {
        Ok(Some(user)) => page(views::setup_link_reveal(s, &user, &link, expires, created)),
        Ok(None) => internal(anyhow::anyhow!("account {id} vanished")),
        Err(e) => internal(e),
    }
}

/// Back to account `id`, whose change asked for the admin's own password and did not get it.
fn not_confirmed(id: i64) -> Response {
    Redirect::to(&format!("/admin/users/{id}?err={}", urlencode(NOT_CONFIRMED))).into_response()
}

/// The error when the admin's own password is missing or wrong.
const NOT_CONFIRMED: &str = "Not done: enter your own current password to confirm.";

/// A new setup link for an account (its password, if any, stays until the link is used).
async fn user_setup_link(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    match signin::confirmed(&state, &s, &form).await {
        Ok(true) => {}
        Ok(false) => return not_confirmed(id),
        Err(r) => return r,
    }
    let _ = state.db.audit(&s.username, "new setup link", Some(user.name.clone()), None).await;
    setup_link_page(&state, &s, id, &headers, false).await
}

/// Turn an account's two-factor sign-in off (a lost authenticator).
async fn user_mfa_off(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    match signin::confirmed(&state, &s, &form).await {
        Ok(true) => {}
        Ok(false) => return not_confirmed(id),
        Err(r) => return r,
    }
    if let Err(e) = state.db.set_mfa(id, None).await {
        return internal(e);
    }
    state.sessions.end_account(id);
    let _ = state.db.audit(&s.username, "turn off two-factor sign-in", Some(user.name), None).await;
    Redirect::to(&format!("/admin/users/{id}?msg=mfa-off")).into_response()
}

/// Revoke one of an account's tokens.
async fn user_token_delete(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path((id, token)): Path<(i64, i64)>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let t = match state.db.token(id, token).await {
        Ok(Some(t)) => t,
        Ok(None) => return (StatusCode::NOT_FOUND, page(views::not_found(&s))).into_response(),
        Err(e) => return internal(e),
    };
    if let Err(e) = state.db.delete_token(id, token).await {
        return internal(e);
    }
    let _ = state
        .db
        .audit(
            &s.username,
            "revoke token",
            Some(user.name),
            Some(format!("{} ({}…)", t.name, t.key_prefix)),
        )
        .await;
    Redirect::to(&format!("/admin/users/{id}?msg=revoked")).into_response()
}

/// Why `s` may not take admin rights away from account `id` (disable, demote or delete it), if so.
async fn last_admin_guard(
    state: &AppState,
    s: &Session,
    user: &User,
    keeps_admin: bool,
) -> Result<(), Response> {
    if !user.is_admin || keeps_admin {
        return Ok(());
    }
    let others = state.db.other_admins(user.id).await.map_err(internal)?;
    let why = if others == 0 {
        Some("This is the only enabled admin account: make another account an admin first.")
    } else if user.id == s.account_id {
        Some("You cannot take your own admin rights away or delete your own account: ask another admin.")
    } else {
        None
    };
    match why {
        Some(w) => {
            Err(Redirect::to(&format!("/admin/users/{}?err={}", user.id, urlencode(w)))
                .into_response())
        }
        None => Ok(()),
    }
}

/// `s` percent-encoded for a query string.
fn urlencode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// The account page of `user`, with the form `f` and `errors` from a post.
async fn render_user(
    state: &AppState,
    s: &Session,
    user: &User,
    form: &UserForm,
    errors: &[String],
    flash: Option<(bool, &str)>,
) -> Response {
    let today = db::start_of_utc_day();
    let month = today - 29 * 86_400;
    let result: anyhow::Result<Response> = async {
        let t = state.db.quota_usage_today(user.id).await?;
        let m = state.db.user_usage_since(user.id, month).await?;
        let series = state.db.daily_series(Some(user.id), 30).await?;
        let tools_month = state.db.tool_breakdown(Some(user.id), month).await?;
        let recent = state.db.recent_usage(Some(user.id), 50).await?;
        let overrides = state.db.prompt_overrides(Some(user.id)).await?;
        let prompts = views::user_prompt_rows(user, &overrides);
        let skill_overrides = state.db.skill_overrides(Some(user.id)).await?;
        let skills = views::user_skill_rows(user, &skill_overrides);
        let tokens = state.db.tokens_with_usage(user.id, today).await?;
        let setup_expires = state.db.setup_expires_at(user.id).await?.filter(|e| *e > db::now());
        let p = views::UserPage {
            tokens: &tokens,
            setup_expires,
            prompts: &prompts,
            skills: &skills,
            user,
            form,
            errors,
            flash,
            today: t,
            month: m,
            series: &series,
            tools_month: &tools_month,
            recent: &recent,
        };
        let status =
            if errors.is_empty() { StatusCode::OK } else { StatusCode::UNPROCESSABLE_ENTITY };
        Ok((status, page(views::user_detail(s, &p))).into_response())
    }
    .await;
    result.unwrap_or_else(internal)
}

/// Account `id`, or a 404 page.
async fn load_user(state: &AppState, s: &Session, id: i64) -> Result<User, Response> {
    match state.db.get_user(id).await {
        Ok(Some(u)) => Ok(u),
        Ok(None) => Err((StatusCode::NOT_FOUND, page(views::not_found(s))).into_response()),
        Err(e) => Err(internal(e)),
    }
}

/// `GET /admin/users/{id}`: one account's settings, tokens and use.
async fn user_detail(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Query(q): Query<FlashQuery>,
) -> Response {
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let flash = if q.saved.is_some() {
        Some((true, "Changes saved."))
    } else if let Some(e) = q.err.as_deref() {
        Some((false, e))
    } else {
        match q.msg.as_deref() {
            Some("enabled") => Some((true, "Account enabled.")),
            Some("disabled") => {
                Some((true, "Account disabled: it cannot sign in, and its keys are refused."))
            }
            Some("mfa-off") => {
                Some((true, "Two-factor sign-in turned off; the account was signed out."))
            }
            Some("revoked") => Some((true, "Token revoked: its key is refused from now on.")),
            _ => None,
        }
    };
    render_user(
        &state,
        &s,
        &user,
        &UserForm::from_user(&user).with_server(&state.config).with_marks(&state.db).await,
        &[],
        flash,
    )
    .await
}

/// `POST /admin/users/{id}`: save an account's settings.
async fn user_update(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let f = UserForm::from_post(&form).with_server(&state.config).with_marks(&state.db).await;
    let fields = match f.validate() {
        Ok(v) => v,
        Err(errors) => return render_user(&state, &s, &user, &f, &errors, None).await,
    };
    match state.db.name_taken(fields.name.clone(), Some(id)).await {
        Ok(true) => {
            let errors = vec![format!("An account named '{}' already exists.", fields.name)];
            return render_user(&state, &s, &user, &f, &errors, None).await;
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    if let Err(r) = last_admin_guard(&state, &s, &user, fields.is_admin && fields.enabled).await {
        return r;
    }
    if fields.is_admin && !user.is_admin {
        match signin::confirmed(&state, &s, &form).await {
            Ok(true) => {}
            Ok(false) => {
                let errors = vec![NOT_CONFIRMED.to_string()];
                return render_user(&state, &s, &user, &f, &errors, None).await;
            }
            Err(r) => return r,
        }
    }
    let change = describe_changes(&user, &fields);
    if let Err(e) = state.db.update_user(id, fields.clone()).await {
        return internal(e);
    }
    // A session keeps the role and name it signed in with: changing them signs the account out.
    if user.is_admin != fields.is_admin
        || !fields.enabled
        || user.name != fields.name
        || (fields.mfa_required && !user.mfa_on)
    {
        state.sessions.end_account(id);
    }
    let _ = state.db.audit(&s.username, "update account", Some(fields.name), Some(change)).await;
    Redirect::to(&format!("/admin/users/{id}?saved=1")).into_response()
}

/// `POST /admin/users/{id}/toggle`: enable or disable an account.
async fn user_toggle(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let enabled = !user.enabled;
    if let Err(r) = last_admin_guard(&state, &s, &user, enabled).await {
        return r;
    }
    if let Err(e) = state.db.set_enabled(id, enabled).await {
        return internal(e);
    }
    if !enabled {
        state.sessions.end_account(id);
    }
    let action = if enabled { "enable account" } else { "disable account" };
    let _ = state.db.audit(&s.username, action, Some(user.name), None).await;
    Redirect::to(&format!("/admin/users/{id}?msg={}", if enabled { "enabled" } else { "disabled" }))
        .into_response()
}

/// `POST /admin/users/{id}/delete`: delete an account with its tokens and history.
async fn user_delete(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let user = match load_user(&state, &s, id).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    if let Err(r) = last_admin_guard(&state, &s, &user, false).await {
        return r;
    }
    if user.id == s.account_id {
        let msg = urlencode("You cannot delete your own account: ask another admin.");
        return Redirect::to(&format!("/admin/users/{id}?err={msg}")).into_response();
    }
    if let Err(e) = state.db.delete_user(id).await {
        return internal(e);
    }
    state.sessions.end_account(id);
    let _ = state.db.audit(&s.username, "delete account", Some(user.name), None).await;
    Redirect::to("/admin/users?msg=deleted").into_response()
}

// ----- prompts --------------------------------------------------------------------

/// The level an override applies to: server-wide (`None`) or one user.
async fn prompts_list(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    let result: anyhow::Result<Response> = async {
        let overrides = state.db.prompt_overrides(None).await?;
        let users = state.db.users_with_usage(db::start_of_utc_day()).await?;
        let users: Vec<User> = users.into_iter().map(|(u, _)| u).collect();
        Ok(page(views::prompts_list(&s, &overrides, &users)))
    }
    .await;
    result.unwrap_or_else(internal)
}

/// `GET /admin/skills`: the skills, with the accounts that have their own version.
async fn skills_list(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    let result: anyhow::Result<Response> = async {
        let overrides = state.db.skill_overrides(None).await?;
        let users = state.db.users_with_usage(db::start_of_utc_day()).await?;
        let users: Vec<User> = users.into_iter().map(|(u, _)| u).collect();
        Ok(page(views::skills_list(&s, &overrides, &users)))
    }
    .await;
    result.unwrap_or_else(internal)
}

// ----- resources ----------------------------------------------------------------

/// The resource fields posted by the editor. Browsers send textarea line breaks as CRLF.
fn resource_from_post(
    form: &HashMap<String, String>,
    name: String,
    by: &str,
) -> db::CustomResource {
    let get = |k: &str| form.get(k).map(|v| v.replace("\r\n", "\n")).unwrap_or_default();
    db::CustomResource {
        name,
        title: get("title").trim().into(),
        description: get("description").trim().into(),
        text: get("text").trim_end().into(),
        updated_at: db::now(),
        updated_by: by.into(),
    }
}

/// The resource editor, with status 422 when it shows errors.
fn resource_editor(s: &Session, e: views::ResourceEditor) -> Response {
    let status =
        if e.errors.is_empty() { StatusCode::OK } else { StatusCode::UNPROCESSABLE_ENTITY };
    (status, page(views::resource_editor(s, &e))).into_response()
}

/// `GET /admin/resources`: the admin's Markdown resources.
async fn resources_list(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Query(q): Query<FlashQuery>,
) -> Response {
    let flash = match q.msg.as_deref() {
        Some("deleted") => Some("Deleted. MCP clients no longer list it."),
        _ => None,
    };
    match state.db.resources().await {
        Ok(list) => page(views::resources_list(&s, &list, flash)),
        Err(e) => internal(e),
    }
}

/// `GET /admin/resources/new`: the form of a new resource.
async fn resource_new(Admin(s): Admin) -> Response {
    let blank = db::CustomResource {
        name: String::new(),
        title: String::new(),
        description: String::new(),
        text: String::new(),
        updated_at: 0,
        updated_by: String::new(),
    };
    resource_editor(
        &s,
        views::ResourceEditor {
            form: &blank,
            stored: None,
            errors: &[],
            preview: false,
            flash: None,
        },
    )
}

/// `POST /admin/resources`: create a resource.
async fn resource_create(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let name = form.get("name").map(|v| v.trim().to_string()).unwrap_or_default();
    let r = resource_from_post(&form, name, &s.username);
    let mut errors = vec![];
    if !crate::guides::valid_name(&r.name) {
        errors.push(format!(
            "The name is required: lower-case letters, digits, - and _ (up to {} characters), starting with a letter or digit.",
            crate::guides::MAX_NAME
        ));
    } else if crate::guides::reserved(&r.name) {
        errors.push(format!(
            "{} is a built-in guide; choose another name.",
            crate::guides::uri_of(&r.name)
        ));
    }
    errors.extend(crate::guides::check_texts(&r.title, &r.description, &r.text));
    let preview = form.get("action").map(String::as_str) == Some("preview");
    if errors.is_empty() && !preview {
        match state.db.create_resource(r.clone()).await {
            Ok(true) => {
                let _ = state.db.audit(&s.username, "create resource", Some(r.uri()), None).await;
                return Redirect::to(&format!("/admin/resources/{}?msg=created", r.name))
                    .into_response();
            }
            Ok(false) => errors.push(format!("A resource named {} exists already.", r.name)),
            Err(e) => return internal(e),
        }
    }
    resource_editor(
        &s,
        views::ResourceEditor { form: &r, stored: None, errors: &errors, preview, flash: None },
    )
}

/// The resource named `name`, or a 404 page.
async fn load_resource(
    state: &AppState,
    s: &Session,
    name: String,
) -> Result<db::CustomResource, Response> {
    match state.db.resource(name).await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err((StatusCode::NOT_FOUND, page(views::not_found(s))).into_response()),
        Err(e) => Err(internal(e)),
    }
}

/// `GET /admin/resources/{name}`: edit a resource.
async fn resource_edit(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Query(q): Query<FlashQuery>,
) -> Response {
    let stored = match load_resource(&state, &s, name).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let flash = match q.msg.as_deref() {
        Some("created") => {
            Some("Created. MCP clients list it from their next resources/list request.")
        }
        Some("saved") => Some("Saved. MCP clients get the new text from their next read."),
        _ => None,
    };
    resource_editor(
        &s,
        views::ResourceEditor {
            form: &stored,
            stored: Some(&stored),
            errors: &[],
            preview: false,
            flash,
        },
    )
}

/// `POST /admin/resources/{name}`: save a resource.
async fn resource_save(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let stored = match load_resource(&state, &s, name).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let r = resource_from_post(&form, stored.name.clone(), &s.username);
    let errors = crate::guides::check_texts(&r.title, &r.description, &r.text);
    let preview = form.get("action").map(String::as_str) == Some("preview");
    if !errors.is_empty() || preview {
        return resource_editor(
            &s,
            views::ResourceEditor {
                form: &r,
                stored: Some(&stored),
                errors: &errors,
                preview,
                flash: None,
            },
        );
    }
    let changed: Vec<&str> = [
        ("title", r.title != stored.title),
        ("description", r.description != stored.description),
        ("text", r.text != stored.text),
    ]
    .into_iter()
    .filter(|(_, c)| *c)
    .map(|(k, _)| k)
    .collect();
    if !changed.is_empty() {
        match state.db.update_resource(r.clone()).await {
            Ok(true) => {
                let detail = format!("changed {}", changed.join(", "));
                let _ = state
                    .db
                    .audit(&s.username, "update resource", Some(r.uri()), Some(detail))
                    .await;
            }
            Ok(false) => {
                return (StatusCode::NOT_FOUND, page(views::not_found(&s))).into_response()
            }
            Err(e) => return internal(e),
        }
    }
    Redirect::to(&format!("/admin/resources/{}?msg=saved", r.name)).into_response()
}

/// `POST /admin/resources/{name}/delete`: delete a resource.
async fn resource_delete(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    match state.db.delete_resource(name.clone()).await {
        Ok(true) => {
            let _ = state
                .db
                .audit(&s.username, "delete resource", Some(crate::guides::uri_of(&name)), None)
                .await;
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    Redirect::to("/admin/resources?msg=deleted").into_response()
}

// ----- watches -----------------------------------------------------------------

/// `GET /admin/watches`: every account's watches.
async fn watches_list(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Query(q): Query<FlashQuery>,
) -> Response {
    let flash = match q.msg.as_deref() {
        Some("queued") => {
            Some("Queued: the watch runs within a minute, then its results are saved here.")
        }
        Some("deleted") => Some("Deleted, with its changes."),
        _ => None,
    };
    match state.db.watches(None).await {
        Ok(list) => page(views::watches_list(
            &s,
            &list,
            state.watches.running(),
            state.config.watch_hours,
            flash,
        )),
        Err(e) => internal(e),
    }
}

/// `POST /admin/watches/{id}/run`: run a watch now.
async fn watch_run(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    match state.db.set_watch_run_now(id).await {
        Ok(true) => {
            let _ = state.db.audit(&s.username, "run watch", Some(format!("w{id}")), None).await;
            state.watches.wake.notify_one();
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    Redirect::to("/admin/watches?msg=queued").into_response()
}

/// `POST /admin/watches/{id}/delete`: delete a watch.
async fn watch_delete(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    match state.db.delete_watch(id, None).await {
        Ok(true) => {
            let _ = state.db.audit(&s.username, "delete watch", Some(format!("w{id}")), None).await;
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    Redirect::to("/admin/watches?msg=deleted").into_response()
}

// ----- settings: OPS credentials ------------------------------------------------

/// The Settings page with `flash` and `status`.
async fn settings_view(
    state: &AppState,
    s: &Session,
    flash: Option<views::Flash>,
    status: StatusCode,
) -> Response {
    let key_in_db = matches!(crate::secrets::load_wrapped_key(&state.db).await, Ok(Some(_)));
    let key_source = state.key_source.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let data = views::SettingsData {
        key_source,
        key_in_db,
        key_file: state.config.key_file.clone(),
        titles: state.titles.status(),
        titles_path: state.titles.path(),
        log_queries: state.sources.ops.logging_requests(),
        arxiv_local: state.sources.literature.arxiv_local().is_some(),
        arxiv: state.arxiv.status(),
        arxiv_progress: state.arxiv.progress(),
        arxiv_path: state.arxiv.path(),
    };
    (status, page(views::settings(s, &data, flash.as_ref()))).into_response()
}

// ----- services ---------------------------------------------------------------------------

/// Every outside service with what it needs, whether it is set, and how it answered lately.
pub(crate) async fn services_data(state: &AppState) -> views::ServicesData {
    let mut rows = vec![];
    let (marks, marks_error) = match crate::trust::load(&state.db).await {
        Ok(m) => (m, None),
        Err(e) => (Default::default(), Some(format!("{e:#}"))),
    };
    let (contact, contact_error) = match crate::contact::load(&state.db).await {
        Ok(c) => (c, None),
        Err(e) => (Default::default(), Some(format!("{e:#}"))),
    };
    let key_request = crate::contact::key_request(&state.db).await.ok().flatten();
    let unusable = crate::tools::unusable_without_keys(|p| state.sources.has_key(p));
    let now = db::now();
    for svc in crate::tools::EXTERNAL_SERVICES.iter().copied() {
        let configured = state.sources.configured(svc);
        let stored = match svc.key {
            Some(p) => {
                Some(match crate::secrets::load_api_key(&state.db, &state.cipher, p).await {
                    Ok(v) => Ok(v.map(|(k, ts)| (crate::ops::mask(&k), ts))),
                    Err(e) => Err(format!("{e:#}")),
                })
            }
            None => None,
        };
        let health = state.sources.health(svc);
        let saved_at =
            stored.as_ref().and_then(|r| r.as_ref().ok()).and_then(|k| k.as_ref()).map(|k| k.1);
        // Days since the key was last used: its last working answer, or when it was saved.
        let unused_days = (configured && svc.key_unused_days.is_some())
            .then(|| health.as_ref().and_then(|h| h.ok_at).max(saved_at))
            .flatten()
            .map(|t| (now - t).max(0) / 86_400);
        let requested =
            svc.name == crate::tools::OPENALEX.name && !configured && key_request.is_some();
        let base = views::service_state(svc.needs, configured, health.as_ref());
        let state_ = views::refine_state(base, svc, unused_days, requested);
        let trust = marks.get(svc).cloned();
        let hidden = crate::tools::tools_using(svc)
            .iter()
            .map(|t| t.name)
            .filter(|n| unusable.contains(n))
            .collect();
        rows.push(views::ServiceRow {
            svc,
            health,
            state: state_,
            stored_key: stored,
            trust,
            unused_days,
            hidden,
        });
    }
    views::ServicesData {
        rows,
        ops: ops_credentials(state).await,
        marks_error,
        contact,
        contact_error,
        key_request,
        crossref_mailto: state.sources.literature.crossref_mailto(),
        openalex_budget: state.sources.literature.budget(),
        core_limit: state.sources.literature.core_limit(),
        web_limit: state.sources.web.limit(),
    }
}

/// The stored OPS credentials, re-read so the page shows what is actually persisted.
async fn ops_credentials(state: &AppState) -> views::OpsCredentials {
    let stored = match crate::secrets::load_ops_credentials(&state.db, &state.cipher).await {
        Ok(v) => v.map(|(c, ts)| (crate::ops::mask(&c.consumer_key), ts)),
        Err(e) => {
            let mut err = state.credentials_error.lock().unwrap_or_else(|e| e.into_inner());
            *err = Some(format!("{e:#}"));
            None
        }
    };
    views::OpsCredentials {
        stored,
        active: state.sources.ops.credentials().is_some(),
        load_error: state.credentials_error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        base_url: state.config.ops_base_url.clone(),
    }
}

/// The Services page with `flash` and `status`.
async fn services_view(
    state: &AppState,
    s: &Session,
    flash: Option<views::Flash>,
    status: StatusCode,
) -> Response {
    let data = services_data(state).await;
    (status, page(views::services(s, &data, flash.as_ref()))).into_response()
}

/// `GET /admin/services`.
async fn services_page(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    services_view(&state, &s, None, StatusCode::OK).await
}

/// `GET /admin/settings`.
async fn settings_page(State(state): State<Arc<AppState>>, Admin(s): Admin) -> Response {
    settings_view(&state, &s, None, StatusCode::OK).await
}

/// `POST /admin/services/ops`: store the OPS credentials and use them from the next request.
async fn credentials_save(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let key = form.get("consumer_key").map(|v| v.trim().to_string()).unwrap_or_default();
    let secret = form.get("consumer_secret").map(|v| v.trim().to_string()).unwrap_or_default();
    if !crate::secrets::valid_credential(&key) || !crate::secrets::valid_credential(&secret) {
        let flash =
            views::Flash::error("Enter both the consumer key and the consumer secret (no spaces).");
        return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let creds = crate::ops::Credentials { consumer_key: key, consumer_secret: secret };
    if let Err(e) = crate::secrets::save_ops_credentials(&state.db, &state.cipher, &creds).await {
        return internal(e);
    }
    let masked = crate::ops::mask(&creds.consumer_key);
    state.sources.ops.set_credentials(Some(creds)).await;
    *state.credentials_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = state
        .db
        .audit(&s.username, "update OPS credentials", None, Some(format!("consumer key {masked}")))
        .await;

    let flash = match state.sources.ops.test_credentials().await {
        Ok(()) => views::Flash::ok(
            "OPS credentials saved, encrypted, and accepted by OPS. They are in use now.",
        ),
        Err(e) => views::Flash::error(format!(
            "OPS credentials saved and in use, but the test failed: {e}"
        )),
    };
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// `POST /admin/services/ops/test`: ask OPS for a token with the stored credentials.
async fn credentials_test(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let flash = match state.sources.ops.test_credentials().await {
        Ok(()) => views::Flash::ok("OPS accepted the credentials and issued an access token."),
        Err(e) => views::Flash::error(format!("Test failed: {e}")),
    };
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// `POST /admin/services/ops/delete`: forget the OPS credentials.
async fn credentials_delete(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    if let Err(e) = state.db.delete_setting(crate::secrets::OPS_CREDENTIALS).await {
        return internal(e);
    }
    state.sources.ops.set_credentials(None).await;
    *state.credentials_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = state.db.audit(&s.username, "remove OPS credentials", None, None).await;
    let flash = views::Flash::ok(
        "OPS credentials removed. The tools that call OPS fail until new ones are entered.",
    );
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

// ----- services: trusted marks -------------------------------------------------------------

/// The service named by the form's `service` field, or the Services page with an error.
async fn posted_service(
    state: &AppState,
    s: &Session,
    form: &HashMap<String, String>,
) -> Result<&'static crate::tools::ExternalService, Response> {
    match form.get("service").and_then(|n| crate::trust::service(n)) {
        Some(svc) => Ok(svc),
        None => {
            let flash = views::Flash::error("There is no such service.");
            Err(services_view(state, s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await)
        }
    }
}

/// Mark a service as trusted, with the admin's note on what they checked.
async fn service_trust(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let svc = match posted_service(&state, &s, &form).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let note = match crate::trust::clean_note(form.get("note").map(String::as_str).unwrap_or("")) {
        Ok(n) => n,
        Err(why) => {
            return services_view(
                &state,
                &s,
                Some(views::Flash::error(why)),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }
    };
    let mark = crate::trust::Trust { by: s.username.clone(), at: db::now(), note: note.clone() };
    if let Err(e) = crate::trust::set(&state.db, svc, Some(mark)).await {
        return internal(e);
    }
    let _ =
        state.db.audit(&s.username, "trust service", Some(svc.name.to_string()), Some(note)).await;
    let flash = views::Flash::ok(format!("{} is marked as trusted.", svc.name));
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// `POST /admin/services/untrust`: remove a service's trusted mark.
async fn service_untrust(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let svc = match posted_service(&state, &s, &form).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = crate::trust::set(&state.db, svc, None).await {
        return internal(e);
    }
    let _ = state.db.audit(&s.username, "untrust service", Some(svc.name.to_string()), None).await;
    let flash = views::Flash::ok(format!("{} is no longer marked as trusted.", svc.name));
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

// ----- settings: service API keys -----------------------------------------------------------

/// Save a service's API key (encrypted) after its provider accepted it; it is used at once.
async fn api_key_save(
    p: Provider,
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let key = form.get("api_key").map(|v| v.trim().to_string()).unwrap_or_default();
    if !crate::secrets::valid_credential(&key) {
        let flash = views::Flash::error(format!("Enter the {} API key (no spaces).", p.label()));
        return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    // Tested first: a key the provider refuses would make every search fail.
    let allows = match state.sources.test_key(p, &key).await {
        Ok(b) => b,
        Err(e) => {
            let flash = views::Flash::error(format!("The key was not saved: {e}."));
            return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    if let Err(e) = crate::secrets::save_api_key(&state.db, &state.cipher, p, &key).await {
        return internal(e);
    }
    let masked = crate::ops::mask(&key);
    state.sources.set_key(p, Some(key));
    if p == Provider::OpenAlex {
        // The key asked for by email has arrived (or another one replaces it).
        let _ = crate::contact::set_key_request(&state.db, None).await;
    }
    let _ = state
        .db
        .audit(
            &s.username,
            &format!("update {} key", p.label()),
            None,
            Some(format!("key {masked}")),
        )
        .await;
    let flash = views::Flash::ok(format!(
        "{} accepted the key ({allows}). It is saved, encrypted, and in use now.",
        p.label()
    ));
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// Test the stored key again: after the service refused it, or to use a key the service deletes
/// when unused (USPTO).
async fn api_key_test(
    p: Provider,
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let key = match crate::secrets::load_api_key(&state.db, &state.cipher, p).await {
        Ok(Some((k, _))) => k,
        Ok(None) => {
            let flash = views::Flash::error(format!("No {} key is set.", p.label()));
            return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
        Err(e) => {
            let flash = views::Flash::error(format!(
                "The stored {} key could not be decrypted: {e:#}.",
                p.label()
            ));
            return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    // The answer is recorded on the card like any other (`crate::health`).
    let flash = match state.sources.test_key(p, &key).await {
        Ok(allows) => views::Flash::ok(format!("{} accepted the key ({allows}).", p.label())),
        Err(e) => views::Flash::error(format!("{} did not accept the key: {e}.", p.label())),
    };
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// A service's own contact address, and for Crossref whether to send it with every request.
async fn contact_save(
    a: Asker,
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let email =
        match crate::contact::clean_email(form.get("email").map(String::as_str).unwrap_or("")) {
            Ok(e) => e,
            Err(why) => {
                return services_view(
                    &state,
                    &s,
                    Some(views::Flash::error(why)),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .await;
            }
        };
    let send = a == Asker::Crossref && form.get("send").is_some_and(|v| v == "on");
    let per = crate::contact::PerService { email: email.clone(), send };
    if let Err(e) = crate::contact::set_service(&state.db, a, per).await {
        return internal(e);
    }
    let c = match crate::contact::load(&state.db).await {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    state.sources.literature.set_crossref_mailto(c.crossref_mailto());
    let name = a.service().name;
    let detail = format!(
        "own address {}{}",
        email.as_deref().unwrap_or("none"),
        if send { ", sent with requests" } else { "" }
    );
    let _ = state
        .db
        .audit(&s.username, "update contact address", Some(name.to_string()), Some(detail))
        .await;
    let flash = views::Flash::ok(match (a, c.crossref_mailto()) {
        (Asker::Crossref, Some(m)) => format!("Saved. Crossref requests carry mailto={m} from now on."),
        (Asker::Crossref, None) if send => {
            "Saved, but no address is sent: set a default on your Account page, or one for Crossref here.".to_string()
        }
        (Asker::Crossref, None) => "Saved. Crossref requests carry no address.".to_string(),
        (Asker::OpenAlex, _) => "Saved. The address is sent to OpenAlex only when you request a key.".to_string(),
    });
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// Ask OpenAlex to email a free key to its contact address.
async fn openalex_key_request(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let c = match crate::contact::load(&state.db).await {
        Ok(c) => c,
        Err(e) => return internal(e),
    };
    let Some((to, _)) = c.address(Asker::OpenAlex) else {
        let flash = views::Flash::error(
            "No address to send: set a default on your Account page, or one for OpenAlex here.",
        );
        return services_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
    };
    let to = to.to_string();
    let flash = match state.sources.literature.request_openalex_key(&to).await {
        Ok(said) => {
            let r = crate::contact::KeyRequest { to: to.clone(), at: db::now() };
            if let Err(e) = crate::contact::set_key_request(&state.db, Some(&r)).await {
                return internal(e);
            }
            let _ = state
                .db
                .audit(&s.username, "request OpenAlex key", None, Some(format!("for {to}")))
                .await;
            views::Flash::ok(format!(
                "OpenAlex took the request ({said}). Follow the link in its email to {to}, then paste the key here and save it."
            ))
        }
        Err(e) => views::Flash::error(format!("No key was requested: {e}.")),
    };
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// `POST /admin/services/{provider}/delete`: forget a service's key.
async fn api_key_delete(
    p: Provider,
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    if let Err(e) = state.db.delete_setting(p.setting()).await {
        return internal(e);
    }
    state.sources.set_key(p, None);
    let _ = state.db.audit(&s.username, &format!("remove {} key", p.label()), None, None).await;
    let flash = views::Flash::ok(match p {
        Provider::Brave => "Brave Search key removed: web_search is off and sends nothing.".to_string(),
        Provider::Uspto => {
            "USPTO key removed: published_fulltext reads no US text and sends nothing to the USPTO.".to_string()
        }
        _ => format!(
            "{} key removed: literature_search uses the limits this server's IP address has without a key.",
            p.label()
        ),
    });
    services_view(&state, &s, Some(flash), StatusCode::OK).await
}

// ----- settings: query log --------------------------------------------------------------

/// Turn the logging of every OPS request with its query on or off (`enabled=on|off`). Stored in
/// the database (setting `log_queries`), which is read at startup, so it survives restarts.
async fn query_log_set(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let on = match form.get("enabled").map(String::as_str) {
        Some("on") => true,
        Some("off") => false,
        _ => {
            let flash = views::Flash::error("Choose whether to turn query logging on or off.");
            return settings_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    let was = state.sources.ops.logging_requests();
    // Stored first: the switch must not show a state that a restart would undo.
    if let Err(e) =
        state.db.set_setting(crate::db::LOG_QUERIES, (if on { "on" } else { "off" }).into()).await
    {
        return internal(e);
    }
    state.sources.ops.log_requests(on);
    if on != was {
        let action = if on { "turn query logging on" } else { "turn query logging off" };
        let _ = state.db.audit(&s.username, action, None, None).await;
        if on {
            tracing::warn!(admin = %s.username, "query logging turned on: every OPS request is logged with its query");
        } else {
            tracing::info!(admin = %s.username, "query logging turned off");
        }
    }
    let flash = views::Flash::ok(if on {
        "Query logging is on: every OPS request is written to the server log with its query, until you turn it off (restarts included)."
    } else {
        "Query logging is off."
    });
    settings_view(&state, &s, Some(flash), StatusCode::OK).await
}

// ----- settings: local arXiv copy -------------------------------------------------------

/// Start a harvest of arXiv's metadata in the background; `false` if one is running.
fn arxiv_harvest(state: &AppState) -> bool {
    crate::arxiv_local::spawn(state.arxiv.clone(), state.sources.literature.arxiv_pace())
}

/// `POST /admin/settings/arxiv-local`: search arXiv locally (`enabled=on`) or by asking arXiv.
/// Turning it on starts the harvest when the copy is not complete or up to date.
async fn arxiv_local_set(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let on = match form.get("enabled").map(String::as_str) {
        Some("on") => true,
        Some("off") => false,
        _ => {
            let flash = views::Flash::error("Choose whether to search arXiv locally or not.");
            return settings_view(&state, &s, Some(flash), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    let was = state.sources.literature.arxiv_local().is_some();
    // Stored first: the switch must not show a state that a restart would undo.
    if let Err(e) =
        state.db.set_setting(crate::db::ARXIV_LOCAL, (if on { "on" } else { "off" }).into()).await
    {
        return internal(e);
    }
    state.sources.literature.set_arxiv_local(on.then(|| state.arxiv.clone()));
    if on != was {
        let action = if on { "search arXiv locally" } else { "search arXiv by asking arXiv" };
        let _ = state.db.audit(&s.username, action, None, None).await;
        tracing::info!(admin = %s.username, "{action}");
    }
    let flash = if !on {
        views::Flash::ok("arXiv is searched by asking arXiv again: queries are sent to arXiv. The local copy is kept, and no longer updated.")
    } else if crate::arxiv_local::due(&state.arxiv, crate::db::now()) && arxiv_harvest(&state) {
        views::Flash::ok("arXiv is searched locally: queries are no longer sent to arXiv. The download of arXiv's metadata has started; \
            until the first one finishes (a few hours), arXiv searches answer that the copy is not ready.")
    } else {
        views::Flash::ok(
            "arXiv is searched locally: queries are no longer sent to arXiv. The copy is updated once a day.",
        )
    };
    settings_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// `POST /admin/settings/arxiv-local/update`: bring the local copy up to date now.
async fn arxiv_local_update(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let flash = if arxiv_harvest(&state) {
        let _ = state.db.audit(&s.username, "update the local arXiv copy", None, None).await;
        views::Flash::ok(
            "The update of the local arXiv copy has started. Reload this page to follow it.",
        )
    } else {
        views::Flash::error("An update of the local arXiv copy is already running.")
    };
    settings_view(&state, &s, Some(flash), StatusCode::OK).await
}

// ----- settings: CPC title index -------------------------------------------------------

/// Validate and load a title list ZIP, record it in the audit log, and describe the outcome.
async fn load_titles(state: &AppState, s: &Session, zip: Vec<u8>, source: String) -> views::Flash {
    let index = state.titles.clone();
    let loaded =
        tokio::task::spawn_blocking(move || index.load_zip(&zip, crate::cpc_titles::MIN_ROWS))
            .await;
    match loaded {
        Ok(Ok(st)) => {
            let detail = format!("version {}, {} entries, from {source}", st.version, st.entries);
            let _ = state.db.audit(&s.username, "load CPC titles", None, Some(detail)).await;
            tracing::info!(
                "CPC title index {} loaded ({} entries) from {source}",
                st.version,
                st.entries
            );
            views::Flash::ok(format!(
                "CPC titles {} loaded: {} entries. cpc_title_search uses them now.",
                st.version, st.entries
            ))
        }
        Ok(Err(e)) => views::Flash::error(format!(
            "The CPC title list was not loaded: {e:#}. The previous index, if any, is still in use."
        )),
        Err(e) => views::Flash::error(format!("The CPC title list was not loaded: {e}")),
    }
}

/// `POST /admin/settings/cpc-titles/download`: fetch a CPC title list and load it.
async fn titles_download(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let version = form.get("version").map(|v| v.trim().to_string()).unwrap_or_default();
    let flash = match crate::cpc_titles::download(&version).await {
        Ok(zip) => load_titles(&state, &s, zip, format!("download of version {version}")).await,
        Err(e) => views::Flash::error(format!("Download failed: {e:#}")),
    };
    settings_view(&state, &s, Some(flash), StatusCode::OK).await
}

/// Load a CPC title list ZIP uploaded by the admin.
async fn titles_upload(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    mut multipart: Multipart,
) -> Response {
    let mut fields = HashMap::new();
    let mut file: Option<(String, Vec<u8>)> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or_default().to_string();
                if name == "file" {
                    // The form sends the token first: refuse before reading a large body.
                    if let Err(r) = check_csrf(&s, &fields) {
                        return r;
                    }
                    let file_name = field.file_name().unwrap_or("upload").to_string();
                    match field.bytes().await {
                        Ok(b) => file = Some((file_name, b.to_vec())),
                        Err(e) => {
                            let flash = views::Flash::error(format!("Upload failed: {e}"));
                            return settings_view(
                                &state,
                                &s,
                                Some(flash),
                                StatusCode::PAYLOAD_TOO_LARGE,
                            )
                            .await;
                        }
                    }
                } else if let Ok(text) = field.text().await {
                    fields.insert(name, text);
                }
            }
            Ok(None) => break,
            Err(e) => {
                let flash = views::Flash::error(format!("Upload failed: {e}"));
                return settings_view(&state, &s, Some(flash), StatusCode::BAD_REQUEST).await;
            }
        }
    }
    if let Err(r) = check_csrf(&s, &fields) {
        return r;
    }
    let flash = match file {
        Some((name, zip)) if !zip.is_empty() => {
            load_titles(&state, &s, zip, format!("upload of {name}")).await
        }
        _ => views::Flash::error("Choose the CPCTitleList ZIP file to upload."),
    };
    settings_view(&state, &s, Some(flash), StatusCode::OK).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_password_checks_are_counted_per_account_until_one_succeeds() {
        let s = Sessions::default();
        for _ in 0..RECHECK_TRIES {
            assert!(s.recheck_begin(1));
        }
        assert!(!s.recheck_begin(1), "the next one signs the account out");
        assert!(s.recheck_begin(2), "per account");
        s.recheck_exhausted(1);
        assert!(s.recheck_begin(1), "counted again after signing out");
        s.recheck_ok(1);
        for _ in 0..RECHECK_TRIES {
            assert!(s.recheck_begin(1), "the right password reset the count");
        }
    }

    #[test]
    fn a_right_password_gives_its_count_back() {
        let s = Sessions::default();
        let c: IpAddr = "192.0.2.1".parse().unwrap();
        // Right passwords from one address, however many, never add up to a refusal.
        for _ in 0..3 * FREE_CLIENT_FAILURES {
            let a = s.sign_in_begin("alice", Some(c)).expect("not refused");
            s.sign_in_right(a);
        }
        // After the free failures, a right password also takes back the wait it started, so that
        // the two-factor code that follows is not refused.
        for _ in 0..FREE_FAILURES {
            s.sign_in_begin("alice", Some(c)).expect("free");
        }
        let a = s.sign_in_begin("alice", Some(c)).expect("no wait yet");
        assert!(s.sign_in_begin("alice", Some(c)).is_err(), "counted while it is checked");
        s.sign_in_right(a);
        assert!(s.sign_in_wait("alice", Some(c)).is_none());
        // The failures before it still count.
        assert!(s.sign_in_begin("alice", None).is_ok() && s.sign_in_begin("alice", None).is_err());
    }

    #[test]
    fn failed_sign_ins_back_off_per_account_and_per_client() {
        let s = Sessions::default();
        let (a, b): (IpAddr, IpAddr) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
        for _ in 0..FREE_FAILURES {
            s.sign_in_failed("Alice", Some(a));
        }
        assert!(s.sign_in_wait("alice", Some(a)).is_none(), "the first failures are free");
        s.sign_in_failed(" ALICE ", Some(a));
        let w = s
            .sign_in_wait("alice", Some(b))
            .expect("the account is refused for a while, from anywhere");
        assert!(w <= Duration::from_secs(1), "{w:?}");
        assert!(s.sign_in_wait("bob", Some(a)).is_none(), "another account is not");
        for _ in 0..20 {
            s.sign_in_failed("alice", None);
        }
        let w = s.sign_in_wait("alice", None).unwrap();
        assert!(w > Duration::from_secs(200) && w <= MAX_SIGN_IN_WAIT, "{w:?}");
        s.sign_in_succeeded("Alice");
        assert!(s.sign_in_wait("alice", None).is_none());

        // One address guessing at many accounts.
        for i in 0..FREE_CLIENT_FAILURES {
            s.sign_in_failed(&format!("user{i}"), Some(b));
        }
        assert!(s.sign_in_wait("carol", Some(b)).is_none(), "the first failures are free");
        s.sign_in_failed("dave", Some(b));
        assert!(s.sign_in_wait("carol", Some(b)).is_some(), "the address is refused for a while");
        assert!(s.sign_in_wait("carol", Some(a)).is_none(), "another address is not");
        s.sign_in_succeeded("erin");
        assert!(s.sign_in_wait("carol", Some(b)).is_some(), "a success does not clear the address");
    }

    #[test]
    fn the_client_address_comes_from_the_proxy_only_when_trusted() {
        let mut req =
            axum::http::Request::get("/").header("x-forwarded-for", "203.0.113.9, 198.51.100.7");
        req = req.header("x-forwarded-for", "198.51.100.8");
        let (mut parts, _) = req.body(()).unwrap().into_parts();
        assert_eq!(client_addr(&parts, false), None);
        parts.extensions.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9000))));
        assert_eq!(client_addr(&parts, false), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(
            client_addr(&parts, true),
            Some("198.51.100.8".parse().unwrap()),
            "the last one added"
        );
        parts.headers.remove("x-forwarded-for");
        assert_eq!(client_addr(&parts, true), Some("127.0.0.1".parse().unwrap()));
    }

    fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn parses_and_validates_user_form() {
        let f = UserForm::from_post(&form(&[
            ("name", " Alice "),
            ("enabled", "on"),
            ("tool.legal", "on"),
            ("tool.not_a_tool", "on"),
            ("services_all", "on"),
            ("rate_per_minute", "10"),
            ("daily_requests", ""),
            ("daily_mb", "1.5"),
        ]));
        let v = f.validate().unwrap();
        assert_eq!(v.name, "Alice");
        assert!(v.enabled);
        assert_eq!(v.allowed_tools, vec!["legal".to_string()]);
        assert_eq!(v.rate_per_minute, Some(10));

        // A tool that could do nothing with the services chosen is not kept: every OPS tool needs
        // OPS, and literature_search any one of its sources.
        let pick = |pairs: &[(&str, &str)]| {
            let mut all = vec![
                ("name", "a"),
                ("tool.legal", "on"),
                ("tool.literature_search", "on"),
                ("tool.quota_status", "on"),
            ];
            all.extend_from_slice(pairs);
            UserForm::from_post(&form(&all)).validate().unwrap()
        };
        assert_eq!(
            pick(&[("svc.arxiv", "on")]).allowed_tools,
            ["literature_search", "quota_status"]
        );
        assert_eq!(pick(&[("svc.epo_ops", "on")]).allowed_tools, ["legal", "quota_status"]);
        // Trusted only: an untrusted service ticked is not stored (none is marked here).
        let t = pick(&[("svc.epo_ops", "on"), ("trusted_only", "on")]);
        assert_eq!(
            (t.allowed_services, t.allowed_tools, t.trusted_only),
            (Some(vec![]), vec!["quota_status".to_string()], true)
        );
        assert_eq!(v.daily_requests, None);
        assert_eq!(v.daily_bytes, Some(1_572_864));

        // Showing a stored limit and saving it again keeps it to the byte.
        for bytes in [200 * 1_048_576, 1_572_864, 1_310_720, 1_234_567, 40_000] {
            let user = db::User {
                id: 1,
                name: "x".into(),
                email: None,
                notes: None,
                is_admin: false,
                mfa_on: false,
                mfa_required: false,
                has_password: true,
                allowed_services: None,
                trusted_only: false,
                token: None,
                enabled: true,
                allowed_tools: Vec::new(),
                rate_per_minute: None,
                daily_requests: None,
                max_response_chars: None,
                daily_bytes: Some(bytes),
                created_at: 0,
                last_used_at: None,
            };
            let shown = UserForm::from_user(&user);
            assert_eq!(
                shown.validate().unwrap().daily_bytes,
                Some(bytes),
                "{bytes} shown as {}",
                shown.daily_mb
            );
        }

        let bad = UserForm::from_post(&form(&[
            ("name", ""),
            ("rate_per_minute", "-1"),
            ("daily_mb", "x"),
        ]));
        assert_eq!(bad.validate().unwrap_err().len(), 3);
    }

    /// The Services page with a USPTO key about to be deleted, an OPS key refused, an OpenAlex key
    /// requested by email and Brave without a key.
    pub(crate) fn sample_services() -> views::ServicesData {
        use crate::health::Entry;
        use crate::tools::{EPO_OPS, EXTERNAL_SERVICES, OPENALEX, USPTO};
        use views::SvcState as S;
        let now = db::now();
        let rows = EXTERNAL_SERVICES
            .iter()
            .copied()
            .map(|svc| {
                let (state, health, unused_days, stored_key) = if svc.name == USPTO.name {
                    let h = Entry { ok_at: Some(now - 80 * 86_400), ..Default::default() };
                    (
                        S::Expiring,
                        Some(h),
                        Some(80),
                        Some(Ok(Some(("abcd…wxyz".to_string(), now - 200 * 86_400)))),
                    )
                } else if svc.name == EPO_OPS.name {
                    let h = Entry {
                        ok_at: Some(now - 7200),
                        failed: Some((now - 60, "the token request was refused, HTTP 401".into())),
                        key_refused: true,
                        calls: 12,
                        failures: 1,
                    };
                    (S::Failing, Some(h), None, None)
                } else if svc.name == OPENALEX.name {
                    (S::KeyRequested, None, None, Some(Ok(None)))
                } else {
                    let st = if svc.key.is_some() { S::Missing } else { S::NotNeeded };
                    (st, None, None, svc.key.map(|_| Ok(None)))
                };
                let hidden = if state == S::Missing {
                    crate::tools::unusable_without_keys(|_| false)
                } else {
                    vec![]
                };
                let hidden = crate::tools::tools_using(svc)
                    .iter()
                    .map(|t| t.name)
                    .filter(|n| hidden.contains(n))
                    .collect();
                views::ServiceRow {
                    svc,
                    health,
                    state,
                    stored_key,
                    trust: None,
                    unused_days,
                    hidden,
                }
            })
            .collect();
        views::ServicesData {
            rows,
            ops: views::OpsCredentials {
                stored: Some(("k3Fq…A2".into(), now - 86_400 * 12)),
                active: true,
                load_error: None,
                base_url: "https://ops.epo.org/3.2".into(),
            },
            marks_error: None,
            contact: crate::contact::Contact {
                default: Some("admin+anteria@example.org".into()),
                per: Default::default(),
            },
            contact_error: None,
            key_request: Some(crate::contact::KeyRequest {
                to: "admin+anteria@example.org".into(),
                at: now - 600,
            }),
            crossref_mailto: None,
            openalex_budget: None,
            core_limit: None,
            web_limit: None,
        }
    }

    #[test]
    fn services_page_warns_of_unused_and_refused_keys() {
        let s = Session {
            account_id: 1,
            username: "admin".into(),
            is_admin: true,
            needs_mfa: false,
            csrf: "c".into(),
            password_in_config: false,
            expires: Instant::now(),
        };
        let html = views::services(&s, &sample_services(), None).into_string();
        for want in [
            "key unused, may be deleted",
            "last used 80 days ago",
            "The service deletes keys unused for 90 days: 10 left.",
            "/admin/services/uspto/test",
            "Check the consumer key and secret under My Apps",
            "key requested, check your email",
            "Follow the link in OpenAlex",
            "Hidden from every token until the key is set",
            "1 failing, 1 with a key about to expire, ",
            "1 waiting for a key",
        ] {
            assert!(html.contains(want), "{want} missing");
        }
    }

    #[test]
    fn service_states() {
        use crate::health::Entry;
        use crate::tools::Needs;
        use views::{service_state as st, SvcState as S};
        let ok = Entry { ok_at: Some(10), calls: 1, ..Entry::default() };
        let failed_after = Entry {
            ok_at: Some(10),
            failed: Some((20, "HTTP 502".into())),
            calls: 2,
            failures: 1,
            key_refused: false,
        };
        let recovered = Entry {
            ok_at: Some(30),
            failed: Some((20, "HTTP 502".into())),
            calls: 3,
            failures: 1,
            key_refused: false,
        };
        assert_eq!(st(Needs::Key, false, Some(&ok)), S::Missing, "a missing key wins");
        assert_eq!(st(Needs::Credentials, true, None), S::Untested);
        assert_eq!(st(Needs::Nothing, false, None), S::NotNeeded);
        assert_eq!(st(Needs::OptionalKey, false, Some(&ok)), S::Ok);
        assert_eq!(st(Needs::OptionalKey, true, None), S::Untested);
        assert_eq!(st(Needs::Nothing, false, Some(&failed_after)), S::Failing);
        assert_eq!(st(Needs::Key, true, Some(&recovered)), S::Ok);
        assert_eq!(
            views::services_summary(&[S::Ok, S::NotNeeded, S::Ok, S::Missing]),
            "4 outside services: 2 working, 1 not set, 1 works without a key"
        );
        // A USPTO key unused for 75 days or more is about to be deleted; a failure stays a failure.
        use crate::tools::{BRAVE, OPENALEX, USPTO};
        use views::refine_state as rf;
        assert_eq!(rf(S::Ok, &USPTO, Some(74), false), S::Ok);
        assert_eq!(rf(S::Ok, &USPTO, Some(75), false), S::Expiring);
        assert_eq!(rf(S::Untested, &USPTO, Some(120), false), S::Expiring);
        assert_eq!(rf(S::Failing, &USPTO, Some(120), false), S::Failing);
        assert_eq!(rf(S::Ok, &BRAVE, Some(400), false), S::Ok, "Brave keeps unused keys");
        assert_eq!(rf(S::Ok, &OPENALEX, None, true), S::KeyRequested);
        assert_eq!(rf(S::Failing, &OPENALEX, None, true), S::Failing);
        // Every service with a key setting needs a key, and says how to get it.
        for svc in crate::tools::EXTERNAL_SERVICES {
            assert_eq!(
                svc.key.is_some(),
                matches!(svc.needs, Needs::OptionalKey | Needs::Key),
                "{}",
                svc.name
            );
            assert_eq!(svc.how.is_empty(), svc.needs == Needs::Nothing, "{}", svc.name);
            assert!(!crate::tools::tools_using(svc).is_empty(), "{}", svc.name);
        }
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; anteria_session=abc; b=2"));
        assert_eq!(session_id(&h).as_deref(), Some("abc"));
    }
}
