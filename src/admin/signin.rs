//! Signing in to an account (password, then the two-factor code when it is on), the setup link
//! a new account uses to choose its password, the Account page, and moving the master key
//! between the key file and the passphrase-protected copy in the database.

use super::views::{self, flash_box, icon, layout, Flash};
use super::{
    check_csrf, internal, page, random_token, session_id, Admin, Client, Session, Signed, COOKIE,
    SESSION_TTL,
};
use crate::account;
use crate::db::SignIn;
use crate::secrets::{self, KeySource, WrappedKey};
use crate::AppState;
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Html as Markup};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Cookie naming the sign-in waiting for its two-factor code.
const MFA_COOKIE: &str = "anteria_mfa";
/// How long a password sign-in waits for its two-factor code.
const MFA_WAIT: Duration = Duration::from_secs(300);
/// Wrong codes allowed for one password sign-in before it must start again.
const MFA_TRIES: u32 = 5;

/// Cookie of a browser that has signed in to an account (see [`known_browser`]).
const BROWSER_COOKIE: &str = "anteria_browser";
/// How long a browser is remembered after a sign-in.
const BROWSER_TTL: i64 = 180 * 86_400;

/// The cookie that makes this browser known to account `a`: the account, the time and a random
/// name, sealed with the master key.
fn browser_cookie(state: &AppState, a: &SignIn) -> Option<HeaderValue> {
    let text = format!("{}:{}:{}", a.id, crate::db::now(), random_token());
    let sealed = state.cipher.seal(BROWSER_COOKIE, text.as_bytes()).ok()?;
    let secure = if state.config.cookie_secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{BROWSER_COOKIE}={sealed}; Path=/admin/login; HttpOnly; SameSite=Strict; Max-Age={BROWSER_TTL}{secure}"
    ))
    .ok()
}

/// Under which name failed sign-ins to account `a` from this browser are counted, when the
/// browser has signed in to it before: its own, so that someone failing on purpose under the
/// account's name does not keep its owner out. The cookie gives nothing else: the password and
/// the code are asked as ever, and its holder's guesses are slowed down like any other.
fn known_browser(state: &AppState, headers: &HeaderMap, a: &SignIn) -> Option<String> {
    let sealed = super::cookie(headers, BROWSER_COOKIE)?;
    let text = String::from_utf8(state.cipher.open(BROWSER_COOKIE, &sealed).ok()?).ok()?;
    let mut parts = text.splitn(3, ':');
    let id: i64 = parts.next()?.parse().ok()?;
    let since: i64 = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    (id == a.id && crate::db::now() - since < BROWSER_TTL).then(|| format!("browser {name}"))
}

/// Whether `name` is the account whose password `ANTERIA_ADMIN_PASSWORD` sets.
fn password_in_config(state: &AppState, name: &str) -> bool {
    state.config.admin_password.is_some()
        && name.eq_ignore_ascii_case(state.config.admin_username.as_deref().unwrap_or("admin"))
}

/// The `Set-Cookie` value of session `id`.
fn session_cookie(state: &AppState, id: &str) -> Option<HeaderValue> {
    let secure = if state.config.cookie_secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={id}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        SESSION_TTL.as_secs()
    ))
    .ok()
}

/// After a change to how the account signs in: its other sessions end, and this one continues
/// under a new id. Returns the session to render the page with, and the cookie to send.
fn renew_session(
    state: &AppState,
    s: Session,
    headers: &HeaderMap,
) -> (Session, Option<HeaderValue>) {
    match session_id(headers).and_then(|id| state.sessions.renew(s.account_id, &id)) {
        Some((id, s)) => (s, session_cookie(state, &id)),
        None => (s, None),
    }
}

/// `resp` with the renewed session's cookie, if any.
fn with_cookie(mut resp: Response, cookie: Option<HeaderValue>) -> Response {
    if let Some(c) = cookie {
        resp.headers_mut().append(header::SET_COOKIE, c);
    }
    resp
}

/// Sign an account in: a session cookie, and the two-factor cookie cleared. Accounts land on the
/// dashboard (an admin's shows every account, another's its own calls), and an account that must
/// set up two-factor sign-in on the Account page. With `first` (a setup link just used), an
/// account that is not an admin lands on its tokens: it has none yet.
async fn start_session(state: &AppState, a: &SignIn, first: bool) -> Response {
    let (id, s) = state.sessions.create(a, password_in_config(state, &a.name));
    let _ = state.db.audit(&s.username, "login", None, None).await;
    let to = if s.needs_mfa {
        "/admin/account"
    } else if first && !s.is_admin {
        "/admin/tokens"
    } else {
        "/admin"
    };
    let mut resp = with_cookie(Redirect::to(to).into_response(), session_cookie(state, &id));
    resp.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "anteria_mfa=; Path=/admin/login; HttpOnly; SameSite=Strict; Max-Age=0",
        ),
    );
    with_cookie(resp, browser_cookie(state, a))
}

