//! MCP prompt catalogue: ready-made patent workflows a user picks in their client (in Claude Code,
//! `/mcp__<server>__<prompt>`).
//!
//! Prompts have no permission of their own. A prompt is listed when the user may call all of its
//! required tools, and the parts of its template guarded by an optional tool are left out when the
//! user may not call that tool, so a prompt never sends the model to a tool it cannot use.
//!
//! Each prompt's text is a template (`src/prompts/<name>.txt`) that admins can override in the
//! admin UI, server-wide or for one user; the title and description can be overridden too. A
//! user's override wins over the server-wide one, which wins over the built-in default, field by
//! field. Template syntax:
//!
//! - `{{var}}`: the value of a variable (the prompt's arguments, plus computed values such as
//!   `since`), or nothing when it has no value;
//! - `{{#if cond...}} ... {{else}} ... {{/if}}`: kept when every condition holds. A condition is
//!   `tool:<name>` (the user may call that tool), `service:<slug>` (this server has that
//!   service's key, e.g. `service:uspto`; see [`with_services`]) or a variable name (it has a
//!   value), each optionally negated with `!`;
//! - `{{#step cond...}} ... {{/step}}`: a numbered step ("1. ", "2. ", ...), optionally guarded
//!   like `#if`. Steps left out do not use up a number.
//!
//! A line that holds only block tags, or only blocks left out, is removed with its line break,
//! so guarded lines leave no blank line behind.

// This version ships no prompts: the catalogue is empty outside the tests, so parts of the machinery
// have no caller in a normal build.
#![cfg_attr(not(test), allow(dead_code))]

use crate::db::PromptOverride;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// One argument of a prompt, as `prompts/list` describes it.
pub struct ArgDef {
    /// Its name, also the template variable holding its value.
    pub name: &'static str,
    /// What to enter, shown by the client.
    pub description: &'static str,
    /// Whether the prompt cannot be run without it.
    pub required: bool,
    /// Example value for the admin preview.
    pub sample: &'static str,
}

/// A template variable that is not an argument.
pub struct VarDef {
    /// Its name in the template.
    pub name: &'static str,
    /// What it holds, for the admin editor.
    pub description: &'static str,
}

/// Computes a prompt's extra variables from its arguments, or says what is wrong with them.
type Values = fn(&Args) -> Result<HashMap<&'static str, String>, String>;

/// A built-in prompt (see the module docs).
pub struct PromptDef {
    /// The prompt's name in `prompts/list` (snake case).
    pub name: &'static str,
    /// The title clients show.
    pub title: &'static str,
    /// What the prompt does, shown by the client.
    pub description: &'static str,
    /// Its arguments.
    pub args: &'static [ArgDef],
    /// Variables computed from the arguments, besides the arguments themselves.
    pub computed: &'static [VarDef],
    /// Tools the workflow cannot do without.
    pub requires: &'static [&'static str],
    /// The built-in template.
    pub template: &'static str,
    /// Computes the [`PromptDef::computed`] variables.
    values: Values,
}

/// Limits on override fields, checked when an admin saves one.
pub const MAX_TITLE: usize = 100;
/// Longest description, in characters.
pub const MAX_DESCRIPTION: usize = 500;
/// Longest template, in characters.
pub const MAX_TEMPLATE: usize = 20_000;

/// A prompt's title, description and template after applying the overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texts {
    /// The title clients show.
    pub title: String,
    /// The description clients show.
    pub description: String,
    /// The template text (see the module docs).
    pub template: String,
}

