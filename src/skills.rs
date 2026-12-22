//! MCP skills (SEP-2640, extension `io.modelcontextprotocol/skills`): the prompt workflows, served
//! as skills a model loads by itself when a task matches (in Claude Code, also `/<server>:<skill>`).
//!
//! Each skill mirrors one prompt of [`crate::prompts`] and is listed to the users who may run that
//! prompt. A prompt is rendered from the arguments the user enters; a skill has none, so its text
//! (`src/skills/<name>.md`) says in words what the prompt decides from an argument ("if the user
//! gives a cut-off date, …"). It is still a template with `{{#if tool:…}}` and `{{#step}}`
//! blocks, rendered for each user from the tools they may call, so a skill never sends the model
//! to a tool it cannot use.
//!
//! Admins can override a skill's description and text in the admin UI, server-wide or for one
//! user, like a prompt's (`db::SkillOverride`): a user's override wins over the server-wide one,
//! which wins over the built-in text, field by field. A prompt's overrides do not apply to its
//! skill.
//!
//! A skill's files are resources under `skill://<name>/`: `SKILL.md` (frontmatter + rendered
//! text) and copies of the CQL guide and the glossary under `references/`, so that a client that
//! installs the skill has them at hand.

// This version ships no skills: see `prompts.rs`.
#![cfg_attr(not(test), allow(dead_code))]

use crate::db::SkillOverride;
use crate::guides;
use crate::prompts::{self, PromptDef, Template};
use rmcp::model::{Skill, SkillFrontmatter, SkillResource, SkillResources};
use serde_json::{json, Value};
use std::collections::HashMap;

/// A built-in skill (see the module docs).
pub struct SkillDef {
    /// Skill name: lower-case words joined by `-`.
    pub name: &'static str,
    /// The prompt it mirrors, which gives its required tools.
    pub prompt: &'static str,
    /// What the skill does and when to use it: the model reads it to decide whether to load it.
    pub description: &'static str,
    /// The text, from `src/skills/<name>.md`: a template without variables (see [`parse`]).
    template: &'static str,
}

/// Limits on override fields, checked when an admin saves one. The description limit is the
/// Agent Skills one; the text stays well under the 100 KB a client accepts for a file.
pub const MAX_DESCRIPTION: usize = 1024;
/// Longest text, in characters.
pub const MAX_TEMPLATE: usize = 50_000;

/// A skill's description and text after applying the overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillTexts {
    /// What the model reads to decide whether to load the skill.
    pub description: String,
    /// The text, as a template.
    pub template: String,
}

impl SkillTexts {
    /// These texts with an override's fields applied.
    pub fn with(&self, o: Option<&SkillOverride>) -> SkillTexts {
        let mut t = self.clone();
        if let Some(o) = o {
            if let Some(v) = &o.description {
                t.description = v.clone();
            }
            if let Some(v) = &o.template {
                t.template = v.clone();
            }
        }
        t
    }
}

/// URI scheme of skill files.
const SCHEME: &str = "skill://";
/// The main file of a skill, at `skill://<name>/SKILL.md`.
const SKILL_MD: &str = "SKILL.md";
/// MIME type of every skill file.
const MARKDOWN: &str = "text/markdown";

/// Supporting files every skill carries: path in the skill, and text.
fn references() -> [(&'static str, &'static str); 2] {
    let text = |uri| guides::find(uri).map(|g| g.text).unwrap_or_default();
    [
        ("references/cql.md", text(guides::CQL_URI)),
        ("references/glossary.md", text(guides::GLOSSARY_URI)),
    ]
}

/// The built-in skills, one per prompt workflow: none in this version.
#[cfg(not(test))]
static CATALOG: &[SkillDef] = &[];

/// The skill of the sample prompt, for the tests.
#[cfg(test)]
static CATALOG: &[SkillDef] = &[SkillDef {
    name: "sample-search",
    prompt: "sample_search",
    description: "A sample skill for the tests.",
    template: "# Sample search\n\n\
        {{#step tool:cpc_title_search}}Find codes with cpc_title_search.{{/step}}\n\
        {{#step}}Run published_search, then published_retrieve.{{/step}}\n\
        {{#step tool:published_fulltext}}Read claims with published_fulltext{{#if service:uspto}}, US too{{/if}}.{{/step}}",
}];

