//! The Tokens pages: an account's MCP keys, each narrowing the account's ceiling (the tools,
//! outside services and limits an admin set for it). Every signed-in account has them, admins
//! included.

use super::views::{self, TokenChoices, TokenForm};
use super::{check_csrf, internal, page, Member, Session};
use crate::db::{self, Token, TokenFields, User};
use crate::mcp::{generate_key, hash_key};
use crate::tools::{self, ExternalService};
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use std::collections::HashMap;
use std::sync::Arc;

/// The `?msg=` a redirect after a change carries, to show its confirmation.
#[derive(serde::Deserialize)]
pub(super) struct Msg {
    /// `revoked` or `saved`.
    msg: Option<String>,
}

/// The signed-in account, freshly read (it may have been changed or deleted since sign-in).
async fn account(state: &AppState, s: &Session) -> Result<User, Response> {
    match state.db.get_user(s.account_id).await {
        Ok(Some(u)) => Ok(u),
        Ok(None) => Err(Redirect::to("/admin/login").into_response()),
        Err(e) => Err(internal(e)),
    }
}

/// What a token of `account` may be given: the tools the server lets the account use (on for the
/// server, its services reachable) and the services the account may reach.
async fn choices(state: &AppState, account: &User) -> Result<TokenChoices, Response> {
    let mut u = account.clone();
    crate::server_tools::restrict(&state.db, &state.sources, &mut u).await.map_err(internal)?;
    let tools = tools::catalog().iter().filter(|t| u.may_use(t.name)).collect();
    // As the server lets the account reach them: with its "trusted only", the trusted ones.
    let services: Vec<&'static ExternalService> =
        tools::EXTERNAL_SERVICES.iter().copied().filter(|svc| u.may_reach(svc.id)).collect();
    let marks = crate::trust::load(&state.db).await.map_err(internal)?;
    Ok(TokenChoices { tools, services, marks })
}

/// The form showing a stored token.
pub(crate) fn form_from_token(t: &Token) -> TokenForm {
    TokenForm {
        name: t.name.clone(),
        enabled: t.enabled,
        expires: t
            .expires_at
            .and_then(|e| chrono::DateTime::from_timestamp(e, 0))
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        same_tools: t.allowed_tools.is_none(),
        tools: t.allowed_tools.clone().unwrap_or_default(),
        same_services: t.allowed_services.is_none(),
        services: t.allowed_services.clone().unwrap_or_default(),
        trusted_only: t.trusted_only,
        rate_per_minute: t.rate_per_minute.map(|v| v.to_string()).unwrap_or_default(),
        daily_requests: t.daily_requests.map(|v| v.to_string()).unwrap_or_default(),
        daily_mb: t.daily_bytes.map(|b| (b as f64 / 1_048_576.0).to_string()).unwrap_or_default(),
        max_chars: t.max_response_chars.map(|v| v.to_string()).unwrap_or_default(),
    }
}

/// The form as posted: tools and services keep only those offered, numbers stay text until
/// [`validate`].
fn form_from_post(form: &HashMap<String, String>, c: &TokenChoices) -> TokenForm {
    let get = |k: &str| form.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    TokenForm {
        name: get("name"),
        enabled: form.contains_key("enabled"),
        expires: get("expires"),
        same_tools: form.contains_key("same_tools"),
        tools: c
            .tools
            .iter()
            .filter(|t| form.contains_key(&format!("tool.{}", t.name)))
            .map(|t| t.name.to_string())
            .collect(),
        same_services: form.contains_key("same_services"),
        services: c
            .services
            .iter()
            .filter(|svc| form.contains_key(&format!("svc.{}", svc.id)))
            .map(|svc| svc.id.to_string())
            .collect(),
        trusted_only: form.contains_key("trusted_only"),
        rate_per_minute: get("rate_per_minute"),
        daily_requests: get("daily_requests"),
        daily_mb: get("daily_mb"),
        max_chars: get("max_chars").replace([',', '_', ' '], ""),
    }
}