impl Texts {
    /// These texts with an override's fields applied.
    pub fn with(&self, o: Option<&PromptOverride>) -> Texts {
        let mut t = self.clone();
        if let Some(o) = o {
            if let Some(v) = &o.title {
                t.title = v.clone();
            }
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

impl PromptDef {
    /// Whether a user who may call the tools `may_use` accepts can run this prompt: every required
    /// tool is callable.
    pub fn available(&self, may_use: &dyn Fn(&str) -> bool) -> bool {
        self.requires.iter().all(|t| may_use(t))
    }

    /// The built-in title, description and template, before overrides.
    pub fn defaults(&self) -> Texts {
        Texts {
            title: self.title.into(),
            description: self.description.into(),
            template: self.template.into(),
        }
    }

    /// Applies `layers` in order (server-wide first, then the user's), each field independently.
    pub fn resolve(&self, layers: &[&PromptOverride]) -> Texts {
        layers.iter().fold(self.defaults(), |t, l| t.with(Some(l)))
    }

    /// The texts for one user, from all stored overrides that may apply to them.
    pub fn resolve_for(&self, overrides: &[PromptOverride], user_id: i64) -> Texts {
        let server = overrides.iter().find(|o| o.prompt == self.name && o.user_id.is_none());
        let user = overrides.iter().find(|o| o.prompt == self.name && o.user_id == Some(user_id));
        self.resolve(&server.into_iter().chain(user).collect::<Vec<_>>())
    }

    /// This prompt's `prompts/list` entry, with `texts` after overrides.
    pub fn to_mcp(&self, texts: &Texts) -> Value {
        let args: Vec<Value> = self
            .args
            .iter()
            .map(
                |a| json!({ "name": a.name, "description": a.description, "required": a.required }),
            )
            .collect();
        json!({ "name": self.name, "title": texts.title, "description": texts.description, "arguments": args })
    }

    /// Every variable a template may use: the arguments, then the computed ones.
    pub fn var_names(&self) -> Vec<&'static str> {
        self.args.iter().map(|a| a.name).chain(self.computed.iter().map(|v| v.name)).collect()
    }

    /// The `prompts/get` result, or an error message for invalid arguments. A stored template
    /// that no longer parses (e.g. after an upgrade removed a variable) falls back to the default.
    pub fn get(
        &self,
        texts: &Texts,
        arguments: &Map<String, Value>,
        may_use: &dyn Fn(&str) -> bool,
    ) -> Result<Value, String> {
        let args = Args::parse(self, arguments)?;
        let text = match Template::parse(&texts.template, self) {
            Ok(t) => self.render_with(&t, &args, may_use)?,
            Err(errors) => {
                tracing::warn!(
                    prompt = self.name,
                    ?errors,
                    "stored prompt template is invalid; using the default"
                );
                self.render_with(
                    &Template::parse(self.template, self).map_err(|e| e.join("; "))?,
                    &args,
                    may_use,
                )?
            }
        };
        Ok(json!({
            "description": texts.description,
            "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
        }))
    }

    /// Render template `t` with the arguments and the variables computed from them.
    fn render_with(
        &self,
        t: &Template,
        args: &Args,
        may_use: &dyn Fn(&str) -> bool,
    ) -> Result<String, String> {
        let mut values = (self.values)(args)?;
        for a in self.args {
            if let Some(v) = args.opt(a.name) {
                values.entry(a.name).or_insert_with(|| v.to_string());
            }
        }
        Ok(t.render(&values, may_use))
    }

    /// Renders a template for the admin preview with the sample arguments: the required ones
    /// only, or all of them.
    pub fn preview(
        &self,
        t: &Template,
        all_args: bool,
        may_use: &dyn Fn(&str) -> bool,
    ) -> Result<String, String> {
        let m: Map<String, Value> = self
            .args
            .iter()
            .filter(|a| all_args || a.required)
            .map(|a| (a.name.to_string(), Value::String(a.sample.to_string())))
            .collect();
        self.render_with(t, &Args::parse(self, &m)?, may_use)
    }
}

/// The built-in prompts.
pub fn catalog() -> &'static [PromptDef] {
    CATALOG
}

/// The built-in prompt named `name`.
pub fn find(name: &str) -> Option<&'static PromptDef> {
    catalog().iter().find(|p| p.name == name)
}

// ----- arguments ----------------------------------------------------------

/// Prompt arguments: MCP sends them as strings. Blank values count as absent.
pub struct Args(Map<String, Value>);

impl Args {
    /// The arguments of a `prompts/get`, trimmed, refusing non-string values and missing required
    /// arguments.
    fn parse(def: &PromptDef, arguments: &Map<String, Value>) -> Result<Args, String> {
        let mut out = Map::new();
        for (k, v) in arguments {
            let s = v.as_str().ok_or_else(|| format!("Argument '{k}' must be a string"))?.trim();
            if !s.is_empty() {
                out.insert(k.clone(), Value::String(s.to_string()));
            }
        }
        for a in def.args.iter().filter(|a| a.required) {
            if !out.contains_key(a.name) {
                return Err(format!("Missing required argument '{}'", a.name));
            }
        }
        Ok(Args(out))
    }