/// The built-in skills.
pub fn catalog() -> &'static [SkillDef] {
    CATALOG
}

/// One rendered skill: its files, `SKILL.md` first.
pub struct Rendered {
    /// The skill rendered.
    pub def: &'static SkillDef,
    /// Its description after overrides.
    pub description: String,
    /// `(URI, text)` of each file, `SKILL.md` first.
    pub files: Vec<(String, String)>,
}

impl SkillDef {
    /// The prompt this skill mirrors.
    pub fn prompt_def(&self) -> &'static PromptDef {
        prompts::find(self.prompt).expect("every catalogue skill names a prompt of `prompts::CATALOG` (test every_skill_is_valid_and_mirrors_a_prompt)")
    }

    /// Whether a user who may call the tools `may_use` accepts can run this skill: the same rule as
    /// its prompt (every required tool callable).
    pub fn available(&self, may_use: &dyn Fn(&str) -> bool) -> bool {
        self.prompt_def().available(may_use)
    }

    /// The URI of this skill's `SKILL.md`.
    pub fn uri(&self) -> String {
        format!("{SCHEME}{}/{SKILL_MD}", self.name)
    }

    /// The built-in description and text, before overrides.
    pub fn defaults(&self) -> SkillTexts {
        SkillTexts { description: self.description.into(), template: self.template.into() }
    }

    /// Applies `layers` in order (server-wide first, then the user's), each field independently.
    pub fn resolve(&self, layers: &[&SkillOverride]) -> SkillTexts {
        layers.iter().fold(self.defaults(), |t, l| t.with(Some(l)))
    }

    /// The texts for one user, from all stored overrides that may apply to them.
    pub fn resolve_for(&self, overrides: &[SkillOverride], user_id: i64) -> SkillTexts {
        let server = overrides.iter().find(|o| o.skill == self.name && o.user_id.is_none());
        let user = overrides.iter().find(|o| o.skill == self.name && o.user_id == Some(user_id));
        self.resolve(&server.into_iter().chain(user).collect::<Vec<_>>())
    }

    /// `SKILL.md` from `texts`, for a user who may call the tools `may_use` accepts. A stored text
    /// that no longer parses (e.g. after an upgrade removed a tool) falls back to the built-in one.
    pub fn skill_md(&self, texts: &SkillTexts, may_use: &dyn Fn(&str) -> bool) -> String {
        let template = parse(&texts.template).unwrap_or_else(|errors| {
            tracing::warn!(skill = self.name, ?errors, "stored skill text is invalid; using the built-in one");
            parse(self.template).expect(
                "the built-in texts are compiled in and parse (test skill_texts_only_name_tools_the_user_may_call)",
            )
        });
        skill_md(self.name, &texts.description, &template, may_use)
    }

    /// Every file of this skill for one user, from texts already resolved for them.
    pub fn render(&'static self, texts: &SkillTexts, may_use: &dyn Fn(&str) -> bool) -> Rendered {
        let root = format!("{SCHEME}{}/", self.name);
        let mut files = vec![(self.uri(), self.skill_md(texts, may_use))];
        files.extend(
            references().iter().map(|(path, text)| (format!("{root}{path}"), text.to_string())),
        );
        Rendered { def: self, description: texts.description.clone(), files }
    }
}

/// Parses a skill text: a template without variables.
pub fn parse(src: &str) -> Result<Template, Vec<String>> {
    Template::parse_with(src, &[])
}

/// `SKILL.md`: the frontmatter, then the text rendered with the user's tools.
pub fn skill_md(
    name: &str,
    description: &str,
    template: &Template,
    may_use: &dyn Fn(&str) -> bool,
) -> String {
    let body = template.render(&HashMap::new(), may_use);
    // A JSON string is a valid YAML scalar, so a ':' or a quote cannot break the frontmatter.
    let description =
        serde_json::to_string(description).expect("serializing a plain `&str` to JSON cannot fail");
    format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n")
}

/// Advice that does not block saving: tools named where some users may not call them.
pub fn warnings(def: &SkillDef, template: &Template) -> Vec<String> {
    // A skill has no arguments, so the prompt's warning about ignored arguments does not apply.
    template
        .warnings(def.prompt_def())
        .into_iter()
        .filter(|w| !w.starts_with("The template does not use"))
        .collect()
}

/// The built-in skill named `name`.
pub fn find(name: &str) -> Option<&'static SkillDef> {
    catalog().iter().find(|s| s.name == name)
}

