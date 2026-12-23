//! Anteria: a self-hosted MCP server that gives AI assistants governed access to patent, scientific
//! and web sources for prior-art and IP work (EPO OPS first among them), with an admin UI that decides
//! who may use which tools and how much of each source's quota.

// Outside tests, a value is never unwrapped blindly: `expect` says why it cannot fail.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod account;
mod admin;
mod arxiv_local;
mod biblio;
mod cache;
mod cli;
mod config;
mod contact;
mod cpc;
mod cpc_titles;
mod db;
pub mod desktop;
mod expiry;
mod family;
mod fit;
mod fulltext;
mod guides;
mod health;
mod http;
mod legal;
mod literature;
mod mcp;
mod online;
mod ops;
mod outputs;
mod portfolio;
mod progress;
mod prompts;
mod queue;
mod register;
mod secrets;
mod server_tools;
mod skills;
mod sources;
mod tools;
mod trust;
mod uspto;
mod watch;
mod websearch;
mod xml;

use axum::{
    http::{header, HeaderValue},
    response::Redirect,
    routing::get,
    Router,
};
use std::sync::Arc;
use std::time::Duration;

/// Everything the server shares between requests, built once at startup (see `start`) and handed to
/// every handler as `Arc<AppState>`.
pub struct AppState {
    /// The configuration read from the environment.
    pub config: config::Config,
    /// The main SQLite database (accounts, tokens, settings, usage, watches).
    pub db: db::Db,
    /// The outside sources: patent offices, literature and web search (see `sources`).
    pub sources: sources::Sources,
    /// The local CPC title index, for `cpc_title_search`.
    pub titles: Arc<cpc_titles::TitleIndex>,
    /// The local copy of arXiv's metadata, searched instead of arXiv when the admin chose so.
    pub arxiv: Arc<arxiv_local::ArxivIndex>,
    /// Per-account and per-token call limits (see `mcp::RateLimiter`).
    pub limiter: mcp::RateLimiter,
    /// Logging level each user's client asked for with `logging/setLevel`.
    pub log_levels: mcp::LogLevels,
    /// Parts of results that did not fit, for `continue_result`.
    pub results: Arc<cache::ResultCache>,
    /// Families fetched recently by `family` with `numbers`, for `same_family_as` across calls.
    pub families: cache::FamilyMemo,
    /// Recent `published_search` responses and totals, so a repeated search uses no quota.
    pub searches: Arc<cache::SearchCache>,
    /// `portfolio_stats` jobs.
    pub jobs: Arc<portfolio::Jobs>,
    /// The watch scheduler (see `watch`).
    pub watches: Arc<watch::Scheduler>,
    /// Web and code archives, for `date_online_content`.
    pub archives: online::Archives,
    /// Admin UI sign-in sessions, pending two-factor sign-ins and the failed sign-in counts.
    pub sessions: admin::Sessions,
    /// The master key, which seals and opens the stored secrets.
    pub cipher: secrets::Cipher,
    /// Where the master key is kept; the admin can move it (Settings, Encryption).
    pub key_source: std::sync::Mutex<secrets::KeySource>,
    /// Set when stored credentials could not be decrypted at startup.
    pub credentials_error: std::sync::Mutex<Option<String>>,
}

/// The full HTTP app: `/mcp`, the admin UI and `/doc`, `/healthz`, with the security headers.
pub fn app(state: Arc<AppState>) -> Router {
    let https = state.config.cookie_secure;
    let router = Router::new()
        .merge(mcp::router(state.clone()))
        .route("/healthz", get(|| async { "ok" }))
        .route("/", get(|| async { Redirect::to("/admin") }))
        .merge(admin::router())
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .with_state(state);
    security_headers(router, https)
}

/// The headers every answer carries, the install wizard's and the unlock page's too.
/// `Strict-Transport-Security` only when the site is served over HTTPS (`ANTERIA_COOKIE_SECURE`).
fn security_headers(router: Router, https: bool) -> Router {
    router.layer(axum::middleware::map_response(
        move |mut resp: axum::response::Response| async move {
            let h = resp.headers_mut();
            h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
            h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            // A handler that sets its own (the /doc screenshots) keeps it.
            h.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
            h.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(admin::content_security_policy()),
            );
            if https {
                h.insert(
                    header::STRICT_TRANSPORT_SECURITY,
                    HeaderValue::from_static("max-age=31536000"),
                );
            }
            resp
        },
    ))
}

/// Serves `pre` (the unlock page or the install wizard, see `admin::setup`) until the full app
/// is put in `slot`, then the full app, on the same listener.
fn dispatch(slot: Arc<std::sync::OnceLock<Router>>, pre: Router) -> Router {
    use tower::ServiceExt;
    Router::new().fallback(move |req: axum::extract::Request| {
        let router = slot.get().cloned().unwrap_or_else(|| pre.clone());
        async move {
            match router.oneshot(req).await {
                Ok(r) => r,
                Err(never) => match never {},
            }
        }
    })
}

/// Where startup stands with the master key and the admin account.
enum Start {
    /// The master key is known and an admin account exists: run the full app.
    Ready(secrets::Cipher, secrets::KeySource),
    /// Serve the unlock page or the install wizard first.
    Gate(admin::setup::Phase),
}

/// Whether the server can start at once or must first be unlocked or set up.
async fn decide_start(config: &config::Config, db: &db::Db) -> anyhow::Result<Start> {
    use admin::setup::Phase;
    let has_account = db.admin_count().await? > 0;
    let wrapped = secrets::load_wrapped_key(db).await?;
    let configured =
        secrets::Cipher::load_configured(config.master_key.as_deref(), &config.key_file)?;
    let key = match (wrapped, configured) {
        (Some(w), Some((c, src))) => {
            if w.key_id != c.key_id() {
                anyhow::bail!(
                    "the master key in the configuration ({}) is not the one sealed with the passphrase in the database; \
                     remove the configured key to unlock with the passphrase",
                    match &src {
                        secrets::KeySource::Env => "ANTERIA_MASTER_KEY".to_string(),
                        secrets::KeySource::File(f) | secrets::KeySource::Generated(f) => f.clone(),
                        secrets::KeySource::Passphrase => "?".into(),
                    }
                );
            }
            tracing::warn!(
                "the master key is sealed with a passphrase in the database, but also given in the configuration; \
                 starting with the configured one. Remove it from the configuration to rely on the passphrase"
            );
            Some((c, src))
        }
        (Some(w), None) => return Ok(Start::Gate(Phase::Unlock(w))),
        (None, Some(k)) => Some(k),
        // An existing install that lost its key file, or the admin set in the configuration:
        // a new key file, as before the wizard existed.
        (None, None) if has_account => Some(secrets::Cipher::load(None, &config.key_file)?),
        (None, None) => None,
    };
    Ok(match key {
        Some((c, src)) if has_account => Start::Ready(c, src),
        key => Start::Gate(Phase::Setup { key }),
    })
}

/// The log filter from `RUST_LOG`.
fn log_filter(rust_log: Option<String>) -> tracing_subscriber::EnvFilter {
    let spec =
        rust_log.filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "anteria=info,warn".into());
    tracing_subscriber::EnvFilter::try_new(spec)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("anteria=info,warn"))
}