// ----- sign-in ----------------------------------------------------------------

/// `GET /admin/login`: the sign-in form, or the dashboard when already signed in.
pub(super) async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if session_id(&headers).and_then(|id| state.sessions.get(&id)).is_some() {
        return Redirect::to("/admin").into_response();
    }
    page(views::login(None))
}

/// The sign-in form.
#[derive(Deserialize)]
pub(super) struct LoginForm {
    /// The account name typed.
    username: String,
    /// The password typed.
    password: String,
}

/// The answer while sign-ins are refused after repeated failures.
fn too_many(wait: Duration) -> Response {
    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
    let msg = format!("Too many failed sign-ins. Try again in {secs} s.");
    let mut resp = (StatusCode::TOO_MANY_REQUESTS, page(views::login(Some(&msg)))).into_response();
    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// `POST /admin/login`: check the password (in constant time per account, Argon2 off the async
/// threads, guesses throttled), then start a session, or ask for the two-factor code.
pub(super) async fn login_submit(
    State(state): State<Arc<AppState>>,
    Client(client): Client,
    headers: HeaderMap,
    Form(f): Form<LoginForm>,
) -> Response {
    let stored = match state.db.sign_in_by_name(f.username.trim().to_string()).await {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    // Counted before the password is checked, so that guesses sent at once are throttled too.
    let counted_as = stored
        .as_ref()
        .and_then(|a| known_browser(&state, &headers, a))
        .unwrap_or_else(|| f.username.clone());
    let attempt = match state.sessions.sign_in_begin(&counted_as, client) {
        Ok(a) => a,
        Err(wait) => return too_many(wait),
    };
    let (hash, pw) = (stored.as_ref().and_then(|a| a.password_hash.clone()), f.password.clone());
    let permit = state.sessions.hashing_permit().await;
    let ok = tokio::task::spawn_blocking(move || match &hash {
        Some(h) => account::verify_password(h, &pw),
        // No such account, or one waiting for its setup link: the same time as a real check.
        None => {
            account::verify_nothing(&pw);
            false
        }
    })
    .await
    .unwrap_or(false);
    drop(permit);
    // A disabled account is refused like a wrong password, after the same check.
    let Some(a) = stored.filter(|a| ok && a.enabled) else {
        tracing::warn!(username = %f.username.escape_debug(), client = ?client, "failed login");
        // Slow down guessing.
        tokio::time::sleep(Duration::from_secs(1)).await;
        return (StatusCode::UNAUTHORIZED, page(views::login(Some("Wrong username or password."))))
            .into_response();
    };
    state.sessions.sign_in_right(attempt);
    if a.mfa.is_none() {
        state.sessions.sign_in_succeeded(&counted_as);
        return start_session(&state, &a, false).await;
    }
    ask_code(&state, &a)
}

/// Keep the sign-in to `a`, whose password is accepted, waiting for its two-factor code, and send
/// the browser to the code form.
fn ask_code(state: &AppState, a: &SignIn) -> Response {
    let token = random_token();
    {
        let mut pending = state.sessions.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, p| p.expires > Instant::now());
        pending.insert(
            token.clone(),
            super::Pending { account_id: a.id, expires: Instant::now() + MFA_WAIT, tries: 0 },
        );
    }
    let secure = if state.config.cookie_secure { "; Secure" } else { "" };
    let cookie = format!(
        "{MFA_COOKIE}={token}; Path=/admin/login; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        MFA_WAIT.as_secs()
    );
    let mut resp = Redirect::to("/admin/login/mfa").into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/// The page asking for the two-factor code, with the error of a wrong one.
fn login_mfa_view(error: Option<&str>) -> Markup {
    layout(
        "Sign in",
        None,
        "",
        html! {
            div.login.card {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                h1 { (icon("lock")) "Two-factor code" }
                p.sub { "Enter the 6-digit code from your authenticator app." }
                @if let Some(e) = error { (flash_box(false, html! { (e) })) }
                form method="post" action="/admin/login/mfa" {
                    label for="otp" { "Code" }
                    input #otp type="text" name="code" inputmode="numeric" pattern="[0-9 ]{6,7}" maxlength="7" autocomplete="one-time-code" required autofocus;
                    p style="margin-top:20px" { button.btn.primary type="submit" { (icon("arrow")) "Sign in" } }
                }
                p.hint { "Lost the authenticator? Ask an admin to turn two-factor sign-in off for your account. "
                    "An admin who lost theirs sets " code.mono { "ANTERIA_ADMIN_PASSWORD" }
                    " in the server configuration and restarts: it replaces the password and turns two-factor sign-in off." }
            }
        },
    )
}

/// The sign-in waiting for a two-factor code from this browser: its cookie token and account id.
fn pending_user(state: &AppState, headers: &HeaderMap) -> Option<(String, i64)> {
    let token = super::cookie(headers, MFA_COOKIE)?;
    let pending = state.sessions.pending.lock().unwrap_or_else(|e| e.into_inner());
    pending
        .get(&token)
        .filter(|p| p.expires > Instant::now())
        .map(|p| (token.clone(), p.account_id))
}

/// `GET /admin/login/mfa`: the code form, while a password sign-in is waiting for it.
pub(super) async fn mfa_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if pending_user(&state, &headers).is_none() {
        return Redirect::to("/admin/login").into_response();
    }
    page(login_mfa_view(None))
}

/// A form with one two-factor code.
#[derive(Deserialize)]
pub(super) struct CodeForm {
    /// The 6-digit code typed.
    #[serde(default)]
    code: String,
}

/// `POST /admin/login/mfa`: check the code (each code once, a few tries per sign-in), then start
/// the session.
pub(super) async fn mfa_submit(
    State(state): State<Arc<AppState>>,
    Client(client): Client,
    headers: HeaderMap,
    Form(f): Form<CodeForm>,
) -> Response {
    let Some((token, account_id)) = pending_user(&state, &headers) else {
        return Redirect::to("/admin/login").into_response();
    };
    let (a, secret) = match state.db.sign_in_by_id(account_id).await {
        Ok(Some(a)) if a.enabled && a.mfa.is_some() => {
            match account::open_totp(&state.cipher, a.mfa.as_deref().unwrap_or("")) {
                Ok(s) => (a, s),
                Err(e) => return internal(e),
            }
        }
        // The account changed since the password was checked: start again.
        Ok(_) => return Redirect::to("/admin/login").into_response(),
        Err(e) => return internal(e),
    };
    // Counted with wrong passwords: a fresh login gives a fresh pending token, so the tries per
    // token alone would not limit guessing.
    let counted_as = known_browser(&state, &headers, &a).unwrap_or_else(|| a.name.clone());
    if let Some(wait) = state.sessions.sign_in_wait(&counted_as, client) {
        return too_many(wait);
    }
    let step = account::totp_check(&secret, &f.code, crate::db::now(), a.totp_step);
    let matched = match step {
        // Recorded first: of two sign-ins racing with the same code, one gets in.
        Some(step) => match state.db.use_totp_step(a.id, step).await {
            Ok(fresh) => fresh,
            Err(e) => return internal(e),
        },
        None => false,
    };
    if matched {
        state.sessions.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&token);
        state.sessions.sign_in_succeeded(&counted_as);
        return start_session(&state, &a, false).await;
    }
    tracing::warn!(username = %a.name.escape_debug(), client = ?client, "wrong two-factor code at login");
    state.sessions.sign_in_failed(&counted_as, client);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let out_of_tries = {
        let mut pending = state.sessions.pending.lock().unwrap_or_else(|e| e.into_inner());
        let tries = pending.get_mut(&token).map(|p| {
            p.tries += 1;
            p.tries
        });
        if tries.is_none_or(|t| t >= MFA_TRIES) {
            pending.remove(&token);
            true
        } else {
            false
        }
    };
    if out_of_tries {
        return (
            StatusCode::UNAUTHORIZED,
            page(views::login(Some("Too many wrong codes. Sign in again."))),
        )
            .into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        page(login_mfa_view(Some("Wrong code, or a code already used. Wait for the next one."))),
    )
        .into_response()
}