impl Rendered {
    /// The `skills/list` and `skills/get` entry: frontmatter, and every file's digest and size.
    pub fn entry(&self) -> Skill {
        let files = self
            .files
            .iter()
            .map(|(uri, text)| SkillResource::from_bytes(uri, text.as_bytes()))
            .collect();
        Skill::new(
            self.def.uri(),
            SkillFrontmatter::new(self.def.name, self.description.as_str()),
            SkillResources::Files(files),
        )
    }
}

/// Who the skills are rendered for: the tools they may call, and the overrides that apply.
pub struct Viewer<'a> {
    /// Whether the user may call a tool, by name.
    pub may_use: &'a dyn Fn(&str) -> bool,
    /// The user's id, to pick their own overrides.
    pub user_id: i64,
    /// All stored skill overrides; those for other users are ignored.
    pub overrides: &'a [SkillOverride],
}

impl Viewer<'_> {
    /// Skill `s` with this viewer's overrides and tools.
    fn render(&self, s: &'static SkillDef) -> Rendered {
        s.render(&s.resolve_for(self.overrides, self.user_id), self.may_use)
    }
}

/// The skills a user may run, rendered for them.
pub fn for_user(v: &Viewer) -> Vec<Rendered> {
    CATALOG.iter().filter(|s| s.available(v.may_use)).map(|s| v.render(s)).collect()
}

/// The skill whose `SKILL.md` is at `uri`, if the user may run it.
pub fn get(uri: &str, v: &Viewer) -> Option<Rendered> {
    CATALOG.iter().find(|s| s.uri() == uri && s.available(v.may_use)).map(|s| v.render(s))
}

/// `resources/read` of a skill file: None when the URI is not a file of a skill the user may run.
pub fn read(uri: &str, v: &Viewer) -> Option<Value> {
    let name = uri.strip_prefix(SCHEME)?.split('/').next()?;
    let skill = CATALOG.iter().find(|s| s.name == name && s.available(v.may_use))?;
    let (uri, text) = v.render(skill).files.into_iter().find(|(u, _)| u == uri)?;
    Some(json!({ "contents": [{ "uri": uri, "mimeType": MARKDOWN, "text": text }] }))
}