    /// The value of argument `name`, if given.
    fn opt(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str)
    }

    /// Argument `name` as a whole number up to `max`, or `default` when absent.
    fn count(&self, name: &str, default: u32, max: u32) -> Result<String, String> {
        match self.opt(name) {
            None => Ok(default.to_string()),
            Some(s) => s
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=max).contains(n))
                .map(|n| n.to_string())
                .ok_or_else(|| format!("Argument '{name}' must be a whole number from 1 to {max}")),
        }
    }

    /// A date as YYYYMMDD (CQL), from 'YYYY-MM-DD' or 'YYYYMMDD'.
    fn date(&self, name: &str) -> Result<Option<String>, String> {
        let Some(s) = self.opt(name) else { return Ok(None) };
        let digits: String = s.chars().filter(|c| *c != '-').collect();
        let valid = digits.len() == 8
            && digits.chars().all(|c| c.is_ascii_digit())
            && matches!(digits[4..6].parse::<u32>(), Ok(1..=12))
            && matches!(digits[6..8].parse::<u32>(), Ok(1..=31));
        if valid {
            Ok(Some(digits))
        } else {
            Err(format!("Argument '{name}' must be a date as YYYY-MM-DD, e.g. 2020-03-15"))
        }
    }
}

// ----- templates ----------------------------------------------------------

/// A condition of an `#if` or `#step` block; the `bool` is `false` when negated with `!`.
#[derive(Debug)]
enum Cond {
    /// `tool:<name>`: the user may call that tool.
    Tool(String, bool),
    /// A service whose key the server has, by its [`Provider`] slug.
    Service(String, bool),
    /// A variable name: it has a value.
    Var(String, bool),
}

use crate::sources::Provider;

/// The condition `service:<slug>` as `may_use` is asked it.
const SERVICE: &str = "service:";

/// `may_use` that also answers `service:<slug>` conditions: true when `sources` has that service's
/// key. The renderer asks `may_use` both questions, so the server's configuration reaches every
/// rendered prompt and skill through the same check as the user's tools.
pub fn with_services<'a>(
    may_use: impl Fn(&str) -> bool + 'a,
    may_reach: impl Fn(&str) -> bool + 'a,
    sources: &'a crate::sources::Sources,
) -> impl Fn(&str) -> bool + 'a {
    // A `service:` condition holds when the server has the key and the caller may reach the
    // service (the key slugs are the services' ids).
    move |n: &str| match n.strip_prefix(SERVICE) {
        Some(slug) => {
            Provider::ALL.iter().any(|p| p.slug() == slug && sources.has_key(*p)) && may_reach(slug)
        }
        None => may_use(n),
    }
}

/// The kind of a block tag.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum BlockKind {
    /// `{{#if …}}`, with an optional `{{else}}`.
    If,
    /// `{{#step …}}`, a numbered step.
    Step,
}

/// A piece of a parsed template.
#[derive(Debug)]
enum Node {
    /// Text and the line it starts on.
    Text(String, usize),
    /// `{{var}}`.
    Var(String),
    /// An `#if` or `#step` block.
    Block {
        /// Which tag opened it.
        kind: BlockKind,
        /// Its conditions, all of which must hold.
        conds: Vec<Cond>,
        /// What is kept when they hold.
        then: Vec<Node>,
        /// What is kept when they do not (`{{else}}`; always empty for a step).
        otherwise: Vec<Node>,
    },
}

/// A parsed, validated template.
#[derive(Debug)]
pub struct Template(Vec<Node>);

/// Marks where a block tag stood; lines made only of these are dropped after rendering.
const MARK: char = '\u{1}';

/// A block whose closing tag the parser has not reached yet.
struct Open {
    /// Which tag opened it.
    kind: BlockKind,
    /// Its conditions.
    conds: Vec<Cond>,
    /// The nodes before `{{else}}` (or all of them, without one).
    then: Vec<Node>,
    /// The nodes after `{{else}}`, once it was seen.
    otherwise: Option<Vec<Node>>,
    /// The line it was opened on, for error messages.
    line: usize,
}

/// How the opening tag of `kind` is written, for error messages.
fn tag_name(kind: BlockKind) -> &'static str {
    match kind {
        BlockKind::If => "#if",
        BlockKind::Step => "#step",
    }
}

impl Template {
    /// Parses `src` and checks it against the prompt's variables and the tool catalogue.
    /// Errors carry 1-based line numbers.
    pub fn parse(src: &str, def: &PromptDef) -> Result<Template, Vec<String>> {
        Template::parse_with(src, &def.var_names())
    }