// ----- Account page -------------------------------------------------------------

/// What the Account page shows.
struct AccountData {
    /// The signed-in account's name.
    username: String,
    /// Whether it is an admin.
    is_admin: bool,
    /// Whether two-factor sign-in is on.
    mfa_on: bool,
    /// Whether an admin requires two-factor sign-in for this account.
    mfa_required: bool,
    /// Required but not on yet: the account's keys are refused until it is.
    needs_mfa: bool,
    /// The password comes from `ANTERIA_ADMIN_PASSWORD`, so it cannot be changed here.
    password_in_config: bool,
    /// A new TOTP secret being set up.
    enrol: Option<String>,
    /// The contact address for outside services (see `crate::contact`), shown to admins.
    contact: Option<crate::contact::Contact>,
}

/// The note shown when the password is set in the configuration.
fn config_note() -> Markup {
    html! {
        p.muted { "The password comes from " code.mono { "ANTERIA_ADMIN_PASSWORD" }
            " in the server configuration, which replaces the stored password and turns two-factor sign-in off at each start. "
            "Remove it from the configuration and restart to change the password or turn two-factor sign-in on here." }
    }
}

/// The Account page.
fn account_view(s: &Session, d: &AccountData, flash: Option<&Flash>) -> Markup {
    layout(
        "Account",
        Some(s),
        "account",
        html! {
            h1 { (icon("user")) "Account" }
            p.sub { "How you sign in" @if d.is_admin { ", and the address given to outside services that ask for one" } "." }
            @if d.needs_mfa {
                div.flash.warn role="status" { (icon("alert")) div { "An admin requires two-factor sign-in for your account. "
                    "Set it up below to reach your tokens." } }
            }
            @if let Some(f) = flash { (flash_box(f.ok, html! { (f.text) })) }
            div.grid.g2 {
                div.card {
                    h2 { (icon("key")) "Password" }
                    table.kv { tbody { tr { th { "Username" } td { span.mono { (d.username) } br; span.muted { "An admin can change it." } } } } }
                    @if d.password_in_config { (config_note()) } @else {
                        form method="post" action="/admin/account/password" autocomplete="off" {
                            (super::views::csrf_field(s))
                            input type="hidden" name="username" value=(d.username) autocomplete="username";
                            label for="cur" { "Current password" }
                            input #cur type="password" name="current" required autocomplete="current-password";
                            label for="np" { "New password " span.hint { "(12 characters or more)" } }
                            input #np type="password" name="password" required minlength="12" autocomplete="new-password";
                            label for="np2" { "New password again" }
                            input #np2 type="password" name="password2" required minlength="12" autocomplete="new-password";
                            p style="margin-top:18px" { button.btn.primary type="submit" { (icon("save")) "Change the password" } }
                        }
                    }
                }
                div.card id="mfa" {
                    h2 { (icon("lock")) "Two-factor sign-in" }
                    table.kv { tbody { tr { th { "Status" } td {
                        @if d.mfa_on { span.badge.b-ok { "on" } } @else { span.badge.b-warn { "off" } }
                        @if d.mfa_required { " " span.badge { "required by an admin" } }
                    }}}}
                    @if d.password_in_config { (config_note()) }
                    @else if let Some(secret) = &d.enrol {
                        form method="post" action="/admin/account/mfa/enable" style="margin-top:12px" {
                            (super::views::csrf_field(s))
                            input type="hidden" name="username" value=(d.username) autocomplete="username";
                            (super::setup::totp_enrol(secret, &d.username))
                            label for="ep" { "Current password" }
                            input #ep type="password" name="current" required autocomplete="current-password";
                            p style="margin-top:18px" { button.btn.primary type="submit" { (icon("check")) "Turn on" } }
                        }
                    } @else if d.mfa_on {
                        p.muted { "A code from the authenticator app is asked after the password. "
                            "If the authenticator is lost, an admin can turn it off for your account." }
                        @if d.mfa_required {
                            p.muted { "An admin requires it for your account, so it cannot be turned off here." }
                        } @else {
                            form method="post" action="/admin/account/mfa/disable" {
                                (super::views::csrf_field(s))
                                label for="dp" { "Current password" }
                                input #dp type="password" name="current" required autocomplete="current-password";
                                p style="margin-top:12px" { button.btn.danger type="submit" { (icon("power")) "Turn off" } }
                            }
                        }
                    } @else {
                        p.muted { "Ask for a 6-digit code from an authenticator app after the password." }
                        form method="post" action="/admin/account/mfa/start" {
                            (super::views::csrf_field(s))
                            button.btn.primary[d.needs_mfa] .btn[!d.needs_mfa] type="submit" { (icon("plus")) "Set up" }
                        }
                    }
                }
            }
            @if let Some(c) = &d.contact { (contact_card(s, c)) }
        },
    )
}

