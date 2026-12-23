//! What the server serves before it has its master key or its admin account: the unlock page
//! (master key sealed with a passphrase, see `secrets::WrappedKey`) and the install wizard (no
//! admin account yet). MCP calls get 503 meanwhile. Once done, [`Gate`] hands the master key to
//! `main`, which builds the full app and puts it in place of this one on the same listener.
//!
//! The wizard is protected by a one-time setup code written to the server log, so that someone
//! who reaches a fresh instance before its owner cannot claim it.

use super::views::{flash_box, icon, layout, pre_escaped};
use crate::account;
use crate::secrets::{self, Cipher, KeySource, WrappedKey};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Form, Router,
};
use maud::{html, Html as Markup};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::{oneshot, Mutex};

/// Cookie tying the two-factor step of the wizard to the browser that created the account.
const SETUP_COOKIE: &str = "anteria_setup";

/// Where startup stands before the full app can run.
pub enum Phase {
    /// The master key is in the database, sealed with a passphrase.
    Unlock(WrappedKey),
    /// No admin account yet: the wizard runs.
    Setup {
        /// The master key when it is already known (from the configuration, or just unlocked);
        /// `None`: the wizard asks where to keep a new one.
        key: Option<(Cipher, KeySource)>,
    },
    /// The account was just created; the wizard offers two-factor sign-in.
    Mfa {
        /// The master key, handed over when this step ends.
        key: (Cipher, KeySource),
        /// The setup cookie value of the browser that created the account; only it may go on.
        browser: String,
        /// The new admin account's name.
        username: String,
        /// The TOTP secret offered, base32; stored only once a code from it is typed.
        secret: String,
    },
    /// Handed over; the full app is being put in place.
    Done,
}

/// The startup app's state: the phase, the setup code and the channel to hand the key over.
pub struct Gate {
    /// The database, already open (the wizard creates the admin account in it).
    db: crate::db::Db,
    /// Where a new master key file is written when the wizard chooses one.
    key_file: String,
    /// Whether to set `Secure` on the setup cookie (`ANTERIA_COOKIE_SECURE`).
    cookie_secure: bool,
    /// The one-time setup code written to the log (see the module docs).
    setup_code: String,
    /// Where startup stands. An async lock, held across each form's checks so that two submissions
    /// cannot both go through.
    phase: Mutex<Phase>,
    /// Hands the master key to `main` once; `None` after that.
    done: std::sync::Mutex<Option<oneshot::Sender<(Cipher, KeySource)>>>,
}

/// An unambiguous code such as `K7QP-3M9X-HT2C`.
fn new_setup_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    let chars: Vec<char> = (0..12)
        .map(|_| ALPHABET[rand::Rng::gen_range(&mut rng, 0..ALPHABET.len())] as char)
        .collect();
    chars.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

/// A setup code as typed, compared without dashes, spaces or case.
fn normalize_code(c: &str) -> String {
    c.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

impl Gate {
    /// A gate starting at `phase`, and the receiver on which `main` waits for the master key.
    pub fn new(
        db: crate::db::Db,
        key_file: String,
        cookie_secure: bool,
        phase: Phase,
    ) -> (Arc<Self>, oneshot::Receiver<(Cipher, KeySource)>) {
        let (tx, rx) = oneshot::channel();
        let gate = Self {
            db,
            key_file,
            cookie_secure,
            setup_code: new_setup_code(),
            phase: Mutex::new(phase),
            done: std::sync::Mutex::new(Some(tx)),
        };
        (Arc::new(gate), rx)
    }

    /// The setup code, for the log and the desktop launcher.
    pub fn setup_code(&self) -> &str {
        &self.setup_code
    }

    /// Hand the master key to `main` (only the first call does anything).
    fn finish(&self, key: (Cipher, KeySource)) {
        if let Some(tx) = self.done.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(key);
        }
    }

    /// After the master key is known: the wizard if there is no account yet, else hand over.
    async fn after_key(&self, key: (Cipher, KeySource)) -> anyhow::Result<Phase> {
        if self.db.admin_count().await? == 0 {
            return Ok(Phase::Setup { key: Some(key) });
        }
        self.finish(key);
        Ok(Phase::Done)
    }
}