    /// Parses `src` with only the variables in `vars` (none for a skill, whose text is fixed).
    pub fn parse_with(src: &str, vars: &[&str]) -> Result<Template, Vec<String>> {
        let mut errors = vec![];
        let mut root: Vec<Node> = vec![];
        let mut stack: Vec<Open> = vec![];
        let mut rest = src;
        let mut line = 1;

        fn push(stack: &mut [Open], root: &mut Vec<Node>, n: Node) {
            match stack.last_mut() {
                Some(o) => o.otherwise.as_mut().unwrap_or(&mut o.then).push(n),
                None => root.push(n),
            }
        }

        while !rest.is_empty() {
            let Some(start) = rest.find("{{") else {
                push(&mut stack, &mut root, Node::Text(rest.to_string(), line));
                break;
            };
            if start > 0 {
                push(&mut stack, &mut root, Node::Text(rest[..start].to_string(), line));
                line += rest[..start].matches('\n').count();
            }
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else {
                errors.push(format!("line {line}: '{{{{' is not closed with '}}}}'"));
                break;
            };
            let tag = after[..end].trim();
            let tag_line = line;
            line += after[..end].matches('\n').count();
            rest = &after[end + 2..];

            let parse_conds = |s: &str, errors: &mut Vec<String>| -> Vec<Cond> {
                s.split_whitespace()
                    .filter_map(|c| {
                        let (neg, c) = c.strip_prefix('!').map_or((false, c), |c| (true, c));
                        if let Some(t) = c.strip_prefix("tool:") {
                            if crate::tools::find(t).is_none() {
                                errors.push(format!("line {tag_line}: unknown tool '{t}'"));
                            }
                            Some(Cond::Tool(t.to_string(), !neg))
                        } else if let Some(s) = c.strip_prefix(SERVICE) {
                            if !Provider::ALL.iter().any(|p| p.slug() == s) {
                                let known: Vec<&str> = Provider::ALL.iter().map(|p| p.slug()).collect();
                                errors.push(format!(
                                    "line {tag_line}: unknown service '{s}' (services: {})",
                                    known.join(", ")
                                ));
                            }
                            Some(Cond::Service(s.to_string(), !neg))
                        } else if vars.contains(&c) {
                            Some(Cond::Var(c.to_string(), !neg))
                        } else {
                            errors.push(if vars.is_empty() {
                                format!("line {tag_line}: unknown condition '{c}' (a skill has no variables: use tool:<name> or service:<slug>)")
                            } else {
                                format!("line {tag_line}: unknown condition '{c}' (use tool:<name>, service:<slug> or a variable)")
                            });
                            None
                        }
                    })
                    .collect()
            };
            // `#if` and `#step` followed by conditions (or nothing).
            let block = |prefix: &str| {
                tag.strip_prefix(prefix)
                    .filter(|c| c.is_empty() || c.starts_with(char::is_whitespace))
            };

            if let Some(c) = block("#if") {
                let conds = parse_conds(c, &mut errors);
                if conds.is_empty() {
                    errors
                        .push(format!("line {tag_line}: {{{{#if}}}} needs at least one condition"));
                }
                stack.push(Open {
                    kind: BlockKind::If,
                    conds,
                    then: vec![],
                    otherwise: None,
                    line: tag_line,
                });
            } else if let Some(c) = block("#step") {
                if stack.iter().any(|o| o.kind == BlockKind::Step) {
                    errors.push(format!("line {tag_line}: a step cannot contain another step"));
                }
                let conds = parse_conds(c, &mut errors);
                stack.push(Open {
                    kind: BlockKind::Step,
                    conds,
                    then: vec![],
                    otherwise: None,
                    line: tag_line,
                });
            } else if tag == "else" {
                match stack.last_mut() {
                    Some(o) if o.kind == BlockKind::If && o.otherwise.is_none() => {
                        o.otherwise = Some(vec![])
                    }
                    Some(o) if o.kind == BlockKind::If => errors.push(format!(
                        "line {tag_line}: second {{{{else}}}} in the same {{{{#if}}}}"
                    )),
                    _ => errors.push(format!("line {tag_line}: {{{{else}}}} outside {{{{#if}}}}")),
                }
            } else if tag == "/if" || tag == "/step" {
                let kind = if tag == "/if" { BlockKind::If } else { BlockKind::Step };
                match stack.pop() {
                    Some(o) if o.kind == kind => {
                        let n = Node::Block {
                            kind,
                            conds: o.conds,
                            then: o.then,
                            otherwise: o.otherwise.unwrap_or_default(),
                        };
                        push(&mut stack, &mut root, n);
                    }
                    Some(o) => {
                        errors.push(format!(
                            "line {tag_line}: {{{{{tag}}}}} closes the {{{{{}}}}} of line {}",
                            tag_name(o.kind),
                            o.line
                        ));
                        return Err(errors);
                    }
                    None => errors
                        .push(format!("line {tag_line}: {{{{{tag}}}}} without an opening tag")),
                }
            } else if vars.contains(&tag) {
                push(&mut stack, &mut root, Node::Var(tag.to_string()));
            } else if tag.starts_with('#') {
                errors
                    .push(format!("line {tag_line}: unknown tag '{{{{{tag}}}}}' (tags: #if, #step, else, /if, /step)"));
            } else if vars.is_empty() {
                errors.push(format!(
                    "line {tag_line}: '{{{{{tag}}}}}': a skill has no variables, so say in words what the model \
                     should do with what the user gives"
                ));
            } else {
                errors.push(format!(
                    "line {tag_line}: unknown variable '{{{{{tag}}}}}' (variables: {})",
                    vars.join(", ")
                ));
            }
        }
        for o in &stack {
            errors.push(format!("line {}: {{{{{}}}}} is never closed", o.line, tag_name(o.kind)));
        }
        if errors.is_empty() {
            Ok(Template(root))
        } else {
            Err(errors)
        }
    }