/// The fields to store, or what is wrong. A limit may not be above the account's: it would
/// never apply.
pub(crate) fn validate(
    f: &TokenForm,
    account: &User,
    c: &TokenChoices,
    now: i64,
) -> Result<TokenFields, Vec<String>> {
    let mut errors = vec![];
    if f.name.is_empty() || f.name.chars().count() > 64 || f.name.chars().any(char::is_control) {
        errors.push("Name is required (up to 64 characters).".to_string());
    }
    let expires_at = if f.expires.is_empty() {
        None
    } else {
        match chrono::NaiveDate::parse_from_str(&f.expires, "%Y-%m-%d") {
            Ok(d) => {
                let ts = d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp()).unwrap_or(0);
                if ts <= now {
                    errors.push("The expiry date must be after today.".to_string());
                }
                Some(ts)
            }
            Err(_) => {
                errors.push("The expiry date must be a date (YYYY-MM-DD), or empty.".to_string());
                None
            }
        }
    };
    let mut limit = |v: &str, label: &str, ceiling: Option<i64>| -> Option<i64> {
        if v.is_empty() {
            return None;
        }
        match v.parse::<i64>() {
            Ok(n) if n > 0 && ceiling.is_none_or(|c| n <= c) => Some(n),
            Ok(n) if n > 0 => {
                errors.push(format!(
                    "{label} can be at most the account's {}.",
                    ceiling.unwrap_or_default()
                ));
                None
            }
            _ => {
                errors.push(format!("{label} must be a whole number above 0, or empty."));
                None
            }
        }
    };
    let rate = limit(&f.rate_per_minute, "Calls per minute", account.rate_per_minute);
    let daily = limit(&f.daily_requests, "Calls per day", account.daily_requests);
    let max_chars = limit(&f.max_chars, "Largest response", account.max_response_chars);
    let bytes = if f.daily_mb.is_empty() {
        None
    } else {
        match f.daily_mb.parse::<f64>() {
            Ok(mb) if mb > 0.0 && mb < 10_000_000.0 => {
                let b = (mb * 1_048_576.0).round() as i64;
                if account.daily_bytes.is_some_and(|c| b > c) {
                    errors.push("Data per day can be at most the account's.".to_string());
                }
                Some(b)
            }
            _ => {
                errors.push("Data per day must be a number of MB above 0, or empty.".to_string());
                None
            }
        }
    };
    if let Some(n) = max_chars.filter(|n| *n < tools::MIN_RESPONSE_CHARS as i64) {
        errors.push(format!(
            "Largest response must be at least {} characters (not {n}).",
            tools::MIN_RESPONSE_CHARS
        ));
    }
    // What is stored is consistent: with "trusted only", no untrusted service in the list, and no
    // tool kept that could do nothing with the services chosen (the form's script unticks them
    // too; this covers a browser without it).
    let offered = |svc: &ExternalService| c.services.iter().any(|o| o.id == svc.id);
    let services = (!f.same_services).then(|| {
        let reach = tools::grant_reach(Some(&f.services), f.trusted_only, &c.marks);
        c.services.iter().filter(|svc| reach(svc)).map(|svc| svc.id.to_string()).collect::<Vec<_>>()
    });
    let reach = tools::grant_reach(services.as_deref(), f.trusted_only, &c.marks);
    let tools =
        (!f.same_tools).then(|| tools::runnable_tools(&f.tools, |svc| offered(svc) && reach(svc)));
    if tools.as_ref().is_some_and(Vec::is_empty) {
        errors.push(
            "Pick at least one tool that can work with the services chosen, or all the account's."
                .to_string(),
        );
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(TokenFields {
        name: f.name.clone(),
        enabled: f.enabled,
        allowed_tools: tools,
        allowed_services: services.clone(),
        trusted_only: f.trusted_only,
        rate_per_minute: rate,
        daily_requests: daily,
        daily_bytes: bytes,
        max_response_chars: max_chars,
        expires_at,
    })
}