/// The startup app: the unlock page, the wizard and a 503 for everything else.
pub fn router(gate: Arc<Gate>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/admin/unlock", get(unlock_page).post(unlock_submit))
        .route("/admin/setup", get(setup_page).post(setup_submit))
        .route("/admin/setup/mfa", get(mfa_page).post(mfa_submit))
        .merge(super::brand::routes())
        .fallback(fallback)
        .with_state(gate)
}

/// An HTML page response.
fn page(m: Markup) -> Response {
    Html(m.into_string()).into_response()
}

/// The text of the 503 MCP clients get in `phase`.
fn not_ready(phase: &Phase) -> &'static str {
    match phase {
        Phase::Unlock(_) => {
            "Anteria is locked: an administrator must enter the passphrase at /admin."
        }
        Phase::Setup { .. } | Phase::Mfa { .. } => {
            "Anteria is being set up: an administrator must finish the setup at /admin."
        }
        Phase::Done => "Anteria is starting, try again in a moment.",
    }
}

/// `GET /healthz`: 503 with `locked`, `setup` or `starting`, so that a health check does not
/// count the server as up.
async fn healthz(State(g): State<Arc<Gate>>) -> Response {
    let phase = g.phase.lock().await;
    let word = match *phase {
        Phase::Unlock(_) => "locked",
        Phase::Setup { .. } | Phase::Mfa { .. } => "setup",
        Phase::Done => "starting",
    };
    (StatusCode::SERVICE_UNAVAILABLE, word).into_response()
}

/// The page a browser should be on in `phase`.
fn phase_url(phase: &Phase) -> &'static str {
    match phase {
        Phase::Unlock(_) => "/admin/unlock",
        Phase::Setup { .. } => "/admin/setup",
        Phase::Mfa { .. } => "/admin/setup/mfa",
        Phase::Done => "/admin/login",
    }
}

/// Any other request: a browser `GET` goes to the phase's page, anything else (MCP) gets a 503
/// with `Retry-After`.
async fn fallback(
    State(g): State<Arc<Gate>>,
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> Response {
    let phase = g.phase.lock().await;
    if method == axum::http::Method::GET && !uri.path().starts_with("/mcp") {
        if matches!(*phase, Phase::Done) {
            return starting();
        }
        return Redirect::to(phase_url(&phase)).into_response();
    }
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "30")], not_ready(&phase))
        .into_response()
}

/// Shown in the moment between the hand-over and the full app taking over.
fn starting() -> Response {
    let m = layout(
        "Starting",
        None,
        "",
        html! {
            meta http-equiv="refresh" content="1;url=/admin/login";
            div.login.card { div.brand { (super::brand::admin_logo()) "Anteria" } p { "Starting…" } }
        },
    );
    (StatusCode::SERVICE_UNAVAILABLE, Html(m.into_string())).into_response()
}

/// Send the browser to the page of the phase it should be on, if it is elsewhere.
fn redirect_unless(phase: &Phase, here: &str) -> Option<Response> {
    if matches!(phase, Phase::Done) {
        return Some(Redirect::to("/admin/login").into_response());
    }
    (phase_url(phase) != here).then(|| Redirect::to(phase_url(phase)).into_response())
}

// ----- unlock -----------------------------------------------------------------

/// The unlock page, with the error of a failed attempt.
fn unlock_view(error: Option<&str>) -> Markup {
    layout(
        "Unlock",
        None,
        "",
        html! {
            div.login.card {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                h1 { (icon("lock")) "Unlock the server" }
                p.sub { "The master key that encrypts the stored credentials is protected by a passphrase. "
                    "Enter it to start the server; MCP calls are refused until then." }
                @if let Some(e) = error { (flash_box(false, html! { (e) })) }
                form method="post" action="/admin/unlock" {
                    label for="pp" { "Passphrase" }
                    input #pp type="password" name="passphrase" autocomplete="current-password" required autofocus;
                    p style="margin-top:20px" { button.btn.primary type="submit" { (icon("arrow")) "Unlock" } }
                }
            }
        },
    )
}

/// `GET /admin/unlock`.
async fn unlock_page(State(g): State<Arc<Gate>>) -> Response {
    let phase = g.phase.lock().await;
    if let Some(r) = redirect_unless(&phase, "/admin/unlock") {
        return r;
    }
    page(unlock_view(None))
}