    /// The template's text for these variable values and tools: blocks whose conditions fail are
    /// left out, steps numbered, and lines left holding only block tags removed.
    pub fn render(
        &self,
        values: &HashMap<&'static str, String>,
        may_use: &dyn Fn(&str) -> bool,
    ) -> String {
        fn holds(
            conds: &[Cond],
            values: &HashMap<&'static str, String>,
            may_use: &dyn Fn(&str) -> bool,
        ) -> bool {
            conds.iter().all(|c| match c {
                Cond::Tool(t, want) => may_use(t) == *want,
                Cond::Service(s, want) => may_use(&format!("{SERVICE}{s}")) == *want,
                Cond::Var(v, want) => values.contains_key(v.as_str()) == *want,
            })
        }
        fn walk(
            nodes: &[Node],
            values: &HashMap<&'static str, String>,
            may_use: &dyn Fn(&str) -> bool,
            out: &mut String,
            step: &mut u32,
        ) {
            for n in nodes {
                match n {
                    // Text and values cannot carry the marker, or they could remove lines.
                    Node::Text(t, _) => out.push_str(&t.replace(MARK, "")),
                    Node::Var(v) => out.push_str(
                        &values.get(v.as_str()).map(|v| v.replace(MARK, "")).unwrap_or_default(),
                    ),
                    Node::Block { kind, conds, then, otherwise } => {
                        out.push(MARK);
                        if holds(conds, values, may_use) {
                            if *kind == BlockKind::Step {
                                *step += 1;
                                out.push_str(&format!("{step}. "));
                            }
                            walk(then, values, may_use, out, step);
                        } else {
                            walk(otherwise, values, may_use, out, step);
                        }
                        out.push(MARK);
                    }
                }
            }
        }
        let mut raw = String::new();
        walk(&self.0, values, may_use, &mut raw, &mut 0);
        let lines: Vec<&str> = raw
            .split('\n')
            .filter(|l| !(l.contains(MARK) && l.chars().all(|c| c == MARK || c.is_whitespace())))
            .collect();
        lines.join("\n").replace(MARK, "").trim().to_string()
    }

    /// Advice that does not block saving: tools mentioned where some users may not call them,
    /// and required arguments the template ignores.
    pub fn warnings(&self, def: &PromptDef) -> Vec<String> {
        struct Walk<'a> {
            def: &'a PromptDef,
            out: Vec<String>,
            seen: HashSet<String>,
            used: HashSet<String>,
        }
        impl Walk<'_> {
            fn nodes(&mut self, nodes: &[Node], guaranteed: &HashSet<String>) {
                for n in nodes {
                    match n {
                        Node::Text(t, line) => self.text(t, *line, guaranteed),
                        Node::Var(v) => {
                            self.used.insert(v.clone());
                        }
                        Node::Block { conds, then, otherwise, .. } => {
                            let mut g = guaranteed.clone();
                            for c in conds {
                                match c {
                                    Cond::Var(v, _) => {
                                        self.used.insert(v.clone());
                                    }
                                    Cond::Tool(t, true) => {
                                        g.insert(t.clone());
                                    }
                                    Cond::Tool(_, false) | Cond::Service(..) => {}
                                }
                            }
                            self.nodes(then, &g);
                            // The else branch runs when some condition fails, which guarantees a
                            // tool only for a lone negated one: {{#if !tool:x}}…{{else}} has x.
                            let mut ge = guaranteed.clone();
                            if let [Cond::Tool(t, false)] = conds.as_slice() {
                                ge.insert(t.clone());
                            }
                            self.nodes(otherwise, &ge);
                        }
                    }
                }
            }