/// Runs `program` (see `desktop::Program`): the `anteria` and `anteria-server` binaries.
pub fn start(program: desktop::Program) -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if program == desktop::Program::Server && args.first().is_some_and(|a| a == "admin") {
        return cli::run(&args[1..]);
    }
    let env: Vec<(String, String)> = std::env::vars().collect();
    let launch = match desktop::launch(program, &args, &env, desktop::db_in_current_dir()) {
        Ok(l) => l,
        Err((text, error)) => {
            if error {
                eprintln!("{text}");
                return std::process::ExitCode::from(2);
            }
            println!("{text}");
            return std::process::ExitCode::SUCCESS;
        }
    };
    // Before any thread starts: settings are environment variables.
    if let Some(f) = &launch.env_file {
        if let Err(e) = desktop::load_env_file(f) {
            eprintln!("anteria-server could not start: {e:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    let mode = launch.mode;
    let desktop = match mode {
        desktop::Mode::Server => None,
        desktop::Mode::Desktop => {
            if desktop::relaunch_in_terminal() {
                return std::process::ExitCode::SUCCESS;
            }
            // Before any thread starts: the defaults are environment variables.
            match desktop::apply_defaults() {
                Ok(dir) => Some(dir),
                Err(e) => {
                    eprintln!("Anteria could not start: {e:#}");
                    desktop::pause();
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
    };
    let ansi = if desktop.is_some() { desktop::ansi() } else { true };
    tracing_subscriber::fmt()
        .with_env_filter(log_filter(std::env::var("RUST_LOG").ok()))
        .with_ansi(ansi)
        .init();
    if program == desktop::Program::Anteria && mode == desktop::Mode::Server {
        tracing::warn!(
            "running as a server because ANTERIA_* settings or a database in the current folder were found; \
             servers should run anteria-server, the anteria program is meant for one person's computer"
        );
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Anteria could not start: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let is_desktop = desktop.is_some();
    match runtime.block_on(run(desktop)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            if is_desktop {
                desktop::pause();
            }
            std::process::ExitCode::FAILURE
        }
    }
}

/// Returns when the server is asked to stop: Ctrl-C, or on Unix also `SIGTERM`, which is what
/// service managers (`systemctl stop`, `docker stop`) send.
async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                tracing::info!("stopping: finishing the requests in progress");
                return;
            }
            Err(e) => tracing::warn!("cannot listen for SIGTERM: {e}"),
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("stopping: finishing the requests in progress");
}

/// The server. `desktop` is the data folder in desktop mode (see `desktop`).
async fn run(desktop: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let config = config::Config::from_env()?;
    let db = db::Db::open(&config.database_path)?;

    if config.admin_username.is_some() && config.admin_password.is_none() {
        tracing::warn!("ANTERIA_ADMIN_USER is set without ANTERIA_ADMIN_PASSWORD; it is ignored");
    }
    if let Some(pw) = &config.admin_password {
        let what = match account::apply_config(&db, config.admin_username.as_deref(), pw).await? {
            account::Applied::Unchanged => "is set in the configuration",
            account::Applied::Set => "was set from the configuration",
            account::Applied::SetMfaOff => {
                "was set from the configuration and two-factor sign-in turned off"
            }
        };
        tracing::warn!(
            "the admin password {what} (ANTERIA_ADMIN_PASSWORD); remove it once you can sign in, \
             and manage the account under Account in the admin UI"
        );
    }

    let listener = match tokio::net::TcpListener::bind(config.bind).await {
        Ok(l) => l,
        // Started again while it runs: show the running one.
        Err(e)
            if desktop.is_some()
                && e.kind() == std::io::ErrorKind::AddrInUse
                && desktop::anteria_at(config.bind).await =>
        {
            println!("Anteria is already running; opening it in the browser.");
            desktop::open_browser(&format!("http://{}/admin", config.bind));
            tokio::time::sleep(Duration::from_secs(2)).await;
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            anyhow::bail!(
                "{} is already used by another program; set ANTERIA_BIND to another address",
                config.bind
            )
        }
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!("cannot listen on {}", config.bind)))
        }
    };
    tracing::info!("MCP endpoint: http://{}/mcp", config.bind);
    tracing::info!("Admin UI:     http://{}/admin", config.bind);
    // Desktop mode: where the browser opens once the server listens.
    let mut first_page = format!("http://{}/admin", config.bind);
    let slot = Arc::new(std::sync::OnceLock::<Router>::new());
    let (pre, ready) = match decide_start(&config, &db).await? {
        Start::Ready(c, src) => {
            let pre = Router::new().fallback(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "Anteria is starting, try again in a moment.",
                )
            });
            (pre, Ok((c, src)))
        }
        Start::Gate(phase) => {
            let locked = matches!(phase, admin::setup::Phase::Unlock(_));
            let (gate, rx) = admin::setup::Gate::new(
                db.clone(),
                config.key_file.clone(),
                config.cookie_secure,
                phase,
            );
            if locked {
                tracing::warn!(
                    "the master key is sealed with a passphrase: the server is locked until it is entered at http://{}/admin",
                    config.bind
                );
            } else {
                tracing::warn!(
                    "no admin account yet: open http://{}/admin/setup and enter the setup code {}",
                    config.bind,
                    gate.setup_code()
                );
                first_page =
                    format!("http://{}/admin/setup?code={}", config.bind, gate.setup_code());
            }
            (security_headers(admin::setup::router(gate), config.cookie_secure), Err(rx))
        }
    };
    let mut server = tokio::spawn(std::future::IntoFuture::into_future(
        // The connection's address counts failed sign-ins per client (see `admin::Client`).
        axum::serve(
            listener,
            dispatch(slot.clone(), pre)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(stop_requested()),
    ));
    if let Some(dir) = &desktop {
        println!("{}", desktop::banner(config.bind, dir));
        desktop::open_browser(&first_page);
    }
    let (cipher, key_source) = match ready {
        Ok(k) => k,
        Err(rx) => tokio::select! {
            k = rx => k?,
            r = &mut server => { r??; return Ok(()); }
        },
    };
    match &key_source {
        secrets::KeySource::Env => tracing::info!("master key loaded from ANTERIA_MASTER_KEY"),
        secrets::KeySource::File(f) => tracing::info!("master key loaded from {f}"),
        secrets::KeySource::Generated(f) => tracing::warn!(
            "generated a new master key in {f}; back it up, stored OPS credentials cannot be decrypted without it"
        ),
        secrets::KeySource::Passphrase => tracing::info!("master key unsealed with the passphrase"),
    }

    let mut credentials_error = None;
    let credentials = match secrets::load_ops_credentials(&db, &cipher).await {
        Ok(Some((c, _))) => {
            tracing::info!(
                "OPS credentials decrypted (consumer key {})",
                ops::mask(&c.consumer_key)
            );
            Some(c)
        }
        Ok(None) => {
            tracing::warn!("no OPS credentials configured yet; enter them in the admin UI on the Services page");
            None
        }
        Err(e) => {
            tracing::error!("could not load OPS credentials: {e:#}");
            credentials_error = Some(format!("{e:#}"));
            None
        }
    };
    let ops = ops::OpsClient::new(config.ops_base_url.clone(), credentials)?;
    let sources = sources::Sources::new(ops, sources::Bases::default())?;
    for p in sources::Provider::ALL {
        match secrets::load_api_key(&db, &cipher, p).await {
            Ok(Some((k, _))) => {
                tracing::info!("{} key decrypted ({})", p.label(), ops::mask(&k));
                sources.set_key(p, Some(k));
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!("could not load the {} key, going on without one: {e:#}", p.label())
            }
        }
    }
    match contact::load(&db).await {
        Ok(c) => sources.literature.set_crossref_mailto(c.crossref_mailto()),
        Err(e) => {
            tracing::error!("could not load the contact address settings, sending none: {e:#}")
        }
    }
    if let Err(e) = health::load(&db).await {
        tracing::warn!("could not read the services' last answers: {e:#}");
    }
    // The query log switch lives in the database only (admin Settings, see `admin::query_log_set`).
    if db.get_setting(db::LOG_QUERIES).await?.is_some_and(|(v, _)| v == "on") {
        sources.ops.log_requests(true);
        tracing::warn!(
            "query logging is on (admin Settings): every OPS request is logged with its query"
        );
    }
    let titles = Arc::new(cpc_titles::TitleIndex::open(&config.cpc_titles_path));
    match titles.status() {
        Some(st) => tracing::info!("CPC title index {} loaded ({} entries)", st.version, st.entries),
        None => tracing::warn!(
            "no CPC title index at {}; cpc_title_search is unavailable until it is loaded under Settings",
            titles.path()
        ),
    }
    let arxiv = Arc::new(arxiv_local::ArxivIndex::open(&config.arxiv_index_path));
    // The choice lives in the database only (admin Settings, see `admin::arxiv_local_set`).
    if db.get_setting(db::ARXIV_LOCAL).await?.is_some_and(|(v, _)| v == "on") {
        let st = arxiv.status();
        tracing::info!(
            "arXiv is searched locally ({} papers, complete to {}); queries are not sent to arXiv",
            st.papers,
            st.complete_to.as_deref().unwrap_or("not yet: first download unfinished")
        );
        sources.literature.set_arxiv_local(Some(arxiv.clone()));
    }
    let state = Arc::new(AppState {
        config: config.clone(),
        db: db.clone(),
        sources,
        titles,
        arxiv,
        limiter: mcp::RateLimiter::default(),
        log_levels: mcp::LogLevels::default(),
        results: Arc::new(cache::ResultCache::new(
            config.result_cache_mb.saturating_mul(1_048_576),
            std::time::Duration::from_secs(config.result_cache_minutes.saturating_mul(60)),
        )),
        // Turned off with the result cache; 100,000 member keys is a few MB.
        families: cache::FamilyMemo::new(
            if config.result_cache_mb == 0 { 0 } else { 100_000 },
            std::time::Duration::from_secs(config.result_cache_minutes.saturating_mul(60)),
        ),
        // A quarter of the result cache's room, for search pages as OPS sent them.
        searches: Arc::new(cache::SearchCache::new(
            config.result_cache_mb.saturating_mul(1_048_576) / 4,
            std::time::Duration::from_secs(config.result_cache_minutes.saturating_mul(60)),
        )),
        jobs: Arc::new(portfolio::Jobs::default()),
        watches: Arc::new(watch::Scheduler::default()),
        archives: online::Archives::new(online::Bases::default())?,
        sessions: admin::Sessions::default(),
        cipher,
        key_source: std::sync::Mutex::new(key_source),
        credentials_error: std::sync::Mutex::new(credentials_error),
    });
    watch::spawn(state.clone());
    tracing::info!(
        "watches run between {}:00 and {}:00 server time (ANTERIA_WATCH_HOURS)",
        config.watch_hours.0,
        config.watch_hours.1
    );

    // The services' last answers, for the admin Services page, kept across restarts.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                let st = state.sources.ops.status();
                health::note_ops(st.last_ok, st.last_error.clone());
                if let Err(e) = health::save(&state.db).await {
                    tracing::warn!("could not save the services' last answers: {e:#}");
                }
            }
        });
    }

    // The local arXiv copy: resumes an unfinished harvest and brings the copy up to date daily.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10 * 60));
            loop {
                tick.tick().await;
                if state.sources.literature.arxiv_local().is_some()
                    && arxiv_local::due(&state.arxiv, db::now())
                {
                    arxiv_local::spawn(state.arxiv.clone(), state.sources.literature.arxiv_pace());
                }
            }
        });
    }

    if config.usage_retention_days > 0 {
        let days = config.usage_retention_days;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(6 * 3600));
            loop {
                tick.tick().await;
                match db.prune_usage(db::now() - days * 86_400).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("pruned {n} usage entries older than {days} days"),
                    Err(e) => tracing::warn!("usage pruning failed: {e:#}"),
                }
            }
        });
    }

    let _ = slot.set(app(state));
    tracing::info!("ready");
    server.await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! End-to-end tests against a mock OPS server.
    use super::*;
    use axum::response::IntoResponse;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::post,
        Json,
    };
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn mock_ops() -> String {
        let app = Router::new()
            .route(
                "/3.2/auth/accesstoken",
                post(|headers: axum::http::HeaderMap| async move {
                    use base64::Engine;
                    let good = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("k:s"));
                    if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(good.as_str()) {
                        Json(json!({"access_token": "tok", "expires_in": "1199"})).into_response()
                    } else {
                        (StatusCode::UNAUTHORIZED, "<error><code>401</code><message>ClientId is Invalid</message></error>").into_response()
                    }
                }),
            )
            .route(
                "/3.2/rest-services/published-data/search",
                get(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers.get("authorization").unwrap(), "Bearer tok");
                    (
                        [
                            ("X-Throttling-Control", "busy (retrieval=green:100, search=yellow:15, inpadoc=green:45, images=green:100, other=green:1000)"),
                            ("X-IndividualQuotaPerHour-Used", "12345"),
                            ("Content-Type", "application/json"),
                        ],
                        r#"{"ops:world-patent-data":{"@xmlns":"x","ops:biblio-search":{"@total-result-count":"2","ops:query":{"$":"ti=plastic"}}}}"#,
                    )
                }),
            )
            // Two families of a company spelled three ways (one of them only in another record).
            .route(
                "/3.2/rest-services/published-data/search/biblio",
                get(|| async {
                    let doc = |n: &str, applicants: &[&str]| json!({"exchange-document": {"@country": "EP", "@doc-number": n, "@kind": "A1", "@family-id": n,
                        "bibliographic-data": {
                            "publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": n, "kind": "A1", "date": "20200101"}},
                            "invention-title": {"$": "T", "@lang": "en"},
                            "parties": {"applicants": {"applicant": applicants.iter().enumerate().map(|(i, a)| json!({"@data-format": "epodoc", "@sequence": (i + 1).to_string(), "applicant-name": {"name": a}})).collect::<Vec<_>>()}}}}});
                    (
                        [
                            ("X-Throttling-Control", "busy (retrieval=green:100, search=yellow:15, inpadoc=green:45, images=green:100, other=green:1000)"),
                            ("Content-Type", "application/json"),
                        ],
                        json!({"ops:world-patent-data": {"ops:biblio-search": {"@total-result-count": "2", "ops:range": {"@begin": "1", "@end": "2"},
                            "ops:search-result": {"exchange-documents": [
                                doc("1", &["NORDWIND CHIPS SRL [IT]", "ACME INC [US]"]),
                                doc("2", &["NORDWINDCHIPS SRL", "NORDWIND-CHIPS S.R.L. [IT]"])]}}}})
                        .to_string(),
                    )
                }),
            )
            // Mimics the OPS gateway relaying a back-end failure with HTTP 200 when asked for JSON.
            .route(
                "/3.2/rest-services/register/search",
                get(|headers: axum::http::HeaderMap| async move {
                    if headers.get("accept").unwrap() == "application/json" {
                        "RESTEASY003515: Malformed parameters: application/json;.\nUnexpected response from remote server:\nGET http://backend/register/search resulted HTTP 400 Bad Request".into_response()
                    } else {
                        ([("Content-Type", "application/xml")], "<ops:register-search>ok</ops:register-search>").into_response()
                    }
                }),
            )
            .route(
                "/3.2/rest-services/classification/cpc/H01M10/05",
                get(|| async {
                    ([("Content-Type", "application/xml")], r#"<?xml version="1.0"?><ops:world-patent-data xmlns:ops="http://ops.epo.org" xmlns:cpc="http://www.epo.org/cpcexport"><ops:classification-scheme><ops:cpc><cpc:class-scheme><cpc:classification-item level="8" has-children="true"><cpc:classification-symbol>H01M10/05</cpc:classification-symbol><cpc:class-title><cpc:title-part><cpc:text>Accumulators with non-aqueous electrolyte (H01M10/39 takes precedence)</cpc:text></cpc:title-part></cpc:class-title><cpc:notes-and-warnings><cpc:note><cpc:note-paragraph>A note.</cpc:note-paragraph></cpc:note></cpc:notes-and-warnings></cpc:classification-item></cpc:class-scheme></ops:cpc></ops:classification-scheme></ops:world-patent-data>"#)
                }),
            )
            // A retired CPC group, as OPS relays it: HTTP 200 wrapping the back end's 404.
            .route(
                "/3.2/rest-services/classification/cpc/G06F11/9999",
                get(|| async {
                    r#"<?xml-stylesheet type='text/xsl' href='../style/cpc.xsl' ?>{"error":{"message":"Unexpected response from remote server: GET http://classification-web.internal.example/cpc/G06F11/9999 resulted HTTP 404 Not Found","details":{"original":{"code":404,"message":"Invalid or unknown class G06F11/9999"}}}}"#
                }),
            )
            .route(
                "/3.2/rest-services/classification/map/cpc/A01D2085/008/ipc",
                get(|| async { "Unexpected response from remote server:\nGET http://backend/map resulted HTTP 500" }),
            )
            // Claims of EP.1.B1 only.
            .route(
                "/3.2/rest-services/published-data/publication/docdb/claims",
                post(|body: String| async move {
                    if body.trim() == "EP.1.B1" {
                        Json(json!({"ops:world-patent-data": {"ftxt:fulltext-documents": {"ftxt:fulltext-document": {
                            "claims": {"@lang": "EN", "claim": {"claim-text": {"$": "1. A widget."}}}}}}})).into_response()
                    } else {
                        (StatusCode::NOT_FOUND, r#"<fault xmlns="http://ops.epo.org"><code>SERVER.EntityNotFound</code><message>No results found</message></fault>"#).into_response()
                    }
                }),
            )
            // EP9 at two stages, both citing US.1.A1; the B1 also cites US.2.B2.
            .route(
                "/3.2/rest-services/published-data/publication/epodoc/biblio",
                post(|| async {
                    let cit = |n: &str, by: &str| json!({"@cited-by": by, "patcit": {"document-id": [
                        {"@document-id-type": "docdb", "country": "US", "doc-number": n, "kind": "A1"}]}});
                    let doc = |kind: &str, cits: Vec<Value>| json!({"@country": "EP", "@doc-number": "9", "@kind": kind, "@family-id": "900",
                        "bibliographic-data": {
                            "publication-reference": {"document-id": {"@document-id-type": "docdb", "country": "EP", "doc-number": "9", "kind": kind}},
                            "references-cited": {"citation": cits}}});
                    Json(json!({"ops:world-patent-data": {"exchange-documents": {"exchange-document": [
                        doc("A1", vec![cit("1", "examiner")]),
                        doc("B1", vec![cit("1", "examiner"), cit("2", "applicant")])]}}}))
                }),
            )
            // A long description: 300 paragraphs of about 200 characters.
            .route(
                "/3.2/rest-services/published-data/publication/epodoc/description",
                post(|| async {
                    let p: Vec<Value> = (0..300).map(|i| json!({"$": format!("[{i:04}] {}", "text ".repeat(40))})).collect();
                    Json(json!({"ops:world-patent-data": {"ftxt:fulltext-documents": {"ftxt:fulltext-document": {"description": {"@lang": "EN", "p": p}}}}}))
                }),
            )
            // Two families: EP1 (members EP.1.A1, EP.1.B1, US.11.B2) and EP2 (one member); EP404 has none.
            .route(
                "/3.2/rest-services/family/publication/docdb/{number}",
                get(|axum::extract::Path(number): axum::extract::Path<String>| async move {
                    let id = |c: &str, n: &str, k: &str, d: &str| json!({"document-id": {"@document-id-type": "docdb", "country": c, "doc-number": n, "kind": k, "date": d}});
                    let member = |fid: &str, c: &str, n: &str, k: &str| json!({
                        "@family-id": fid,
                        "publication-reference": id(c, n, k, "20200101"),
                        "application-reference": id(c, &format!("{n}0"), "A", "20190101"),
                        "priority-claim": {"document-id": {"@document-id-type": "docdb", "country": "US", "doc-number": format!("P{fid}"), "kind": "A", "date": "20180101"}, "priority-active-indicator": "YES"}});
                    let members = match number.as_str() {
                        "EP.1.A1" => vec![member("100", "EP", "1", "A1"), member("100", "EP", "1", "B1"), member("100", "US", "11", "B2")],
                        "EP.2.A1" => vec![member("200", "EP", "2", "A1")],
                        // OPS announcing an inpadoc limit of 1 a minute, so the next request is paced.
                        "EP.3.A1" => {
                            let body = json!({"ops:world-patent-data": {"ops:patent-family": {"@total-result-count": "1",
                                "ops:family-member": [member("300", "EP", "3", "A1")]}}});
                            return ([("X-Throttling-Control", "busy (retrieval=green:100, search=green:15, inpadoc=green:1, images=green:100, other=green:1000)")],
                                Json(body)).into_response();
                        }
                        _ => return (StatusCode::NOT_FOUND, r#"<fault xmlns="http://ops.epo.org"><code>SERVER.EntityNotFound</code><message>No results found</message></fault>"#).into_response(),
                    };
                    let (c, rest) = number.split_once('.').unwrap_or(("", ""));
                    let (n, k) = rest.split_once('.').unwrap_or((rest, ""));
                    Json(json!({"ops:world-patent-data": {"ops:patent-family": {"@total-result-count": members.len().to_string(),
                        "ops:publication-reference": {"document-id": {"@document-id-type": "docdb", "country": c, "doc-number": n, "kind": k}},
                        "ops:family-member": members}}})).into_response()
                }),
            )
            // The legal events of EP.1.B1: renewed in DE, lapsed in FR.
            .route(
                "/3.2/rest-services/legal/publication/docdb",
                post(|| async {
                    let id = |c: &str, n: &str, k: &str| json!({"document-id": {"@document-id-type": "docdb", "country": c, "doc-number": n, "kind": k}});
                    let event = |code: &str, date: &str, country: &str, extra: (&str, &str, &str)| json!({
                        "@code": code, "@desc": "EVENT", "@infl": "-",
                        "ops:L007EP": {"$": date, "@desc": "Gazette DATE"},
                        "ops:L500EP": {"ops:L501EP": {"$": country, "@desc": "Ref Country Code"},
                            extra.0: {"$": extra.2, "@desc": extra.1}}});
                    Json(json!({"ops:world-patent-data": {"ops:patent-family": {"@legal": "true", "@total-result-count": "3",
                        "ops:publication-reference": id("EP", "1", "B1"),
                        "ops:family-member": {"@family-id": "100", "publication-reference": id("EP", "1", "B1"),
                            "application-reference": id("EP", "10", "A"),
                            "ops:legal": [
                                event("PGFP", "2026-10-10", "DE", ("ops:L503EP", "Year of Fee Payment", "08")),
                                event("PG25", "2024-07-05", "FR", ("ops:L510EP", "Free Format Text", "LAPSE BECAUSE OF NON-PAYMENT OF DUE FEES"))]}}}}))
                }),
            )
            .route(
                "/3.2/rest-services/legal/publication/epodoc",
                post(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        r#"<fault xmlns="http://ops.epo.org"><code>SERVER.EntityNotFound</code><message>No results found</message></fault>"#,
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/3.2")
    }

    async fn test_state() -> Arc<AppState> {
        test_state_with(|_| {}).await
    }

    async fn test_state_with(tweak: impl FnOnce(&mut config::Config)) -> Arc<AppState> {
        let base = mock_ops().await;
        let db = db::Db::open(":memory:").unwrap();
        account::apply_config(&db, None, "correct horse battery").await.unwrap();
        let titles_path = cpc_titles::tests::temp_path("titles");
        let arxiv_path = arxiv_local::tests::temp_path("state");
        let mut config = config::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            database_path: ":memory:".into(),
            cpc_titles_path: titles_path.display().to_string(),
            arxiv_index_path: arxiv_path.display().to_string(),
            ops_base_url: base.clone(),
            master_key: None,
            key_file: String::new(),
            admin_username: None,
            admin_password: None,
            cookie_secure: false,
            trust_proxy: false,
            allowed_origins: vec![],
            max_response_chars: 10_000,
            max_response_chars_ceiling: 40_000,
            result_cache_mb: 1,
            result_cache_minutes: 15,
            usage_retention_days: 0,
            watch_hours: (1, 6),
        };
        tweak(&mut config);
        Arc::new(AppState {
            config,
            db,
            sources: sources::Sources::new(
                ops::OpsClient::new(
                    base,
                    Some(ops::Credentials {
                        consumer_key: "k".into(),
                        consumer_secret: "s".into(),
                    }),
                )
                .unwrap(),
                sources::Bases::default(),
            )
            .unwrap(),
            titles: Arc::new(cpc_titles::TitleIndex::open(&titles_path)),
            // Nothing listens on port 9: a test never harvests from arXiv.
            arxiv: Arc::new(
                arxiv_local::ArxivIndex::open(&arxiv_path).with_base("http://127.0.0.1:9/oai"),
            ),
            limiter: mcp::RateLimiter::default(),
            log_levels: mcp::LogLevels::default(),
            results: Arc::new(cache::ResultCache::new(
                1_048_576,
                std::time::Duration::from_secs(900),
            )),
            families: cache::FamilyMemo::new(10_000, std::time::Duration::from_secs(900)),
            searches: Arc::new(cache::SearchCache::new(
                1_048_576,
                std::time::Duration::from_secs(900),
            )),
            jobs: Arc::new(portfolio::Jobs::default()),
            watches: Arc::new(watch::Scheduler::default()),
            archives: online::Archives::new(online::Bases::default()).unwrap(),
            sessions: admin::Sessions::default(),
            cipher: secrets::Cipher::from_bytes([9u8; 32]),
            key_source: std::sync::Mutex::new(secrets::KeySource::Env),
            credentials_error: std::sync::Mutex::new(None),
        })
    }

    async fn rpc(state: &Arc<AppState>, key: Option<&str>, body: Value) -> (StatusCode, Value) {
        rpc_with(state, key, body, &[]).await
    }

    async fn rpc_with(
        state: &Arc<AppState>,
        key: Option<&str>,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut req = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        if let Some(k) = key {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        let resp = app(state.clone())
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, rpc_reply(&bytes))
    }

    /// The JSON-RPC message a response carries: the body itself, or the last event of a stream.
    fn rpc_reply(bytes: &[u8]) -> Value {
        if let Ok(v) = serde_json::from_slice(bytes) {
            return v;
        }
        let text = String::from_utf8_lossy(bytes);
        text.lines()
            .rev()
            .filter_map(|l| l.strip_prefix("data:"))
            .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
            .unwrap_or(Value::Null)
    }

    async fn make_user(state: &Arc<AppState>, tools: &[&str], daily: Option<i64>) -> String {
        let (key, prefix) = mcp::generate_key();
        state
            .db
            .create_user_with_token(
                db::UserFields {
                    name: format!("u-{prefix}"),
                    email: None,
                    notes: None,
                    enabled: true,
                    is_admin: false,
                    mfa_required: false,
                    allowed_services: None,
                    trusted_only: false,
                    allowed_tools: tools.iter().map(|s| s.to_string()).collect(),
                    rate_per_minute: None,
                    daily_requests: daily,
                    daily_bytes: None,
                    max_response_chars: None,
                },
                mcp::hash_key(&key),
                prefix,
            )
            .await
            .unwrap();
        key
    }

    /// `key`, after its client asked for warnings only: its calls send no progress messages, so a
    /// call that would wait longer than `ops::MAX_HOLD` is refused at once.
    async fn quiet(state: &Arc<AppState>, key: String) -> String {
        let (_, r) = rpc(
            state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":0,"method":"logging/setLevel","params":{"level":"warning"}}),
        )
        .await;
        assert_eq!(r["result"], json!({}), "{r}");
        key
    }

    /// A key allowed one call a minute, which it made 59.2 s ago: its next call waits ~0.8 s.
    async fn key_waiting_for_its_rate_limit(state: &Arc<AppState>) -> String {
        let key = make_user(state, &["published_search"], None).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let fields = db::UserFields {
            name: user.name.clone(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_required: false,
            allowed_services: None,
            trusted_only: false,
            allowed_tools: user.allowed_tools.clone(),
            rate_per_minute: Some(1),
            daily_requests: None,
            daily_bytes: None,
            max_response_chars: None,
        };
        state.db.update_user(user.id, fields).await.unwrap();
        let ago = std::time::Instant::now()
            .checked_sub(Duration::from_millis(59_200))
            .expect("uptime above 60 s");
        state.limiter.record(user.id, ago);
        key
    }

    async fn call_search(
        state: &Arc<AppState>,
        key: &str,
        id: i64,
        meta: Value,
        accept: &str,
    ) -> (String, String) {
        let body = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic"},"_meta":meta}});
        let req = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", accept)
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        let content_type = resp.headers()["content-type"].to_str().unwrap().to_string();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (content_type, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_waiting_call_streams_its_progress() {
        let state = test_state().await;
        const BOTH: &str = "application/json, text/event-stream";

        // With a progress token: progress notifications, then the result.
        let key = key_waiting_for_its_rate_limit(&state).await;
        let (content_type, body) =
            call_search(&state, &key, 7, json!({"progressToken": "p1"}), BOTH).await;
        assert_eq!(content_type, "text/event-stream");
        let events: Vec<Value> = body
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        let (last, notes) = events.split_last().unwrap();
        assert_eq!(notes[0]["method"], "notifications/progress", "{body}");
        assert_eq!(notes[0]["params"]["progressToken"], "p1");
        assert!(
            notes[0]["params"]["message"].as_str().unwrap().contains("1 calls per minute"),
            "{body}"
        );
        assert_eq!(
            (last["id"].clone(), last["result"]["isError"].clone()),
            (json!(7), json!(false)),
            "{body}"
        );

        // Without one: logging messages at level info.
        let key = key_waiting_for_its_rate_limit(&state).await;
        let (_, set) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":8,"method":"logging/setLevel","params":{"level":"info"}}),
        )
        .await;
        assert_eq!(set["result"], json!({}));
        let (_, body) = call_search(&state, &key, 9, json!({}), BOTH).await;
        assert!(
            body.contains(r#""method":"notifications/message""#)
                && body.contains(r#""level":"info""#),
            "{body}"
        );

        // A client that wants no messages gets plain JSON once the wait is over.
        let key = quiet(&state, key_waiting_for_its_rate_limit(&state).await).await;
        let (content_type, body) = call_search(&state, &key, 10, json!({}), BOTH).await;
        assert_eq!(content_type, "application/json");
        assert!(body.contains(r#""isError":false"#), "{body}");

        // Streamable HTTP clients must accept both media types.
        let req = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(json!({"jsonrpc":"2.0","id":11,"method":"ping"}).to_string()))
            .unwrap();
        assert_eq!(
            app(state.clone()).oneshot(req).await.unwrap().status(),
            StatusCode::NOT_ACCEPTABLE
        );
    }

    #[tokio::test]
    async fn newer_protocol_versions_are_served() {
        let state = test_state().await;
        let key = make_user(
            &state,
            &["published_search", "published_retrieve", "cpc_title_search"],
            None,
        )
        .await;

        // 2025-11-25 still starts with initialize.
        let (_, init) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25", "{init}");
        assert_eq!(init["result"]["serverInfo"]["name"], "anteria");

        // 2026-07-28 has no initialize: each request names its version and client.
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        let headers = |method| [("mcp-protocol-version", "2026-07-28"), ("mcp-method", method)];
        let (status, found) = rpc_with(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":2,"method":"server/discover","params":{"_meta":meta}}),
            &headers("server/discover"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{found}");
        assert!(
            found["result"]["supportedVersions"]
                .as_array()
                .is_some_and(|v| v.contains(&json!("2026-07-28"))),
            "{found}"
        );
        let (_, list) = rpc_with(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":meta}}),
            &headers("tools/list"),
        )
        .await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"published_search"), "{list}");
        assert_eq!(list["result"]["resultType"], "complete", "{list}");

        // Results say they are complete (SEP-2322), as this version requires.
        let mut call_headers = headers("tools/call").to_vec();
        call_headers.push(("mcp-name", "cpc_title_search"));
        let (_, call) = rpc_with(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"cpc_title_search","arguments":{"query":"battery"},"_meta":meta}}),
            &call_headers,
        )
        .await;
        assert_eq!(call["result"]["resultType"], "complete", "{call}");
        let mut prompt_headers = headers("prompts/get").to_vec();
        prompt_headers.push(("mcp-name", "sample_search"));
        let (_, prompt) = rpc_with(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":5,"method":"prompts/get",
            "params":{"name":"sample_search","arguments":{"description":"a lithium battery cathode"},"_meta":meta}}),
            &prompt_headers,
        )
        .await;
        assert_eq!(prompt["result"]["resultType"], "complete", "{prompt}");

        // Clients on earlier versions do not get the field.
        let (_, old) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"cpc_title_search","arguments":{"query":"battery"}}}),
        )
        .await;
        assert!(old["result"].get("resultType").is_none(), "{old}");
    }

    #[tokio::test]
    async fn a_client_that_goes_away_gives_up_its_call() {
        let state = test_state().await;
        let key = key_waiting_for_its_rate_limit(&state).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic"},"_meta":{"progressToken":"p"}}});
        let req = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        assert_eq!(resp.headers()["x-accel-buffering"], "no");
        // Read the first progress message, then hang up before the slot frees (~0.8 s in).
        let mut body = resp.into_body();
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert!(String::from_utf8_lossy(&frame).contains("notifications/progress"), "{frame:?}");
        drop(body);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        // The call never ran: nothing logged, and the slot is still free for the next call.
        assert_eq!(state.db.user_usage_since(user.id, 0).await.unwrap().requests, 0);
        assert_eq!(state.sources.ops.status().requests, 0);
    }

    #[tokio::test]
    async fn a_call_cancelled_while_it_runs_counts() {
        let state = test_state().await;
        let key = make_user(&state, &["published_search"], None).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let tool = tools::find("published_search").unwrap();
        let args = json!({"query": "ti=plastic"}).as_object().cloned().unwrap();
        // Hold the call at OPS: its search slots are all taken, the next one free in a while.
        let past = std::time::Instant::now()
            .checked_sub(Duration::from_millis(50_000))
            .expect("uptime above 60 s");
        state.sources.ops.fill_pacing("search", past);
        let call = mcp::call_tool(&state, &user, tool, args);
        assert!(tokio::time::timeout(Duration::from_millis(300), call).await.is_err());
        for _ in 0..50 {
            if state.db.quota_usage_today(user.id).await.unwrap().requests > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.db.quota_usage_today(user.id).await.unwrap().requests, 1);
        let rows = state.db.recent_usage(Some(user.id), 5).await.unwrap();
        assert_eq!(rows[0].detail.as_deref(), Some("cancelled by the client"));
    }

    #[tokio::test]
    async fn a_skipped_watch_run_leaves_nothing_unread() {
        let state = test_state().await;
        let key = make_user(&state, &["watch", "published_search"], None).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let id = state
            .db
            .create_watch(db::NewWatch {
                user_id: user.id,
                name: "w".into(),
                query: Some("ti=plastic".into()),
                numbers: vec![],
                format: "epodoc".into(),
                frequency: "weekly".into(),
                next_run_at: 0,
            })
            .await
            .unwrap();
        // The last complete run was 60 days ago, and a failed one yesterday.
        let day = 86_400;
        let earlier = |days: i64, error: Option<&str>| db::WatchRun {
            started_at: db::now() - days * day,
            next_run_at: 0,
            snapshot: Some(r#"{"seen":{}}"#.into()),
            changes: vec![],
            requests: 0,
            error: error.map(str::to_string),
            note: None,
        };
        state.db.finish_watch_run(id, earlier(60, None)).await.unwrap();
        state.db.finish_watch_run(id, earlier(1, Some("skipped"))).await.unwrap();
        watch::run(&state, id).await;
        let w = state.db.watch(id).await.unwrap().unwrap();
        assert_eq!(w.last_error, None);
        let from = chrono::DateTime::from_timestamp(db::now() - 74 * day, 0).unwrap();
        let snapshot = w.snapshot.unwrap();
        assert!(snapshot.contains(&format!("pd>={}", from.format("%Y%m%d"))), "{snapshot}");
        assert_eq!(w.complete_at, w.last_run_at);
    }

    #[tokio::test]
    async fn arguments_formats_guides_and_structured_results() {
        let state = test_state().await;
        // A missing key gets the bare challenge; a wrong one says the token is invalid (RFC 6750).
        let challenge = |key: Option<&'static str>| {
            let state = state.clone();
            async move {
                let mut req = Request::post("/mcp").header("content-type", "application/json");
                if let Some(k) = key {
                    req = req.header("authorization", format!("Bearer {k}"));
                }
                let resp = app(state).oneshot(req.body(Body::from("{}")).unwrap()).await.unwrap();
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
                resp.headers()["www-authenticate"].to_str().unwrap().to_string()
            }
        };
        assert_eq!(challenge(None).await, r#"Bearer realm="anteria""#);
        assert_eq!(
            challenge(Some("anteria_wrong")).await,
            r#"Bearer realm="anteria", error="invalid_token""#
        );

        let key = make_user(&state, &["legal", "number_convert"], None).await;
        let (_, list) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        let tool = |n: &str| tools.iter().find(|t| t["name"] == n).cloned().unwrap_or(Value::Null);
        assert_eq!(tool("legal")["outputSchema"]["type"], "object", "{list}");
        assert!(tool("read_guide").is_object(), "read_guide comes with any tool");

        let call = |args: Value, name: &'static str| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let body = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name": name, "arguments": args}});
                rpc(&state, Some(&key), body).await.1["result"].clone()
            }
        };
        // The guides as a tool, with the same JSON as structured content.
        let r = call(json!({"name": "cql"}), "read_guide").await;
        assert_eq!(r["isError"], false, "{r}");
        assert!(r["structuredContent"]["text"].as_str().unwrap().starts_with("# CQL"), "{r}");
        assert_eq!(r["structuredContent"]["uri"], "anteria://guides/cql");
        let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, r["structuredContent"]);
        let r = call(json!({}), "read_guide").await;
        assert_eq!(r["structuredContent"]["guides"][1]["name"], "glossary", "{r}");
        let r = call(json!({"name": "nope"}), "read_guide").await;
        assert!(
            r["isError"] == true
                && r["content"][0]["text"].as_str().unwrap().contains("cql, glossary"),
            "{r}"
        );

        // A misspelt argument is refused, with the closest name, before any OPS request.
        let r = call(json!({"numbr": "EP1000000"}), "legal").await;
        let msg = r["content"][0]["text"].as_str().unwrap();
        assert!(
            r["isError"] == true && msg.contains("no argument 'numbr': did you mean 'number'?"),
            "{r}"
        );
        let r = call(json!({"number": "EP1000000", "zzz": 1}), "legal").await;
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("its arguments are: format, max_chars, number, numbers"),
            "{r}"
        );
        // A docdb number sent as epodoc is refused here (without 'format' it would be read as docdb).
        let r = call(json!({"number": "EP.1000000.B1", "format": "epodoc"}), "legal").await;
        assert!(r["content"][0]["text"].as_str().unwrap().contains("is in docdb format"), "{r}");
        assert_eq!(state.sources.ops.status().requests, 0, "nothing reached OPS");
    }

    #[tokio::test]
    async fn mcp_flow_with_permissions_and_limits() {
        let state = test_state().await;

        let (status, _) =
            rpc(&state, None, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            rpc(&state, Some("anteria_wrong"), json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
                .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let key = make_user(&state, &["published_search"], Some(1)).await;

        let (_, init) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

        let (status, _) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let (_, list) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        let names: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        // continue_result comes with any tool whose results can be cut, read_guide with any tool.
        assert_eq!(names, vec!["published_search", "continue_result", "read_guide"]);

        // The CQL guide is a resource.
        let (_, list) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":20,"method":"resources/list"}))
                .await;
        assert_eq!(list["result"]["resources"][0]["uri"], "anteria://guides/cql", "{list}");
        assert_eq!(list["result"]["resources"][0]["mimeType"], "text/markdown");
        let (_, read) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":21,"method":"resources/read","params":{"uri":"anteria://guides/cql"}}),
        )
        .await;
        assert!(
            read["result"]["contents"][0]["text"].as_str().unwrap().starts_with("# CQL"),
            "{read}"
        );
        let (_, missing) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":22,"method":"resources/read","params":{"uri":"anteria://guides/nope"}}),
        )
        .await;
        assert_eq!(missing["error"]["code"], -32002, "{missing}");

        // Allowed call: reaches the mock, JSON simplified, fair-use headers recorded.
        let (_, ok) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
        )
        .await;
        assert_eq!(ok["result"]["isError"], false, "{ok}");
        let text = ok["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(r#""query":"ti=plastic""#)
                && text.contains(r#""total":2"#)
                && !text.contains("ops:"),
            "{text}"
        );
        assert!(!text.contains("@xmlns"));
        let st = state.sources.ops.status();
        assert_eq!(st.throttling.unwrap().state, "busy");
        assert_eq!(st.hour_used, Some(12345));

        // Tool not granted.
        let (_, denied) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"legal","arguments":{"number":"EP1000000"}}}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        assert!(denied["result"]["content"][0]["text"].as_str().unwrap().contains("may not use"));

        // Daily limit of 1 call reached.
        let (_, limited) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
        )
        .await;
        assert!(limited["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Daily request limit"));

        let rows = state.db.recent_usage(None, 10).await.unwrap();
        let outcomes: Vec<_> = rows.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(outcomes, vec!["limited", "denied", "ok"]);
    }

    #[tokio::test]
    async fn clearing_the_activity_log_keeps_daily_limits() {
        let state = test_state().await;
        let key = make_user(&state, &["published_search"], Some(1)).await;
        let search = || {
            let state = state.clone();
            let key = key.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
                )
                .await;
                r["result"]["content"][0]["text"].as_str().unwrap().to_string()
            }
        };
        assert!(!search().await.contains("Daily request limit"));
        assert_eq!(state.sources.ops.status().requests, 1);

        let (cookie, csrf) = login(&state).await;
        let clear = |body: String| {
            app(state.clone()).oneshot(
                Request::post("/admin/activity/clear")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        assert_eq!(clear(String::new()).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(
            state.db.recent_usage(None, 10).await.unwrap().len(),
            1,
            "kept without a CSRF token"
        );
        let r = clear(format!("csrf={csrf}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()["location"], "/admin/activity?msg=cleared");

        // The log and counters are empty, what OPS said about fair use is kept, the clear is audited.
        assert!(state.db.recent_usage(None, 10).await.unwrap().is_empty());
        let st = state.sources.ops.status();
        assert_eq!((st.requests, st.bytes), (0, 0));
        assert!(st.counted_since.is_some() && st.throttling.is_some());
        let audit = state.db.recent_audit(1).await.unwrap();
        assert_eq!(
            (audit[0].action.as_str(), audit[0].detail.as_deref()),
            ("clear activity log", Some("1 calls"))
        );
        let html = body_text(
            app(state.clone())
                .oneshot(
                    Request::get("/admin/activity?msg=cleared")
                        .header("cookie", &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(html.contains("Log and statistics cleared"), "{html}");

        // The call made before the clear still counts against the daily limit.
        assert!(search().await.contains("Daily request limit"));
        assert_eq!(state.sources.ops.status().requests, 0);
    }

    #[tokio::test]
    async fn prompts_follow_tool_permissions() {
        let state = test_state().await;
        let key =
            make_user(&state, &["family", "legal", "published_search", "published_retrieve"], None)
                .await;

        let (_, init) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        )
        .await;
        assert!(init["result"]["capabilities"]["prompts"].is_object(), "{init}");

        let (_, list) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":2,"method":"prompts/list"})).await;
        let names: Vec<_> = list["result"]["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["sample_search"]);

        let (_, got) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":3,"method":"prompts/get",
            "params":{"name":"sample_search","arguments":{"description":"a widget"}}}),
        )
        .await;
        let msg = &got["result"]["messages"][0];
        assert_eq!(msg["role"], "user");
        let text = msg["content"]["text"].as_str().unwrap();
        assert!(text.contains("a widget") && !text.contains("published_fulltext"), "{text}");

        // Bad arguments are invalid params; missing tools hide the prompt from prompts/get too.
        let (_, missing) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":4,"method":"prompts/get",
            "params":{"name":"sample_search","arguments":{}}}),
        )
        .await;
        assert!(missing["error"]["message"].as_str().unwrap().contains("description"), "{missing}");
        let other = make_user(&state, &["family"], None).await;
        let (_, hidden) = rpc(
            &state,
            Some(&other),
            json!({"jsonrpc":"2.0","id":5,"method":"prompts/get",
            "params":{"name":"sample_search","arguments":{"description":"x"}}}),
        )
        .await;
        assert_eq!(hidden["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn a_call_refused_by_the_daily_limit_uses_no_rate_slot() {
        let state = test_state().await;
        let (key, prefix) = mcp::generate_key();
        let fields = db::UserFields {
            name: "rate-and-daily".into(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_required: false,
            allowed_services: None,
            trusted_only: false,
            allowed_tools: vec!["published_search".into()],
            rate_per_minute: Some(2),
            daily_requests: Some(1),
            daily_bytes: None,
            max_response_chars: None,
        };
        state.db.create_user_with_token(fields, mcp::hash_key(&key), prefix).await.unwrap();
        let mut texts = Vec::new();
        for id in 1..=3 {
            let (_, r) = rpc(
                &state,
                Some(&key),
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
            )
            .await;
            texts.push(r["result"]["content"][0]["text"].as_str().unwrap().to_string());
        }
        // Calls 2 and 3 are both refused by the daily limit; call 2 did not use the second slot.
        assert!(texts[1].contains("Daily request limit"), "{}", texts[1]);
        assert!(texts[2].contains("Daily request limit"), "{}", texts[2]);
    }

    #[tokio::test]
    async fn a_call_refused_by_the_account_rate_gives_back_the_key_slot() {
        let state = test_state().await;
        // An account allowed one call a minute, which it made 10 s ago (by another key).
        let key = quiet(&state, make_user(&state, &["published_search"], None).await).await;
        let mut user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let fields = db::UserFields {
            name: user.name.clone(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_required: false,
            allowed_services: None,
            trusted_only: false,
            allowed_tools: user.allowed_tools.clone(),
            rate_per_minute: Some(1),
            daily_requests: None,
            daily_bytes: None,
            max_response_chars: None,
        };
        state.db.update_user(user.id, fields).await.unwrap();
        user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let ago = std::time::Instant::now()
            .checked_sub(Duration::from_secs(10))
            .expect("uptime above 10 s");
        state.limiter.record(user.id, ago);
        // A key of that account with its own limit of five a minute.
        let fields = db::TokenFields {
            name: "paced".into(),
            enabled: true,
            rate_per_minute: Some(5),
            ..Default::default()
        };
        let (k, p) = mcp::generate_key();
        let tid = state.db.create_token(user.id, fields, mcp::hash_key(&k), p).await.unwrap();
        let k = quiet(&state, k).await;
        for id in 1..=3 {
            let (_, r) = rpc(
                &state,
                Some(&k),
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
            )
            .await;
            let text = r["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("for your account"), "{text}");
        }
        // None of the refused calls ran, so none uses one of the key's slots.
        assert_eq!(state.limiter.hits(-tid), 0);
    }

    #[tokio::test]
    async fn ops_errors_and_disabled_keys() {
        let state = test_state().await;
        let key = make_user(&state, &["legal"], None).await;
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"legal","arguments":{"number":"EP1"}}}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("SERVER.EntityNotFound"));

        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        state.db.set_enabled(user.id, false).await.unwrap();
        let (status, _) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn relayed_backend_errors() {
        let state = test_state().await;
        let key = make_user(&state, &["register_search", "classification_map"], None).await;
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"register_search","arguments":{"query":"ti=battery"}}}),
        )
        .await;
        assert_ne!(r["result"]["isError"], true, "{r}");
        assert!(
            r["result"]["content"][0]["text"].as_str().unwrap().contains("register-search>ok"),
            "{r}"
        );

        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"classification_map","arguments":{"symbol":"A01D2085/008"}}}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("OPS error 500") && !text.contains("http://backend"), "{r}");
    }

    /// Every page's inline scripts are allowed by the Content-Security-Policy it is sent with
    /// (by hash), and it has no inline event handlers, which the policy would block.
    fn assert_csp_allows_the_page(path: &str, headers: &axum::http::HeaderMap, html: &str) {
        use base64::Engine;
        use sha2::Digest;
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(
            csp.contains("frame-ancestors 'none'") && csp.contains("object-src 'none'"),
            "{csp}"
        );
        let script_src = csp.split(';').find(|d| d.trim().starts_with("script-src")).unwrap();
        assert!(!script_src.contains("unsafe-inline"), "{script_src}");
        for chunk in html.split("<script>").skip(1) {
            let js = &chunk[..chunk.find("</script>").unwrap()];
            let h = base64::engine::general_purpose::STANDARD
                .encode(sha2::Sha256::digest(js.as_bytes()));
            assert!(
                script_src.contains(&format!("'sha256-{h}'")),
                "{path}: a script the policy does not allow"
            );
        }
        let handler =
            html.split(['<', '>']).skip(1).step_by(2).flat_map(|tag| tag.split_whitespace()).find(
                |a| {
                    a.strip_prefix("on").is_some_and(|r| {
                        r.split('=').next().is_some_and(|n| n.len() > 2 && r.contains('='))
                    })
                },
            );
        assert!(handler.is_none(), "{path}: inline handler {handler:?}");
    }

    #[tokio::test]
    async fn pages_carry_a_content_security_policy_that_allows_their_scripts() {
        let state = test_state().await;
        let (cookie, _) = login(&state).await;
        let id = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap().id;
        for path in [
            "/doc",
            "/doc/cql",
            "/admin/login",
            "/admin",
            "/admin/users/new",
            &format!("/admin/users/{id}"),
            "/admin/tokens/new",
            "/admin/services",
            "/admin/tools",
            "/admin/settings",
            "/admin/account",
        ] {
            // Signed in, apart from the sign-in page (which sends a session to the dashboard).
            let mut req = Request::get(path);
            if path != "/admin/login" {
                req = req.header("cookie", &cookie);
            }
            let r = app(state.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            let headers = r.headers().clone();
            assert!(!headers.contains_key("strict-transport-security"), "not over HTTPS");
            assert_csp_allows_the_page(path, &headers, &body_text(r).await);
        }
        let https = test_state_with(|c| c.cookie_secure = true).await;
        let r = app(https)
            .oneshot(Request::get("/admin/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.headers()["strict-transport-security"], "max-age=31536000");
    }

    #[tokio::test]
    async fn admin_requires_login_and_csrf() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);

        let r = send(Request::get("/admin/users").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()["location"], "/admin/login");

        let r = send(
            Request::post("/admin/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("username=admin&password=nope"))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let r = send(
            Request::post("/admin/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("username=admin&password=correct+horse+battery"))
                .unwrap(),
        )
        .await
        .unwrap();
        let cookie =
            r.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();

        let r = send(
            Request::get("/admin/users/new").header("cookie", &cookie).body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html =
            String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        let csrf = html
            .split(r#"name="csrf" value=""#)
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();

        // Missing CSRF token is rejected.
        let r = send(
            Request::post("/admin/users")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("name=bob"))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let r = send(
            Request::post("/admin/users")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "csrf={csrf}&name=bob&enabled=on&services_all=on&tool.cpc_search=on&daily_mb=5"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html =
            String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        let link = html
            .split(r#"<div class="key">"#)
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_string();
        assert!(link.contains("/admin/welcome/"), "{link}");

        let user = state
            .db
            .users_with_usage(0)
            .await
            .unwrap()
            .into_iter()
            .find(|(u, _)| u.name == "bob")
            .unwrap()
            .0;
        assert_eq!(user.allowed_tools, vec!["cpc_search".to_string()]);
        assert_eq!(user.daily_bytes, Some(5 * 1_048_576));
        assert!(!user.has_password && !user.is_admin);

        for path in
            ["/admin", "/admin/users", "/admin/activity", &format!("/admin/users/{}", user.id)]
        {
            let r = send(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
        }
        assert_eq!(state.db.recent_audit(10).await.unwrap()[0].action, "create account");
    }

    async fn body_text(r: axum::response::Response) -> String {
        String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
    }

    /// Sign in and return (cookie, csrf token).
    async fn login(state: &Arc<AppState>) -> (String, String) {
        let r = app(state.clone())
            .oneshot(
                Request::post("/admin/login")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("username=admin&password=correct+horse+battery"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie =
            r.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();
        let r = app(state.clone())
            .oneshot(
                Request::get("/admin/settings")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = body_text(r).await;
        let csrf = html
            .split(r#"name="csrf" value=""#)
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        (cookie, csrf)
    }

    /// The dashboard counts the requests each call sent to each outside service, by account,
    /// token and tool. OPS's fair use is in its own service view, not on the overview. An account
    /// that is not an admin sees the same pages, limited to its own calls whatever it asks for.
    #[tokio::test]
    async fn dashboard_counts_service_requests_and_shows_members_only_their_calls() {
        let state = test_state().await;
        let key = make_user(&state, &["cpc_retrieve"], None).await;
        let other = make_user(&state, &["cpc_retrieve"], None).await;
        for k in [&key, &other] {
            let (_, r) = rpc(
                &state,
                Some(k),
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"cpc_retrieve","arguments":{"symbol":"H01M10/05"}}}),
            )
            .await;
            assert_eq!(r["result"]["isError"], false, "{r}");
        }
        // The meter writes when the call is over, from a task of its own.
        let all = db::UsageFilter::default();
        for _ in 0..100 {
            if state.db.service_totals(&all).await.unwrap().first().is_some_and(|r| r.calls == 2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let totals = state.db.service_totals(&all).await.unwrap();
        assert_eq!(totals.len(), 1, "{totals:?}");
        assert_eq!((totals[0].key.as_str(), totals[0].calls), ("epo_ops", 2));
        assert!(totals[0].requests >= 2 && totals[0].bytes > 0, "{totals:?}");
        let me = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let mine = db::UsageFilter { user_id: Some(me.id), ..Default::default() };
        assert_eq!(state.db.service_totals(&mine).await.unwrap()[0].calls, 1);
        let by_token = state.db.service_grouped(&all, db::Group::Token).await.unwrap();
        assert_eq!(by_token.len(), 2);

        let get = |path: String, cookie: String| {
            let state = state.clone();
            async move {
                let r = app(state)
                    .oneshot(
                        Request::get(&path).header("cookie", &cookie).body(Body::empty()).unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(r.status(), StatusCode::OK, "{path}");
                body_text(r).await
            }
        };
        let (admin, _) = login(&state).await;
        let html = get("/admin".into(), admin.clone()).await;
        assert!(
            html.contains("Tool calls") && !html.contains("Fair use"),
            "OPS is one service among others"
        );
        let html = get("/admin?tab=services".into(), admin.clone()).await;
        assert!(html.contains("/admin?tab=services&amp;service=epo%5Fops"), "{html}");
        let html = get("/admin?tab=services&service=epo_ops".into(), admin.clone()).await;
        assert!(
            html.contains("Fair use")
                && html.contains("By account")
                && html.contains("cpc_retrieve"),
            "{html}"
        );
        let html =
            get(format!("/admin?tab=tools&tool=cpc_retrieve&user={}", me.id), admin.clone()).await;
        assert!(
            html.contains("By token") && html.contains(&format!("account {}", me.name)),
            "{html}"
        );
        let live = get("/admin/dashboard/live?tab=services&service=epo_ops".into(), admin).await;
        assert!(live.contains("Fair use") && !live.contains("<script"), "{live}");

        // The account signs in: its dashboard has its own call only, whatever account it asks for.
        state
            .db
            .set_password(me.id, account::hash_password("ann long password").unwrap())
            .await
            .unwrap();
        let r = app(state.clone())
            .oneshot(
                Request::post("/admin/login")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("username={}&password=ann+long+password", me.name)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.headers()["location"], "/admin");
        let ann =
            r.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();
        let them = state.db.user_by_key_hash(mcp::hash_key(&other)).await.unwrap().unwrap();
        let theirs = state.db.token_choices(Some(them.id)).await.unwrap()[0].id;
        let html = get(
            format!("/admin?tab=services&service=epo_ops&user={}&token={theirs}", them.id),
            ann,
        )
        .await;
        assert!(html.contains("your account, all its tokens"), "{html}");
        assert!(!html.contains(&them.name) && !html.contains(r#"name="user""#), "{html}");
        assert!(html.contains("By token") && !html.contains("By account"), "{html}");
        assert!(html.contains(r#"<div class="v">1</div>"#), "one call: {html}");
    }

    #[tokio::test]
    async fn requests_are_paced_to_the_announced_limit() {
        let state = test_state().await;
        let key = quiet(&state, make_user(&state, &["published_search"], None).await).await;
        // The mock announces search=yellow:15, so this server allows itself 12 per minute. The
        // queries differ: a repeated one would be answered from the search cache.
        for i in 0..12 {
            let (_, r) = rpc(
                &state,
                Some(&key),
                json!({"jsonrpc":"2.0","id":i,"method":"tools/call",
                "params":{"name":"published_search","arguments":{"query":format!("ti=plastic{i}")}}}),
            )
            .await;
            assert_eq!(r["result"]["isError"], false, "call {i}: {r}");
        }
        // The 13th would have to wait about a minute: refused at once, without calling OPS, with
        // the wait as a field a script can read.
        let started = std::time::Instant::now();
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic13"}}}),
        )
        .await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("about 12 'search' requests per minute")
                && text.contains("Retry in about"),
            "{text}"
        );
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["service"], "search");
        assert!(v["retry_after"].as_u64().is_some_and(|s| (1..=61).contains(&s)), "{v}");
        assert_eq!(r["result"]["structuredContent"], v);
        assert_eq!(r["result"]["isError"], true);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(state.sources.ops.status().requests, 12);
        // A search repeated within the cache's time is answered without OPS, even now.
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic3"}}}),
        )
        .await;
        let v: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            (v["total"].clone(), v["total_counts"].clone()),
            (json!(2), json!("simple families")),
            "{v}"
        );
        assert!(v["from_cache"]["age_s"].is_u64(), "{v}");
        assert_eq!(state.sources.ops.status().requests, 12);
    }

    #[tokio::test]
    async fn portfolio_tools_end_to_end() {
        let state = test_state().await;
        let key = make_user(&state, &["portfolio_stats", "applicant_variants"], None).await;
        let call = |key: String, name: &'static str, args: Value| {
            let state = state.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}),
                )
                .await;
                let text =
                    r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
                (
                    r["result"]["isError"] == true,
                    serde_json::from_str::<Value>(&text).unwrap_or(json!(text)),
                )
            }
        };
        // Spellings that differ in spacing, punctuation or country are one variant.
        let (err, v) =
            call(key.clone(), "applicant_variants", json!({"name": "nordwind chips"})).await;
        assert!(!err, "{v}");
        assert_eq!(v["query"], "pa=\"nordwind chips\"");
        assert_eq!((v["total"].clone(), v["sample"].clone()), (json!(2), json!(2)));
        let first = &v["variants"][0];
        assert_eq!(
            (first["name"].clone(), first["sample_families"].clone(), first["countries"].clone()),
            (json!("NORDWIND CHIPS SRL"), json!(2), json!({"IT": 2})),
            "{v}"
        );
        assert_eq!(first["cql"], "pa=\"NORDWIND CHIPS SRL\"");
        assert_eq!(v["variants"][1]["name"], "ACME INC");
        let (err, _) =
            call(key.clone(), "applicant_variants", json!({"name": "a\" or pa=\"b"})).await;
        assert!(err, "quotes are refused");

        // A small query: one count, one page, done within the call.
        let (err, v) = call(key.clone(), "portfolio_stats", json!({"query": "pa=st"})).await;
        assert!(!err, "{v}");
        assert_eq!(
            (v["status"].clone(), v["total"].clone(), v["families"].clone()),
            (json!("done"), json!(2), json!(2)),
            "{v}"
        );
        assert_eq!(v["applicants"][0]["families"], 2);
        let job = v["job"].as_str().unwrap().to_string();
        // The result stays available to its user, and only to them.
        let (_, again) = call(key.clone(), "portfolio_stats", json!({"job": job})).await;
        assert_eq!(again["families"], 2);
        let other = make_user(&state, &["portfolio_stats"], None).await;
        let (err, v) = call(other.clone(), "portfolio_stats", json!({"job": job})).await;
        assert!(err && v.as_str().unwrap().contains("is unknown"), "{v}");
        // Neither a query nor a job: the caller's own jobs.
        let (err, v) = call(key.clone(), "portfolio_stats", json!({})).await;
        assert!(!err, "{v}");
        assert_eq!(
            (v["jobs"][0]["job"].clone(), v["jobs"][0]["status"].clone()),
            (json!(job), json!("done")),
            "{v}"
        );
        assert_eq!(v["jobs"][0]["query"], "pa=st");
        let (_, v) = call(other, "portfolio_stats", json!({})).await;
        assert_eq!(v["jobs"], json!([]), "{v}");
        let (err, _) = call(key.clone(), "portfolio_stats", json!({"cancel": true})).await;
        assert!(err, "'cancel' needs a job");
        // The job's two searches count as calls, with their data, for the account and the token;
        // the call that waited for it does not.
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let rows = state.db.recent_usage(Some(user.id), 50).await.unwrap();
        let job_rows: Vec<_> = rows.iter().filter(|r| r.outcome == "job").collect();
        assert_eq!(job_rows.len(), 2);
        assert_eq!(job_rows[0].detail.as_deref(), Some("waited for the job"));
        assert!(job_rows[0].bytes == 0 && job_rows[1].bytes > 0);
        let used = state.db.quota_usage_today(user.id).await.unwrap();
        assert_eq!(used.requests as usize, rows.len() - 2 + 2);
        assert!(used.bytes >= job_rows[1].bytes);
        let token = state.db.tokens_with_usage(user.id, 0).await.unwrap()[0].0.id;
        let by_token = state.db.token_quota_usage_today(token).await.unwrap();
        assert_eq!((by_token.requests, by_token.bytes), (used.requests, used.bytes));

        // With the day's calls used up, the job's result can still be fetched, and nothing started.
        let limited = db::TokenFields {
            name: "limited".into(),
            enabled: true,
            daily_requests: Some(1),
            ..Default::default()
        };
        assert!(state.db.update_token(user.id, token, limited).await.unwrap());
        let (err, v) = call(key.clone(), "portfolio_stats", json!({"job": job})).await;
        assert!(!err && v["families"] == 2, "{v}");
        let (err, v) = call(key.clone(), "portfolio_stats", json!({"query": "pa=st"})).await;
        assert!(err && v.as_str().unwrap().contains("Daily request limit"), "{v}");
    }

    #[tokio::test]
    async fn quota_status_shows_the_pacing_and_the_key() {
        let state = test_state().await;
        let key = make_user(&state, &["published_search", "quota_status"], Some(50)).await;
        let call = |name: &'static str, args: Value| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}),
                )
                .await;
                assert_eq!(r["result"]["isError"], false, "{r}");
                serde_json::from_str::<Value>(r["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap()
            }
        };
        call("published_search", json!({"query": "ti=plastic"})).await;
        let v = call("quota_status", json!({})).await;
        let search = &v["services"]["search"];
        // The mock reports search=yellow:15: a budget of 12, one used by the search above.
        assert_eq!(
            (
                search["per_minute"].clone(),
                search["used_last_minute"].clone(),
                search["free_now"].clone()
            ),
            (json!(12), json!(1), json!(11)),
            "{v}"
        );
        assert_eq!(
            (search["ops_light"].clone(), search["next_slot_s"].clone()),
            (json!("yellow"), json!(0))
        );
        assert_eq!(v["services"]["retrieval"]["used_last_minute"], 0);
        assert_eq!(v["ops_state"], "busy");
        assert_eq!(v["your_key"]["daily_requests"], 50);
        assert_eq!(v["your_key"]["used_today"]["requests"], 1, "{v}");
        assert!(v["your_key"].get("per_minute").is_none());
    }

    #[tokio::test]
    async fn fulltext_falls_back_to_a_family_member() {
        let state = test_state().await;
        let key = make_user(&state, &["published_fulltext"], None).await;
        let call = |args: Value| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"published_fulltext","arguments":args}}),
                )
                .await;
                (
                    r["result"]["isError"] == true,
                    r["result"]["content"][0]["text"].as_str().unwrap().to_string(),
                )
            }
        };
        // EP.1.A1 has no claims; its family (EP.1.A1, EP.1.B1, US.11.B2) gives those of the grant.
        let (err, text) =
            call(json!({"number": "EP.1.A1", "format": "docdb", "from_family": true})).await;
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (v["from_member"].clone(), v["asked_for"].clone()),
            (json!("EP.1.B1"), json!("EP.1.A1")),
            "{v}"
        );
        assert!(text.contains("1. A widget."), "{text}");
        // Without 'from_family', the number's own (missing) full text.
        let (err, _) = call(json!({"number": "EP.1.A1", "format": "docdb"})).await;
        assert!(err);
        // A family whose members have no full text either.
        let (err, text) =
            call(json!({"number": "EP.2.A1", "format": "docdb", "from_family": true})).await;
        assert!(err && text.contains("none of its members"), "{text}");
    }

    #[tokio::test]
    async fn citations_join_stages_and_search_the_citing_families() {
        let state = test_state().await;
        let key = make_user(&state, &["citations"], None).await;
        let call = |args: Value| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"citations","arguments":args}}),
                )
                .await;
                let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
                (
                    r["result"]["isError"] == true,
                    serde_json::from_str::<Value>(&text).unwrap_or(json!(text)),
                )
            }
        };
        let (err, v) = call(json!({"number": "EP9"})).await;
        assert!(!err, "{v}");
        let patents = v["cites"]["patents"].as_array().unwrap();
        assert_eq!(patents.len(), 2, "{v}");
        assert_eq!(
            (patents[0]["patent"].clone(), patents[0]["stages"].clone()),
            (json!("US.1.A1"), json!(["A1", "B1"]))
        );
        assert_eq!(v["cites"]["publications_read"], json!(["EP.9.A1", "EP.9.B1"]));
        // The mock answers every search with a total of 2 (and echoes a fixed query).
        assert_eq!(
            (v["cited_by"]["total"].clone(), v["cited_by"]["hits"].clone()),
            (json!(2), json!([])),
            "{v}"
        );
        assert_eq!(v["cited_by"]["total_counts"], "simple families");

        // A kind code still reads every stage: the citations are on the A1.
        let (err, v) =
            call(json!({"number": "EP.9.B1", "format": "docdb", "direction": "cites"})).await;
        assert!(!err, "{v}");
        assert_eq!(v["cites"]["publications_read"], json!(["EP.9.A1", "EP.9.B1"]), "{v}");
        assert_eq!(v["cites"]["patents"].as_array().unwrap().len(), 2);
        let (_, v) = call(json!({"number": "EP9", "direction": "cites"})).await;
        assert!(v.get("cited_by").is_none() && v.get("cites").is_some(), "{v}");
        let (_, v) = call(json!({"number": "EP9", "direction": "cited_by"})).await;
        assert!(
            v.get("cites").is_none() && v["cited_by"].get("from_cache").is_some(),
            "the same search again: {v}"
        );
        let (err, _) = call(json!({"number": "EP9", "direction": "cites", "range": "1-50"})).await;
        assert!(err, "'range' only pages citing families");
    }

    #[tokio::test]
    async fn count_only_returns_the_total_and_reuses_it() {
        let state = test_state().await;
        let key = make_user(&state, &["published_search"], None).await;
        let call = |args: Value| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"published_search","arguments":args}}),
                )
                .await;
                r["result"].clone()
            }
        };
        let r = call(json!({"query": "ti=plastic", "count_only": true})).await;
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"query": "ti=plastic", "total": 2, "total_counts": "simple families"})
        );
        assert_eq!(state.sources.ops.status().requests, 1);
        // The total is kept: counting again, or after another page of the query, costs nothing.
        let r = call(json!({"query": "ti=plastic", "count_only": true})).await;
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["total"], 2);
        assert!(v.get("from_cache").is_some(), "{v}");
        assert_eq!(state.sources.ops.status().requests, 1);
        // Only the total: no range or constituents.
        let r = call(json!({"query": "ti=plastic", "count_only": true, "range": "1-10"})).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("'count_only' returns only the total"));
    }

    #[tokio::test]
    async fn cpc_title_search_tool() {
        let state = test_state().await;
        let key = make_user(&state, &["cpc_title_search"], None).await;
        let call = |args: Value| {
            let state = state.clone();
            let key = key.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"cpc_title_search","arguments":args}}),
                )
                .await;
                r["result"].clone()
            }
        };

        // Before an index is loaded the tool says so, without touching OPS.
        let r = call(json!({"query": "remote test"})).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("not loaded"), "{r}");

        state.titles.load_zip(&cpc_titles::tests::sample_zip(), 1).unwrap();
        let r = call(json!({"query": "fault distributed", "within": "G06F", "limit": 3})).await;
        assert_eq!(r["isError"], false, "{r}");
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["results"][0]["symbol"], "G06F11/0709");

        let r = call(json!({"query": "fault", "limit": 99})).await;
        assert!(
            r["content"][0]["text"].as_str().unwrap().contains("'limit' must be 1 to 50"),
            "{r}"
        );
        let r = call(json!({"query": "fault", "within": "G06F%"})).await;
        assert!(r["content"][0]["text"].as_str().unwrap().contains("'within' must be"), "{r}");
    }

    #[tokio::test]
    async fn retired_cpc_symbols_are_explained() {
        let state = test_state().await;
        let key = make_user(&state, &["cpc_retrieve"], None).await;
        let call = || {
            rpc(
                &state,
                Some(&key),
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"cpc_retrieve","arguments":{"symbol":"G06F11/9999"}}}),
            )
        };
        // Without a title index: still a clean message, no internal host names.
        let (_, r) = call().await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(
            text.contains("'G06F11/9999' is not in the current CPC scheme")
                && !text.contains("internal.example"),
            "{text}"
        );
        // With the index: points to the nearest group that exists.
        state.titles.load_zip(&cpc_titles::tests::sample_zip(), 1).unwrap();
        let (_, r) = call().await;
        assert!(
            r["result"]["content"][0]["text"].as_str().unwrap().contains("Browse 'G06F11/00'"),
            "{r}"
        );
        assert!(state.sources.ops.status().last_error.is_none(), "a 404 is not a server problem");

        // Both requests are recorded for the dashboard, as one symbol.
        let rows = state.db.unknown_cpc_since(0, 10).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].symbol.as_str(), rows[0].hits), ("G06F11/9999", 2));
        assert_eq!(rows[0].nearest.as_deref(), Some("G06F11/00"));
        assert_eq!(rows[0].in_title_index, Some(false));
        assert!(rows[0].last_user_name.is_some());

        // The dashboard lists it, and it can be dismissed.
        let (cookie, csrf) = login(&state).await;
        let dashboard = || async {
            let r = app(state.clone())
                .oneshot(
                    Request::get("/admin").header("cookie", &cookie).body(Body::empty()).unwrap(),
                )
                .await
                .unwrap();
            body_text(r).await
        };
        let html = dashboard().await;
        assert!(html.contains("Retired CPC symbols") && html.contains("G06F11/9999"), "{html}");
        let r = app(state.clone())
            .oneshot(
                Request::post("/admin/unknown-cpc/dismiss")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("csrf={csrf}&symbol=G06F11%2F9999")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert!(state.db.unknown_cpc_since(0, 10).await.unwrap().is_empty());
        let html = dashboard().await;
        assert!(html.contains("No retired or unknown CPC symbols"), "{html}");
    }

    #[tokio::test]
    async fn cpc_retrieve_several_symbols_and_brief() {
        let state = test_state().await;
        let key = make_user(&state, &["cpc_retrieve"], None).await;
        let call = |args: Value| {
            let state = state.clone();
            let key = key.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"cpc_retrieve","arguments":args}}),
                )
                .await;
                r["result"].clone()
            }
        };
        // One call, two symbols: a good one and a retired one, each with its own outcome.
        let r = call(json!({"symbols": ["H01M10/05", "G06F11/9999"]})).await;
        assert_eq!(r["isError"], false, "{r}");
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["symbol"], "H01M10/05");
        assert_eq!(
            results[0]["items"][0]["title"],
            "Accumulators with non-aqueous electrolyte (H01M10/39 takes precedence)"
        );
        assert_eq!(results[0]["items"][0]["notes"], "A note.");
        assert!(
            results[1]["error"].as_str().unwrap().contains("not in the current CPC scheme"),
            "{v}"
        );
        // The call is logged as ok, with the failed symbol in the detail.
        let log = state.db.recent_usage(None, 1).await.unwrap();
        assert_eq!(
            (log[0].outcome.as_str(), log[0].detail.as_deref()),
            ("ok", Some("1 of 2 symbols failed: G06F11/9999 not in the current CPC scheme; 2 OPS requests, each counted as a call"))
        );
        // The retired symbol is recorded even though the call as a whole succeeded.
        let rows = state.db.unknown_cpc_since(0, 10).await.unwrap();
        assert_eq!(rows.iter().map(|r| r.symbol.as_str()).collect::<Vec<_>>(), ["G06F11/9999"]);

        // brief: no notes, no references in titles.
        let r = call(json!({"symbol": "H01M10/05", "brief": true})).await;
        assert!(
            state.db.recent_usage(None, 1).await.unwrap()[0].detail.is_none(),
            "nothing failed, nothing to note"
        );
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["items"][0]["title"], "Accumulators with non-aqueous electrolyte");
        assert!(v["items"][0].get("notes").is_none());

        // A bad 'brief' is refused before any OPS request, not once per symbol after it.
        let sent = state.sources.ops.status().requests;
        let r = call(json!({"symbols": ["H01M10/05", "H01M10/05"], "brief": "yes"})).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(
            r["content"][0]["text"].as_str().unwrap().contains("'brief' must be a boolean"),
            "{r}"
        );
        assert_eq!(
            state.sources.ops.status().requests,
            sent,
            "no OPS request for invalid arguments"
        );

        // A null 'symbols' (as many clients send for unset optional arguments) is a single-symbol call.
        let r = call(json!({"symbol": "H01M10/05", "symbols": null})).await;
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(v.get("results").is_none() && v["items"][0]["symbol"] == "H01M10/05", "{v}");

        for (args, why) in [
            (json!({"symbol": "H01M", "symbols": ["H01M"]}), "not both"),
            (json!({"symbols": []}), "1 to 20"),
            (json!({"symbols": "H01M"}), "must be an array"),
            (json!({"symbol": "H01M", "symbols": "H01M"}), "must be an array"),
            (json!({}), "is required"),
        ] {
            let r = call(args).await;
            assert!(r["content"][0]["text"].as_str().unwrap().contains(why), "{why}: {r}");
        }
    }

    #[tokio::test]
    async fn response_size_limits_per_server_and_user() {
        // The test server: default 10,000 characters, ceiling 40,000.
        let state = test_state().await;
        let key = make_user(&state, &["published_search", "number_convert"], None).await;
        let user_id = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap().id;
        let listed = |key: String| {
            let state = state.clone();
            async move {
                let (_, r) =
                    rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
                        .await;
                r["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        (
                            t["name"].as_str().unwrap().to_string(),
                            t["inputSchema"]["properties"].get("max_chars").cloned(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let search = |key: String, max: Value| {
            let state = state.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"published_search","arguments":{"query":"ti=plastic","max_chars":max}}}),
                )
                .await;
                (
                    r["result"]["isError"].as_bool().unwrap(),
                    r["result"]["content"][0]["text"].as_str().unwrap().to_string(),
                )
            }
        };

        // Without a user ceiling: the server's numbers, and only on tools whose results can be long.
        let tools = listed(key.clone()).await;
        let p = tools.iter().find(|t| t.0 == "published_search").unwrap().1.clone().unwrap();
        assert_eq!((p["default"].clone(), p["maximum"].clone()), (json!(10_000), json!(40_000)));
        assert!(tools.iter().find(|t| t.0 == "number_convert").unwrap().1.is_none());
        assert!(!search(key.clone(), json!(40_000)).await.0);

        // Over the ceiling: refused before any OPS request, and logged as an error.
        let sent = state.sources.ops.status().requests;
        let (err, text) = search(key.clone(), json!(40_001)).await;
        assert!(err && text.contains("from 5000 to 40000 for your key (default 10000)"), "{text}");
        assert_eq!(state.sources.ops.status().requests, sent);

        // The admin sets a lower ceiling for this user: below the server default, it lowers the default too.
        let (cookie, csrf) = login(&state).await;
        let save = |max: &str| {
            let body = format!(
                "csrf={csrf}&name=limited&enabled=on&services_all=on&tool.published_search=on&tool.number_convert=on&max_chars={max}"
            );
            app(state.clone()).oneshot(
                Request::post(format!("/admin/users/{user_id}"))
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let r = save("8000").await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state.db.get_user(user_id).await.unwrap().unwrap().max_response_chars,
            Some(8_000)
        );
        let audit = state.db.recent_audit(1).await.unwrap();
        assert!(
            audit[0].detail.as_deref().unwrap().contains("largest response server ceiling → 8000"),
            "{:?}",
            audit[0].detail
        );
        let p = listed(key.clone())
            .await
            .into_iter()
            .find(|t| t.0 == "published_search")
            .unwrap()
            .1
            .unwrap();
        assert_eq!((p["default"].clone(), p["maximum"].clone()), (json!(8_000), json!(8_000)));
        let (err, text) = search(key.clone(), json!(10_000)).await;
        assert!(err && text.contains("from 5000 to 8000 for your key (default 8000)"), "{text}");

        // Above the server ceiling, or below the floor: refused by the form, nothing saved.
        for bad in ["40001", "4999", "lots"] {
            let html = body_text(save(bad).await.unwrap()).await;
            assert!(
                html.contains("Largest response must be a number of characters from 5000 to 40000"),
                "{bad}"
            );
        }
        assert_eq!(
            state.db.get_user(user_id).await.unwrap().unwrap().max_response_chars,
            Some(8_000)
        );
        // Emptied: back to the server's ceiling.
        save("").await.unwrap();
        assert_eq!(state.db.get_user(user_id).await.unwrap().unwrap().max_response_chars, None);
    }

    #[tokio::test]
    async fn truncated_results_continue_from_the_cache() {
        let state = test_state().await;
        let key = make_user(&state, &["published_fulltext"], None).await;
        let other = make_user(&state, &["published_fulltext"], None).await;
        let call = |key: String, name: &'static str, args: Value| {
            let state = state.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}),
                )
                .await;
                let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
                (r["result"]["isError"].as_bool().unwrap(), text)
            }
        };
        let paragraphs = |v: &Value| -> Vec<String> {
            v["description"]["en"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap()[..6].to_string())
                .collect()
        };

        let (err, text) = call(
            key.clone(),
            "published_fulltext",
            json!({"number": "EP1000000", "part": "description"}),
        )
        .await;
        assert!(!err, "{text}");
        let sent = state.sources.ops.status().requests;
        let mut v: Value = serde_json::from_str(&text).unwrap();
        let mut seen = paragraphs(&v);
        let first_token = v["truncated"]["continuation"].as_str().unwrap().to_string();
        let mut parts = 1;
        while let Some(token) = v["truncated"]["continuation"].as_str().map(str::to_string) {
            // Another user cannot use it.
            let (err, msg) =
                call(other.clone(), "continue_result", json!({"continuation": token})).await;
            assert!(err && msg.contains("unknown or has expired"), "{msg}");
            let (err, text) = call(
                key.clone(),
                "continue_result",
                json!({"continuation": token, "max_chars": 10_000}),
            )
            .await;
            assert!(!err, "{text}");
            v = serde_json::from_str(&text).unwrap();
            seen.extend(paragraphs(&v));
            parts += 1;
        }
        assert_eq!(
            seen,
            (0..300).map(|i| format!("[{i:04}]")).collect::<Vec<_>>(),
            "every paragraph once, in order"
        );
        assert!(parts >= 6, "{parts} parts");
        assert_eq!(state.sources.ops.status().requests, sent, "continuations use no OPS request");
        // A part can be asked for again (e.g. after a lost response), with another size.
        let (err, text) = call(
            key.clone(),
            "continue_result",
            json!({"continuation": first_token, "max_chars": 40_000}),
        )
        .await;
        assert!(!err && serde_json::from_str::<Value>(&text).is_ok(), "{text}");
        // Logged under its own name, with no OPS data.
        let log = state.db.recent_usage(None, 1).await.unwrap();
        assert_eq!(
            (log[0].tool.as_str(), log[0].outcome.as_str(), log[0].bytes),
            ("continue_result", "ok", 0)
        );

        let (err, msg) =
            call(key.clone(), "continue_result", json!({"continuation": "c_nope"})).await;
        assert!(err && msg.contains("Repeat the original call"), "{msg}");
        let (err, msg) = call(key.clone(), "continue_result", json!({})).await;
        assert!(err && msg.contains("'continuation' is required"), "{msg}");

        // A user whose tools never get cut has no continue_result.
        let short = make_user(&state, &["number_convert"], None).await;
        let (_, list) =
            rpc(&state, Some(&short), json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        assert_eq!(
            list["result"]["tools"].as_array().unwrap().len(),
            2,
            "number_convert and read_guide"
        );
        let (err, msg) = call(short, "continue_result", json!({"continuation": first_token})).await;
        assert!(err && msg.contains("may not use 'continue_result'"), "{msg}");
    }

    #[tokio::test]
    async fn family_summaries_for_several_numbers() {
        let state = test_state().await;
        let key = make_user(&state, &["family"], None).await;
        let call = |args: Value| {
            let state = state.clone();
            let key = key.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"family","arguments":args}}),
                )
                .await;
                r["result"].clone()
            }
        };
        let sent = state.sources.ops.status().requests;
        // US.11.B2 is a member of EP.1.A1's family and EP.1 (no kind) one of its publications: no request for either.
        let r =
            call(json!({"numbers": ["EP.1.A1", "US.11.B2", "EP.2.A1", "EP.404.A1", "EP.1"], "format": "docdb"})).await;
        assert_eq!(r["isError"], false, "{r}");
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            v["results"][0],
            json!({"number": "EP.1.A1", "family_id": "100", "granted_as": ["EP.1.B1"],
            "summary": {"members": 3, "applications": 2, "granted_in": ["EP", "US"],
                "by_country": {"EP": {"A1": 1, "B1": 1}, "US": {"B2": 1}}},
            "priorities": [{"number": "US.P100.A", "date": "20180101"}]})
        );
        assert_eq!(
            v["results"][1],
            json!({"number": "US.11.B2", "family_id": "100", "same_family_as": "EP.1.A1",
            "granted_as": ["US.11.B2"]})
        );
        assert_eq!(v["results"][2]["summary"]["members"], 1);
        assert!(v["results"][3]["error"].as_str().is_some(), "{v}");
        assert_eq!(
            v["results"][4],
            json!({"number": "EP.1", "family_id": "100", "same_family_as": "EP.1.A1",
            "granted_as": ["EP.1.B1"]})
        );
        assert!(v["results"][0].get("ops:family-member").is_none());
        assert_eq!(
            state.sources.ops.status().requests - sent,
            3,
            "one request per distinct family, plus the failed one"
        );
        let log = state.db.recent_usage(None, 1).await.unwrap();
        assert_eq!(log[0].outcome, "ok");
        assert!(
            log[0].detail.as_deref().unwrap().starts_with("1 of 5 numbers failed: EP.404.A1"),
            "{:?}",
            log[0].detail
        );

        // Arguments are checked before any request.
        let sent = state.sources.ops.status().requests;
        for (args, why) in [
            (
                json!({"numbers": ["EP.1.A1"], "include": ["legal"]}),
                "'include' is not available with 'numbers'",
            ),
            (json!({"numbers": ["EP.1.A1", "EP,2"]}), "does not look like a single patent number"),
            (json!({"number": "EP.1.A1", "numbers": ["EP.1.A1"]}), "not both"),
            (json!({"numbers": []}), "1 to 20"),
            (json!({}), "'number' (or 'numbers') is required"),
        ] {
            let r = call(args).await;
            assert!(r["content"][0]["text"].as_str().unwrap().contains(why), "{why}: {r}");
        }
        assert_eq!(
            state.sources.ops.status().requests,
            sent,
            "no OPS request for invalid arguments"
        );
    }

    #[tokio::test]
    async fn family_and_legal_results_are_flat() {
        let state = test_state().await;
        let key = make_user(&state, &["family", "legal"], None).await;
        let call = |name: &str, args: Value| {
            let (state, key, name) = (state.clone(), key.clone(), name.to_string());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}),
                )
                .await;
                assert_eq!(r["result"]["isError"], false, "{r}");
                r["result"]["content"][0]["text"].as_str().unwrap().to_string()
            }
        };
        let text = call("family", json!({"number": "EP.1.A1", "format": "docdb"})).await;
        assert!(!text.contains("ops:"), "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (v["number"].clone(), v["family_id"].clone(), v["total"].clone()),
            (json!("EP.1.A1"), json!("100"), json!(3))
        );
        assert_eq!(v["granted_as"], json!(["EP.1.B1"]), "the grant of EP.1.A1's own application");
        assert_eq!(v["summary"]["granted_in"], json!(["EP", "US"]));
        assert_eq!(v["members"].as_array().unwrap().len(), 3);

        let text = call("legal", json!({"number": "EP.1.B1", "format": "docdb"})).await;
        assert!(!text.contains("ops:"), "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["number"], "EP.1.B1");
        assert!(v.get("summary").is_none(), "{v}");
        let m = &v["members"][0];
        assert_eq!(m["publication"], "EP.1.B1");
        assert_eq!(m["legal"].as_array().unwrap().len(), 2);
        assert_eq!(
            m["status"],
            json!({"renewed_in": ["DE"], "lapsed_in": ["FR"], "by_event": {
            "fee for year 8 paid 20261010": ["DE"], "lapsed 20240705: non-payment of due fees": ["FR"]}})
        );

        // With 'numbers': each number's members with their status, without the events.
        let text =
            call("legal", json!({"numbers": ["EP.1.B1", "EP.1.A1"], "format": "docdb"})).await;
        let v: Value = serde_json::from_str(&text).unwrap();
        let r = v["results"].as_array().unwrap();
        assert_eq!(r.len(), 2, "{v}");
        assert_eq!(
            (r[0]["number"].clone(), r[0]["family_id"].clone()),
            (json!("EP.1.B1"), json!("100"))
        );
        let m = &r[0]["members"][0];
        assert_eq!((m["publication"].clone(), m["events"].clone()), (json!("EP.1.B1"), json!(2)));
        assert_eq!(m["status"]["lapsed_in"], json!(["FR"]));
        assert!(m.get("legal").is_none() && v.get("not_tried").is_none(), "{v}");
    }

    #[tokio::test]
    async fn family_batches_remember_families_across_calls() {
        let state = test_state().await;
        let key = make_user(&state, &["family"], None).await;
        let other = make_user(&state, &["family"], None).await;
        let call = |key: String, args: Value| {
            let state = state.clone();
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"family","arguments":args}}),
                )
                .await;
                serde_json::from_str::<Value>(r["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap()
            }
        };
        call(key.clone(), json!({"numbers": ["EP.1.A1", "EP.2.A1"], "format": "docdb"})).await;
        let sent = state.sources.ops.status().requests;
        // US.11.B2 was a member of EP.1.A1's family: answered in full from the earlier call, and
        // EP.1.B1 (same family) points to it within this call.
        let v =
            call(key.clone(), json!({"numbers": ["US.11.B2", "EP.1.B1"], "format": "docdb"})).await;
        assert_eq!(state.sources.ops.status().requests, sent, "no OPS request: {v}");
        assert_eq!(
            v["results"][0],
            json!({"number": "US.11.B2", "family_id": "100", "same_family_as": "EP.1.A1",
            "from_earlier_call": true, "granted_as": ["US.11.B2"], "priorities": [{"number": "US.P100.A", "date": "20180101"}],
            "summary": {"members": 3, "applications": 2, "granted_in": ["EP", "US"],
                "by_country": {"EP": {"A1": 1, "B1": 1}, "US": {"B2": 1}}}})
        );
        assert_eq!(
            v["results"][1],
            json!({"number": "EP.1.B1", "family_id": "100", "same_family_as": "US.11.B2",
            "granted_as": ["EP.1.B1"]})
        );
        // Another user's earlier calls are not used.
        let v = call(other, json!({"numbers": ["US.11.B2"], "format": "docdb"})).await;
        assert_eq!(state.sources.ops.status().requests, sent + 1, "{v}");
        assert!(v["results"][0].get("from_earlier_call").is_none(), "{v}");
    }

    #[tokio::test]
    async fn a_batch_counts_each_request_and_stops_at_the_daily_limit() {
        let state = test_state().await;
        let key = quiet(&state, make_user(&state, &["family", "legal"], None).await).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let token = state.db.tokens_with_usage(user.id, 0).await.unwrap()[0].0.id;
        let limited = db::TokenFields {
            name: "limited".into(),
            enabled: true,
            daily_requests: Some(3),
            ..Default::default()
        };
        assert!(state.db.update_token(user.id, token, limited).await.unwrap());
        let call = |args: Value| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"family","arguments":args}}),
                )
                .await;
                let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
                serde_json::from_str::<Value>(&text).unwrap_or(json!(text))
            }
        };
        let used = || async { state.db.token_quota_usage_today(token).await.unwrap().requests };
        // A single number is one call.
        call(json!({"number": "EP.1.A1", "format": "docdb"})).await;
        assert_eq!(used().await, 1);

        // Two calls are left: US.11.B2 is in EP.1.A1's family and costs none, so EP.2.A1 is the
        // last one sent. No 'retry_after': the limit is not a matter of seconds.
        let sent = state.sources.ops.status().requests;
        let v = call(json!({"numbers": ["EP.1.A1", "US.11.B2", "EP.2.A1", "EP.404.A1", "EP.1.B1"],
            "format": "docdb"}))
        .await;
        assert_eq!(state.sources.ops.status().requests, sent + 2, "{v}");
        assert!(v["results"][2].get("error").is_none(), "{v}");
        let error = v["results"][3]["error"].as_str().unwrap();
        assert!(error.contains("Daily request limit of your key reached (3 calls"), "{v}");
        assert_eq!(v["not_tried"], json!(["EP.404.A1", "EP.1.B1"]));
        assert!(v.get("retry_after").is_none(), "{v}");
        assert_eq!(used().await, 3);
        let log = state.db.recent_token_usage(token, 1).await.unwrap();
        assert!(log[0].detail.as_deref().unwrap().contains("2 OPS requests"), "{log:?}");

        // The next call is refused, and counts for nothing.
        let v = call(json!({"number": "EP.2.A1", "format": "docdb"})).await;
        assert!(v.as_str().unwrap().contains("Daily request limit"), "{v}");
        assert_eq!(used().await, 3);
    }

    #[tokio::test]
    async fn family_batch_stops_with_retry_after_when_paced_too_long() {
        let state = test_state().await;
        let key = quiet(&state, make_user(&state, &["family"], None).await).await;
        // EP.3.A1's answer announces 1 inpadoc request a minute: EP.2.A1 would wait about 60 s,
        // longer than a batch waits, so the batch stops at once and says when to retry.
        let started = std::time::Instant::now();
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"family","arguments":{"numbers": ["EP.3.A1", "EP.2.A1", "EP.1.A1"], "format": "docdb"}}}),
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let v: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["results"][0]["summary"]["members"], 1, "{v}");
        assert!(
            v["results"][1]["error"].as_str().unwrap().contains("'inpadoc' requests per minute"),
            "{v}"
        );
        assert_eq!(v["results"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(v["not_tried"], json!(["EP.2.A1", "EP.1.A1"]));
        let wait = v["retry_after"].as_i64().unwrap();
        assert!((50..=60).contains(&wait), "{v}");
    }

    #[tokio::test]
    async fn user_form_tags_tools_for_the_grant_filters() {
        let state = test_state().await;
        let (cookie, _) = login(&state).await;
        let form = || async {
            let r = app(state.clone())
                .oneshot(
                    Request::get("/admin/users/new")
                        .header("cookie", &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            body_text(r).await
        };
        let html = form().await;
        assert!(
            html.contains("id=\"grant-filters\"") && html.contains("Non-patent literature"),
            "{html}"
        );
        let tag = r#"data-kind="literature" data-trust="untrusted" data-sends="content""#;
        assert!(html.contains(tag), "{html}");
        assert!(html.contains(r#"data-kind="local" data-trust="trusted" data-sends="no-content""#));
        for s in [&tools::OPENALEX, &tools::ARXIV, &tools::CROSSREF, &tools::CORE] {
            trust::set(
                &state.db,
                s,
                Some(trust::Trust { by: "admin".into(), at: 0, note: "x".into() }),
            )
            .await
            .unwrap();
        }
        let html = form().await;
        assert!(html.contains(r#"data-kind="literature" data-trust="trusted""#), "{html}");
        assert!(html.contains(r#"data-kind="patent" data-trust="untrusted""#));
    }

    #[tokio::test]
    async fn services_are_marked_trusted_in_admin_ui() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let post = |path: &'static str, body: String| {
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let doc = || async {
            body_text(
                app(state.clone())
                    .oneshot(Request::get("/doc").body(Body::empty()).unwrap())
                    .await
                    .unwrap(),
            )
            .await
        };
        let form =
            |note: &str| format!("csrf={csrf}&service=OpenAlex&note={}", note.replace(' ', "+"));

        let r = post("/admin/services/trust", "service=OpenAlex&note=x".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "no CSRF token");
        let r = post("/admin/services/trust", form("  ")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY, "a note is required");
        let r = post("/admin/services/trust", format!("csrf={csrf}&service=Nope&note=x"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY, "unknown service");
        assert_eq!(trust::load(&state.db).await.unwrap().count(), 0);
        assert!(doc().await.contains("0 of 10 services are marked"));

        let html = body_text(
            post("/admin/services/trust", form("Terms read 2026-11-28: no training."))
                .await
                .unwrap(),
        )
        .await;
        assert!(
            html.contains("OpenAlex is marked as trusted") && html.contains("Remove the mark"),
            "{html}"
        );
        let m = trust::load(&state.db).await.unwrap();
        assert_eq!(m.get(&tools::OPENALEX).unwrap().note, "Terms read 2026-11-28: no training.");
        let page = doc().await;
        assert!(
            page.contains("1 of 10 services are marked")
                && page.contains("Terms read 2026-11-28: no training.")
        );
        assert!(!page.contains(" by admin"), "no admin name on /doc");

        let html = body_text(
            post("/admin/services/untrust", format!("csrf={csrf}&service=OpenAlex")).await.unwrap(),
        )
        .await;
        assert!(html.contains("no longer marked as trusted"), "{html}");
        assert_eq!(trust::load(&state.db).await.unwrap().count(), 0);
        let audit: Vec<String> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert!(
            audit.contains(&"trust service".into()) && audit.contains(&"untrust service".into()),
            "{audit:?}"
        );
    }

    #[tokio::test]
    async fn contact_address_is_set_on_account_and_services_pages() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let post = |path: &'static str, body: String| {
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let get = |path: &'static str| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };
        let html = body_text(get("/admin/account").await.unwrap()).await;
        assert!(
            html.contains("Contact address for outside services") && html.contains("no address"),
            "{html}"
        );
        let html = body_text(get("/admin/services").await.unwrap()).await;
        assert!(html.contains("Request a key") && html.contains(" needs an address"), "{html}");
        assert!(
            html.contains("web_search")
                && html.contains("Hidden from every token until the key is set"),
            "{html}"
        );

        let r = post("/admin/account/contact", format!("csrf={csrf}&email=not+an+address"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body_text(
            post("/admin/account/contact", format!("csrf={csrf}&email=me%2Banteria%40example.org"))
                .await
                .unwrap(),
        )
        .await;
        assert!(html.contains("me+anteria@example.org is the contact address"), "{html}");
        assert_eq!(
            state.sources.literature.crossref_mailto(),
            None,
            "Crossref gets nothing until turned on"
        );

        let html = body_text(
            post("/admin/services/crossref/contact", format!("csrf={csrf}&email=&send=on"))
                .await
                .unwrap(),
        )
        .await;
        assert!(html.contains("Crossref requests carry mailto=me+anteria@example.org"), "{html}");
        assert_eq!(
            state.sources.literature.crossref_mailto().as_deref(),
            Some("me+anteria@example.org")
        );
        post(
            "/admin/services/crossref/contact",
            format!("csrf={csrf}&email=me%2Bcrossref%40example.org&send=on"),
        )
        .await
        .unwrap();
        assert_eq!(
            state.sources.literature.crossref_mailto().as_deref(),
            Some("me+crossref@example.org")
        );
        let html = body_text(get("/admin/services").await.unwrap()).await;
        assert!(
            html.contains("Request a key for me+anteria@example.org"),
            "OpenAlex uses the default: {html}"
        );
        post(
            "/admin/services/crossref/contact",
            format!("csrf={csrf}&email=me%2Bcrossref%40example.org"),
        )
        .await
        .unwrap();
        assert_eq!(state.sources.literature.crossref_mailto(), None, "turned off again");
        let audit: Vec<String> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert!(audit.contains(&"update contact address".into()), "{audit:?}");

        // Testing a key needs one.
        let r = post("/admin/services/uspto/test", format!("csrf={csrf}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn arxiv_is_searched_locally_when_switched_in_admin_ui() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let post = |path: &'static str, body: String| {
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let r = post("/admin/settings/arxiv-local", "enabled=on".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "no CSRF token");
        assert!(state.sources.literature.arxiv_local().is_none());

        // On with no copy yet: the download starts at once.
        let html = body_text(
            post("/admin/settings/arxiv-local", format!("csrf={csrf}&enabled=on")).await.unwrap(),
        )
        .await;
        assert!(state.sources.literature.arxiv_local().is_some());
        assert_eq!(
            state.db.get_setting(db::ARXIV_LOCAL).await.unwrap().unwrap().0,
            "on",
            "stored for restarts"
        );
        assert!(
            html.contains("The download of arXiv") && html.contains("Ask arXiv again"),
            "{html}"
        );
        assert!(state.arxiv.running());
        let html = body_text(
            post("/admin/settings/arxiv-local/update", format!("csrf={csrf}")).await.unwrap(),
        )
        .await;
        assert!(html.contains("already running"), "{html}");

        let html = body_text(
            post("/admin/settings/arxiv-local", format!("csrf={csrf}&enabled=off")).await.unwrap(),
        )
        .await;
        assert!(state.sources.literature.arxiv_local().is_none());
        assert_eq!(state.db.get_setting(db::ARXIV_LOCAL).await.unwrap().unwrap().0, "off");
        assert!(
            html.contains("queries are sent to arXiv") && html.contains("Search arXiv locally"),
            "{html}"
        );
        let r = post("/admin/settings/arxiv-local", format!("csrf={csrf}&enabled=maybe"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let audit: Vec<String> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert!(audit.contains(&"search arXiv locally".into()), "{audit:?}");
    }

    #[tokio::test]
    async fn query_log_is_switched_in_admin_ui() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let set = |body: String| {
            app(state.clone()).oneshot(
                Request::post("/admin/settings/query-log")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        assert!(!state.sources.ops.logging_requests());
        let r = set("enabled=on".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "no CSRF token");
        assert!(!state.sources.ops.logging_requests());

        let html = body_text(set(format!("csrf={csrf}&enabled=on")).await.unwrap()).await;
        assert!(state.sources.ops.logging_requests());
        assert_eq!(
            state.db.get_setting(db::LOG_QUERIES).await.unwrap().unwrap().0,
            "on",
            "stored for restarts"
        );
        assert!(html.contains("Query logging is on") && html.contains("Turn off"), "{html}");
        // Turning it on again changes nothing and is not audited twice.
        set(format!("csrf={csrf}&enabled=on")).await.unwrap();
        let r = set(format!("csrf={csrf}&enabled=maybe")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(state.sources.ops.logging_requests());

        let html = body_text(set(format!("csrf={csrf}&enabled=off")).await.unwrap()).await;
        assert!(!state.sources.ops.logging_requests());
        assert_eq!(state.db.get_setting(db::LOG_QUERIES).await.unwrap().unwrap().0, "off");
        assert!(html.contains("Query logging is off") && html.contains("Turn on"), "{html}");
        let audit: Vec<String> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert_eq!(
            audit.iter().filter(|a| a.starts_with("turn query logging")).count(),
            2,
            "{audit:?}"
        );
    }

    #[tokio::test]
    async fn cpc_titles_upload_in_admin_ui() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let upload = |file: Vec<u8>, csrf: String| {
            let mut body = Vec::new();
            body.extend_from_slice(
                format!("--XB\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{csrf}\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(b"--XB\r\nContent-Disposition: form-data; name=\"file\"; filename=\"CPCTitleList.zip\"\r\nContent-Type: application/zip\r\n\r\n");
            body.extend_from_slice(&file);
            body.extend_from_slice(b"\r\n--XB--\r\n");
            app(state.clone()).oneshot(
                Request::post("/admin/settings/cpc-titles/upload")
                    .header("cookie", &cookie)
                    .header("content-type", "multipart/form-data; boundary=XB")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        // A valid archive that is far too small for a real title list is refused.
        let html =
            body_text(upload(cpc_titles::tests::sample_zip(), csrf.clone()).await.unwrap()).await;
        assert!(html.contains("was not loaded") && html.contains("only 21 entries"), "{html}");
        assert!(state.titles.status().is_none());

        // Bodies above the app-wide 1 MB limit reach the handler (the route raises it): 2 MB of
        // junk is read and rejected as not being a ZIP, not cut off by the body limit.
        let html =
            body_text(upload(vec![b'x'; 2 * 1024 * 1024], csrf.clone()).await.unwrap()).await;
        assert!(html.contains("not a ZIP archive"), "{html}");

        // A wrong CSRF token is rejected before anything is read.
        let r = upload(cpc_titles::tests::sample_zip(), "nope".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        // The settings page shows the index state.
        let r = app(state.clone())
            .oneshot(
                Request::get("/admin/settings")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = body_text(r).await;
        assert!(html.contains("CPC title index") && html.contains("not loaded"), "{html}");

        // The dashboard has a refresh button and says when it was generated.
        let r = app(state.clone())
            .oneshot(Request::get("/admin").header("cookie", &cookie).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let html = body_text(r).await;
        assert!(html.contains("Refresh") && html.contains("updated "), "{html}");
        assert!(
            html.contains(r#"id="dash-live""#) && html.contains("/admin/dashboard/live"),
            "{html}"
        );

        // The page fetches its live part alone: the metrics, without the page around them.
        let r = app(state.clone())
            .oneshot(
                Request::get("/admin/dashboard/live")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["cache-control"], "no-store");
        let html = body_text(r).await;
        assert!(html.contains("Tool calls") && html.contains("Retired CPC symbols"), "{html}");
        assert!(
            !html.contains("<html") && !html.contains("<script") && !html.contains("Refresh"),
            "{html}"
        );

        // Signed out (or a server restart), it answers 401 rather than the sign-in page, so the
        // script stops instead of swapping a sign-in form into the dashboard.
        for cookie in [None, Some("anteria_session=nope")] {
            let mut req = Request::get("/admin/dashboard/live");
            if let Some(c) = cookie {
                req = req.header("cookie", c);
            }
            let r = app(state.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{cookie:?}");
        }
    }

    #[tokio::test]
    async fn tools_described_in_admin_ui() {
        let state = test_state().await;
        let (cookie, _) = login(&state).await;
        let key = make_user(&state, &["published_search", "published_retrieve"], None).await;
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"legal","arguments":{"number":"EP1000000"}}}),
        )
        .await;
        assert!(r.to_string().contains("not allowed") || r["result"]["isError"] == true, "{r}");
        let get = |path: &str| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };

        let r = get("/admin/tools").await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html = body_text(r).await;
        for t in tools::catalog().iter().chain(tools::companions()) {
            assert!(
                html.contains(&format!("href=\"/admin/tools/{}\"", t.name)),
                "{} missing",
                t.name
            );
        }
        assert!(html.contains(r#"href="/admin/tools" aria-current="page""#), "nav entry");

        let html = body_text(get("/admin/tools/published_retrieve").await.unwrap()).await;
        // The description as listed, its parameters with constraints, the prompts and the user allowed.
        assert!(html.contains("Quota: OPS 'retrieval'"), "{html}");
        assert!(html.contains("<code>numbers</code>") && html.contains("5000 to 40000"), "{html}");
        assert!(html.contains("/admin/tools/published_image"), "cross reference: {html}");
        assert!(html.contains("href=\"/admin/prompts/sample_search\""), "{html}");
        assert!(html.contains("tools/list"), "{html}");
        assert!(html.contains("received from OPS"), "an OPS tool shows the OPS data it received");

        // Only OPS data is metered, so a tool that never calls OPS shows no data figure.
        for name in ["web_search", "literature_search", "date_online_content", "cpc_title_search"] {
            let html = body_text(get(&format!("/admin/tools/{name}")).await.unwrap()).await;
            assert!(
                html.contains("Mean duration") && !html.contains("received from OPS"),
                "{name}: {html}"
            );
        }

        // The refused call shows up in the legal tool's usage, the user is listed as not allowed.
        let html = body_text(get("/admin/tools/legal").await.unwrap()).await;
        assert!(html.contains("Not allowed:") && html.contains("permission or limit"), "{html}");
        assert!(html.contains(r#"<div class="v warn">1</div>"#), "one refused call: {html}");

        assert!(body_text(get("/admin/tools/continue_result").await.unwrap())
            .await
            .contains("not granted directly"));
        assert_eq!(get("/admin/tools/nope").await.unwrap().status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn log_filter_has_a_default() {
        assert_eq!(log_filter(None).to_string(), "anteria=info,warn");
        assert_eq!(log_filter(Some("  ".into())).to_string(), "anteria=info,warn");
    }

    #[tokio::test]
    async fn a_tool_off_for_the_server_reaches_no_user_whatever_their_grants() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let key = make_user(&state, &["quota_status", "legal"], None).await;
        let user_id = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap().id;
        let listed = || {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let (_, r) =
                    rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
                        .await;
                r["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["name"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };
        let switch = |on: &str| {
            app(state.clone()).oneshot(
                Request::post("/admin/tools/legal/server")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("csrf={csrf}&on={on}&back=list")))
                    .unwrap(),
            )
        };
        let get = |path: String| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };
        assert!(listed().await.contains(&"legal".to_string()));

        let r = switch("0").await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()["location"], "/admin/tools#legal");
        assert_eq!(listed().await, vec!["quota_status", "read_guide"]);
        let (_, denied) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"legal","arguments":{"number":"EP1000000"}}}),
        )
        .await;
        assert!(
            denied["result"]["content"][0]["text"].as_str().unwrap().contains("may not use"),
            "{denied}"
        );
        // The grant is kept, shown greyed out on the user's form, and held back on the tool's page.
        assert_eq!(
            state.db.get_user(user_id).await.unwrap().unwrap().allowed_tools,
            vec!["quota_status", "legal"]
        );
        let html = body_text(get(format!("/admin/users/{user_id}")).await.unwrap()).await;
        assert!(
            html.contains("off on server") && html.contains(r#"type="hidden" name="tool.legal""#),
            "{html}"
        );
        let html = body_text(get("/admin/tools/legal".into()).await.unwrap()).await;
        assert!(html.contains("turned off for the server") && html.contains("held back"), "{html}");

        switch("1").await.unwrap();
        assert!(listed().await.contains(&"legal".to_string()), "turning it back on gives it back");
    }

    #[tokio::test]
    async fn watches_from_the_tool_to_the_admin_page() {
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let key = make_user(&state, &["watch", "legal"], None).await;
        let call = |args: Value| {
            let state = state.clone();
            let key = key.clone();
            async move {
                let (_, v) = rpc(
                    &state,
                    Some(&key),
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"watch","arguments":args}}),
                )
                .await;
                v["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string()
            }
        };
        let made =
            call(json!({"action":"create","name":"Grants","numbers":["EP1000000","EP1000000"]}))
                .await;
        assert!(made.contains("\"watch\":\"w1\"") && made.contains("[\"EP1000000\"]"), "{made}");
        // A query watch needs published_search, which this user may not use.
        let refused = call(json!({"action":"create","name":"Q","query":"pa=x"})).await;
        assert!(refused.contains("needs the published_search tool"), "{refused}");
        let listed = call(json!({})).await;
        assert!(listed.contains("Grants") && listed.contains("server time"), "{listed}");

        let get = |path: &str| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };
        let html = body_text(get("/admin/watches").await.unwrap()).await;
        assert!(
            html.contains("Grants") && html.contains("1 numbers") && html.contains("Run now"),
            "{html}"
        );
        let post = |path: String| {
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("csrf={csrf}")))
                    .unwrap(),
            )
        };
        let r = post("/admin/watches/1/run".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert!(state.db.watch(1).await.unwrap().unwrap().run_now);
        let r = post("/admin/watches/1/delete".into()).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert!(call(json!({"action":"list"})).await.contains("\"watches\":[]"));
    }

    #[tokio::test]
    async fn prompts_tailored_in_admin_ui() {
        use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let key = make_user(&state, &["published_search", "published_retrieve"], None).await;
        let user = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        let def = prompts::find("sample_search").unwrap();

        let post = |path: String, fields: Vec<(&str, String)>| {
            let body = fields
                .iter()
                .map(|(k, v)| format!("{k}={}", utf8_percent_encode(v, NON_ALPHANUMERIC)))
                .collect::<Vec<_>>()
                .join("&");
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let get = |path: String| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };
        let form = |action: &str, title: &str, description: &str, template: &str| {
            vec![
                ("csrf", csrf.clone()),
                ("action", action.to_string()),
                ("title", title.to_string()),
                ("description", description.to_string()),
                // As browsers send textarea content.
                ("template", template.replace('\n', "\r\n")),
            ]
        };
        let mcp_title = || async {
            let (_, list) =
                rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"prompts/list"}))
                    .await;
            list["result"]["prompts"][0]["title"].as_str().unwrap().to_string()
        };
        let mcp_text = || async {
            let (_, got) = rpc(
                &state,
                Some(&key),
                json!({"jsonrpc":"2.0","id":2,"method":"prompts/get",
                "params":{"name":"sample_search","arguments":{"description":"a widget"}}}),
            )
            .await;
            got["result"]["messages"][0]["content"]["text"].as_str().unwrap().to_string()
        };

        let html = body_text(get("/admin/prompts".into()).await.unwrap()).await;
        assert!(html.contains("sample_search") && html.contains("built-in"), "{html}");

        // Invalid template: refused with the line, nothing stored.
        let r = post("/admin/prompts/sample_search".into(), form("save", "T", "D", "ok\n{{nope}}"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body_text(r).await.contains("line 2: unknown variable"));
        // Preview: rendered with sample arguments, an unguarded optional tool is flagged, nothing stored.
        let r = post(
            "/admin/prompts/sample_search".into(),
            form("preview", "T", "D", "Look at {{description}} with published_fulltext"),
        )
        .await
        .unwrap();
        let html = body_text(r).await;
        assert!(
            html.contains("Look at A bicycle frame")
                && html.contains("mentions published_fulltext"),
            "{html}"
        );
        assert!(state.db.prompt_overrides(None).await.unwrap().is_empty());
        // Missing CSRF token.
        let mut no_csrf = form("save", "T", "D", "x");
        no_csrf.remove(0);
        assert_eq!(
            post("/admin/prompts/sample_search".into(), no_csrf).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // Server-wide version: the unchanged description is not stored, so it keeps following the default.
        let server_tpl = format!("{}\nServer extra.", def.template.trim_end());
        let r = post(
            "/admin/prompts/sample_search".into(),
            form("save", "Server PA", def.description, &server_tpl),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let stored = state.db.prompt_overrides(None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            (stored[0].title.as_deref(), stored[0].description.as_deref()),
            (Some("Server PA"), None)
        );
        assert_eq!(stored[0].template.as_deref(), Some(server_tpl.as_str()), "CRLF normalised");
        assert_eq!(mcp_title().await, "Server PA");
        assert!(mcp_text().await.ends_with("Server extra."));

        // The user's own version: only the template differs from the server-wide one.
        let upath = format!("/admin/users/{}/prompts/sample_search", user.id);
        let r = post(
            upath.clone(),
            form("save", "Server PA", def.description, "Mine: {{description}}"),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(mcp_text().await, "Mine: a widget");
        let html = body_text(get(format!("/admin/users/{}", user.id)).await.unwrap()).await;
        assert!(html.contains("own version"), "{html}");
        let html = body_text(get(upath.clone()).await.unwrap()).await;
        assert!(html.contains("Reset to server-wide version"), "{html}");

        // Resetting the server-wide version: the user keeps their text, the title is the default again.
        post("/admin/prompts/sample_search/reset".into(), vec![("csrf", csrf.clone())])
            .await
            .unwrap();
        assert_eq!(mcp_title().await, def.title);
        assert_eq!(mcp_text().await, "Mine: a widget");
        // Resetting the user's version: back to the built-in text.
        post(format!("{upath}/reset"), vec![("csrf", csrf.clone())]).await.unwrap();
        assert!(mcp_text().await.starts_with("Sample: a widget"));
        assert!(state.db.prompt_overrides(None).await.unwrap().is_empty());

        let actions: Vec<_> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert_eq!(
            &actions[..4],
            ["reset prompt", "reset prompt", "update prompt", "update prompt"]
        );

        // Deleting the user removes their versions.
        post(upath.clone(), form("save", "Gone", def.description, "x {{description}}"))
            .await
            .unwrap();
        state.db.delete_user(user.id).await.unwrap();
        assert!(state.db.prompt_overrides(None).await.unwrap().is_empty());
        assert_eq!(
            get("/admin/prompts/nope".into()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn resources_added_in_admin_ui() {
        use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
        let state = test_state().await;
        let (cookie, csrf) = login(&state).await;
        let key = make_user(&state, &["published_search"], None).await;
        let post = |path: &str, fields: Vec<(&str, &str)>| {
            let body = fields
                .iter()
                .map(|(k, v)| format!("{k}={}", utf8_percent_encode(v, NON_ALPHANUMERIC)))
                .collect::<Vec<_>>()
                .join("&");
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let get = |path: &str| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
        };
        let uris = || async {
            let (_, list) =
                rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"resources/list"}))
                    .await;
            list["result"]["resources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["uri"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let (state_r, key_r) = (&state, &key);
        let read = |uri: &'static str| async move {
            let req =
                json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":uri}});
            rpc(state_r, Some(key_r), req).await.1
        };
        let text = "# House style\r\n\r\nUse **epodoc** numbers.\r\n\r\n<script>x</script>";
        let new = |action: &'static str, name: &'static str| {
            vec![
                ("csrf", csrf.as_str()),
                ("action", action),
                ("name", name),
                ("title", "House style"),
                ("description", "How we write patent numbers"),
                ("text", text),
            ]
        };

        let html = body_text(get("/admin/resources").await.unwrap()).await;
        assert!(html.contains("anteria://guides/cql") && html.contains("None yet"), "{html}");
        // Bad and reserved names, missing CSRF: nothing stored.
        let r = post("/admin/resources", new("save", "Bad Name")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let r = post("/admin/resources", new("save", "cql")).await.unwrap();
        assert!(body_text(r).await.contains("is a built-in guide"));
        let mut no_csrf = new("save", "house");
        no_csrf.remove(0);
        assert_eq!(
            post("/admin/resources", no_csrf).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        // Preview renders the Markdown, escaped, and stores nothing.
        let html =
            body_text(post("/admin/resources", new("preview", "house")).await.unwrap()).await;
        assert!(
            html.contains("<strong>epodoc</strong>") && html.contains("&lt;script&gt;"),
            "{html}"
        );
        assert!(state.db.resources().await.unwrap().is_empty());

        // Created: listed after the built-in guide and readable, line breaks normalised.
        let r = post("/admin/resources", new("save", "house")).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin/resources/house?msg=created");
        assert_eq!(
            uris().await,
            ["anteria://guides/cql", "anteria://guides/glossary", "anteria://guides/house"]
        );
        let got = read("anteria://guides/house").await;
        assert_eq!(got["result"]["contents"][0]["text"], text.replace("\r\n", "\n"), "{got}");
        assert_eq!(got["result"]["contents"][0]["mimeType"], "text/markdown");
        assert_eq!(
            post("/admin/resources", new("save", "house")).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );

        // Edited: the name stays, the text changes.
        let edit = vec![
            ("csrf", csrf.as_str()),
            ("action", "save"),
            ("name", "other"),
            ("title", "House style"),
            ("description", "How we write patent numbers"),
            ("text", "# New"),
        ];
        assert_eq!(
            post("/admin/resources/house", edit).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(read("anteria://guides/house").await["result"]["contents"][0]["text"], "# New");
        assert_eq!(get("/admin/resources/nope").await.unwrap().status(), StatusCode::NOT_FOUND);

        // Deleted: gone from the list and unreadable.
        post("/admin/resources/house/delete", vec![("csrf", csrf.as_str())]).await.unwrap();
        assert_eq!(uris().await, ["anteria://guides/cql", "anteria://guides/glossary"]);
        assert_eq!(read("anteria://guides/house").await["error"]["code"], -32002);
        let actions: Vec<_> =
            state.db.recent_audit(3).await.unwrap().into_iter().map(|a| a.action).collect();
        assert_eq!(actions, ["delete resource", "update resource", "create resource"]);
    }

    #[tokio::test]
    async fn credentials_entered_in_admin_ui_are_encrypted_and_applied() {
        let state = test_state().await;
        state.sources.ops.set_credentials(None).await;
        let key = make_user(&state, &["published_search"], None).await;

        // Without credentials, tool calls explain what is missing.
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=x"}}}),
        )
        .await;
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("no OPS credentials"));

        let (cookie, csrf) = login(&state).await;
        let post_form = |path: &'static str, body: String| {
            app(state.clone()).oneshot(
                Request::post(path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        // Wrong secret: saved, but the test result reports the OPS rejection.
        let html = body_text(
            post_form(
                "/admin/services/ops",
                format!("csrf={csrf}&consumer_key=k&consumer_secret=bad"),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(html.contains("test failed") && html.contains("ClientId is Invalid"), "{html}");

        // Correct credentials: accepted and used immediately.
        let html = body_text(
            post_form(
                "/admin/services/ops",
                format!("csrf={csrf}&consumer_key=k&consumer_secret=s"),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(html.contains("accepted by OPS"), "{html}");
        assert!(!html.contains(r#"value="s""#), "secret must never be echoed back");

        let (raw, _) = state.db.get_setting(secrets::OPS_CREDENTIALS).await.unwrap().unwrap();
        assert!(raw.starts_with("v1:") && !raw.contains("\"consumer_secret\""));
        let (stored, _) =
            secrets::load_ops_credentials(&state.db, &state.cipher).await.unwrap().unwrap();
        assert_eq!(stored.consumer_secret, "s");

        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"published_search","arguments":{"query":"ti=plastic"}}}),
        )
        .await;
        assert_eq!(r["result"]["isError"], false, "{r}");

        // Missing CSRF is rejected; removal clears both storage and the running client.
        let r = post_form("/admin/services/ops/delete", String::new()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        post_form("/admin/services/ops/delete", format!("csrf={csrf}")).await.unwrap();
        assert!(state.db.get_setting(secrets::OPS_CREDENTIALS).await.unwrap().is_none());
        assert!(state.sources.ops.credentials().is_none());

        let actions: Vec<_> =
            state.db.recent_audit(10).await.unwrap().into_iter().map(|a| a.action).collect();
        assert!(actions.contains(&"update OPS credentials".to_string()));
    }

    #[tokio::test]
    async fn doc_page_is_public_and_covers_every_tool() {
        let state = test_state().await;
        let get = |req: Request<Body>| app(state.clone()).oneshot(req);
        // No cookie, no key: the documentation is for anyone who reaches the server.
        let r = get(Request::get("/doc")
            .header("host", "ops.example.org")
            .body(Body::empty())
            .unwrap())
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html = body_text(r).await;
        for t in tools::catalog().iter().chain(tools::companions()) {
            assert!(html.contains(&format!("id=\"tool-{}\"", t.name)), "{} missing", t.name);
        }
        for p in prompts::catalog() {
            assert!(html.contains(&format!(">{}</code>", p.name)), "prompt {} missing", p.name);
        }
        // The endpoint as the client reached it, the fair-use rules with their figures, the guide.
        assert!(html.contains("http://ops.example.org/mcp"), "endpoint");
        // Behind a TLS proxy: the same address on /doc and the admin pages (`admin::site_root`).
        let r = get(Request::get("/doc")
            .header("host", "ops.example.org")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap())
        .await
        .unwrap();
        assert!(
            body_text(r).await.contains("https://ops.example.org/mcp"),
            "scheme from the proxy"
        );
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "ops.example.org".parse().unwrap());
        let mut config = state.config.clone();
        assert_eq!(admin::site_root(&config, &headers), "http://ops.example.org");
        config.cookie_secure = true;
        assert_eq!(
            admin::site_root(&config, &headers),
            "https://ops.example.org",
            "served over HTTPS"
        );
        headers.insert("x-forwarded-proto", "http".parse().unwrap());
        assert_eq!(
            admin::site_root(&config, &headers),
            "http://ops.example.org",
            "the proxy says how it was reached"
        );
        headers.remove("host");
        assert_eq!(admin::site_root(&config, &headers), format!("http://{}", config.bind));
        for needle in [
            "X-Throttling-Control",
            "80 %",
            "Retry-After",
            "round robin",
            "anteria://guides/cql",
            "Quota: OPS 'search'",
        ] {
            assert!(html.contains(needle), "{needle}");
        }
        // Nothing private: no user, key or usage data, and no admin navigation for strangers.
        assert!(!html.contains("anteria_c") && !html.contains("Sign out"));
        // Only watch saves anything; portfolio_stats is not read-only so that hosts ask first. The
        // tools that call other services say which, and that they keep to its own limits.
        assert_eq!(html.matches("saves state").count(), 1, "one tool card saves state");
        assert_eq!(html.matches(">asks first<").count(), 1, "one tool card asks first");
        assert!(
            html.contains("Brave · own limits")
                && html.contains("literature · own limits")
                && html.contains("OPS search · scarce")
        );
        assert!(
            html.contains("id=\"watches\"")
                && html.contains("id=\"admin\"")
                && html.contains("ANTERIA_WATCH_HOURS")
        );
        // Every screenshot the page shows is served, without signing in.
        let shots: Vec<String> = html
            .split("src=\"/doc/img/")
            .skip(1)
            .map(|r| r[..r.find('"').unwrap()].to_string())
            .collect();
        assert_eq!(shots.len(), 5, "{shots:?}");
        // Each link carries a tag of the image's content, so a retaken screenshot gets a new link.
        assert!(
            shots.iter().all(|f| f.split_once("?v=").is_some_and(|(_, v)| v.len() == 8)),
            "{shots:?}"
        );
        for f in shots {
            let r = get(Request::get(format!("/doc/img/{f}")).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{f}");
            assert_eq!(r.headers()["content-type"], "image/webp");
            assert_eq!(r.headers()["cache-control"], "public, max-age=86400", "{f}");
        }
        // The logo, in both themes, and the favicon, also without signing in.
        // Each with a tag of its content, so a new logo gets a new link.
        assert!(
            html.contains("src=\"/brand/logo.png?v=")
                && html.contains("src=\"/brand/logo-dark.png?v=")
        );
        assert!(html.contains("rel=\"icon\" href=\"/favicon.ico?v="));
        for (path, kind) in [
            ("/brand/logo.png", "image/png"),
            ("/brand/logo-dark.png", "image/png"),
            ("/favicon.ico", "image/x-icon"),
        ] {
            let r = get(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            assert_eq!(r.headers()["content-type"], kind, "{path}");
        }
        let r = get(Request::get("/brand/nope.png").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = get(Request::get("/doc/img/nope.webp").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.headers()["cache-control"], "no-store", "the default for every other answer");
        let r = get(Request::get("/doc/").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.headers()["location"], "/doc");
        // The CQL guide, rendered from its Markdown, also without signing in.
        let r = get(Request::get("/doc/cql").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html = body_text(r).await;
        assert!(
            html.contains("<h1>CQL for published_search</h1>") && html.contains("<table>"),
            "{html}"
        );
        assert!(html.contains("href=\"/doc/glossary\""), "the other guides in the sidebar");
        let r = get(Request::get("/doc/glossary").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let html = body_text(r).await;
        assert!(
            html.contains("<h1>Glossary of patent and OPS terms</h1>") && html.contains("<li>"),
            "{html}"
        );
        let r = get(Request::get("/doc/nope").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    // ----- admin account, two-factor sign-in, master key ------------------------------

    fn form_post(path: &str, cookie: Option<&str>, body: &str) -> Request<Body> {
        let mut r = Request::post(path).header("content-type", "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        r.body(Body::from(body.to_string())).unwrap()
    }

    fn set_cookie(r: &axum::response::Response, name: &str) -> String {
        r.headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap().to_string())
            .find(|c| c.starts_with(&format!("{name}=")) && !c.ends_with('='))
            .unwrap_or_else(|| panic!("no {name} cookie"))
    }

    fn enc(v: &str) -> String {
        percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC).to_string()
    }

    /// The csrf token of a page.
    fn csrf_of(html: &str) -> String {
        html.split(r#"name="csrf" value=""#).nth(1).unwrap().split('"').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn an_account_signs_up_with_its_link_and_makes_narrow_tokens() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let get = |path: &str, cookie: &str| {
            app(state.clone())
                .oneshot(Request::get(path).header("cookie", cookie).body(Body::empty()).unwrap())
        };
        let (admin, csrf) = login(&state).await;

        // The admin creates the account: a ceiling of three tools and three services, 2 calls a day.
        let r = send(form_post(
            "/admin/users",
            Some(&admin),
            &format!(
                "csrf={csrf}&name=dana&enabled=on&tool.legal=on&tool.literature_search=on&tool.quota_status=on\
                 &svc.epo_ops=on&svc.arxiv=on&svc.crossref=on&daily_requests=2"
            ),
        ))
        .await
        .unwrap();
        let html = body_text(r).await;
        let link = html
            .split(r#"<div class="key">"#)
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_string();
        let path =
            link.split_once("/admin/welcome/").map(|(_, t)| format!("/admin/welcome/{t}")).unwrap();

        // Dana chooses a password with the link, and lands on her tokens; the link works once.
        let r = send(form_post(&path, None, "password=short&password2=short")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let r = send(form_post(
            &path,
            None,
            "password=dana+long+password&password2=dana+long+password",
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/tokens");
        let dana = set_cookie(&r, "anteria_session");
        assert_eq!(
            send(Request::get(&path).body(Body::empty()).unwrap()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        // She is not an admin: the admin pages send her to her tokens; the dashboard shows her own calls.
        for p in ["/admin/users", "/admin/services", "/admin/activity"] {
            assert_eq!(get(p, &dana).await.unwrap().headers()["location"], "/admin/tokens", "{p}");
        }
        let r = get("/admin", &dana).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(body_text(r).await.contains("your account, all its tokens"));
        let html = body_text(get("/admin/tokens/new", &dana).await.unwrap()).await;
        assert!(
            html.contains(r#"name="tool.legal""#) && !html.contains(r#"name="tool.web_search""#),
            "only her ceiling"
        );
        assert!(html.contains(r#"name="svc.arxiv""#) && !html.contains(r#"name="svc.core""#));
        let dcsrf = csrf_of(&html);

        // A token for two tools and arXiv only, at most 1 call a minute; above her ceiling is refused.
        let r = send(form_post(
            "/admin/tokens",
            Some(&dana),
            &format!(
                "csrf={dcsrf}&name=script&tool.literature_search=on&tool.quota_status=on&svc.arxiv=on&daily_requests=5"
            ),
        ))
        .await
        .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "5 calls a day is above the account's 2"
        );
        let r = send(form_post(
            "/admin/tokens",
            Some(&dana),
            &format!("csrf={dcsrf}&name=script&tool.literature_search=on&tool.quota_status=on&tool.web_search=on&svc.arxiv=on"),
        ))
        .await
        .unwrap();
        let html = body_text(r).await;
        let key = html
            .split(r#"<div class="key">"#)
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_string();
        assert!(key.starts_with("anteria_"), "{html}");

        // What the key sees: both lists' tools (web_search was not hers), arXiv only.
        let (_, r) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            names.contains(&"literature_search") && names.contains(&"quota_status"),
            "{names:?}"
        );
        assert!(!names.contains(&"legal") && !names.contains(&"web_search"), "{names:?}");
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"literature_search",
                "arguments":{"query":"silicon carbide","sources":["openalex"]}}}),
        )
        .await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("may not send requests to 'openalex'") && text.contains("arxiv"),
            "{text}"
        );
        // The account's daily limit counts every call (the refused one too), and refuses the third.
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"quota_status","arguments":{}}}),
        )
        .await;
        let v: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["your_key"]["token"]["name"], "script", "{v}");
        let (_, r) = rpc(
            &state,
            Some(&key),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"quota_status","arguments":{}}}),
        )
        .await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Daily request limit of your account reached (2 calls)"), "{text}");

        // Turned off, then revoked: refused.
        let tokens = state
            .db
            .tokens_with_usage(
                state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap().id,
                0,
            )
            .await
            .unwrap();
        let tid = tokens[0].0.id;
        assert_eq!((tokens[0].1.requests, tokens[0].1.refused), (2, 1), "usage per token");
        let r = send(form_post(
            &format!("/admin/tokens/{tid}"),
            Some(&dana),
            &format!("csrf={dcsrf}&name=script&same_tools=on&same_services=on"),
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/tokens?msg=saved");
        let (status, _) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "not ticked 'On'");
        let r = send(form_post(
            &format!("/admin/tokens/{tid}/delete"),
            Some(&dana),
            &format!("csrf={dcsrf}"),
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/tokens?msg=revoked");
        let (status, _) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":5,"method":"tools/list"})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Another account's token is not hers to see.
        let other = make_user(&state, &["legal"], None).await;
        let oid = state.db.user_by_key_hash(mcp::hash_key(&other)).await.unwrap().unwrap().id;
        let otid = state.db.tokens_with_usage(oid, 0).await.unwrap()[0].0.id;
        assert_eq!(
            get(&format!("/admin/tokens/{otid}"), &dana).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // An expired key is refused.
        let fields = db::TokenFields {
            name: "old".into(),
            enabled: true,
            expires_at: Some(db::now() - 1),
            ..Default::default()
        };
        let (k, p) = mcp::generate_key();
        state.db.create_token(oid, fields, mcp::hash_key(&k), p).await.unwrap();
        let (status, _) =
            rpc(&state, Some(&k), json!({"jsonrpc":"2.0","id":6,"method":"tools/list"})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A new setup link resets her password: her sessions from before end.
        let did = state.db.sign_in_by_name("dana".into()).await.unwrap().unwrap().id;
        let r = send(form_post(
            &format!("/admin/users/{did}/setup-link"),
            Some(&admin),
            &format!("csrf={csrf}&current=correct+horse+battery"),
        ))
        .await
        .unwrap();
        let html = body_text(r).await;
        let link = html
            .split(r#"<div class="key">"#)
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_string();
        let path =
            link.split_once("/admin/welcome/").map(|(_, t)| format!("/admin/welcome/{t}")).unwrap();
        let r =
            send(form_post(&path, None, "password=dana+new+password&password2=dana+new+password"))
                .await
                .unwrap();
        let renewed = set_cookie(&r, "anteria_session");
        assert_eq!(
            get("/admin/tokens", &dana).await.unwrap().headers()["location"],
            "/admin/login"
        );
        assert_eq!(get("/admin/tokens", &renewed).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn trusted_only_follows_the_marks_and_saving_drops_tools_that_cannot_run() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (admin, csrf) = login(&state).await;
        let mark = |path: &'static str, name: &'static str| {
            let body = format!(
                "csrf={csrf}&service={}&note={}",
                enc(name),
                enc("Terms read for the test.")
            );
            send(form_post(path, Some(&admin), &body))
        };
        for name in ["arXiv API", "Crossref REST API"] {
            assert_eq!(
                mark("/admin/services/trust", name).await.unwrap().status(),
                StatusCode::OK,
                "{name}"
            );
        }
        let new_token = |name: &str, body: &str| {
            let req = form_post(
                "/admin/tokens",
                Some(&admin),
                &format!("csrf={csrf}&name={name}&enabled=on&{body}"),
            );
            async move {
                let html = body_text(send(req).await.unwrap()).await;
                html.split(r#"<div class="key">"#)
                    .nth(1)
                    .map(|k| k.split('<').next().unwrap().to_string())
            }
        };
        let tools_of = |key: String| {
            let state = state.clone();
            async move {
                let (_, r) =
                    rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
                        .await;
                r["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["name"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };

        // All the account's tools and services, trusted only: arXiv and Crossref are reached, OPS not.
        let key = new_token("all", "same_tools=on&same_services=on&trusted_only=on").await.unwrap();
        let tools = tools_of(key.clone()).await;
        assert!(
            tools.iter().any(|t| t == "literature_search")
                && !tools.iter().any(|t| t == "published_search"),
            "{tools:?}"
        );
        // A mark removed takes effect at the next call; nothing is reached that was not listed.
        for name in ["arXiv API", "Crossref REST API"] {
            mark("/admin/services/untrust", name).await.unwrap();
        }
        let tools = tools_of(key).await;
        assert!(!tools.iter().any(|t| t == "literature_search"), "{tools:?}");

        // An explicit list: a tool that could do nothing with the services ticked is not stored
        // (date_online_content needs a web archive), and with trusted only an untrusted service ticked
        // is not stored either.
        new_token(
            "listed",
            "svc.epo_ops=on&svc.arxiv=on&tool.legal=on&tool.literature_search=on&tool.date_online_content=on",
        )
        .await
        .unwrap();
        mark("/admin/services/trust", "arXiv API").await.unwrap();
        new_token(
            "trusted",
            "trusted_only=on&svc.epo_ops=on&svc.arxiv=on&tool.legal=on&tool.literature_search=on",
        )
        .await
        .unwrap();
        let id = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap().id;
        let stored: Vec<_> =
            state.db.tokens_with_usage(id, 0).await.unwrap().into_iter().map(|(t, _)| t).collect();
        let pruned = stored.iter().find(|t| !t.trusted_only && t.allowed_tools.is_some()).unwrap();
        assert_eq!(pruned.allowed_tools.as_deref().unwrap(), ["legal", "literature_search"]);
        let trusted = stored.iter().find(|t| t.trusted_only && t.allowed_tools.is_some()).unwrap();
        assert_eq!(trusted.allowed_services.as_deref().unwrap(), ["arxiv"]);
        assert_eq!(trusted.allowed_tools.as_deref().unwrap(), ["literature_search"]);
    }

    #[tokio::test]
    async fn required_two_factor_and_the_last_admin() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (admin, csrf) = login(&state).await;
        let key = make_user(&state, &["quota_status"], None).await;
        let u = state.db.user_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        state
            .db
            .set_password(u.id, account::hash_password("eve long password").unwrap())
            .await
            .unwrap();
        // The admin requires two-factor sign-in: her key is refused, and she reaches only her Account page.
        let r = send(form_post(
            &format!("/admin/users/{}", u.id),
            Some(&admin),
            &format!("csrf={csrf}&name={}&enabled=on&mfa_required=on&services_all=on&tool.quota_status=on", u.name),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let (status, _) =
            rpc(&state, Some(&key), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let r = send(form_post(
            "/admin/login",
            None,
            &format!("username={}&password=eve+long+password", u.name),
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/account");
        let eve = set_cookie(&r, "anteria_session");
        let r =
            send(Request::get("/admin/tokens").header("cookie", &eve).body(Body::empty()).unwrap())
                .await
                .unwrap();
        assert_eq!(r.headers()["location"], "/admin/account");
        let html = body_text(
            send(
                Request::get("/admin/account").header("cookie", &eve).body(Body::empty()).unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(html.contains("requires two-factor sign-in"), "{html}");

        // The only admin cannot drop their own rights, nor delete their account.
        let me = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap().id;
        let r = send(form_post(
            &format!("/admin/users/{me}"),
            Some(&admin),
            &format!("csrf={csrf}&name=admin&enabled=on&services_all=on"),
        ))
        .await
        .unwrap();
        assert!(r.headers()["location"].to_str().unwrap().contains("err="));
        assert!(state.db.sign_in_by_id(me).await.unwrap().unwrap().is_admin);
        let r = send(form_post(
            &format!("/admin/users/{me}/delete"),
            Some(&admin),
            &format!("csrf={csrf}"),
        ))
        .await
        .unwrap();
        assert!(r.headers()["location"].to_str().unwrap().contains("err="));
        // Made an admin, Eve's session ends; the role shows at her next sign-in.
        let r = send(form_post(
            &format!("/admin/users/{}", u.id),
            Some(&admin),
            &format!(
                "csrf={csrf}&name={}&enabled=on&is_admin=on&services_all=on&tool.quota_status=on\
                 &current=correct+horse+battery",
                u.name
            ),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let r = send(
            Request::get("/admin/account").header("cookie", &eve).body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/login");
    }

    #[tokio::test]
    async fn two_factor_sign_in() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (cookie, csrf) = login(&state).await;

        // Set up: the page shows a secret, and a wrong code does not turn it on.
        let r = send(form_post("/admin/account/mfa/start", Some(&cookie), &format!("csrf={csrf}")))
            .await
            .unwrap();
        let html = body_text(r).await;
        assert!(html.contains("<svg"), "QR code");
        assert!(!html.contains(r#"name="secret""#), "the secret stays on the server");
        let secret = html
            .split(r#"user-select:all">"#)
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_string();
        let enable = |extra: String| {
            send(form_post(
                "/admin/account/mfa/enable",
                Some(&cookie),
                &format!("csrf={csrf}&{extra}"),
            ))
        };
        let pw = "current=correct+horse+battery";
        let r = enable(format!("{pw}&code=000000")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let code = account::totp_code(&secret, db::now());
        let r = enable(format!("current=wrong&code={code}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "the password is asked");
        // A secret sent with the form is ignored: only the one shown is turned on.
        let mine = account::new_totp_secret();
        let r = enable(format!("{pw}&secret={mine}&code={}", account::totp_code(&mine, db::now())))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let r = enable(format!("{pw}&code={code}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // The session continues under a new cookie and form token; the old ones stop working.
        let (old_cookie, cookie) = (cookie, set_cookie(&r, "anteria_session"));
        let csrf = csrf_of(&body_text(r).await);
        let r = send(
            Request::get("/admin/account")
                .header("cookie", &old_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/login");
        // Once on, it cannot be replaced from the session: it is turned off first, with the password.
        for path in ["/admin/account/mfa/start", "/admin/account/mfa/enable"] {
            let r = send(form_post(path, Some(&cookie), &format!("csrf={csrf}&{pw}&code={code}")))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::CONFLICT, "{path}");
        }
        let stored = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap();
        assert!(stored.mfa.as_ref().is_some_and(|m| !m.contains(&secret)), "sealed");

        // The password alone no longer opens a session.
        let r =
            send(form_post("/admin/login", None, "username=admin&password=correct+horse+battery"))
                .await
                .unwrap();
        assert_eq!(r.headers()["location"], "/admin/login/mfa");
        assert!(!r
            .headers()
            .get_all("set-cookie")
            .iter()
            .any(|v| v.to_str().unwrap().starts_with("anteria_session=")));
        let mfa = set_cookie(&r, "anteria_mfa");
        let r = send(form_post("/admin/login/mfa", Some(&mfa), "code=000000")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // The enrolment code was used already.
        let r =
            send(form_post("/admin/login/mfa", Some(&mfa), &format!("code={code}"))).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // The next one (accepted one step early, for clock drift) signs in.
        let next = account::totp_code(&secret, db::now() + account::TOTP_STEP);
        let r =
            send(form_post("/admin/login/mfa", Some(&mfa), &format!("code={next}"))).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin");
        let session = set_cookie(&r, "anteria_session");
        let r = send(
            Request::get("/admin/account").header("cookie", &session).body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // The same code cannot be used twice. The very code that signed in, not one computed again:
        // past a step boundary, that would be the next step's code, fresh and rightly accepted.
        let r =
            send(form_post("/admin/login", None, "username=admin&password=correct+horse+battery"))
                .await
                .unwrap();
        let mfa = set_cookie(&r, "anteria_mfa");
        let r =
            send(form_post("/admin/login/mfa", Some(&mfa), &format!("code={next}"))).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // A setup link replaces the password, not the code.
        let admin = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap();
        state.db.set_setup(admin.id, secrets::sha256_hex("link"), db::now() + 3600).await.unwrap();
        let r = send(form_post(
            "/admin/welcome/link",
            None,
            "password=correct+horse+battery&password2=correct+horse+battery",
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/login/mfa");
        assert!(set_cookie(&r, "anteria_mfa").len() > 40);
        assert!(!r
            .headers()
            .get_all("set-cookie")
            .iter()
            .any(|v| v.to_str().unwrap().starts_with("anteria_session=")));
        // It signed the account out; the rest needs a session.
        let (session, s) = state.sessions.create_for_test(&admin);
        let (cookie, csrf) = (format!("anteria_session={session}"), s);

        // Turning it off needs the password.
        let r = send(form_post(
            "/admin/account/mfa/disable",
            Some(&cookie),
            &format!("csrf={csrf}&current=wrong"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = send(form_post(
            "/admin/account/mfa/disable",
            Some(&cookie),
            &format!("csrf={csrf}&current=correct+horse+battery"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap().mfa.is_none());
    }

    #[tokio::test]
    async fn failing_on_purpose_does_not_lock_other_accounts_out() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let guess = |name: &'static str| {
            send(form_post("/admin/login", None, &format!("username={name}&password=nope")))
        };
        // Sent at once: each is counted before it is checked, so only the free failures and the
        // one that starts the wait are.
        let answers = futures_util::future::join_all((0..20).map(|_| guess("Nobody"))).await;
        let count =
            |s: StatusCode| answers.iter().filter(|r| r.as_ref().unwrap().status() == s).count();
        assert_eq!(count(StatusCode::UNAUTHORIZED), 6);
        assert_eq!(count(StatusCode::TOO_MANY_REQUESTS), 14);
        // The first wait (1 s) is over by the time those are answered; the next one is longer.
        assert_eq!(guess("nobody").await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let r = guess("nobody").await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "that name is refused for a while");
        assert!(r.headers().contains_key("retry-after"));
        // The admin still signs in.
        let r =
            send(form_post("/admin/login", None, "username=admin&password=correct+horse+battery"))
                .await
                .unwrap();
        assert_eq!(r.headers()["location"], "/admin");
    }

    #[tokio::test]
    async fn a_known_browser_signs_in_while_others_fail_under_the_name() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let sign_in = |cookie: Option<String>, name: &str, pw: &str| {
            let body = format!("username={name}&password={}", enc(pw));
            send(form_post("/admin/login", cookie.as_deref(), &body))
        };
        let good = "correct horse battery";
        let r = sign_in(None, "admin", good).await.unwrap();
        let known = set_cookie(&r, "anteria_browser");
        // Someone else keeps failing under the name until it is refused.
        for _ in 0..7 {
            sign_in(None, "admin", "nope").await.unwrap();
        }
        let r = sign_in(None, "admin", good).await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "an unknown browser waits");
        let r = sign_in(Some("anteria_browser=v1:AAAA".into()), "admin", good).await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "and so does a made-up cookie");
        let r = sign_in(Some(known.clone()), "admin", good).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin", "the owner's browser does not");
        // The cookie is no way to guess without limit.
        let answers = futures_util::future::join_all(
            (0..10).map(|_| sign_in(Some(known.clone()), "admin", "nope")),
        )
        .await;
        assert!(answers
            .iter()
            .any(|r| r.as_ref().unwrap().status() == StatusCode::TOO_MANY_REQUESTS));
    }

    #[tokio::test]
    async fn what_lets_someone_into_an_account_asks_for_the_admins_password() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (admin, csrf) = login(&state).await;
        let me = state.db.sign_in_by_name("admin".into()).await.unwrap().unwrap().id;
        for (what, extra) in [("setup-link", ""), ("mfa-off", ""), ("setup-link", "&current=nope")]
        {
            let r = send(form_post(
                &format!("/admin/users/{me}/{what}"),
                Some(&admin),
                &format!("csrf={csrf}{extra}"),
            ))
            .await
            .unwrap();
            assert!(r.headers()["location"].to_str().unwrap().contains("err=Not"), "{what}");
        }
        assert!(state.db.setup_expires_at(me).await.unwrap().is_none(), "no link was made");
        // A new admin, and an account made one.
        let new = |name: &str, extra: &str| {
            let body = format!("csrf={csrf}&name={name}&enabled=on&services_all=on{extra}");
            send(form_post("/admin/users", Some(&admin), &body))
        };
        let r = new("mallory", "&is_admin=on").await.unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(state.db.sign_in_by_name("mallory".into()).await.unwrap().is_none());
        assert_eq!(new("mallory", "").await.unwrap().status(), StatusCode::OK);
        let id = state.db.sign_in_by_name("mallory".into()).await.unwrap().unwrap().id;
        let promote = |extra: &str| {
            let body =
                format!("csrf={csrf}&name=mallory&enabled=on&services_all=on&is_admin=on{extra}");
            send(form_post(&format!("/admin/users/{id}"), Some(&admin), &body))
        };
        assert!(body_text(promote("").await.unwrap()).await.contains("your own current password"));
        assert!(!state.db.sign_in_by_id(id).await.unwrap().unwrap().is_admin);
        promote("&current=correct+horse+battery").await.unwrap();
        assert!(state.db.sign_in_by_id(id).await.unwrap().unwrap().is_admin);
    }

    #[tokio::test]
    async fn password_change_on_the_account_page() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (cookie, csrf) = login(&state).await;
        let body = |cur: &str, new: &str, new2: &str| {
            format!(
                "csrf={csrf}&current={}&password={}&password2={}",
                enc(cur),
                enc(new),
                enc(new2)
            )
        };
        let r = send(form_post(
            "/admin/account/password",
            Some(&cookie),
            &body("nope", "a new password", "a new password"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = send(form_post(
            "/admin/account/password",
            Some(&cookie),
            &body("correct horse battery", "a new password", "another one!"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let (other, _) = login(&state).await;
        let r = send(form_post(
            "/admin/account/password",
            Some(&cookie),
            &body("correct horse battery", "a new password", "a new password"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // Every session of the account ends, this one continuing under a new cookie.
        let renewed = set_cookie(&r, "anteria_session");
        assert_ne!(renewed, cookie);
        assert!(csrf_of(&body_text(r).await) != csrf, "a new form token");
        let page = |c: String| {
            send(Request::get("/admin/account").header("cookie", c).body(Body::empty()).unwrap())
        };
        assert_eq!(page(renewed).await.unwrap().status(), StatusCode::OK);
        for old in [cookie.clone(), other] {
            assert_eq!(page(old).await.unwrap().headers()["location"], "/admin/login");
        }
        let r = send(form_post("/admin/login", None, "username=admin&password=a+new+password"))
            .await
            .unwrap();
        assert_eq!(r.headers()["location"], "/admin");
        let r =
            send(form_post("/admin/login", None, "username=admin&password=correct+horse+battery"))
                .await
                .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn guessing_the_current_password_from_a_session_signs_the_account_out() {
        let state = test_state().await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (cookie, csrf) = login(&state).await;
        let (other, _) = login(&state).await;
        let wrong =
            format!("csrf={csrf}&current=wrong&password=a+new+password&password2=a+new+password");
        // Sent at once: each is counted before it is checked.
        let answers = futures_util::future::join_all(
            (0..8).map(|_| send(form_post("/admin/account/password", Some(&cookie), &wrong))),
        )
        .await;
        let statuses: Vec<StatusCode> = answers.into_iter().map(|r| r.unwrap().status()).collect();
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::UNAUTHORIZED).count(),
            5,
            "{statuses:?}"
        );
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::SEE_OTHER).count(),
            3,
            "{statuses:?}"
        );
        // Every session of the account has ended; the password did not change.
        for c in [cookie, other] {
            let r = send(
                Request::get("/admin/account").header("cookie", c).body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(r.headers()["location"], "/admin/login");
        }
        // Signing in again works, and the count started again.
        let (cookie, csrf) = login(&state).await;
        let body = format!("csrf={csrf}&current=wrong&password=short&password2=short");
        let r = send(form_post("/admin/account/password", Some(&cookie), &body)).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn password_from_the_configuration_shows_a_warning_and_locks_the_account_page() {
        let state =
            test_state_with(|c| c.admin_password = Some("correct horse battery".into())).await;
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (cookie, csrf) = login(&state).await;
        for path in ["/admin", "/admin/settings", "/admin/account"] {
            let r = send(Request::get(path).header("cookie", &cookie).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(
                body_text(r).await.contains("Your password is set in the server configuration."),
                "{path}"
            );
        }
        let r = send(form_post("/admin/account/mfa/start", Some(&cookie), &format!("csrf={csrf}")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);

        let plain = test_state().await;
        let (cookie, _) = login(&plain).await;
        let r = app(plain.clone())
            .oneshot(Request::get("/admin").header("cookie", &cookie).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(!body_text(r).await.contains("set in the server configuration"));
    }

    #[tokio::test]
    async fn master_key_moves_between_file_and_passphrase() {
        let dir = std::env::temp_dir().join(format!("anteria-keymove-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k.key").display().to_string();
        let _ = std::fs::remove_file(&file);
        let f2 = file.clone();
        let state = test_state_with(move |c| c.key_file = f2).await;
        state.cipher.write_key_file(&file).unwrap();
        *state.key_source.lock().unwrap() = secrets::KeySource::File(file.clone());
        let send = |req: Request<Body>| app(state.clone()).oneshot(req);
        let (cookie, csrf) = login(&state).await;

        let pp = "a long passphrase";
        let body = |cur: &str| {
            format!(
                "csrf={csrf}&passphrase={}&passphrase2={}&current={}",
                enc(pp),
                enc(pp),
                enc(cur)
            )
        };
        let r = send(form_post("/admin/settings/key/passphrase", Some(&cookie), &body("wrong")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(std::path::Path::new(&file).exists());
        let r = send(form_post(
            "/admin/settings/key/passphrase",
            Some(&cookie),
            &body("correct horse battery"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!std::path::Path::new(&file).exists(), "key file deleted");
        assert!(matches!(*state.key_source.lock().unwrap(), secrets::KeySource::Passphrase));
        let w = secrets::load_wrapped_key(&state.db).await.unwrap().unwrap();
        assert_eq!(w.unwrap(pp).unwrap().key_id(), state.cipher.key_id());

        let r = send(form_post(
            "/admin/settings/key/file",
            Some(&cookie),
            &format!("csrf={csrf}&current=correct+horse+battery"),
        ))
        .await
        .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(secrets::load_wrapped_key(&state.db).await.unwrap().is_none());
        let (c, _) = secrets::Cipher::load_configured(None, &file).unwrap().unwrap();
        assert_eq!(c.key_id(), state.cipher.key_id());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn gate_config(key_file: &str) -> config::Config {
        config::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            database_path: ":memory:".into(),
            cpc_titles_path: String::new(),
            arxiv_index_path: String::new(),
            ops_base_url: String::new(),
            master_key: None,
            key_file: key_file.into(),
            admin_username: None,
            admin_password: None,
            cookie_secure: false,
            trust_proxy: false,
            allowed_origins: vec![],
            max_response_chars: 10_000,
            max_response_chars_ceiling: 10_000,
            result_cache_mb: 0,
            result_cache_minutes: 0,
            usage_retention_days: 0,
            watch_hours: (0, 24),
        }
    }

    #[tokio::test]
    async fn startup_decides_between_setup_unlock_and_ready() {
        use admin::setup::Phase;
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("anteria-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k.key").display().to_string();
        let _ = std::fs::remove_file(&file);
        let cfg = gate_config(&file);
        let db = db::Db::open(":memory:").unwrap();

        // Fresh: the wizard picks where the key goes, and no file is made.
        assert!(matches!(
            decide_start(&cfg, &db).await.unwrap(),
            Start::Gate(Phase::Setup { key: None })
        ));
        assert!(!std::path::Path::new(&file).exists());
        // A configured key but no account: the wizard, with that key.
        let env = Some(base64::engine::general_purpose::STANDARD.encode([2u8; 32]));
        let with_env = config::Config { master_key: env.clone(), ..cfg.clone() };
        assert!(matches!(
            decide_start(&with_env, &db).await.unwrap(),
            Start::Gate(Phase::Setup { key: Some(_) })
        ));
        // An account and no key: a key file, as before.
        account::apply_config(&db, None, "correct horse battery").await.unwrap();
        assert!(matches!(
            decide_start(&cfg, &db).await.unwrap(),
            Start::Ready(_, secrets::KeySource::Generated(_))
        ));
        std::fs::remove_file(&file).unwrap();

        // Sealed with a passphrase: locked.
        let key = secrets::Cipher::from_bytes([2u8; 32]);
        secrets::save_wrapped_key(
            &db,
            &secrets::WrappedKey::wrap(&key, "a long passphrase").unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(decide_start(&cfg, &db).await.unwrap(), Start::Gate(Phase::Unlock(_))));
        // ...unless the same key is also configured; another key stops startup.
        assert!(matches!(
            decide_start(&with_env, &db).await.unwrap(),
            Start::Ready(_, secrets::KeySource::Env)
        ));
        let other = config::Config {
            master_key: Some(base64::engine::general_purpose::STANDARD.encode([3u8; 32])),
            ..cfg.clone()
        };
        assert!(decide_start(&other, &db).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn locked_server_unlocks_with_the_passphrase() {
        let db = db::Db::open(":memory:").unwrap();
        account::apply_config(&db, None, "correct horse battery").await.unwrap();
        let key = secrets::Cipher::from_bytes([4u8; 32]);
        let w = secrets::WrappedKey::wrap(&key, "a long passphrase").unwrap();
        let (gate, mut rx) =
            admin::setup::Gate::new(db, String::new(), false, admin::setup::Phase::Unlock(w));
        let router = admin::setup::router(gate);
        let send = |req: Request<Body>| router.clone().oneshot(req);

        let r = send(Request::post("/mcp").body(Body::from("{}")).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_text(r).await.contains("locked"));
        let r = send(Request::get("/healthz").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let r = send(Request::get("/admin/users").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin/unlock");
        // The unlock page shows the logo, so the locked server serves it too.
        let r = send(Request::get("/admin/unlock").body(Body::empty()).unwrap()).await.unwrap();
        assert!(body_text(r).await.contains("src=\"/brand/logo-dark.png?v="));
        for path in ["/brand/logo-dark.png", "/favicon.ico"] {
            let r = send(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{path}");
        }

        let r =
            send(form_post("/admin/unlock", None, "passphrase=wrong+passphrase")).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(rx.try_recv().is_err());
        let r =
            send(form_post("/admin/unlock", None, "passphrase=a+long+passphrase")).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin/login");
        let (c, src) = rx.try_recv().unwrap();
        assert_eq!(c.key_id(), key.key_id());
        assert!(matches!(src, secrets::KeySource::Passphrase));
    }

    #[tokio::test]
    async fn install_wizard_creates_the_account_key_and_two_factor() {
        let db = db::Db::open(":memory:").unwrap();
        let (gate, mut rx) = admin::setup::Gate::new(
            db.clone(),
            String::new(),
            false,
            admin::setup::Phase::Setup { key: None },
        );
        let code = gate.setup_code().to_string();
        let router = admin::setup::router(gate);
        let send = |req: Request<Body>| router.clone().oneshot(req);

        let r = send(Request::get("/admin").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin/setup");
        let r = send(Request::get("/admin/setup").body(Body::empty()).unwrap()).await.unwrap();
        assert!(body_text(r).await.contains("protected by a passphrase"), "key choice offered");
        // The desktop launcher opens the wizard with the code: filled in and hidden; a wrong one is ignored.
        let r =
            send(Request::get(format!("/admin/setup?code={code}")).body(Body::empty()).unwrap())
                .await
                .unwrap();
        let html = body_text(r).await;
        assert!(
            html.contains(&format!("type=\"hidden\" name=\"code\" value=\"{code}\"")),
            "{html}"
        );
        let r = send(Request::get("/admin/setup?code=AAAA-BBBB-CCCC").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let html = body_text(r).await;
        assert!(html.contains("id=\"code\"") && !html.contains("AAAA-BBBB-CCCC"));

        let form = |code: &str, pp2: &str| {
            format!(
                "code={}&username=boss&password=correct+horse+battery&password2=correct+horse+battery\
                 &key_mode=passphrase&passphrase=a+long+passphrase&passphrase2={}&mfa=on",
                enc(code),
                enc(pp2)
            )
        };
        let r = send(form_post("/admin/setup", None, &form("AAAA-BBBB-CCCC", "a long passphrase")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r =
            send(form_post("/admin/setup", None, &form(&code.to_lowercase(), "a different one")))
                .await
                .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(db.sign_in_by_name("boss".into()).await.unwrap().is_none());

        let r =
            send(form_post("/admin/setup", None, &form(&code, "a long passphrase"))).await.unwrap();
        assert_eq!(r.headers()["location"], "/admin/setup/mfa");
        let browser = set_cookie(&r, "anteria_setup");
        let a = db.sign_in_by_name("boss".into()).await.unwrap().unwrap();
        assert!(a.is_admin);
        let w = secrets::load_wrapped_key(&db).await.unwrap().unwrap();

        // Another browser cannot take over the two-factor step.
        let r = send(Request::get("/admin/setup/mfa").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = send(
            Request::get("/admin/setup/mfa")
                .header("cookie", &browser)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let html = body_text(r).await;
        let secret =
            html.split("user-select:all\">").nth(1).unwrap().split('<').next().unwrap().to_string();
        let r = send(form_post(
            "/admin/setup/mfa",
            Some(&browser),
            &format!("code={}", account::totp_code(&secret, db::now())),
        ))
        .await
        .unwrap();
        assert_eq!(r.headers()["location"], "/admin/login");
        let (c, src) = rx.try_recv().unwrap();
        assert!(matches!(src, secrets::KeySource::Passphrase));
        assert_eq!(w.unwrap("a long passphrase").unwrap().key_id(), c.key_id());
        let a = db.sign_in_by_name("boss".into()).await.unwrap().unwrap();
        assert_eq!(account::open_totp(&c, a.mfa.as_deref().unwrap()).unwrap(), secret);
        assert!(
            a.totp_step >= db::now() / account::TOTP_STEP - 1,
            "the enrolment code counts as used"
        );
    }
}
