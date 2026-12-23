//! The editor for prompts and skills, server-wide and per account: one implementation for both,
//! through [`Kind`]. A version saved at a level stores only the fields that differ from what that
//! level inherits (the built-in text, then the server-wide version), so the rest follows later
//! changes below it.

use super::{check_csrf, internal, load_user, page, views, Admin, FlashQuery, Session};
use crate::db::{self, Db, PromptOverride, SkillOverride, User};
use crate::prompts::{self, PromptDef, Template, Texts};
use crate::skills::{self, SkillDef, SkillTexts};
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::Html as Markup;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

/// `None`: the server-wide version; `Some`: an account's own.
pub(super) type Level = Option<User>;

/// What the editor needs to know about prompts or skills.
pub(super) trait Kind: Send + Sync + 'static {
    /// "prompt" or "skill": in audit entries and in `/admin/{KIND}s/…`.
    const KIND: &'static str;
    /// The flash after a save.
    const SAVED: &'static str;
    /// The built-in definition (`PromptDef` or `SkillDef`).
    type Def: Sync + 'static;
    /// The editable texts, after overrides.
    type Texts: Clone + Send + Sync;
    /// A stored override (`PromptOverride` or `SkillOverride`).
    type Override: Clone + Send + Sync + 'static;

    /// The built-in definition named `name`.
    fn find(name: &str) -> Option<&'static Self::Def>;
    /// The name of a built-in definition.
    fn name(def: &Self::Def) -> &'static str;
    /// The name and the level of a stored override.
    fn key(o: &Self::Override) -> (&str, Option<i64>);
    /// The built-in texts of `def`.
    fn defaults(def: &Self::Def) -> Self::Texts;
    /// `t` with the fields `o` sets.
    fn apply(t: &Self::Texts, o: Option<&Self::Override>) -> Self::Texts;
    /// The texts posted by the editor (browsers send textarea line breaks as CRLF).
    fn from_post(form: &HashMap<String, String>) -> Self::Texts;
    /// What is wrong with `t` (a template that does not parse, a field too long), if anything.
    fn validate(def: &Self::Def, t: &Self::Texts) -> Result<(), Vec<String>>;
    /// The override keeping the fields of `t` that differ from `inherited`, with their labels.
    fn diff(
        def: &Self::Def,
        user_id: Option<i64>,
        t: &Self::Texts,
        inherited: &Self::Texts,
        by: &str,
    ) -> (Self::Override, Vec<&'static str>);
    /// Whether an override sets no field, i.e. the level keeps nothing of its own.
    fn is_empty(o: &Self::Override) -> bool;

    /// Like [`Db::prompt_overrides`]: a user's and the server-wide ones, all with `None`, or only
    /// the server-wide ones with `Some(0)`.
    fn load(
        db: &Db,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<Vec<Self::Override>>> + Send;
    /// Store an override, replacing the one at its level.
    fn store(db: &Db, o: Self::Override) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Delete the override of `name` at a level; `false` when there was none.
    fn remove(
        db: &Db,
        name: &'static str,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send;

    /// The editor page, with its warnings and, when asked, its preview under `may_use`.
    fn page(s: &Session, e: &Editor<'_, Self>, may_use: &dyn Fn(&str) -> bool) -> Markup
    where
        Self: Sized;
}

/// What the editor page shows.
pub(super) struct Editor<'a, K: Kind> {
    /// The definition being edited.
    pub def: &'static K::Def,
    /// The account whose own version this is; `None` for the server-wide version.
    pub user: Option<&'a User>,
    /// Where the form posts to.
    pub url: String,
    /// The texts in the form (as posted, or as they apply).
    pub form: &'a K::Texts,
    /// What applies at this level without its own override.
    pub inherited: &'a K::Texts,
    /// This level's stored override, if any.
    pub own: Option<&'a K::Override>,
    /// What is wrong with the posted texts.
    pub errors: &'a [String],
    /// Show the rendered preview.
    pub preview: bool,
    /// The confirmation after a save or a reset.
    pub flash: Option<&'a str>,
    /// Server-wide page: the users who have their own version.
    pub user_overrides: &'a [User],
}

/// Prompts, edited under `/admin/prompts/…`.
pub(super) struct Prompts;
/// Skills, edited under `/admin/skills/…`.
pub(super) struct Skills;

/// A field to store: the new text when it differs from the inherited one. The post is trimmed at
/// the end (see `from_post`), so the inherited text is compared trimmed so.
fn keep(new: &str, old: &str) -> Option<String> {
    (new != old.trim_end()).then(|| new.to_string())
}

/// A posted field with CRLF line breaks made LF (empty when absent).
fn posted(form: &HashMap<String, String>, k: &str) -> String {
    form.get(k).map(|v| v.replace("\r\n", "\n")).unwrap_or_default()
}

/// The labels of the fields that are set.
fn set_fields(fields: &[(&'static str, &Option<String>)]) -> Vec<&'static str> {
    fields.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| *k).collect()
}

/// Errors for a required text longer than `max` characters.
fn check_len(errors: &mut Vec<String>, what: &str, v: &str, max: usize) {
    if v.trim().is_empty() || v.chars().count() > max {
        errors.push(format!("The {what} is required (up to {max} characters)."));
    }
}

impl Kind for Prompts {
    const KIND: &'static str = "prompt";
    const SAVED: &'static str =
        "Saved. MCP clients get the new version from their next prompt request.";
    type Def = PromptDef;
    type Texts = Texts;
    type Override = PromptOverride;

    fn find(name: &str) -> Option<&'static PromptDef> {
        prompts::find(name)
    }
    fn name(def: &PromptDef) -> &'static str {
        def.name
    }
    fn key(o: &PromptOverride) -> (&str, Option<i64>) {
        (&o.prompt, o.user_id)
    }
    fn defaults(def: &PromptDef) -> Texts {
        def.defaults()
    }
    fn apply(t: &Texts, o: Option<&PromptOverride>) -> Texts {
        t.with(o)
    }
    fn from_post(form: &HashMap<String, String>) -> Texts {
        Texts {
            title: posted(form, "title").trim().into(),
            description: posted(form, "description").trim().into(),
            template: posted(form, "template").trim_end().into(),
        }
    }
    fn validate(def: &PromptDef, t: &Texts) -> Result<(), Vec<String>> {
        let mut errors = vec![];
        check_len(&mut errors, "title", &t.title, prompts::MAX_TITLE);
        if t.title.contains('\n') {
            errors.push("The title must fit on one line.".into());
        }
        check_len(&mut errors, "description", &t.description, prompts::MAX_DESCRIPTION);
        check_len(&mut errors, "prompt text", &t.template, prompts::MAX_TEMPLATE);
        if let Err(e) = Template::parse(&t.template, def) {
            errors.extend(e.into_iter().map(|e| format!("Prompt text, {e}")));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
    fn diff(
        def: &PromptDef,
        user_id: Option<i64>,
        t: &Texts,
        inherited: &Texts,
        by: &str,
    ) -> (PromptOverride, Vec<&'static str>) {
        let o = PromptOverride {
            prompt: def.name.into(),
            user_id,
            title: keep(&t.title, &inherited.title),
            description: keep(&t.description, &inherited.description),
            template: keep(&t.template, &inherited.template),
            updated_at: db::now(),
            updated_by: by.to_string(),
        };
        let changed = set_fields(&[
            ("title", &o.title),
            ("description", &o.description),
            ("prompt text", &o.template),
        ]);
        (o, changed)
    }
    fn is_empty(o: &PromptOverride) -> bool {
        o.is_empty()
    }
    fn load(
        db: &Db,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<Vec<PromptOverride>>> + Send {
        db.prompt_overrides(user_id)
    }
    fn store(db: &Db, o: PromptOverride) -> impl Future<Output = anyhow::Result<()>> + Send {
        db.set_prompt_override(o)
    }
    fn remove(
        db: &Db,
        name: &'static str,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send {
        db.delete_prompt_override(name.into(), user_id)
    }
    fn page(s: &Session, e: &Editor<'_, Self>, may_use: &dyn Fn(&str) -> bool) -> Markup {
        let (warnings, preview) = match Template::parse(&e.form.template, e.def) {
            Ok(t) => {
                let preview = e.preview.then(|| {
                    let r = |all| {
                        e.def
                            .preview(&t, all, may_use)
                            .unwrap_or_else(|err| format!("(preview failed: {err})"))
                    };
                    (r(false), r(true))
                });
                (t.warnings(e.def), preview)
            }
            Err(_) => (vec![], None),
        };
        views::prompt_editor(
            s,
            &views::PromptEditor {
                def: e.def,
                user: e.user,
                url: e.url.clone(),
                form: e.form,
                inherited: e.inherited,
                own: e.own,
                errors: e.errors,
                warnings: &warnings,
                preview: preview.as_ref(),
                flash: e.flash,
                user_overrides: e.user_overrides,
            },
        )
    }
}

impl Kind for Skills {
    const KIND: &'static str = "skill";
    const SAVED: &'static str =
        "Saved. MCP clients get the new version from their next skills request.";
    type Def = SkillDef;
    type Texts = SkillTexts;
    type Override = SkillOverride;

    fn find(name: &str) -> Option<&'static SkillDef> {
        skills::find(name)
    }
    fn name(def: &SkillDef) -> &'static str {
        def.name
    }
    fn key(o: &SkillOverride) -> (&str, Option<i64>) {
        (&o.skill, o.user_id)
    }
    fn defaults(def: &SkillDef) -> SkillTexts {
        def.defaults()
    }
    fn apply(t: &SkillTexts, o: Option<&SkillOverride>) -> SkillTexts {
        t.with(o)
    }
    fn from_post(form: &HashMap<String, String>) -> SkillTexts {
        SkillTexts {
            description: posted(form, "description").trim().into(),
            template: posted(form, "template").trim_end().into(),
        }
    }
    fn validate(_: &SkillDef, t: &SkillTexts) -> Result<(), Vec<String>> {
        let mut errors = vec![];
        check_len(&mut errors, "description", &t.description, skills::MAX_DESCRIPTION);
        check_len(&mut errors, "skill text", &t.template, skills::MAX_TEMPLATE);
        if let Err(e) = skills::parse(&t.template) {
            errors.extend(e.into_iter().map(|e| format!("Skill text, {e}")));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
    fn diff(
        def: &SkillDef,
        user_id: Option<i64>,
        t: &SkillTexts,
        inherited: &SkillTexts,
        by: &str,
    ) -> (SkillOverride, Vec<&'static str>) {
        let o = SkillOverride {
            skill: def.name.into(),
            user_id,
            description: keep(&t.description, &inherited.description),
            template: keep(&t.template, &inherited.template),
            updated_at: db::now(),
            updated_by: by.to_string(),
        };
        let changed = set_fields(&[("description", &o.description), ("skill text", &o.template)]);
        (o, changed)
    }
    fn is_empty(o: &SkillOverride) -> bool {
        o.is_empty()
    }
    fn load(
        db: &Db,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<Vec<SkillOverride>>> + Send {
        db.skill_overrides(user_id)
    }
    fn store(db: &Db, o: SkillOverride) -> impl Future<Output = anyhow::Result<()>> + Send {
        db.set_skill_override(o)
    }
    fn remove(
        db: &Db,
        name: &'static str,
        user_id: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send {
        db.delete_skill_override(name.into(), user_id)
    }
    fn page(s: &Session, e: &Editor<'_, Self>, may_use: &dyn Fn(&str) -> bool) -> Markup {
        let (warnings, preview) = match skills::parse(&e.form.template) {
            Ok(t) => (
                skills::warnings(e.def, &t),
                e.preview.then(|| skills::skill_md(e.def.name, &e.form.description, &t, may_use)),
            ),
            Err(_) => (vec![], None),
        };
        views::skill_editor(
            s,
            &views::SkillEditor {
                def: e.def,
                user: e.user,
                url: e.url.clone(),
                form: e.form,
                inherited: e.inherited,
                own: e.own,
                errors: e.errors,
                warnings: &warnings,
                preview: preview.as_deref(),
                flash: e.flash,
                user_overrides: e.user_overrides,
            },
        )
    }
}

/// "server-wide" or "for `<account>`", for flashes and audit entries.
pub(super) fn level_label(level: &Level) -> String {
    match level {
        None => "server-wide".into(),
        Some(u) => format!("for {}", u.name),
    }
}

/// The editor's address for `def` at `level`.
fn url<K: Kind>(def: &K::Def, level: &Level) -> String {
    match level {
        None => format!("/admin/{}s/{}", K::KIND, K::name(def)),
        Some(u) => format!("/admin/users/{}/{}s/{}", u.id, K::KIND, K::name(def)),
    }
}

/// The definition named `name`, or a 404 page.
fn find<K: Kind>(s: &Session, name: &str) -> Result<&'static K::Def, Response> {
    K::find(name).ok_or_else(|| (StatusCode::NOT_FOUND, page(views::not_found(s))).into_response())
}

/// This level's stored override, and the texts that apply without it.
async fn layers<K: Kind>(
    state: &AppState,
    def: &'static K::Def,
    level: &Level,
) -> anyhow::Result<(Option<K::Override>, K::Texts)> {
    let all = K::load(&state.db, level.as_ref().map(|u| u.id).or(Some(0))).await?;
    let at = |user: Option<i64>| all.iter().find(|o| K::key(o) == (K::name(def), user)).cloned();
    let server = at(None);
    Ok(match level {
        None => (server, K::defaults(def)),
        Some(u) => (at(Some(u.id)), K::apply(&K::defaults(def), server.as_ref())),
    })
}

/// What [`render`] shows besides what it reads itself.
struct Input<'a, K: Kind> {
    /// The definition edited.
    def: &'static K::Def,
    /// The level edited.
    level: &'a Level,
    /// The texts in the form.
    form: &'a K::Texts,
    /// What is wrong with them.
    errors: &'a [String],
    /// Show the rendered preview.
    preview: bool,
    /// The confirmation to show.
    flash: Option<&'a str>,
}

/// The editor page for one definition and level: reads the stored overrides (and, server-wide,
/// the accounts with their own version) and renders with `i`.
async fn render<K: Kind>(state: &AppState, s: &Session, i: Input<'_, K>) -> Response {
    let result: anyhow::Result<Response> = async {
        let (own, inherited) = layers::<K>(state, i.def, i.level).await?;
        let user_overrides: Vec<User> = match i.level {
            None => {
                let all = K::load(&state.db, None).await?;
                let users = state.db.users_with_usage(db::start_of_utc_day()).await?;
                all.iter()
                    .filter(|o| K::key(o).0 == K::name(i.def))
                    .filter_map(|o| K::key(o).1)
                    .filter_map(|id| users.iter().find(|(u, _)| u.id == id).map(|(u, _)| u.clone()))
                    .collect()
            }
            Some(_) => vec![],
        };
        let all_tools = |_: &str| true;
        let user_may: &dyn Fn(&str) -> bool = match i.level {
            None => &all_tools,
            Some(u) => &|t: &str| u.may_use(t),
        };
        // The preview shows the server's configuration as it is: `service:` conditions hold
        // only for the keys it has.
        let user_reach: &dyn Fn(&str) -> bool = match i.level {
            None => &all_tools,
            Some(u) => &|id: &str| u.may_reach(id),
        };
        let may_use = &prompts::with_services(user_may, user_reach, &state.sources);
        let editor = Editor::<K> {
            def: i.def,
            user: i.level.as_ref(),
            url: url::<K>(i.def, i.level),
            form: i.form,
            inherited: &inherited,
            own: own.as_ref(),
            errors: i.errors,
            preview: i.preview,
            flash: i.flash,
            user_overrides: &user_overrides,
        };
        let status =
            if i.errors.is_empty() { StatusCode::OK } else { StatusCode::UNPROCESSABLE_ENTITY };
        Ok((status, page(K::page(s, &editor, may_use))).into_response())
    }
    .await;
    result.unwrap_or_else(internal)
}

/// The editor showing what applies at `level`.
async fn edit_at<K: Kind>(
    state: &AppState,
    s: &Session,
    name: &str,
    level: Level,
    saved: Option<&str>,
) -> Response {
    let def = match find::<K>(s, name) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let current = match layers::<K>(state, def, &level).await {
        Ok((own, inherited)) => K::apply(&inherited, own.as_ref()),
        Err(e) => return internal(e),
    };
    let flash = match saved {
        Some("saved") => Some(K::SAVED),
        Some("reset") => {
            Some("Reset: this level's version is removed, the inherited one applies again.")
        }
        Some("unchanged") => {
            Some("Nothing to save: identical to the inherited version, which still applies.")
        }
        _ => None,
    };
    render::<K>(
        state,
        s,
        Input { def, level: &level, form: &current, errors: &[], preview: false, flash },
    )
    .await
}

/// Save the posted texts at `level`: only the fields that differ from what the level inherits are
/// stored; the preview button renders without saving.
async fn save_at<K: Kind>(
    state: &AppState,
    s: &Session,
    name: &str,
    level: Level,
    form: HashMap<String, String>,
) -> Response {
    if let Err(r) = check_csrf(s, &form) {
        return r;
    }
    let def = match find::<K>(s, name) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let texts = K::from_post(&form);
    let validated = K::validate(def, &texts);
    if form.get("action").map(String::as_str) == Some("preview") || validated.is_err() {
        let errors = validated.err().unwrap_or_default();
        let input =
            Input { def, level: &level, form: &texts, errors: &errors, preview: true, flash: None };
        return render::<K>(state, s, input).await;
    }
    let (own, inherited) = match layers::<K>(state, def, &level).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    let (o, changed) = K::diff(def, level.as_ref().map(|u| u.id), &texts, &inherited, &s.username);
    let empty = K::is_empty(&o);
    if let Err(e) = K::store(&state.db, o).await {
        return internal(e);
    }
    let target = Some(format!("{} {}", K::name(def), level_label(&level)));
    let outcome = if empty {
        if own.is_some() {
            let detail = Some("saved identical to the inherited version".into());
            let _ =
                state.db.audit(&s.username, &format!("reset {}", K::KIND), target, detail).await;
        }
        "unchanged"
    } else {
        let detail = Some(format!("overrides {}", changed.join(", ")));
        let _ = state.db.audit(&s.username, &format!("update {}", K::KIND), target, detail).await;
        "saved"
    };
    Redirect::to(&format!("{}?msg={outcome}", url::<K>(def, &level))).into_response()
}

/// Delete the override at `level`, so that what it inherits applies again.
async fn reset_at<K: Kind>(
    state: &AppState,
    s: &Session,
    name: &str,
    level: Level,
    form: HashMap<String, String>,
) -> Response {
    if let Err(r) = check_csrf(s, &form) {
        return r;
    }
    let def = match find::<K>(s, name) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match K::remove(&state.db, K::name(def), level.as_ref().map(|u| u.id)).await {
        Ok(true) => {
            let target = Some(format!("{} {}", K::name(def), level_label(&level)));
            let _ = state.db.audit(&s.username, &format!("reset {}", K::KIND), target, None).await;
        }
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    Redirect::to(&format!("{}?msg=reset", url::<K>(def, &level))).into_response()
}

// ----- routes: `/admin/{kind}s/{name}` and `/admin/users/{id}/{kind}s/{name}` --------------

/// `GET /admin/{kind}s/{name}`: the server-wide editor.
pub(super) async fn edit<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Query(q): Query<FlashQuery>,
) -> Response {
    edit_at::<K>(&state, &s, &name, None, q.msg.as_deref()).await
}

/// `POST /admin/{kind}s/{name}`: save the server-wide version.
pub(super) async fn save<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    save_at::<K>(&state, &s, &name, None, form).await
}

/// `POST /admin/{kind}s/{name}/reset`: go back to the built-in texts.
pub(super) async fn reset<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path(name): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    reset_at::<K>(&state, &s, &name, None, form).await
}

/// `GET /admin/users/{id}/{kind}s/{name}`: an account's own version.
pub(super) async fn user_edit<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path((id, name)): Path<(i64, String)>,
    Query(q): Query<FlashQuery>,
) -> Response {
    match load_user(&state, &s, id).await {
        Ok(u) => edit_at::<K>(&state, &s, &name, Some(u), q.msg.as_deref()).await,
        Err(r) => r,
    }
}

/// `POST /admin/users/{id}/{kind}s/{name}`: save an account's own version.
pub(super) async fn user_save<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path((id, name)): Path<(i64, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    match load_user(&state, &s, id).await {
        Ok(u) => save_at::<K>(&state, &s, &name, Some(u), form).await,
        Err(r) => r,
    }
}

/// `POST /admin/users/{id}/{kind}s/{name}/reset`: go back to the server-wide version.
pub(super) async fn user_reset<K: Kind>(
    State(state): State<Arc<AppState>>,
    Admin(s): Admin,
    Path((id, name)): Path<(i64, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    match load_user(&state, &s, id).await {
        Ok(u) => reset_at::<K>(&state, &s, &name, Some(u), form).await,
        Err(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn skill_editor_form() {
        let def = &skills::catalog()[0];
        let t = Skills::from_post(&form(&[
            ("description", "  Find prior art. "),
            ("template", "Step one.\r\nTwo.\r\n\r\n"),
        ]));
        assert_eq!(
            t,
            SkillTexts {
                description: "Find prior art.".into(),
                template: "Step one.\nTwo.".into()
            }
        );
        assert!(Skills::validate(def, &t).is_ok());

        let errors = Skills::validate(
            def,
            &SkillTexts {
                description: "x".repeat(skills::MAX_DESCRIPTION + 1),
                template: "Search {{description}} with {{#if tool:nope}}it{{/if}}.".into(),
            },
        )
        .unwrap_err();
        assert!(errors[0].starts_with("The description is required"), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("a skill has no variables")), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("unknown tool 'nope'")), "{errors:?}");
        let empty = SkillTexts { description: String::new(), template: " ".into() };
        assert_eq!(Skills::validate(def, &empty).unwrap_err().len(), 2);
    }

    #[test]
    fn prompt_editor_form_and_what_is_stored() {
        let def = &prompts::catalog()[0];
        let t = Prompts::from_post(&form(&[
            ("title", " A title "),
            ("description", "d"),
            ("template", "x\r\n"),
        ]));
        assert_eq!((t.title.as_str(), t.template.as_str()), ("A title", "x"));
        let bad = Texts {
            title: "two\nlines".into(),
            description: String::new(),
            template: "{{#if}}".into(),
        };
        let errors = Prompts::validate(def, &bad).unwrap_err();
        assert!(errors.iter().any(|e| e == "The title must fit on one line."), "{errors:?}");
        assert!(errors.iter().any(|e| e.starts_with("The description is required")), "{errors:?}");
        assert!(errors.iter().any(|e| e.starts_with("Prompt text, ")), "{errors:?}");
        assert!(Prompts::validate(def, &def.defaults()).is_ok(), "the built-in text is valid");

        // Only the fields that differ from the inherited texts are stored.
        let inherited = def.defaults();
        let mut new = inherited.clone();
        new.title = "Another title".into();
        new.template = inherited.template.trim_end().to_string();
        let (o, changed) = Prompts::diff(def, Some(7), &new, &inherited, "admin");
        assert_eq!(changed, ["title"]);
        assert_eq!(
            (o.user_id, o.title.as_deref(), o.template.as_deref()),
            (Some(7), Some("Another title"), None)
        );
        // As posted: the editor trims the end of the text.
        let mut same = inherited.clone();
        same.template = inherited.template.trim_end().to_string();
        let (o, changed) = Prompts::diff(def, None, &same, &inherited, "admin");
        assert!(changed.is_empty() && Prompts::is_empty(&o));
    }

    #[test]
    fn urls_and_labels() {
        let p = &prompts::catalog()[0];
        let s = &skills::catalog()[0];
        assert_eq!(url::<Prompts>(p, &None), format!("/admin/prompts/{}", p.name));
        assert_eq!(url::<Skills>(s, &None), format!("/admin/skills/{}", s.name));
        assert_eq!(level_label(&None), "server-wide");
    }
}