/// The contact address for outside services, with where it goes.
fn contact_card(s: &Session, c: &crate::contact::Contact) -> Markup {
    use crate::contact::{Asker, From};
    html! {
        div.card style="margin-top:20px" id="contact" {
            h2 { (icon("mail")) "Contact address for outside services" }
            p.muted { "Some outside services ask for an email address: to send a free key to, or to reach whoever runs a "
                "client before blocking it. This address is used only for that, never shown on " code.mono { "/doc" }
                " or to MCP users. Use an alias, such as " span.mono { "name+anteria@example.org" } " or a dedicated mailbox: "
                "it can then be filtered or dropped without touching your own address, and shows which service passed it on "
                "if spam arrives. Each service can use its own alias instead (" code.mono { "name+crossref@…" } "), on the "
                a href="/admin/services" { "Services" } " page." }
            table.kv { tbody {
                @for a in Asker::ALL {
                    tr { th { (a.service().name) } td {
                        @match c.address(a) {
                            Some((e, From::Own)) => { "its own address, " span.mono { (e) } }
                            Some((_, From::Default)) => { "this address" }
                            None => { span.muted { "no address" } }
                        }
                        br; span.muted { "sent " (a.when()) }
                    } }
                }
            } }
            form method="post" action="/admin/account/contact" autocomplete="off" style="margin-top:8px" {
                (super::views::csrf_field(s))
                label for="contact-email" { "Address " span.hint { "(leave empty to send none)" } }
                input #contact-email type="email" name="email" maxlength=(crate::contact::EMAIL_MAX)
                    value=[c.default.as_deref()] placeholder="name+anteria@example.org";
                p style="margin-top:12px" { button.btn.primary type="submit" { (icon("save")) "Save" } }
            }
        }
    }
}