/// `GET /admin/tokens`: the account's tokens with today's use.
pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    Query(q): Query<Msg>,
) -> Response {
    let account = match account(&state, &s).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let tokens = match state.db.tokens_with_usage(account.id, db::start_of_utc_day()).await {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    let flash = match q.msg.as_deref() {
        Some("revoked") => Some("Token revoked: its key is refused from now on."),
        Some("saved") => Some("Changes saved. They apply to the next call."),
        _ => None,
    };
    page(views::tokens_list(&s, &account, &tokens, flash))
}

/// `GET /admin/tokens/new`: the form for a new token, inheriting everything from the account.
pub(super) async fn new(State(state): State<Arc<AppState>>, Member(s): Member) -> Response {
    let account = match account(&state, &s).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match choices(&state, &account).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let f =
        TokenForm { enabled: true, same_tools: true, same_services: true, ..Default::default() };
    page(views::token_new(&s, &f, &c, &account, &[]))
}

/// `POST /admin/tokens`: create the token and show its key, once (only its hash is stored).
pub(super) async fn create(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let account = match account(&state, &s).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match choices(&state, &account).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let f = form_from_post(&form, &c);
    let mut fields = match validate(&f, &account, &c, db::now()) {
        Ok(v) => v,
        Err(errors) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                page(views::token_new(&s, &f, &c, &account, &errors)),
            )
                .into_response()
        }
    };
    match state.db.token_name_taken(account.id, fields.name.clone(), None).await {
        Ok(true) => {
            let errors = vec![format!("You have a token named '{}' already.", fields.name)];
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                page(views::token_new(&s, &f, &c, &account, &errors)),
            )
                .into_response();
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    fields.enabled = true;
    let (key, prefix) = generate_key();
    if let Err(e) =
        state.db.create_token(account.id, fields.clone(), hash_key(&key), prefix.clone()).await
    {
        return internal(e);
    }
    let _ = state
        .db
        .audit(
            &s.username,
            "create token",
            Some(account.name.clone()),
            Some(format!("{} ({prefix}…)", fields.name)),
        )
        .await;
    page(views::key_reveal(
        &s,
        &fields.name,
        &key,
        &super::mcp_endpoint(&state, &headers),
        "/admin/tokens",
    ))
}

/// Token `id` if it belongs to the signed-in account; a 404 page otherwise, so that another
/// account's tokens cannot be probed.
async fn own_token(state: &AppState, s: &Session, id: i64) -> Result<Token, Response> {
    match state.db.token(s.account_id, id).await {
        Ok(Some(t)) => Ok(t),
        Ok(None) => Err((StatusCode::NOT_FOUND, page(views::not_found(s))).into_response()),
        Err(e) => Err(internal(e)),
    }
}

/// The token detail page, with its use today and its recent calls, and `errors` from a post.
async fn render(
    state: &AppState,
    s: &Session,
    account: &User,
    t: &Token,
    f: &TokenForm,
    c: &TokenChoices,
    errors: &[String],
) -> Response {
    let today = match state.db.token_quota_usage_today(t.id).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let recent = match state.db.recent_token_usage(t.id, 30).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let p = views::TokenPage {
        token: t,
        account,
        form: f,
        choices: c,
        errors,
        flash: None,
        today,
        recent: &recent,
    };
    let status = if errors.is_empty() { StatusCode::OK } else { StatusCode::UNPROCESSABLE_ENTITY };
    (status, page(views::token_detail(s, &p))).into_response()
}

/// `GET /admin/tokens/{id}`: one token's settings and use.
pub(super) async fn detail(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    Path(id): Path<i64>,
) -> Response {
    let t = match own_token(&state, &s, id).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let account = match account(&state, &s).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match choices(&state, &account).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    render(&state, &s, &account, &t, &form_from_token(&t), &c, &[]).await
}