/// The unlock form.
#[derive(Deserialize)]
struct UnlockForm {
    /// The passphrase typed.
    passphrase: String,
}

/// `POST /admin/unlock`: unseal the master key with the passphrase (Argon2, off the async
/// threads), then go on to the wizard or hand over. A wrong passphrase costs a second.
async fn unlock_submit(State(g): State<Arc<Gate>>, Form(f): Form<UnlockForm>) -> Response {
    // Held through the check: attempts are made one at a time.
    let mut phase = g.phase.lock().await;
    let Phase::Unlock(w) = &*phase else {
        return Redirect::to(phase_url(&phase)).into_response();
    };
    let w = w.clone();
    let result = tokio::task::spawn_blocking(move || w.unwrap(&f.passphrase)).await;
    match result {
        Ok(Ok(cipher)) => {
            let _ = g.db.audit("-", "unlock master key", None, None).await;
            match g.after_key((cipher, KeySource::Passphrase)).await {
                Ok(next) => *phase = next,
                Err(e) => return super::internal(e),
            }
            Redirect::to(phase_url(&phase)).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!("failed unlock attempt: {e:#}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            (StatusCode::UNAUTHORIZED, page(unlock_view(Some("Wrong passphrase.")))).into_response()
        }
        Err(e) => super::internal(anyhow::anyhow!("unlock task failed: {e}")),
    }
}

// ----- wizard: account and key --------------------------------------------------

/// The wizard's form. Every field defaults to empty, so that a partial post shows the form again
/// with its errors rather than failing to parse.
#[derive(Default, Deserialize)]
struct SetupForm {
    /// The setup code from the log.
    #[serde(default)]
    code: String,
    /// The admin account's name.
    #[serde(default)]
    username: String,
    /// Its password.
    #[serde(default)]
    password: String,
    /// The password again, to catch a typo.
    #[serde(default)]
    password2: String,
    /// "file" or "passphrase"; only asked when the key is not known yet.
    #[serde(default)]
    key_mode: String,
    /// The passphrase sealing a new master key, with `key_mode` "passphrase".
    #[serde(default)]
    passphrase: String,
    /// The passphrase again.
    #[serde(default)]
    passphrase2: String,
    /// Present when the box to set up two-factor sign-in next is ticked.
    #[serde(default)]
    mfa: Option<String>,
}

/// `code_given`: `f.code` is the right setup code (from the address the desktop launcher opened),
/// so the field is not shown.
fn setup_view(
    f: &SetupForm,
    ask_key: bool,
    key_file: &str,
    errors: &[String],
    code_given: bool,
) -> Markup {
    let mode = if f.key_mode == "passphrase" { "passphrase" } else { "file" };
    layout(
        "Set up",
        None,
        "",
        html! {
            div.login.card style="max-width:560px" {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                h1 { (icon("settings")) "Set up this server" }
                p.sub { "Create the admin account. Its password is stored hashed (Argon2) in the database." }
                @if !errors.is_empty() {
                    (flash_box(false, html! { @for e in errors { div { (e) } } }))
                }
                form method="post" action="/admin/setup" autocomplete="off" {
                    @if code_given {
                        // Opened by the desktop launcher with the right code: nothing to copy.
                        input type="hidden" name="code" value=(f.code);
                    } @else {
                        label for="code" { "Setup code " span.hint { "(written to the server log at startup)" } }
                        input #code type="text" name="code" value=(f.code) required autofocus spellcheck="false" autocomplete="off";
                    }
                    label for="u" { "Admin username" }
                    input #u type="text" name="username" value=(if f.username.is_empty() { "admin" } else { &f.username }) required maxlength="64" autocomplete="username" autofocus[code_given];
                    label for="p" { "Password " span.hint { "(12 characters or more)" } }
                    input #p type="password" name="password" required minlength="12" autocomplete="new-password";
                    label for="p2" { "Password again" }
                    input #p2 type="password" name="password2" required minlength="12" autocomplete="new-password";
                    @if ask_key {
                        h2 style="margin-top:24px" { (icon("key")) "Master key" }
                        p.muted { "A new master key encrypts the credentials and API keys this server stores. Where should it be kept?" }
                        label.check {
                            input type="radio" name="key_mode" value="file" checked[mode == "file"];
                            div { "In a key file " code.mono { (key_file) }
                                div.hint { "The server starts on its own. Back the file up separately from the database." } }
                        }
                        label.check {
                            input type="radio" name="key_mode" value="passphrase" checked[mode == "passphrase"];
                            div { "In the database, protected by a passphrase"
                                div.hint { "Nothing on disk can decrypt the secrets, but after each restart the server stays locked until "
                                    "you enter the passphrase here. If the passphrase is lost, the stored credentials must be entered again." } }
                        }
                        label for="pp" { "Passphrase " span.hint { "(only for the database option, 12 characters or more)" } }
                        input #pp type="password" name="passphrase" autocomplete="new-password";
                        label for="pp2" { "Passphrase again" }
                        input #pp2 type="password" name="passphrase2" autocomplete="new-password";
                    }
                    label.check style="margin-top:20px" {
                        input type="checkbox" name="mfa" checked[f.mfa.is_some()];
                        div { "Set up two-factor sign-in next" div.hint { "A code from an authenticator app, asked after the password. It can also be turned on later, under Account." } }
                    }
                    p style="margin-top:20px" { button.btn.primary type="submit" { (icon("arrow")) "Create the account" } }
                }
            }
        },
    )
}

/// The wizard's query string.
#[derive(Deserialize, Default)]
struct SetupQuery {
    /// The setup code, when the desktop launcher opens the wizard.
    #[serde(default)]
    code: String,
}

impl Gate {
    /// Whether `code` is the setup code, compared in constant time.
    fn code_matches(&self, code: &str) -> bool {
        bool::from(
            normalize_code(code).as_bytes().ct_eq(normalize_code(&self.setup_code).as_bytes()),
        )
    }
}

/// `?code=` is how the desktop launcher (see `crate::desktop`) passes the setup code: the right
/// one is filled in and hidden, a wrong one is ignored.
async fn setup_page(State(g): State<Arc<Gate>>, Query(q): Query<SetupQuery>) -> Response {
    let phase = g.phase.lock().await;
    if let Some(r) = redirect_unless(&phase, "/admin/setup") {
        return r;
    }
    let Phase::Setup { key } = &*phase else {
        unreachable!("redirect_unless sent every other phase elsewhere")
    };
    let code = Some(q.code).filter(|c| g.code_matches(c)).unwrap_or_default();
    let given = !code.is_empty();
    page(setup_view(
        &SetupForm { code, ..SetupForm::default() },
        key.is_none(),
        &g.key_file,
        &[],
        given,
    ))
}

/// `POST /admin/setup`: check the code and fields, create the master key if needed and the admin
/// account, then hand over or go on to two-factor sign-in.
async fn setup_submit(State(g): State<Arc<Gate>>, Form(f): Form<SetupForm>) -> Response {
    let mut phase = g.phase.lock().await;
    if let Some(r) = redirect_unless(&phase, "/admin/setup") {
        return r;
    }
    let Phase::Setup { key } = &*phase else {
        unreachable!("redirect_unless sent every other phase elsewhere")
    };
    let ask_key = key.is_none();

    let code_given = g.code_matches(&f.code);
    if !code_given {
        tracing::warn!("wrong setup code entered in the install wizard");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let errors = ["Wrong setup code: copy it from the server log.".to_string()];
        return (
            StatusCode::UNAUTHORIZED,
            page(setup_view(&f, ask_key, &g.key_file, &errors, code_given)),
        )
            .into_response();
    }
    let username = f.username.trim().to_string();
    let mut errors = Vec::new();
    if let Err(e) = account::check_username(&username) {
        errors.push(format!("{}.", capitalize(&e.to_string())));
    }
    if let Err(e) = account::check_password(&f.password) {
        errors.push(format!("{}.", capitalize(&e.to_string())));
    } else if f.password != f.password2 {
        errors.push("The two passwords differ.".into());
    }
    let use_passphrase = ask_key && f.key_mode == "passphrase";
    if use_passphrase {
        if let Err(e) = secrets::check_passphrase(&f.passphrase) {
            errors.push(format!("{}.", capitalize(&e.to_string())));
        } else if f.passphrase != f.passphrase2 {
            errors.push("The two passphrases differ.".into());
        } else if f.passphrase == f.password {
            errors.push("Use a passphrase different from the password.".into());
        }
    }
    if !errors.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            page(setup_view(&f, ask_key, &g.key_file, &errors, code_given)),
        )
            .into_response();
    }

    let result: anyhow::Result<(Cipher, KeySource)> = async {
        let key = match key {
            Some((c, s)) => (c.clone(), s.clone()),
            None if use_passphrase => {
                let c = Cipher::generate();
                let (c2, pp) = (c.clone(), f.passphrase.clone());
                let w = tokio::task::spawn_blocking(move || WrappedKey::wrap(&c2, &pp)).await??;
                secrets::save_wrapped_key(&g.db, &w).await?;
                (c, KeySource::Passphrase)
            }
            None => {
                let c = Cipher::generate();
                c.write_key_file(&g.key_file)?;
                (c, KeySource::Generated(g.key_file.clone()))
            }
        };
        let pw = f.password.clone();
        let hash = tokio::task::spawn_blocking(move || account::hash_password(&pw)).await??;
        account::create_admin(&g.db, &username, hash).await?;
        Ok(key)
    }
    .await;
    let key = match result {
        Ok(k) => k,
        Err(e) => {
            tracing::error!("install wizard failed: {e:#}");
            let errors = [format!("Setup failed: {e:#}")];
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                page(setup_view(&f, ask_key, &g.key_file, &errors, code_given)),
            )
                .into_response();
        }
    };
    let where_ = match &key.1 {
        KeySource::Passphrase => "in the database, sealed with the passphrase".to_string(),
        KeySource::Env => "from ANTERIA_MASTER_KEY".to_string(),
        KeySource::File(p) | KeySource::Generated(p) => format!("in {p}"),
    };
    tracing::info!("install wizard: admin account '{username}' created; master key {where_}");
    let _ =
        g.db.audit(&username, "create admin account", None, Some(format!("master key {where_}")))
            .await;

    if f.mfa.is_none() {
        g.finish(key);
        *phase = Phase::Done;
        return Redirect::to("/admin/login").into_response();
    }
    let browser = super::random_token();
    *phase =
        Phase::Mfa { key, browser: browser.clone(), username, secret: account::new_totp_secret() };
    let secure = if g.cookie_secure { "; Secure" } else { "" };
    let cookie =
        format!("{SETUP_COOKIE}={browser}; Path=/admin/setup; HttpOnly; SameSite=Strict; Max-Age=3600{secure}");
    let mut resp = Redirect::to("/admin/setup/mfa").into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/// `s` with its first letter in upper case (error texts start in lower case).
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