/// The Account page for the signed-in account, read fresh, with `flash` and `status`.
async fn account_view_for(
    state: &AppState,
    s: &Session,
    enrol: Option<String>,
    flash: Option<Flash>,
    status: StatusCode,
) -> Response {
    let u = match state.db.get_user(s.account_id).await {
        Ok(Some(u)) => u,
        Ok(None) => return Redirect::to("/admin/login").into_response(),
        Err(e) => return internal(e),
    };
    let contact = if u.is_admin {
        match crate::contact::load(&state.db).await {
            Ok(c) => Some(c),
            Err(e) => return internal(e),
        }
    } else {
        None
    };
    let d = AccountData {
        username: u.name.clone(),
        is_admin: u.is_admin,
        mfa_on: u.mfa_on,
        mfa_required: u.mfa_required,
        needs_mfa: u.mfa_required && !u.mfa_on,
        password_in_config: password_in_config(state, &u.name),
        enrol,
        contact,
    };
    (status, page(account_view(s, &d, flash.as_ref()))).into_response()
}

/// `GET /admin/account`.
pub(super) async fn account_page(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
) -> Response {
    account_view_for(&state, &s, None, None, StatusCode::OK).await
}

/// Whether the `current` field of `form` is the signed-in account's password, asked before an
/// admin does what would let a stolen session take an account over: a setup link, two-factor
/// sign-in turned off, a new admin. `Err` as for [`check_current`].
pub(super) async fn confirmed(
    state: &AppState,
    s: &Session,
    form: &HashMap<String, String>,
) -> Result<bool, Response> {
    let current = form.get("current").map(String::as_str).unwrap_or("");
    if current.is_empty() {
        return Ok(false);
    }
    Ok(check_current(state, s, current).await?.is_some())
}

/// The signed-in account, if `current` is its password (`Ok(None)` if not). After
/// `RECHECK_TRIES` wrong ones the account is signed out, so that a stolen session cannot be used
/// to guess the password: `Err` is then the way to the sign-in page (or an internal error).
async fn check_current(
    state: &AppState,
    s: &Session,
    current: &str,
) -> Result<Option<SignIn>, Response> {
    if !state.sessions.recheck_begin(s.account_id) {
        tracing::warn!(username = %s.username.escape_debug(), "too many wrong current passwords: signed out");
        state.sessions.recheck_exhausted(s.account_id);
        let _ = state
            .db
            .audit(&s.username, "signed out after wrong current passwords", None, None)
            .await;
        return Err(Redirect::to("/admin/login").into_response());
    }
    let a = match state.db.sign_in_by_id(s.account_id).await {
        Ok(Some(a)) => a,
        Ok(None) => return Err(Redirect::to("/admin/login").into_response()),
        Err(e) => return Err(internal(e)),
    };
    let (hash, pw) = (a.password_hash.clone(), current.to_string());
    // Argon2 is slow on purpose: these share the sign-in's limit on checks at once.
    let permit = state.sessions.hashing_permit().await;
    let ok = tokio::task::spawn_blocking(move || {
        hash.is_some_and(|h| account::verify_password(&h, &pw))
    })
    .await
    .unwrap_or(false);
    drop(permit);
    if ok {
        state.sessions.recheck_ok(s.account_id);
    } else {
        tracing::warn!(username = %s.username.escape_debug(), "wrong current password");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(ok.then_some(a))
}

/// The checks of every password or two-factor change: the CSRF token, and that the password is
/// not set in the configuration. Returns the page with an error otherwise.
macro_rules! guard {
    ($state:expr, $s:expr, $form:expr) => {
        if let Err(r) = check_csrf(&$s, &$form) {
            return r;
        }
        if password_in_config(&$state, &$s.username) {
            let flash =
                Flash::error("The password is set in the server configuration; change it there.");
            return account_view_for(&$state, &$s, None, Some(flash), StatusCode::CONFLICT).await;
        }
    };
}

/// The account, after checking the `current` password posted; returns the page with an error when
/// it is wrong.
macro_rules! current_or_fail {
    ($state:expr, $s:expr, $form:expr) => {
        match check_current(&$state, &$s, $form.get("current").map(String::as_str).unwrap_or(""))
            .await
        {
            Ok(Some(a)) => a,
            Ok(None) => {
                let flash = Flash::error("The current password is wrong.");
                return account_view_for(&$state, &$s, None, Some(flash), StatusCode::UNAUTHORIZED)
                    .await;
            }
            Err(r) => return r,
        }
    };
}

/// The default contact address for outside services. Not guarded by the current password: it is
/// not a sign-in setting, and a session is needed to reach it.
pub(super) async fn contact_save(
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
                return account_view_for(
                    &state,
                    &s,
                    None,
                    Some(Flash::error(why)),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .await
            }
        };
    if let Err(e) = crate::contact::set_default(&state.db, email.clone()).await {
        return internal(e);
    }
    match crate::contact::load(&state.db).await {
        Ok(c) => state.sources.literature.set_crossref_mailto(c.crossref_mailto()),
        Err(e) => return internal(e),
    }
    let _ = state
        .db
        .audit(
            &s.username,
            "update contact address",
            None,
            Some(email.clone().unwrap_or("none".into())),
        )
        .await;
    let flash = Flash::ok(match email {
        Some(e) => format!("Saved: {e} is the contact address for outside services."),
        None => "Saved: no default contact address.".into(),
    });
    account_view_for(&state, &s, None, Some(flash), StatusCode::OK).await
}