            fn text(&mut self, t: &str, line: usize, guaranteed: &HashSet<String>) {
                let mut at = 0;
                for word in t.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                    // Only names with an underscore: 'family' and 'legal' are also plain words.
                    if word.contains('_')
                        && crate::tools::find(word).is_some()
                        && !guaranteed.contains(word)
                        && !self.def.requires.contains(&word)
                        && self.seen.insert(word.to_string())
                    {
                        let l = line + t[..at].matches('\n').count();
                        self.out.push(format!(
                            "line {l}: mentions {word}, which is not a required tool of this prompt, so users without \
                             it would be sent to a tool they cannot call. Put it inside {{{{#if tool:{word}}}}}…{{{{/if}}}} \
                             or {{{{#step tool:{word}}}}}…{{{{/step}}}}."
                        ));
                    }
                    at += word.len() + 1;
                }
            }
        }
        let mut w = Walk { def, out: vec![], seen: HashSet::new(), used: HashSet::new() };
        w.nodes(&self.0, &HashSet::new());
        for a in def.args.iter().filter(|a| a.required) {
            if !w.used.contains(a.name) {
                w.out.push(format!(
                    "The template does not use {{{{{}}}}}: what the user enters there is ignored.",
                    a.name
                ));
            }
        }
        w.out
    }
}

// ----- prompts ------------------------------------------------------------

/// `classify_invention`: how many symbols to propose.
/// The built-in prompts: none in this version.
#[cfg(not(test))]
static CATALOG: &[PromptDef] = &[];

/// A neutral stand-in, so that the tests can exercise the machinery.
#[cfg(test)]
static CATALOG: &[PromptDef] = &[PromptDef {
    name: "sample_search",
    title: "Sample search",
    description: "A sample prompt for the tests.",
    args: &[
        ArgDef {
            name: "description",
            required: true,
            sample: "A bicycle frame",
            description: "What to search.",
        },
        ArgDef {
            name: "cpc_codes",
            required: false,
            sample: "cpc=B62K15/00",
            description: "CPC symbols.",
        },
        ArgDef {
            name: "date_before",
            required: false,
            sample: "2021-06-30",
            description: "Cut-off date.",
        },
        ArgDef {
            name: "max_results",
            required: false,
            sample: "10",
            description: "1 to 50 (default 20).",
        },
    ],
    computed: &[],
    requires: &["published_search", "published_retrieve"],
    template: "Sample: {{description}}\n\n\
        {{#step !cpc_codes tool:cpc_title_search}}Find codes with cpc_title_search.{{/step}}\n\
        {{#step}}Run published_search{{#if cpc_codes}} with {{cpc_codes}}{{/if}}\
        {{#if date_before}} and pd<{{date_before}}{{/if}}.{{/step}}\n\
        {{#step}}Read the hits with published_retrieve.{{/step}}\n\
        {{#step tool:published_fulltext}}Read claims with published_fulltext.{{/step}}\n\n\
        Report at most {{max_results}} documents.",
    values: sample_values,
}];

/// The computed values of the sample prompt: its date and count, checked.
#[cfg(test)]
fn sample_values(a: &Args) -> Result<HashMap<&'static str, String>, String> {
    let mut v = HashMap::from([("max_results", a.count("max_results", 20, 50)?)]);
    if let Some(d) = a.date("date_before")? {
        v.insert("date_before", d);
    }
    Ok(v)
}