/// `POST /admin/tokens/{id}`: save a token's settings.
pub(super) async fn update(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let t = match own_token(&state, &s, id).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let account = match account(&state, &s).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let c = match choices(&state, &account).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let f = form_from_post(&form, &c);
    // Keeping an expiry date already past is fine; setting a new one in the past is not.
    let now = if t.expires_at.is_some() && form_from_token(&t).expires == f.expires {
        i64::MIN
    } else {
        db::now()
    };
    let fields = match validate(&f, &account, &c, now) {
        Ok(v) => v,
        Err(errors) => return render(&state, &s, &account, &t, &f, &c, &errors).await,
    };
    match state.db.token_name_taken(account.id, fields.name.clone(), Some(id)).await {
        Ok(true) => {
            let errors = vec![format!("You have a token named '{}' already.", fields.name)];
            return render(&state, &s, &account, &t, &f, &c, &errors).await;
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    if let Err(e) = state.db.update_token(account.id, id, fields.clone()).await {
        return internal(e);
    }
    let _ = state
        .db
        .audit(
            &s.username,
            "update token",
            Some(account.name),
            Some(format!("{} ({}…)", fields.name, t.key_prefix)),
        )
        .await;
    Redirect::to("/admin/tokens?msg=saved").into_response()
}

/// `POST /admin/tokens/{id}/delete`: revoke a token; its key is refused from then on.
pub(super) async fn delete(
    State(state): State<Arc<AppState>>,
    Member(s): Member,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(r) = check_csrf(&s, &form) {
        return r;
    }
    let t = match own_token(&state, &s, id).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Err(e) = state.db.delete_token(s.account_id, id).await {
        return internal(e);
    }
    let _ = state
        .db
        .audit(
            &s.username,
            "revoke token",
            Some(s.username.clone()),
            Some(format!("{} ({}…)", t.name, t.key_prefix)),
        )
        .await;
    Redirect::to("/admin/tokens?msg=revoked").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> User {
        User {
            id: 1,
            name: "a".into(),
            email: None,
            notes: None,
            enabled: true,
            is_admin: false,
            mfa_on: false,
            mfa_required: false,
            has_password: true,
            allowed_tools: vec!["legal".into()],
            allowed_services: None,
            trusted_only: false,
            rate_per_minute: Some(30),
            daily_requests: None,
            daily_bytes: Some(1_048_576),
            max_response_chars: None,
            created_at: 0,
            last_used_at: None,
            token: None,
        }
    }

    #[test]
    fn token_limits_stay_under_the_account() {
        let f = |rate: &str, mb: &str, expires: &str| TokenForm {
            name: "laptop".into(),
            enabled: true,
            same_tools: true,
            same_services: true,
            rate_per_minute: rate.into(),
            daily_mb: mb.into(),
            expires: expires.into(),
            ..Default::default()
        };
        let a = account();
        let c = TokenChoices {
            tools: vec![],
            services: tools::EXTERNAL_SERVICES.to_vec(),
            marks: Default::default(),
        };
        let validate = |f: &TokenForm, a: &User, now| validate(f, a, &c, now);
        let ok = validate(&f("10", "0.5", "2099-01-01"), &a, 0).unwrap();
        assert_eq!(
            (ok.rate_per_minute, ok.daily_bytes, ok.allowed_tools),
            (Some(10), Some(524_288), None)
        );
        assert_eq!(ok.expires_at, Some(4_070_908_800));
        assert_eq!(
            validate(&f("31", "", ""), &a, 0).unwrap_err().len(),
            1,
            "above the account's rate"
        );
        assert_eq!(
            validate(&f("", "2", ""), &a, 0).unwrap_err().len(),
            1,
            "above the account's data"
        );
        assert_eq!(
            validate(&f("", "", "2001-01-01"), &a, db::now()).unwrap_err().len(),
            1,
            "in the past"
        );
        let none = TokenForm { same_tools: false, ..f("", "", "") };
        assert!(validate(&none, &a, 0).is_err(), "no tool at all");
    }
}