/// `POST /admin/account/password`: change the password (the current one is required); other
/// sessions of the account are signed out.
pub(super) async fn password_save(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    guard!(state, s, form);
    let a = current_or_fail!(state, s, form);
    let new = form.get("password").cloned().unwrap_or_default();
    let problem = match account::check_password(&new) {
        Err(e) => Some(e.to_string()),
        Ok(()) if form.get("password2") != Some(&new) => {
            Some("the two new passwords differ".to_string())
        }
        Ok(()) => None,
    };
    if let Some(p) = problem {
        let flash = Flash::error(format!("Not changed: {p}."));
        return account_view_for(&state, &s, None, Some(flash), StatusCode::UNPROCESSABLE_ENTITY)
            .await;
    }
    let hash = match tokio::task::spawn_blocking(move || account::hash_password(&new)).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e.into()),
    };
    if let Err(e) = state.db.set_password(a.id, hash).await {
        return internal(e);
    }
    let _ = state.db.audit(&s.username, "change password", Some(a.name.clone()), None).await;
    let (s, cookie) = renew_session(&state, s, &headers);
    let flash = Flash::ok("Password changed. Your other sessions are signed out.");
    with_cookie(account_view_for(&state, &s, None, Some(flash), StatusCode::OK).await, cookie)
}

/// Refused while two-factor sign-in is on: replacing the authenticator would lock its owner out.
/// It is turned off first (with the password), or by an admin when the authenticator is lost.
async fn refuse_if_on(state: &AppState, s: &Session) -> Option<Response> {
    match state.db.sign_in_by_id(s.account_id).await {
        Ok(Some(a)) if a.mfa.is_some() => {
            let flash = Flash::error(
                "Two-factor sign-in is on already. Turn it off first to use another authenticator.",
            );
            Some(account_view_for(state, s, None, Some(flash), StatusCode::CONFLICT).await)
        }
        Ok(_) => None,
        Err(e) => Some(internal(e)),
    }
}

/// `POST /admin/account/mfa/start`: show a new secret to enrol, while two-factor sign-in is off.
pub(super) async fn mfa_start(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    guard!(state, s, form);
    if let Some(r) = refuse_if_on(&state, &s).await {
        return r;
    }
    let Some(id) = session_id(&headers) else {
        return Redirect::to("/admin/login").into_response();
    };
    let secret = account::new_totp_secret();
    state.sessions.start_enrolling(&id, secret.clone());
    account_view_for(&state, &s, Some(secret), None, StatusCode::OK).await
}