/// How a template variable is described to admins: arguments first, then computed values.
pub fn variable_help(def: &PromptDef) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = def
        .args
        .iter()
        .map(|a| {
            let note = match (a.required, a.name) {
                (_, "date_before") => " In the template it is YYYYMMDD, as CQL expects.",
                (true, _) => " Always set.",
                (false, "max_results" | "max_symbols") => {
                    " Always set: the default applies when it is not given."
                }
                (false, _) => " Empty when not given.",
            };
            (a.name, format!("{}{note}", a.description))
        })
        .collect();
    out.extend(def.computed.iter().map(|v| (v.name, v.description.to_string())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> Map<String, Value> {
        pairs.iter().map(|(k, v)| (k.to_string(), Value::String(v.to_string()))).collect()
    }

    fn text(
        name: &str,
        pairs: &[(&str, &str)],
        may_use: &dyn Fn(&str) -> bool,
    ) -> Result<String, String> {
        let p = find(name).unwrap();
        let v = p.get(&p.defaults(), &args(pairs), may_use)?;
        Ok(v["messages"][0]["content"]["text"].as_str().unwrap().to_string())
    }

    const ALL: &dyn Fn(&str) -> bool = &|_| true;

    fn ov(
        prompt: &str,
        user_id: Option<i64>,
        title: Option<&str>,
        template: Option<&str>,
    ) -> PromptOverride {
        PromptOverride {
            prompt: prompt.into(),
            user_id,
            title: title.map(Into::into),
            description: None,
            template: template.map(Into::into),
            updated_at: 0,
            updated_by: "admin".into(),
        }
    }

    #[test]
    fn built_in_templates_are_valid_and_clean() {
        for p in catalog() {
            let t = Template::parse(p.template, p).unwrap_or_else(|e| panic!("{}: {e:?}", p.name));
            assert_eq!(t.warnings(p), Vec::<String>::new(), "{}", p.name);
            for t in p.requires {
                assert!(crate::tools::find(t).is_some(), "{}: unknown tool {t}", p.name);
            }
        }
    }

    #[test]
    fn listed_only_with_all_required_tools() {
        let p = find("sample_search").unwrap();
        assert!(p.available(&|t| t == "published_search" || t == "published_retrieve"));
        assert!(!p.available(&|t| t == "published_search"));
    }

    #[test]
    fn optional_steps_follow_permissions() {
        let t =
            text("sample_search", &[("description", "a widget")], &|t| t != "published_fulltext")
                .unwrap();
        assert!(!t.contains("published_fulltext"), "{t}");
        // Steps left out do not use up a number.
        assert!(
            t.contains("\n1. Find codes")
                && t.contains("\n3. Read the hits")
                && !t.contains("\n4. "),
            "{t}"
        );
        assert!(text("sample_search", &[("description", "a widget")], ALL)
            .unwrap()
            .contains("published_fulltext"));
    }

    #[test]
    fn arguments_reach_the_text() {
        let t = text(
            "sample_search",
            &[
                ("description", "a widget"),
                ("cpc_codes", "cpc=A01B1/00"),
                ("date_before", "2020-03-15"),
            ],
            ALL,
        )
        .unwrap();
        assert!(t.contains("cpc=A01B1/00") && t.contains("pd<20200315"), "{t}");
        assert!(!t.contains("cpc_title_search") && t.contains("at most 20 documents"), "{t}");
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        assert!(text("sample_search", &[], ALL).unwrap_err().contains("description"));
        assert!(text("sample_search", &[("description", "  ")], ALL).is_err());
        assert!(text("sample_search", &[("description", "x"), ("date_before", "2020-13-01")], ALL)
            .is_err());
        assert!(text("sample_search", &[("description", "x"), ("max_results", "0")], ALL).is_err());
        let p = find("sample_search").unwrap();
        let mut m = args(&[("description", "x")]);
        m.insert("cpc_codes".into(), json!(3));
        assert!(p.get(&p.defaults(), &m, ALL).is_err());
    }

    #[test]
    fn template_syntax() {
        let p = find("sample_search").unwrap();
        let render = |src: &str, vals: &[(&'static str, &str)], may: &dyn Fn(&str) -> bool| {
            let vals = vals.iter().map(|(k, v)| (*k, v.to_string())).collect();
            Template::parse(src, p).unwrap().render(&vals, may)
        };
        let src =
            "A\n{{#step}}one{{/step}}\n{{#step tool:published_fulltext}}two{{/step}}\n{{#step}}three{{/step}}\n\nB";
        assert_eq!(render(src, &[], ALL), "A\n1. one\n2. two\n3. three\n\nB");
        assert_eq!(render(src, &[], &|t| t != "published_fulltext"), "A\n1. one\n2. three\n\nB");
        // Block tags alone on a line take their line break with them; inline ones just vanish.
        let src = "x{{#if cpc_codes}} [{{cpc_codes}}]{{/if}}.\n{{#if !cpc_codes}}\nnone\n{{else}}\nsome\n{{/if}}\nend";
        assert_eq!(render(src, &[], ALL), "x.\nnone\nend");
        assert_eq!(render(src, &[("cpc_codes", "c")], ALL), "x [c].\nsome\nend");
        // Several conditions must all hold.
        let src = "{{#if tool:cpc_search !date_before}}yes{{else}}no{{/if}}";
        assert_eq!(render(src, &[], ALL), "yes");
        assert_eq!(render(src, &[("date_before", "1")], ALL), "no");
        // Server configuration: `service:` asks `may_use` too, and with_services answers it.
        let src = "EP{{#if service:uspto}}, US{{/if}}{{#if !service:brave}}; no web{{/if}}";
        assert_eq!(render(src, &[], &|t| !t.starts_with("service:")), "EP; no web");
        assert_eq!(render(src, &[], &|t| t == "service:uspto"), "EP, US; no web");
        let lit = crate::sources::Sources::new(
            crate::ops::OpsClient::new("http://127.0.0.1:9".into(), None).unwrap(),
            Default::default(),
        )
        .unwrap();
        let none = |_: &str| false;
        assert_eq!(render(src, &[], &with_services(none, |_| true, &lit)), "EP; no web");
        lit.set_key(Provider::Uspto, Some("k".into()));
        let may = with_services(none, |_| true, &lit);
        assert_eq!(render(src, &[], &may), "EP, US; no web");
        // Tool questions still go to the user's check.
        assert!(!may("published_fulltext") && may("service:uspto") && !may("service:nope"));
        // A value cannot smuggle in the line marker.
        assert_eq!(render("a\n{{cpc_codes}}\nb", &[("cpc_codes", "\u{1}")], ALL), "a\n\nb");
    }

    #[test]
    fn template_errors_name_the_line() {
        let p = find("sample_search").unwrap();
        let err = |src: &str| Template::parse(src, p).unwrap_err().join("\n");
        assert!(err("a\n{{nope}}").contains("line 2: unknown variable '{{nope}}'"));
        assert!(err("{{#if tool:nope}}x{{/if}}").contains("unknown tool 'nope'"));
        assert!(err("{{#if service:nope}}x{{/if}}")
            .contains("unknown service 'nope' (services: openalex, core, brave, uspto)"));
        assert!(err("{{#if}}x{{/if}}").contains("at least one condition"));
        assert!(
            err("{{#step}}{{#step}}x{{/step}}{{/step}}").contains("cannot contain another step")
        );
        assert!(err("x\n{{#if cpc_codes}}\ny").contains("line 2: {{#if}} is never closed"));
        assert!(err("{{#if cpc_codes}}x{{/step}}").contains("closes the {{#if}} of line 1"));
        assert!(err("{{else}}").contains("outside"));
        assert!(err("{{/if}}").contains("without an opening tag"));
        assert!(err("{{description").contains("not closed"));
        assert!(err("{{#ifx cpc_codes}}{{/if}}").contains("unknown tag"));
    }

    #[test]
    fn warnings_for_unguarded_tools_and_unused_arguments() {
        let p = find("sample_search").unwrap();
        let w = |src: &str| Template::parse(src, p).unwrap().warnings(p);
        let ws = w("{{description}}\n\nthen published_fulltext");
        assert_eq!(ws.len(), 1);
        assert!(ws[0].starts_with("line 3: mentions published_fulltext"), "{ws:?}");
        assert!(
            w("{{description}} {{#if tool:published_fulltext}}published_fulltext{{/if}} published_search").is_empty()
        );
        assert!(w(
            "{{description}} {{#if !tool:published_fulltext}}x{{else}}published_fulltext{{/if}}"
        )
        .is_empty());
        assert_eq!(
            w("{{description}} {{#if tool:published_fulltext}}x{{else}}published_fulltext{{/if}}")
                .len(),
            1
        );
        assert!(w("no description")[0].contains("does not use {{description}}"));
    }

    #[test]
    fn overrides_apply_field_by_field_user_last() {
        let p = find("sample_search").unwrap();
        let all = vec![
            ov("sample_search", None, Some("Server title"), Some("server {{description}}")),
            ov("sample_search", Some(7), None, Some("user {{description}}")),
            ov("sample_search", Some(8), Some("Other user"), None),
            ov("other_prompt", Some(7), Some("Not this prompt"), None),
        ];
        let t = p.resolve_for(&all, 7);
        assert_eq!(
            (t.title.as_str(), t.template.as_str()),
            ("Server title", "user {{description}}")
        );
        assert_eq!(t.description, p.description);
        let t = p.resolve_for(&all, 8);
        assert_eq!(
            (t.title.as_str(), t.template.as_str()),
            ("Other user", "server {{description}}")
        );
        assert_eq!(p.resolve_for(&[], 7), p.defaults());
    }

    #[test]
    fn an_invalid_stored_template_falls_back_to_the_default() {
        let p = find("sample_search").unwrap();
        let mut texts = p.defaults();
        texts.template = "{{removed_variable}}".into();
        let v = p.get(&texts, &args(&[("description", "a widget")]), ALL).unwrap();
        assert!(v["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Sample: a widget"));
    }

    #[test]
    fn preview_uses_sample_arguments() {
        let p = find("sample_search").unwrap();
        let t = Template::parse(p.template, p).unwrap();
        assert!(!p.preview(&t, false, ALL).unwrap().contains("B62K15/00"));
        assert!(p.preview(&t, true, ALL).unwrap().contains("B62K15/00"));
    }
}