// ----- wizard: two-factor sign-in -----------------------------------------------

/// The enrolment block, shared with the Account page: QR code, secret, code field.
pub(super) fn totp_enrol(secret: &str, username: &str) -> Markup {
    let uri = account::otpauth_uri(secret, username);
    html! {
        p { "Scan this code with an authenticator app (Aegis, Google Authenticator, 1Password, …), "
            "or enter the secret by hand, then type the 6-digit code it shows." }
        div.qr { (pre_escaped(account::qr_svg(&uri))) }
        p.muted { "Secret: " code.mono style="user-select:all" { (secret) } }
        label for="otp" { "Code" }
        input #otp type="text" name="code" inputmode="numeric" pattern="[0-9 ]{6,7}" maxlength="7" autocomplete="one-time-code" required autofocus;
    }
}

/// The wizard's two-factor page, with the error of a wrong code.
fn mfa_view(secret: &str, username: &str, error: Option<&str>) -> Markup {
    layout(
        "Two-factor sign-in",
        None,
        "",
        html! {
            div.login.card style="max-width:460px" {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                h1 { (icon("lock")) "Two-factor sign-in" }
                @if let Some(e) = error { (flash_box(false, html! { (e) })) }
                form method="post" action="/admin/setup/mfa" {
                    (totp_enrol(secret, username))
                    p style="margin-top:20px" { button.btn.primary type="submit" { (icon("check")) "Turn on" } }
                }
                form method="post" action="/admin/setup/mfa" {
                    input type="hidden" name="skip" value="1";
                    button.btn type="submit" { "Skip for now" }
                }
            }
        },
    )
}