/// Whether `uri` is under `skill://`, so `resources/read` should look for it here.
pub fn is_skill_uri(uri: &str) -> bool {
    uri.starts_with(SCHEME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn everything(_: &str) -> bool {
        true
    }

    fn viewer<'a>(may_use: &'a dyn Fn(&str) -> bool, overrides: &'a [SkillOverride]) -> Viewer<'a> {
        Viewer { may_use, user_id: 7, overrides }
    }

    fn built_in(s: &'static SkillDef, may_use: &dyn Fn(&str) -> bool) -> Rendered {
        s.render(&s.defaults(), may_use)
    }

    fn over(
        skill: &str,
        user_id: Option<i64>,
        description: Option<&str>,
        template: Option<&str>,
    ) -> SkillOverride {
        SkillOverride {
            skill: skill.into(),
            user_id,
            description: description.map(Into::into),
            template: template.map(Into::into),
            updated_at: 0,
            updated_by: "admin".into(),
        }
    }

    #[test]
    fn every_skill_is_valid_and_mirrors_a_prompt() {
        assert_eq!(CATALOG.len(), prompts::catalog().len());
        for s in catalog() {
            assert_eq!(s.prompt.replace('_', "-"), s.name);
            let r = built_in(s, &everything);
            r.entry().validate().unwrap_or_else(|e| panic!("{}: {e}", s.name));
            assert!(s.description.chars().count() <= MAX_DESCRIPTION, "{}", s.name);
            assert!(s.template.chars().count() <= MAX_TEMPLATE, "{}", s.name);
            // Within the limits Claude Code puts on a skill file and a whole skill.
            assert!(r.files.iter().all(|(_, t)| t.len() < 100_000));
            assert!(r.files.iter().map(|(_, t)| t.len()).sum::<usize>() < 400_000);
            assert!(r.files.iter().all(|(_, t)| !t.is_empty()));
        }
        let all = for_user(&viewer(&everything, &[]));
        rmcp::model::validate_skills(&all.iter().map(Rendered::entry).collect::<Vec<_>>()).unwrap();
    }

    #[test]
    fn skill_md_has_frontmatter_and_no_template_tags() {
        for s in catalog() {
            let md = s.skill_md(&s.defaults(), &everything);
            let fm = md.strip_prefix("---\n").and_then(|r| r.split_once("\n---\n")).unwrap().0;
            assert!(fm.starts_with(&format!("name: {}\ndescription: \"", s.name)), "{fm}");
            assert!(!md.contains("{{") && !md.contains("}}"), "{}", s.name);
            assert!(md.contains("\n1. "), "{}: numbered steps", s.name);
        }
    }

    #[test]
    fn skill_texts_only_name_tools_the_user_may_call() {
        // The check the admin UI runs on prompt templates.
        for s in catalog() {
            assert_eq!(
                warnings(s, &parse(s.template).unwrap()),
                Vec::<String>::new(),
                "{}",
                s.name
            );
        }
    }

    #[test]
    fn skill_texts_have_no_variables() {
        let errors = parse("Search {{description}} now").unwrap_err();
        assert!(errors[0].contains("a skill has no variables"), "{errors:?}");
    }

    #[test]
    fn rendering_follows_the_users_tools() {
        let s = find("sample-search").unwrap();
        let all = s.skill_md(&s.defaults(), &everything);
        assert!(all.contains("published_fulltext") && all.contains(", US too"), "{all}");
        assert!(!s
            .skill_md(&s.defaults(), &|t: &str| !t.starts_with("service:"))
            .contains(", US too"));
        let few = |t: &str| ["published_search", "published_retrieve"].contains(&t);
        let md = s.skill_md(&s.defaults(), &few);
        assert!(!md.contains("published_fulltext") && !md.contains("cpc_title_search"), "{md}");
        // The digests differ, so a client sees that the skill changed with the user's access.
        assert_ne!(built_in(s, &everything).entry(), built_in(s, &few).entry());
    }

    #[test]
    fn overrides_apply_field_by_field_user_over_server() {
        let s = find("sample-search").unwrap();
        let o = [
            over("sample-search", None, Some("Server description."), Some("Server text.")),
            over(
                "sample-search",
                Some(7),
                None,
                Some("{{#if tool:published_fulltext}}Read it.{{/if}} Own text."),
            ),
            over("sample-search", Some(8), Some("Someone else's."), None),
            over("other-skill", Some(7), Some("Not this skill."), None),
        ];
        let t = s.resolve_for(&o, 7);
        assert_eq!(t.description, "Server description.");
        assert!(t.template.ends_with("Own text."));
        let r = get(&s.uri(), &viewer(&everything, &o)).unwrap();
        assert_eq!(r.entry().frontmatter.description, "Server description.");
        assert!(r.files[0].1.ends_with("\n\nRead it. Own text.\n"), "{}", r.files[0].1);
        // Another user gets the server-wide text; a user without the tool loses the guarded part.
        assert_eq!(s.resolve_for(&o, 9).template, "Server text.");
        let no_map = |t: &str| t != "published_fulltext";
        assert!(s.skill_md(&t, &no_map).ends_with("\n\nOwn text.\n"));
    }

    #[test]
    fn an_invalid_stored_text_falls_back_to_the_built_in_one() {
        let s = find("sample-search").unwrap();
        let t =
            SkillTexts { description: "D".into(), template: "{{#if tool:gone}}x{{/if}}".into() };
        let md = s.skill_md(&t, &everything);
        assert!(md.contains("description: \"D\"") && md.contains("# Sample search"), "{md}");
    }

    #[test]
    fn listing_and_reads_respect_access() {
        let none = |_: &str| false;
        let v = viewer(&none, &[]);
        assert!(for_user(&v).is_empty());
        assert!(get("skill://sample-search/SKILL.md", &v).is_none());
        assert!(read("skill://sample-search/SKILL.md", &v).is_none());

        let v = viewer(&everything, &[]);
        let r = get("skill://sample-search/SKILL.md", &v).unwrap();
        for (uri, text) in &r.files {
            let got = read(uri, &v).unwrap();
            assert_eq!(got["contents"][0]["text"], json!(text));
        }
        assert!(read("skill://sample-search/nope.md", &v).is_none());
        assert!(read("skill://nope/SKILL.md", &v).is_none());
        assert!(get("skill://sample-search/references/cql.md", &v).is_none());
    }
}