/// `POST /admin/account/mfa/enable`: turn two-factor sign-in on with a code from the new secret.
pub(super) async fn mfa_enable(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    guard!(state, s, form);
    if let Some(r) = refuse_if_on(&state, &s).await {
        return r;
    }
    // The secret this server showed to this session, never one sent with the form.
    let id = session_id(&headers).unwrap_or_default();
    let Some(secret) = state.sessions.enrolling(&id) else {
        let flash = Flash::error("The setup has expired. Start again.");
        return account_view_for(&state, &s, None, Some(flash), StatusCode::CONFLICT).await;
    };
    let current = form.get("current").map(String::as_str).unwrap_or("");
    match check_current(&state, &s, current).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            let flash = Flash::error("The current password is wrong.");
            return account_view_for(
                &state,
                &s,
                Some(secret),
                Some(flash),
                StatusCode::UNAUTHORIZED,
            )
            .await;
        }
        Err(r) => return r,
    }
    let code = form.get("code").cloned().unwrap_or_default();
    let Some(step) = account::totp_check(&secret, &code, crate::db::now(), i64::MIN) else {
        let flash = Flash::error(
            "That code does not match. Check the phone's clock and try the next code.",
        );
        return account_view_for(
            &state,
            &s,
            Some(secret),
            Some(flash),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    };
    let sealed = match account::seal_totp(&state.cipher, &secret) {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    if let Err(e) = state.db.set_mfa(s.account_id, Some(sealed)).await {
        return internal(e);
    }
    state.sessions.stop_enrolling(&id);
    // The code just typed counts as used: it cannot sign in a second time.
    if let Err(e) = state.db.use_totp_step(s.account_id, step).await {
        return internal(e);
    }
    state.sessions.mfa_done(s.account_id);
    let _ = state
        .db
        .audit(&s.username, "turn on two-factor sign-in", Some(s.username.clone()), None)
        .await;
    let flash =
        Flash::ok("Two-factor sign-in is on: the next sign-in asks for a code. Your other sessions are signed out.");
    let (mut s, cookie) = renew_session(&state, s, &headers);
    s.needs_mfa = false;
    with_cookie(account_view_for(&state, &s, None, Some(flash), StatusCode::OK).await, cookie)
}

/// `POST /admin/account/mfa/disable`: turn two-factor sign-in off, after the current password.
pub(super) async fn mfa_disable(
    State(state): State<Arc<AppState>>,
    Signed(s): Signed,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    guard!(state, s, form);
    let a = current_or_fail!(state, s, form);
    if a.mfa_required {
        let flash = Flash::error("An admin requires two-factor sign-in for your account.");
        return account_view_for(&state, &s, None, Some(flash), StatusCode::CONFLICT).await;
    }
    if let Err(e) = state.db.set_mfa(a.id, None).await {
        return internal(e);
    }
    let _ = state
        .db
        .audit(&s.username, "turn off two-factor sign-in", Some(a.name.clone()), None)
        .await;
    let (s, cookie) = renew_session(&state, s, &headers);
    let flash = Flash::ok("Two-factor sign-in is off. Your other sessions are signed out.");
    with_cookie(account_view_for(&state, &s, None, Some(flash), StatusCode::OK).await, cookie)
}

// ----- setup link ----------------------------------------------------------------

/// How long a setup link works.
pub(crate) const SETUP_LINK_TTL: i64 = 7 * 86_400;

/// A new setup link token and the hash stored for it.
pub(crate) fn new_setup_token() -> (String, String) {
    let t = random_token();
    let h = setup_hash(&t);
    (t, h)
}

/// How a setup link's token is stored: its SHA-256.
fn setup_hash(token: &str) -> String {
    crate::secrets::sha256_hex(token)
}

/// The page where a new account chooses its password, from its setup link.
fn welcome_view(token: &str, name: Option<&str>, error: Option<&str>) -> Markup {
    layout(
        "Choose a password",
        None,
        "",
        html! {
            div.login.card {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                @match name {
                    None => {
                        h1 { (icon("alert")) "Link not valid" }
                        p.sub { "This setup link has expired or was used already. Ask an admin for a new one." }
                        p { a href="/admin/login" { "Sign in" } }
                    }
                    Some(name) => {
                        h1 { (icon("key")) "Choose a password" }
                        p.sub { "For the account " span.mono { (name) } ". You sign in with this name and password; "
                            "two-factor sign-in can be set up next, on the Account page." }
                        @if let Some(e) = error { (flash_box(false, html! { (e) })) }
                        form method="post" action=(format!("/admin/welcome/{token}")) autocomplete="off" {
                            input type="hidden" name="username" value=(name) autocomplete="username";
                            label for="np" { "Password " span.hint { "(12 characters or more)" } }
                            input #np type="password" name="password" required minlength="12" autocomplete="new-password" autofocus;
                            label for="np2" { "Password again" }
                            input #np2 type="password" name="password2" required minlength="12" autocomplete="new-password";
                            p style="margin-top:20px" { button.btn.primary type="submit" { (icon("arrow")) "Save and sign in" } }
                        }
                    }
                }
            }
        },
    )
}

/// `GET /admin/welcome/{token}`: the password form, if the setup link is valid.
pub(super) async fn welcome_page(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Response {
    match state.db.user_by_setup_hash(setup_hash(&token)).await {
        Ok(Some(u)) if u.enabled => page(welcome_view(&token, Some(&u.name), None)),
        Ok(_) => (StatusCode::NOT_FOUND, page(welcome_view(&token, None, None))).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /admin/welcome/{token}`: set the password and use up the link. The link stands for the
/// password only: an account with two-factor sign-in still gives its code.
pub(super) async fn welcome_submit(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let u = match state.db.user_by_setup_hash(setup_hash(&token)).await {
        Ok(Some(u)) if u.enabled => u,
        Ok(_) => {
            return (StatusCode::NOT_FOUND, page(welcome_view(&token, None, None))).into_response()
        }
        Err(e) => return internal(e),
    };
    let new = form.get("password").cloned().unwrap_or_default();
    let problem = match account::check_password(&new) {
        Err(e) => Some(e.to_string()),
        Ok(()) if form.get("password2") != Some(&new) => {
            Some("the two passwords differ".to_string())
        }
        Ok(()) => None,
    };
    if let Some(p) = problem {
        let msg = format!("Not saved: {p}.");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            page(welcome_view(&token, Some(&u.name), Some(&msg))),
        )
            .into_response();
    }
    let hash = match tokio::task::spawn_blocking(move || account::hash_password(&new)).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e.into()),
    };
    // Also ends the link.
    if let Err(e) = state.db.set_password(u.id, hash).await {
        return internal(e);
    }
    // A setup link also resets a password: sessions from before end.
    state.sessions.end_account(u.id);
    let _ =
        state.db.audit(&u.name, "set password from setup link", Some(u.name.clone()), None).await;
    match state.db.sign_in_by_id(u.id).await {
        Ok(Some(a)) if a.mfa.is_some() => ask_code(&state, &a),
        Ok(Some(a)) => start_session(&state, &a, true).await,
        Ok(None) => Redirect::to("/admin/login").into_response(),
        Err(e) => internal(e),
    }
}

// ----- where the master key is kept ------------------------------------------------

/// The Settings page with `flash`.
async fn settings_flash(
    state: &AppState,
    s: &Session,
    flash: Flash,
    status: StatusCode,
) -> Response {
    super::settings_view(state, s, Some(flash), status).await
}

/// Keep the master key in the database, sealed with a passphrase (or set a new passphrase).
/// A key file is deleted; a key given by `ANTERIA_MASTER_KEY` must be removed by the operator.
pub(super) async fn key_to_passphrase(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    match check_current(&state, &s, form.get("current").map(String::as_str).unwrap_or("")).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return settings_flash(
                &state,
                &s,
                Flash::error("Your password is wrong."),
                StatusCode::UNAUTHORIZED,
            )
            .await
        }
        Err(r) => return r,
    }
    let pp = form.get("passphrase").cloned().unwrap_or_default();
    if let Err(e) = secrets::check_passphrase(&pp) {
        return settings_flash(
            &state,
            &s,
            Flash::error(format!("Not changed: {e}.")),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    if form.get("passphrase2") != Some(&pp) {
        return settings_flash(
            &state,
            &s,
            Flash::error("Not changed: the two passphrases differ."),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let cipher = state.cipher.clone();
    let passphrase = pp.clone();
    let wrapped = match tokio::task::spawn_blocking(move || WrappedKey::wrap(&cipher, &pp)).await {
        Ok(Ok(w)) => w,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e.into()),
    };
    // The sealed copy must read back before the file goes.
    if let Err(e) =
        secrets::save_wrapped_key_checked(&state.db, wrapped, &state.cipher, passphrase).await
    {
        return internal(e);
    }
    let source = state.key_source.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let flash = match source {
        KeySource::Passphrase => Flash::ok("Passphrase changed. Enter the new one at the next start."),
        KeySource::File(f) | KeySource::Generated(f) => match std::fs::remove_file(&f) {
            Ok(()) => {
                *state.key_source.lock().unwrap_or_else(|e| e.into_inner()) = KeySource::Passphrase;
                tracing::info!(admin = %s.username, "master key moved into the database; key file {f} deleted");
                Flash::ok(format!(
                    "The master key is now in the database, sealed with the passphrase, and {f} was deleted. \
                     After each restart, enter the passphrase at /admin to unlock the server."
                ))
            }
            Err(e) => Flash::error(format!(
                "The master key is stored with the passphrase, but {f} could not be deleted ({e}). \
                 Delete it yourself: while it exists the server starts with it and does not ask for the passphrase."
            )),
        },
        KeySource::Env => Flash::ok(
            "The master key is stored with the passphrase. Remove ANTERIA_MASTER_KEY from the configuration: \
             while it is set the server starts with it and does not ask for the passphrase.",
        ),
    };
    let _ = state.db.audit(&s.username, "protect master key with a passphrase", None, None).await;
    settings_flash(&state, &s, flash, StatusCode::OK).await
}

/// Keep the master key in a key file again, so that the server starts without a passphrase.
pub(super) async fn key_to_file(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    match check_current(&state, &s, form.get("current").map(String::as_str).unwrap_or("")).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return settings_flash(
                &state,
                &s,
                Flash::error("Your password is wrong."),
                StatusCode::UNAUTHORIZED,
            )
            .await
        }
        Err(r) => return r,
    }
    if !matches!(*state.key_source.lock().unwrap_or_else(|e| e.into_inner()), KeySource::Passphrase)
    {
        return settings_flash(
            &state,
            &s,
            Flash::error("The master key is not kept with a passphrase."),
            StatusCode::CONFLICT,
        )
        .await;
    }
    let file = state.config.key_file.clone();
    if let Err(e) = state.cipher.write_key_file(&file) {
        return settings_flash(
            &state,
            &s,
            Flash::error(format!("Not changed: {e:#}.")),
            StatusCode::CONFLICT,
        )
        .await;
    }
    if let Err(e) = state.db.delete_setting(secrets::WRAPPED_KEY).await {
        return internal(e);
    }
    *state.key_source.lock().unwrap_or_else(|e| e.into_inner()) = KeySource::File(file.clone());
    tracing::info!(admin = %s.username, "master key moved to the key file {file}");
    let _ = state
        .db
        .audit(&s.username, "move master key to a key file", Some(file.clone()), None)
        .await;
    let flash = Flash::ok(format!(
        "The master key is now in {file} and the server starts without a passphrase. Back the file up separately from the database."
    ));
    settings_flash(&state, &s, flash, StatusCode::OK).await
}