/// The setup cookie's value, if the browser sent it.
fn setup_cookie(headers: &HeaderMap) -> Option<String> {
    super::cookie(headers, SETUP_COOKIE)
}

/// Whether the request comes from the browser that created the account, in the two-factor step.
fn same_browser(phase: &Phase, headers: &HeaderMap) -> bool {
    let Phase::Mfa { browser, .. } = phase else { return false };
    setup_cookie(headers).is_some_and(|c| bool::from(c.as_bytes().ct_eq(browser.as_bytes())))
}

/// `GET /admin/setup/mfa`: the QR code and secret to enrol an authenticator.
async fn mfa_page(State(g): State<Arc<Gate>>, headers: HeaderMap) -> Response {
    let phase = g.phase.lock().await;
    if let Some(r) = redirect_unless(&phase, "/admin/setup/mfa") {
        return r;
    }
    if !same_browser(&phase, &headers) {
        return (
            StatusCode::FORBIDDEN,
            "Finish the setup in the browser that created the account.",
        )
            .into_response();
    }
    let Phase::Mfa { username, secret, .. } = &*phase else {
        unreachable!("redirect_unless sent every other phase elsewhere")
    };
    page(mfa_view(secret, username, None))
}

/// The two-factor form.
#[derive(Deserialize)]
struct MfaForm {
    /// The 6-digit code from the authenticator.
    #[serde(default)]
    code: String,
    /// Present when "Skip for now" was pressed.
    #[serde(default)]
    skip: Option<String>,
}

/// `POST /admin/setup/mfa`: turn two-factor sign-in on with a correct code, or skip it, then
/// hand over.
async fn mfa_submit(
    State(g): State<Arc<Gate>>,
    headers: HeaderMap,
    Form(f): Form<MfaForm>,
) -> Response {
    let mut phase = g.phase.lock().await;
    if let Some(r) = redirect_unless(&phase, "/admin/setup/mfa") {
        return r;
    }
    if !same_browser(&phase, &headers) {
        return (
            StatusCode::FORBIDDEN,
            "Finish the setup in the browser that created the account.",
        )
            .into_response();
    }
    let Phase::Mfa { key, username, secret, .. } = std::mem::replace(&mut *phase, Phase::Done)
    else {
        unreachable!("redirect_unless sent every other phase elsewhere")
    };
    if f.skip.is_none() {
        let Some(step) = account::totp_check(&secret, &f.code, crate::db::now(), i64::MIN) else {
            let resp = page(mfa_view(
                &secret,
                &username,
                Some("That code does not match. Check the phone's clock and try the next code."),
            ));
            *phase = Phase::Mfa {
                key,
                browser: setup_cookie(&headers).unwrap_or_default(),
                username,
                secret,
            };
            return (StatusCode::BAD_REQUEST, resp).into_response();
        };
        let result: anyhow::Result<()> = async {
            let a =
                g.db.sign_in_by_name(username.clone())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("the admin account is missing"))?;
            g.db.set_mfa(a.id, Some(account::seal_totp(&key.0, &secret)?)).await?;
            // The code just typed counts as used: it cannot sign in a second time.
            g.db.use_totp_step(a.id, step).await?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            *phase = Phase::Mfa {
                key,
                browser: setup_cookie(&headers).unwrap_or_default(),
                username,
                secret,
            };
            return super::internal(e);
        }
        tracing::info!("install wizard: two-factor sign-in turned on");
        let _ = g.db.audit(&username, "turn on two-factor sign-in", None, None).await;
    }
    g.finish(key);
    let mut resp = Redirect::to("/admin/login").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "anteria_setup=; Path=/admin/setup; HttpOnly; SameSite=Strict; Max-Age=0",
        ),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_codes() {
        let c = new_setup_code();
        assert_eq!(c.len(), 14);
        assert_eq!(normalize_code(&c.to_lowercase().replace('-', " ")), normalize_code(&c));
        assert_ne!(new_setup_code(), c);
    }
}
