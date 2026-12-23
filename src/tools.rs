//! MCP tool catalogue and the mapping from tool arguments to OPS requests.
//!
//! Every tool is a separate permission: in an account's ceiling, narrowed per token.

use crate::cache::{FamilyMemo, KnownFamily, ResultCache, SearchCache};
use crate::cpc_titles::{SearchError, TitleIndex};
use crate::family::Filing;
use crate::fit::{fit_json_keep, fit_text_keep, Rest};
use crate::ops::{encode_segment, OpsClient, OpsError, OpsRequest, PaceInfo, Service};
use base64::Engine;
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

/// One MCP tool: what `tools/list` shows of it and what it costs.
pub struct ToolDef {
    /// The tool's name, also its permission name.
    pub name: &'static str,
    /// The title clients show.
    pub title: &'static str,
    /// The group it is listed under on the admin and `/doc` pages.
    pub group: &'static str,
    /// What the tool does, for the model (the quota note is added to it).
    pub description: &'static str,
    /// The OPS throttling bucket it uses (`Other` for tools that do not call OPS).
    pub service: Service,
    /// What a call sends outside this server (see [`Sends`]).
    pub sends: Sends,
    /// Builds the tool's input schema.
    schema: fn() -> Value,
}

/// What a tool's request reveals to the external service it calls. A patent team deciding
/// whether to use the server for an unpublished invention needs to know which tools can carry
/// words that describe it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sends {
    /// Answered on this server: nothing leaves it.
    Nothing,
    /// Publication, application or priority numbers only: already public, they reveal little.
    Numbers,
    /// Classification symbols only (CPC, IPC): they reveal a technical field, not wording.
    Classification,
    /// A web or repository address (URL) only: it shows which page is being looked at, not the
    /// wording of an invention.
    Address,
    /// Free text (a CQL query, keywords or a name) that can describe an invention.
    Content,
}

impl Sends {
    /// A short label, the same on `/doc` and in the admin pages.
    pub fn label(self) -> &'static str {
        match self {
            Sends::Nothing => "local",
            Sends::Numbers => "number lookup",
            Sends::Classification => "classification lookup",
            Sends::Address => "address lookup",
            Sends::Content => "content query",
        }
    }

    /// What is sent, in a sentence.
    pub fn explain(self) -> &'static str {
        match self {
            Sends::Nothing => "Nothing leaves this server: the tool reads its local data or earlier results.",
            Sends::Numbers => "Sends only publication, application or priority numbers, which are already public.",
            Sends::Classification => {
                "Sends only classification symbols (CPC or IPC): they show a technical field, not the wording of an invention."
            }
            Sends::Address => {
                "Sends only a web or code repository address (URL), to public web archives: it shows which page is being \
                 dated, not the wording of an invention (but an address can itself contain words)."
            }
            Sends::Content => {
                "Sends free text (a CQL query, keywords or a name) that can describe an unpublished invention."
            }
        }
    }
}

/// What a tool searches or looks up, for granting tools by kind on the user form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Patent data: EPO OPS, the EP Register, the USPTO.
    Patent,
    /// Scholarly articles and other non-patent literature.
    Literature,
    /// The web: search engines and web or code archives.
    Web,
    /// Answered on this server.
    Local,
}

impl Kind {
    /// Every kind, in the order the forms show them.
    pub const ALL: [Kind; 4] = [Kind::Patent, Kind::Literature, Kind::Web, Kind::Local];

    /// The value used in the form's `data-kind` attributes.
    pub fn slug(self) -> &'static str {
        match self {
            Kind::Patent => "patent",
            Kind::Literature => "literature",
            Kind::Web => "web",
            Kind::Local => "local",
        }
    }

    /// The kind's name on the admin pages.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Patent => "Patent",
            Kind::Literature => "Non-patent literature",
            Kind::Web => "Web",
            Kind::Local => "Local",
        }
    }
}

/// An outside service a tool sends requests to.
pub struct ExternalService {
    /// Short id, in a token's or account's allowed services, and as a source name in
    /// `literature_search` and `date_online_content`.
    pub id: &'static str,
    /// The service's name as people know it.
    pub name: &'static str,
    /// Who runs it.
    pub operator: &'static str,
    /// The service's terms of use, as the place that says what it records.
    pub terms: &'static str,
    /// The operator's data protection notice.
    pub privacy: &'static str,
    /// What the linked pages say about keeping requests (checked 2026-11-27).
    pub retention: &'static str,
    /// What the server needs from the admin to use it.
    pub needs: Needs,
    /// How to get it, in a sentence or two (empty when nothing is needed).
    pub how: &'static str,
    /// Where to register (empty when nothing is needed).
    pub signup: &'static str,
    /// The key setting, for a service whose key is set on the Services page.
    pub key: Option<crate::sources::Provider>,
    /// The service deletes a key unused for this many days (the Services page warns 15 days before).
    pub key_unused_days: Option<i64>,
    /// What to do when the service refuses a key that was accepted (empty: a general advice).
    pub refused_hint: &'static str,
}

/// What a service needs before this server can use it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Needs {
    /// Works without any key or account.
    Nothing,
    /// Works without a key, with lower limits.
    OptionalKey,
    /// Its tools do nothing until a key is set.
    Key,
    /// Its tools do nothing until an account's credentials are set.
    Credentials,
}

impl Needs {
    /// How the admin pages say what the service needs.
    pub fn label(self) -> &'static str {
        match self {
            Needs::Nothing => "nothing",
            Needs::OptionalKey => "an optional key",
            Needs::Key => "a key",
            Needs::Credentials => "account credentials",
        }
    }
}

/// Whether `t` can do anything when only the services `ok` says yes to can be reached. A tool on
/// OPS needs OPS (its other services are extras); any other needs one of its services.
pub fn can_run(t: &ToolDef, ok: impl Fn(&ExternalService) -> bool) -> bool {
    let svcs = t.external_services();
    if svcs.is_empty() {
        return true;
    }
    if svcs.iter().any(|s| s.id == EPO_OPS.id) {
        return ok(&EPO_OPS);
    }
    svcs.iter().any(|s| ok(s))
}

/// The catalogue tools that cannot do anything: every service they need is out of reach, because
/// it needs a key the server has not (today `web_search` without a Brave key) or because
/// `may_reach` (the caller's allowed services) leaves it out. They are hidden from the caller
/// and refused, as a tool turned off for the server is.
pub fn unusable(
    has_key: impl Fn(crate::sources::Provider) -> bool,
    may_reach: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    let ok = |s: &ExternalService| {
        may_reach(s.id) && !(s.needs == Needs::Key && s.key.is_some_and(|p| !has_key(p)))
    };
    catalog().iter().filter(|t| !can_run(t, ok)).map(|t| t.name).collect()
}

/// The services a grant reaches: those of `services` (`None`: all), less, with `trusted_only`,
/// those without a trusted mark in `marks`.
pub fn grant_reach<'a>(
    services: Option<&'a [String]>,
    trusted_only: bool,
    marks: &'a crate::trust::Marks,
) -> impl Fn(&ExternalService) -> bool + 'a {
    move |s| {
        services.is_none_or(|l| l.iter().any(|x| x == s.id))
            && (!trusted_only || marks.is_trusted(s))
    }
}

/// `tools` without those that could do nothing with only the services `reach` allows: what a
/// grant stores, so that a tool ticked for a service left out is not kept.
pub fn runnable_tools(tools: &[String], reach: impl Fn(&ExternalService) -> bool) -> Vec<String> {
    tools.iter().filter(|n| find(n).is_none_or(|t| can_run(t, &reach))).cloned().collect()
}

/// [`unusable`] for every caller: the tools that need a key the server does not have.
pub fn unusable_without_keys(
    has_key: impl Fn(crate::sources::Provider) -> bool,
) -> Vec<&'static str> {
    unusable(has_key, |_| true)
}

/// The catalogue tools that send requests to `service`.
pub fn tools_using(service: &ExternalService) -> Vec<&'static ToolDef> {
    catalog()
        .iter()
        .filter(|t| t.external_services().iter().any(|s| s.name == service.name))
        .collect()
}

/// What a service without key or contact address needs: nothing.
const NOTHING: (Needs, &str, &str, Option<crate::sources::Provider>) =
    (Needs::Nothing, "", "", None);

/// The European Patent Office's Open Patent Services, behind most tools.
pub const EPO_OPS: ExternalService = ExternalService {
    id: "epo_ops",
    name: "EPO Open Patent Services (OPS)",
    operator: "European Patent Office",
    terms: "https://www.epo.org/en/service-support/ordering/terms-and-conditions/ops-terms-and-conditions",
    privacy: "https://www.epo.org/en/about-us/office/data-protection-and-privacy",
    retention: "The OPS terms let the EPO monitor and record data on the use of OPS; neither page gives a \
        retention period for request logs.",
    needs: Needs::Credentials,
    how: "A consumer key and secret: register at developers.epo.org, then My Apps → Add a new app. \
        Free within the EPO fair-use limits. Set them on this card.",
    signup: "https://developers.epo.org",
    key: None,
    key_unused_days: None,
    refused_hint: "Check the consumer key and secret under My Apps at developers.epo.org (an app can be \
        deleted or its key renewed), then save them again on this card.",
};

/// The Wayback Machine, for `date_online_content`.
pub const INTERNET_ARCHIVE: ExternalService = ExternalService {
    id: "internet_archive",
    name: "Internet Archive (Wayback Machine)",
    operator: "Internet Archive",
    terms: "https://archive.org/about/terms",
    privacy: "https://archive.org/about/terms",
    retention: "The terms say usage data is collected automatically (IP address, pages requested, time of the \
        visit); they give no retention period.",
    needs: NOTHING.0,
    how: NOTHING.1,
    signup: NOTHING.2,
    key: NOTHING.3,
    key_unused_days: None,
    refused_hint: "",
};

/// Common Crawl's index, for `date_online_content`.
pub const COMMON_CRAWL: ExternalService = ExternalService {
    id: "common_crawl",
    name: "Common Crawl index",
    operator: "Common Crawl Foundation",
    terms: "https://commoncrawl.org/terms-of-use",
    privacy: "https://commoncrawl.org/privacy-policy",
    retention: "Not checked: read the linked pages before relying on it.",
    needs: NOTHING.0,
    how: NOTHING.1,
    signup: NOTHING.2,
    key: NOTHING.3,
    key_unused_days: None,
    refused_hint: "",
};

/// Software Heritage's source code archive, for `date_online_content`.
pub const SOFTWARE_HERITAGE: ExternalService = ExternalService {
    id: "software_heritage",
    name: "Software Heritage archive",
    operator: "Software Heritage (Inria, UNESCO)",
    // Not reachable from the network this was written on (2026-11-27): check the links.
    terms: "https://www.softwareheritage.org/legal/",
    privacy: "https://www.softwareheritage.org/legal/",
    retention: "Not checked: read the linked pages before relying on it.",
    needs: NOTHING.0,
    how: NOTHING.1,
    signup: NOTHING.2,
    key: NOTHING.3,
    key_unused_days: None,
    refused_hint: "",
};

/// The services of `date_online_content`.
const WEB_ARCHIVES: &[&ExternalService] = &[&INTERNET_ARCHIVE, &COMMON_CRAWL, &SOFTWARE_HERITAGE];

/// OpenAlex, for `literature_search`.
pub const OPENALEX: ExternalService = ExternalService {
    id: "openalex",
    name: "OpenAlex",
    operator: "OurResearch (non-profit)",
    terms: "https://openalex.org/terms",
    privacy: "https://openalex.org/terms",
    retention: "Not checked: the terms page is rendered with JavaScript and the privacy page refused automated \
        reading (2026-11-27). Without a key, the daily budget is shared by every client on this server's IP address.",
    needs: Needs::OptionalKey,
    how: "Without a key, $0.10 a day shared by every client on this server's IP address. A free \
        key, created on the OpenAlex settings page after signing in, gives $1 a day.",
    signup: "https://openalex.org/settings/api",
    key: Some(crate::sources::Provider::OpenAlex),
    key_unused_days: None,
    refused_hint: "",
};

/// arXiv, for `literature_search`.
pub const ARXIV: ExternalService = ExternalService {
    id: "arxiv",
    name: "arXiv API",
    operator: "Cornell University",
    terms: "https://info.arxiv.org/help/api/tou.html",
    privacy: "https://info.arxiv.org/help/policies/privacy_policy.html",
    retention: "The privacy policy says the IP address and the pages requested are stored in log files; it gives \
        no retention period.",
    needs: NOTHING.0,
    how: NOTHING.1,
    signup: NOTHING.2,
    key: NOTHING.3,
    key_unused_days: None,
    refused_hint: "",
};

/// Crossref, for `literature_search` and `citations` with `resolve_npl`.
pub const CROSSREF: ExternalService = ExternalService {
    id: "crossref",
    name: "Crossref REST API",
    operator: "Crossref",
    terms: "https://www.crossref.org/documentation/retrieve-metadata/rest-api/",
    privacy: "https://www.crossref.org/operations-and-sustainability/privacy/",
    retention: "The privacy page says information is kept as long as its purpose needs; it does not mention \
        API request logs.",
    needs: NOTHING.0,
    how: NOTHING.1,
    signup: NOTHING.2,
    key: NOTHING.3,
    key_unused_days: None,
    refused_hint: "",
};

/// CORE, for `literature_search`.
pub const CORE: ExternalService = ExternalService {
    id: "core",
    name: "CORE API",
    operator: "The Open University (UK, non-profit service)",
    terms: "https://core.ac.uk/terms",
    privacy: "https://core.ac.uk/privacy",
    retention: "Not checked: the site refused automated reading of its pages (2026-11-27). Without a key, the \
        daily allowance is shared by every client on this server's IP address.",
    needs: Needs::OptionalKey,
    how: "Without a key, 100 tokens a day and 10 a minute for this server's IP address, and no full \
        texts. A free personal key, from the registration form, gives 1,000 tokens a day and 25 a minute.",
    signup: "https://core.ac.uk/services/api",
    key: Some(crate::sources::Provider::Core),
    key_unused_days: None,
    refused_hint: "",
};

/// The services of `literature_search`.
const LITERATURE: &[&ExternalService] = &[&OPENALEX, &ARXIV, &CROSSREF, &CORE];

/// Brave Search, for `web_search`.
pub const BRAVE: ExternalService = ExternalService {
    id: "brave",
    name: "Brave Search API",
    operator: "Brave Software",
    terms: "https://api-dashboard.search.brave.com/terms-of-service",
    privacy: "https://api-dashboard.search.brave.com/privacy-policy",
    retention: "The privacy notice (read 2026-11-27) says a record of the queries sent with a Search API account \
        is kept up to 90 days, for billing and troubleshooting, with Zero Data Retention as an option for \
        enterprise clients. Queries go under this server's key, not tied to the individual user.",
    needs: Needs::Key,
    how: "Without a key, web_search is off. Create a key on the API dashboard ($5 per 1,000 \
        requests, $5 of free credit a month). For confidential work, ask Brave for Zero Data Retention \
        (enterprise plans) and have it confirmed in writing.",
    signup: "https://api-dashboard.search.brave.com/",
    key: Some(crate::sources::Provider::Brave),
    key_unused_days: None,
    refused_hint: "",
};

/// The USPTO Open Data Portal, for US full text in `published_fulltext`.
pub const USPTO: ExternalService = ExternalService {
    id: "uspto",
    name: "USPTO Open Data Portal",
    operator: "United States Patent and Trademark Office",
    terms: "https://data.uspto.gov/apis/getting-started",
    privacy: "https://www.uspto.gov/privacy",
    retention: "Not checked: the data.uspto.gov pages are rendered with JavaScript and could not be read \
        (2026-11-28). Only US publication numbers are sent, under this server's key.",
    needs: Needs::Key,
    how: "Without a key, published_fulltext gives no US text (only a family member's, with from_family). \
        The free key comes from data.uspto.gov (API key page), and needs a USPTO.gov account verified with \
        ID.me and a completed profile. Keys unused for 90 days are deleted.",
    signup: "https://data.uspto.gov/apis/getting-started",
    key: Some(crate::sources::Provider::Uspto),
    key_unused_days: Some(90),
    refused_hint: "If the key worked before: the USPTO deactivates the keys of accounts whose profile is \
        incomplete (since 2026-10-08), and deletes keys unused for 90 days. Sign in at data.uspto.gov, complete \
        the profile or create a new key, then test it again here.",
};

/// Every outside service a catalogue tool may call, for the lists on `/doc` and the admin pages.
pub const EXTERNAL_SERVICES: &[&ExternalService] = &[
    &EPO_OPS,
    &USPTO,
    &OPENALEX,
    &ARXIV,
    &CROSSREF,
    &CORE,
    &BRAVE,
    &INTERNET_ARCHIVE,
    &COMMON_CRAWL,
    &SOFTWARE_HERITAGE,
];

/// Passages of a tool's description that point to another tool, as (tool, referenced tool,
/// passage). `to_mcp` removes a passage when the user may not call the referenced tool, so a
/// description never sends the model to a tool it cannot use. (published_image keeps its
/// reference to published_retrieve: that call is a prerequisite, not a suggestion.)
pub const CROSS_REFS: &[(&str, &str, &str)] = &[
    ("published_retrieve", "published_image", " (use published_image to download them)"),
    ("cpc_retrieve", "cpc_title_search", " If you only have keywords, find symbols with cpc_title_search first."),
    ("cpc_search", "cpc_title_search", " (use cpc_title_search for that)"),
    (
        "cpc_search",
        "cpc_retrieve",
        " To reach subgroups, browse the promising branch with cpc_retrieve (depth 'all' on a main group).",
    ),
    ("cpc_title_search", "cpc_retrieve", ", then check candidates with cpc_retrieve (notes, precedence, children)"),
    ("legal", "family", " For the events of every family member, use family with include ['legal']."),
    ("citations", "family", " (use family, then citations on a member)"),
    ("web_search", "date_online_content", " To show when a page was online, date it with date_online_content."),
];

/// Smallest response a caller may ask for with `max_chars`.
pub const MIN_RESPONSE_CHARS: usize = 5_000;

/// How long one user's tool results may be, in characters: `default` when the call does not say,
/// and at most `ceiling` when it asks for more with `max_chars`. Results longer than the limit are
/// shrunk by `crate::fit`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResponseLimits {
    /// The size a result gets when the call does not ask for one, in characters.
    pub default: usize,
    /// The most a call may ask for with `max_chars`.
    pub ceiling: usize,
}

impl ResponseLimits {
    /// From the server's default and ceiling (`ANTERIA_MAX_RESPONSE_CHARS` and
    /// `ANTERIA_MAX_RESPONSE_CHARS_CEILING`) and the user's own ceiling (None: the server's). A
    /// user's ceiling never exceeds the server's, and a user's ceiling below the server's default
    /// lowers that user's default too.
    pub fn new(server_default: usize, server_ceiling: usize, user_ceiling: Option<i64>) -> Self {
        let ceiling = match user_ceiling {
            // Never below the floor: a stored value that small would shrink every result to nothing.
            Some(u) => (u.max(MIN_RESPONSE_CHARS as i64) as usize).min(server_ceiling),
            None => server_ceiling,
        };
        ResponseLimits { default: server_default.min(ceiling), ceiling }
    }

    /// The smallest value `max_chars` accepts.
    fn floor(&self) -> usize {
        MIN_RESPONSE_CHARS.min(self.ceiling)
    }

    /// The limit for one call: its `max_chars`, or the default.
    fn resolve(&self, a: &Args) -> Result<usize, ToolError> {
        let n = match a.get("max_chars") {
            None | Some(Value::Null) => return Ok(self.default),
            Some(Value::Number(n)) => n.as_u64(),
            // Some clients send numbers as strings.
            Some(Value::String(v)) => v.trim().parse::<u64>().ok(),
            Some(_) => None,
        };
        match n {
            Some(n) if (self.floor() as u64..=self.ceiling as u64).contains(&n) => Ok(n as usize),
            _ => Err(bad(format!(
                "'max_chars' must be a whole number from {} to {} for your key (default {})",
                self.floor(),
                self.ceiling,
                self.default
            ))),
        }
    }

    /// The `max_chars` property as listed to this user.
    fn schema(&self) -> Value {
        json!({ "type": "integer", "minimum": self.floor(), "maximum": self.ceiling, "default": self.default,
            "description": format!(
                "Largest result in characters, at most {} for your key; a longer one is shrunk, with a \
                 'truncated' note.",
                self.ceiling) })
    }
}

/// Tools whose results can be long enough for `max_chars` to matter (images are binary, and
/// number conversions and CPC to IPC mappings are always short).
pub fn takes_max_chars(tool: &str) -> bool {
    !matches!(
        tool,
        "published_image"
            | "number_convert"
            | "classification_map"
            | "quota_status"
            | "date_online_content"
    )
}

/// Serves the parts of earlier results that did not fit (see `crate::cache`). It is not a
/// permission of its own: a user may call it when they may call a tool whose results can be cut,
/// since it only returns what their own calls already received.
pub static CONTINUE: ToolDef = ToolDef {
    name: "continue_result",
    title: "Continue a truncated result",
    group: "Results",
    description: "Get the part of an earlier result that did not fit the response limit: pass the \
        'continuation' from that result's 'truncated' note. The part is kept on this \
        server for some minutes after the original call (the note says how long) and is lost if the server \
        restarts. It comes back in the same format as the original result, shrunk to 'max_chars' with a new \
        'continuation' if it still does not fit.",
    service: Service::Other,
    sends: Sends::Nothing,
    schema: || {
        obj(
            json!({
                "continuation": { "type": "string", "description": "The 'continuation' of a 'truncated' note, e.g. 'c_3f2a…'." }
            }),
            &["continuation"],
        )
    },
};

/// Serves this server's guides (the `resources` of `crate::guides`) as a tool, for clients that
/// do not let the model read resources. Like `continue_result`, it is not a permission of its
/// own: a user may call it when they may call any tool, since a guide explains how to use them.
pub static GUIDE: ToolDef = ToolDef {
    name: "read_guide",
    title: "Read a usage guide",
    group: "Results",
    description: "Read one of this server's guides: 'cql' (how to write the CQL queries of published_search, \
        portfolio_stats, applicant_variants and watch: fields, operators, dates, wildcards, and what results \
        mean), 'glossary' (the patent and OPS terms the tools use), or one the administrator added. Without \
        'name', lists them. The same texts as the resources anteria://guides/<name>, for clients that do \
        not let you read resources.",
    service: Service::Other,
    sends: Sends::Nothing,
    schema: || {
        obj(
            json!({
                "name": { "type": "string", "description": "The guide, e.g. 'cql' or 'glossary'. Leave out to list the guides." }
            }),
            &[],
        )
    },
};

/// The tools that come with access to others rather than being granted: `continue_result` and
/// `read_guide`, listed after the catalogue.
pub fn companions() -> [&'static ToolDef; 2] {
    [&CONTINUE, &GUIDE]
}

/// Whether a user who may call the tools for which `may_use` is true may call `tool`.
pub fn may_call(may_use: &dyn Fn(&str) -> bool, tool: &ToolDef, cache: &ResultCache) -> bool {
    if tool.name == GUIDE.name {
        return CATALOG.iter().any(|t| may_use(t.name));
    }
    if tool.name == CONTINUE.name {
        return cache.enabled()
            && CATALOG.iter().any(|t| takes_max_chars(t.name) && may_use(t.name));
    }
    may_use(tool.name)
}

/// Who is calling, as far as fitting their results goes.
pub struct Caller<'a> {
    /// The user the call is for.
    pub user_id: i64,
    /// The token the call came with, if any.
    pub token_id: Option<i64>,
    /// Their response size limits.
    pub limits: &'a ResponseLimits,
    /// Where the rests of results that did not fit are kept, for `continue_result`.
    pub results: &'a Arc<ResultCache>,
    /// Families seen recently, for `family` with `numbers`.
    pub families: &'a FamilyMemo,
    /// Recent search pages, so that a repeated search costs no quota.
    pub searches: &'a Arc<SearchCache>,
    /// `portfolio_stats` jobs.
    pub jobs: &'a Arc<crate::portfolio::Jobs>,
    /// The caller's key limits and usage today, for `quota_status` only (None for other tools).
    pub key: Option<Value>,
    /// The database, for `watch`.
    pub db: &'a crate::db::Db,
    /// Whether the caller may use a tool (a watch needs the tool it reruns).
    pub may_use: &'a (dyn Fn(&str) -> bool + Sync),
    /// Night window of watch runs (`Config::watch_hours`).
    pub watch_hours: (u32, u32),
    /// Web and code archives, for `date_online_content`.
    pub archives: &'a crate::online::Archives,
    /// The outside sources (see [`crate::sources`]).
    pub sources: &'a crate::sources::Sources,
    /// Whether the caller may send requests to an outside service, by id (see
    /// [`ExternalService::id`]): a token or account can leave some out.
    pub may_reach: &'a (dyn Fn(&str) -> bool + Sync),
}

/// Fits results to one call's limit, keeping what was left out for `continue_result`.
pub struct Fitter<'a> {
    /// The size of this call's result, in characters.
    pub max: usize,
    /// Where what did not fit is kept.
    pub cache: &'a ResultCache,
    /// The user the rests belong to.
    pub user_id: i64,
}

impl Fitter<'_> {
    /// Keep a rest; its continuation token and how many minutes it is kept, `None` when the cache
    /// cannot take it.
    fn keep(&self, rest: Rest) -> Option<(String, u64)> {
        self.cache.put(self.user_id, rest).map(|t| (t, self.cache.minutes()))
    }

    /// `v` serialized and shrunk to the limit, with a note on how to get the rest.
    pub(crate) fn json(&self, v: Value) -> String {
        fit_json_keep(v, self.max, &mut |r| self.keep(r))
    }

    /// `s` shrunk to the limit, with a note on how to get the rest.
    fn text(&self, s: &str) -> String {
        fit_text_keep(s, self.max, &mut |r| self.keep(r))
    }
}

impl ToolDef {
    /// The outside services a call sends requests to; empty for a tool answered locally.
    pub fn external_services(&self) -> &'static [&'static ExternalService] {
        if self.sends == Sends::Nothing {
            &[]
        } else if self.name == "date_online_content" {
            WEB_ARCHIVES
        } else if self.name == "literature_search" {
            LITERATURE
        } else if self.name == "web_search" {
            &[&BRAVE]
        } else if self.name == "citations" {
            &[&EPO_OPS, &CROSSREF]
        } else if self.name == "published_fulltext" {
            &[&EPO_OPS, &USPTO]
        } else {
            &[&EPO_OPS]
        }
    }

    /// What the tool searches or looks up, from the first outside service it calls (citations
    /// also asks Crossref, but about patent citations).
    pub fn kind(&self) -> Kind {
        match self.external_services().first() {
            None => Kind::Local,
            Some(s) if s.name == EPO_OPS.name || s.name == USPTO.name => Kind::Patent,
            Some(s) if LITERATURE.iter().any(|l| l.name == s.name) => Kind::Literature,
            Some(_) => Kind::Web,
        }
    }

    /// Whether every outside service the tool calls is marked as trusted (true for a local tool:
    /// nothing leaves this server).
    pub fn all_trusted(&self, marks: &crate::trust::Marks) -> bool {
        self.external_services().iter().all(|s| marks.is_trusted(s))
    }

    /// The tool as listed to a user who may call the tools for which `may_use` is true, with that
    /// user's response limits.
    pub fn to_mcp(&self, may_use: &dyn Fn(&str) -> bool, limits: &ResponseLimits) -> Value {
        let mut description = self.description.to_string();
        for (tool, referenced, passage) in CROSS_REFS {
            if *tool == self.name && !may_use(referenced) {
                description = description.replace(passage, "");
            }
        }
        description.push(' ');
        description.push_str(self.quota());
        let mut schema = (self.schema)();
        if takes_max_chars(self.name) {
            schema["properties"]["max_chars"] = limits.schema();
        }
        let mut tool = json!({
            "name": self.name,
            "title": self.title,
            "description": description,
            "inputSchema": schema,
            "annotations": {
                "title": self.title,
                // `watch` creates and deletes watches. `portfolio_stats` changes nothing outside
                // this server, but one call may spend hundreds of the searches every user shares,
                // for up to an hour: hosts should ask before running it rather than auto-approve.
                "readOnlyHint": !matches!(self.name, "watch" | "portfolio_stats"),
                // A job only reads; a watch can be deleted.
                "destructiveHint": self.name == "watch",
                // A job's progress, and a watch's unread changes, change from one call to the next.
                "idempotentHint": !matches!(self.name, "portfolio_stats" | "watch"),
                "openWorldHint": !answered_locally(self.name)
            }
        });
        if let Some(out) = crate::outputs::schema(self.name) {
            tool["outputSchema"] = out;
        }
        tool
    }

    /// The closing sentence of every description: which quota a call draws on, an OPS throttle
    /// bucket or the allowances of the services it calls. The same wording for every tool of a
    /// bucket, so a model can compare costs across tools.
    pub fn quota(&self) -> &'static str {
        if answered_locally(self.name) {
            return "Quota: none (answered on this server, no outside request).";
        }
        if self.name == "literature_search" {
            return "Quota: the literature services' own (OpenAlex has a daily budget, reported in 'sources.openalex.budget'; CORE \
                a token allowance, in 'sources.core.rate_limit'; arXiv takes one request every 3 s; an answer is \
                kept 1 hour).";
        }
        if self.name == "web_search" {
            return "Quota: Brave Search's (each search is billed to this server's Brave account and counts against \
                its monthly quota, reported in 'quota'; an answer is kept 1 hour).";
        }
        if self.name == "date_online_content" {
            return "Quota: the web archives' own (each archive is paced on this server, and an answer is kept 24 hours).";
        }
        if self.name == "watch" {
            return "Quota: none for the call (its runs use OPS 'search' for a query, 'inpadoc' for numbers, at night).";
        }
        match self.service {
            Service::Search => {
                "Quota: OPS 'search', the scarcest (a few requests a minute for all users of this server)."
            }
            Service::Retrieval => "Quota: OPS 'retrieval' (plentiful, a few hundred requests a minute).",
            Service::Inpadoc => "Quota: OPS 'inpadoc' (a few dozen requests a minute).",
            Service::Images => "Quota: OPS 'images' (plentiful, a few hundred requests a minute).",
            Service::Other => "Quota: OPS 'other' (plentiful).",
        }
    }
}

/// Tools that never call OPS: they read this server's local data or caches.
pub fn answered_locally(tool: &str) -> bool {
    matches!(tool, "cpc_title_search" | "continue_result" | "quota_status" | "read_guide")
}

/// Whether calls of `tool` draw on an OPS quota bucket. Some tools never call OPS: those answered
/// locally, and those that call other services.
pub fn uses_ops(tool: &str) -> bool {
    !answered_locally(tool)
        && !matches!(tool, "date_online_content" | "literature_search" | "web_search")
}

/// The catalogue tools (without the companions `continue_result` and `read_guide`).
pub fn catalog() -> &'static [ToolDef] {
    &CATALOG
}

/// The catalogue tool named `name`.
pub fn find(name: &str) -> Option<&'static ToolDef> {
    CATALOG.iter().find(|t| t.name == name)
}

/// A catalogue tool or a companion (`continue_result`, `read_guide`), as the admin pages show them.
pub fn find_any(name: &str) -> Option<&'static ToolDef> {
    find(name).or_else(|| companions().into_iter().find(|t| t.name == name))
}

/// The names of every catalogue tool.
pub fn all_names() -> Vec<String> {
    CATALOG.iter().map(|t| t.name.to_string()).collect()
}

// ----- shared schema fragments -------------------------------------------

/// Schema of `reference_type`.
fn ref_type() -> Value {
    json!({ "type": "string", "enum": ["publication", "application", "priority"], "default": "publication",
            "description": "Which reference the number identifies." })
}

/// Schema of `format`.
fn num_format() -> Value {
    json!({ "type": "string", "enum": ["epodoc", "docdb"],
            "description": "Leave out to read it from the numbers: docdb has dots ('EP.1000000.B1', as in \
                results), epodoc none ('EP1000000'). Name one stage (A1, B1) in docdb." })
}

/// The `range` of a search. `default` is what OPS returns when no range is sent.
fn range_from(default: &str) -> Value {
    json!({ "type": "string", "pattern": "^[0-9]+-[0-9]+$", "default": default,
            "description": "Result range 'first-last', at most 100 results per call and position 2000 overall." })
}

/// Published-data and register searches: OPS returns 1-25 by default.
fn range() -> Value {
    range_from("1-25")
}

/// Schema of `number`.
fn number() -> Value {
    json!({ "type": "string", "description": "A single patent reference number in the chosen format." })
}

/// Schema of `omit`.
fn omit() -> Value {
    json!({ "type": "array", "uniqueItems": true,
        "items": { "type": "string", "enum": crate::biblio::OMIT },
        "description": "Parts of each record to leave out so that more fit ('citations' is about a quarter)." })
}

/// Schema of `cpc_titles`.
fn cpc_titles() -> Value {
    json!({ "type": "boolean", "default": false,
        "description": "Add 'cpc_titles': {symbol: title} for the records' CPC symbols, from this server's \
            copy of the scheme (no quota; null for a symbol no longer in it). About 80 characters per symbol." })
}

/// Schema of `language`.
fn language() -> Value {
    json!({ "type": "string", "pattern": "^[A-Za-z]{2}$",
        "description": "Keep only this language of titles and abstracts, e.g. 'en' (all languages when \
            it is missing)." })
}

/// An object schema with these properties, refusing others.
fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
}

/// Every catalogue tool, in the order `tools/list` gives them.
static CATALOG: [ToolDef; 21] = [
    ToolDef {
        name: "published_search",
        title: "Search published patents",
        group: "Published data",
        description: "Search EPO's worldwide bibliographic database (DOCDB) with a CQL query, e.g. 'ti=\"electric \
            vehicle\" and pa=siemens', 'cpc=H01M10/0525 and pd within \"2020 2023\"', 'txt=graphene'. OPS \
            returns one publication per DOCDB simple family (a member of its choosing): 'total' counts \
            simple families, not publications, so per-office counts (pn=EP, pn=US, …) add up to more than \
            the total, and 'not' is applied per publication before families are collapsed. Without \
            constituents each hit is {publication, family_id}; with 'biblio' it is a compact record of about \
            2,500 characters with an abstract, so about 40 fit in a response ('omit' and 'language' fit \
            more). The representative member is often a CN, IT or FR publication without English text \
            ('title_language' says so); another member may have it (published_retrieve with 'equivalents'). \
            Records of a page that did not fit are listed in the 'truncated' note's 'not_returned': get them \
            with published_retrieve, which does not use the search quota. Searches are the scarcest OPS \
            quota (about 4 to 12 a minute for all users of this server; 'paced' says how long a call \
            waited): prefer a few pages of 100 to many narrow queries, use count_only for counts, and an \
            identical search within minutes comes from this server's cache ('from_cache').",
        service: Service::Search,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string", "description": "CQL query. Fields: ti, ab, ta (title+abstract), txt (also names), pa (applicant), in (inventor), pn, ap, pr, pd (publication date), cpc, ipc, ct (cited). Operators: and, or, not, prox, within, =, <, >. Syntax, wildcards and pitfalls: read_guide 'cql'." },
                    "range": range(),
                    "constituents": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": ["biblio", "abstract", "full-cycle"] },
                        "description": "Extra data to return for each hit. Omit for references only (cheapest)." },
                    "omit": omit(),
                    "cpc_titles": cpc_titles(),
                    "language": language(),
                    "count_only": { "type": "boolean", "default": false,
                        "description": "Return only {query, total, total_counts}: the cheapest way to count (one search, or none when the same query was seen in the last minutes). 'range' and 'constituents' are not allowed with it." }
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "portfolio_stats",
        title: "Compute portfolio statistics",
        group: "Published data",
        description: "Aggregate statistics of every simple family matching a CQL query (e.g. a company's portfolio: \
            'pa=nordwindchips or pa=\"nordwind chips\"'), computed on this server so that no \
            record passes through the conversation: families per publication and earliest-priority year, the \
            main CPC subclass per priority year, every CPC subclass (with titles), the top applicants \
            (spelling variants joined) and inventors with their countries ({code: families}, so a stray code \
            stands out), and families without an English title. With 'group' (the company's own entities) \
            those applicants count as one 'self', and the others are reported as co-applicants \
            (partnerships). The server splits the query by publication year (and month) past OPS's 2,000 \
            results and reads every slice: one search request per slice and per 100 families, paced like any \
            search, so 3,000 families take 10 to 40 minutes. The first call starts a job and returns {job, \
            status: 'running', progress} after up to a minute; call again with 'job' to wait for the result \
            (the job runs between calls and is kept about an hour after it ends, in memory); 'cancel' stops \
            it with what it has. With neither 'query' nor 'job', it lists your jobs (no quota). \
            'max_searches' caps the requests: a larger query is refused before harvesting, with the \
            estimate. Each search counts as a call toward your daily limits; waiting with 'job' does not. \
            The records can be read afterwards with continue_result, from 'records_continuation'.",
        service: Service::Search,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string", "description": "CQL query, as for published_search (see read_guide 'cql'). Required to start a job." },
                    "job": { "type": "string", "description": "A job started earlier ('p_…'): wait for it and return its result or progress." },
                    "cancel": { "type": "boolean", "default": false, "description": "With 'job': stop it and return the statistics of what it harvested." },
                    "max_searches": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 300,
                        "description": "Most search requests the job may use (counts and pages)." },
                    "top": { "type": "integer", "minimum": 5, "maximum": 100, "default": 25,
                        "description": "How many applicants, inventors and CPC subclasses to list." },
                    "group": { "type": "array", "items": { "type": "string" }, "maxItems": 20,
                        "description": "The company's own entities, as the start of their names (case, spaces and punctuation ignored, at least 3 letters), e.g. ['nordwind chips', 'aquilon semi']: they count as one 'self', the others as co-applicants. Find the names with applicant_variants." }
                }),
                &[],
            )
        },
    },
    ToolDef {
        name: "watch",
        title: "Watch a search or patents for changes",
        group: "Published data",
        description: "Save a CQL query or a list of patent numbers that this server reruns in the background (weekly \
            by default, or daily, at night server time), and read what changed. action 'create' with 'name' \
            and either 'query' (new publications matching it: each run searches the last weeks and reports \
            those not seen before, at most 500 per run, one per simple family) or 'numbers' (up to 100 \
            publications whose legal status is compared run to run: new events, new publications such as the \
            grant, a new office status, newly lapsed countries, a changed expiry estimate). The first run \
            only takes a baseline. action 'list' (the default) gives your watches; 'changes' returns the \
            changes not read yet and marks them read ('watch' limits it to one, 'include_seen' repeats the \
            last ones read); 'delete' with 'watch' removes one. At most 10 watches per user.",
        service: Service::Search,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "action": { "type": "string", "enum": ["create", "list", "changes", "delete"], "default": "list",
                        "description": "What to do: create a watch, list yours, read the changes found, or delete one." },
                    "name": { "type": "string", "maxLength": 100, "description": "With 'create': a name for the watch." },
                    "query": { "type": "string", "description": "With 'create': a CQL query, as for published_search (see read_guide 'cql'), e.g. 'pa=nordwindchips and cpc=H10D'. Do not add a pd restriction: each run adds its own." },
                    "numbers": { "type": "array", "maxItems": 100, "items": { "type": "string" },
                        "description": "With 'create', instead of 'query': up to 100 publication numbers in 'format', e.g. 'EP3346425' (every publication with that number) or docdb 'EP.3346425.B1'." },
                    "format": num_format(),
                    "frequency": { "type": "string", "enum": ["weekly", "daily"], "default": "weekly",
                        "description": "With 'create': how often the watch runs (at night, server time)." },
                    "watch": { "type": "string", "description": "A watch id from 'list', e.g. 'w3': for 'changes' (only that watch) or 'delete'." },
                    "include_seen": { "type": "boolean", "default": false, "description": "With 'changes': also return the latest changes already read (up to 50 per watch)." }
                }),
                &[],
            )
        },
    },
    ToolDef {
        name: "applicant_variants",
        title: "Find applicant name variants",
        group: "Published data",
        description: "Show how an applicant is spelled in DOCDB, to build the 'pa=… or pa=…' clause of a portfolio \
            query from data rather than guesswork. Runs one search for pa=\"<name>\" (and 'and_query' if \
            given) with bibliographic data on a sample of up to 100 families, and returns the applicant \
            names seen with the number of sample families each appears in; spellings that differ only in \
            spacing, punctuation, case or country code are joined, each with a ready 'cql' clause. With \
            'count', also counts each of the first 10 variants over the whole database (one search each). \
            Run it for each name you know (current, former, subsidiaries), e.g. 'nordwindchips', 'st \
            microelectronics', 'aquilon semi'.",
        service: Service::Search,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "name": { "type": "string", "description": "An applicant name as searched with pa=, e.g. 'nordwind chips'." },
                    "and_query": { "type": "string", "description": "Optional CQL clause joined with 'and', e.g. 'pd>=2015' or 'pd<2005' for older spellings." },
                    "sample": { "type": "integer", "minimum": 10, "maximum": 100, "default": 100,
                        "description": "How many families to read the names from (one search request either way)." },
                    "count": { "type": "boolean", "default": false,
                        "description": "Also count each of the first 10 variants with its own search (more quota)." }
                }),
                &["name"],
            )
        },
    },
    ToolDef {
        name: "published_retrieve",
        title: "Get bibliographic data",
        group: "Published data",
        description: "Retrieve bibliographic data, abstract and/or full publication cycle for up to 100 publications \
            at once, as compact records (the format of published_search; a number without kind code, or \
            'full-cycle', gives one record per publication stage). Records that do not fit the response \
            limit are listed in the 'truncated' note's 'not_returned' ('omit' and 'language' make records \
            smaller). Can also list the simple-family equivalents, or list the available document images \
            (use published_image to download them).",
        service: Service::Retrieval,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "numbers": { "type": "array", "minItems": 1, "maxItems": 100, "items": { "type": "string" },
                        "description": "Reference numbers in the chosen format." },
                    "reference_type": ref_type(),
                    "format": num_format(),
                    "constituents": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": ["biblio", "abstract", "full-cycle", "images"] },
                        "default": ["biblio"],
                        "description": "'images' lists available drawings/full-text PDFs and cannot be combined with the others." },
                    "equivalents": { "type": "boolean", "default": false,
                        "description": "Return the simple-family equivalents of each document instead of the document itself." },
                    "omit": omit(),
                    "cpc_titles": cpc_titles(),
                    "language": language()
                }),
                &["numbers"],
            )
        },
    },
    ToolDef {
        name: "published_fulltext",
        title: "Get description or claims",
        group: "Published data",
        description: "Retrieve the claims or description of a publication, or ask which full text is available \
            ('inquiry', cheap, before fetching a long description). A number without kind code gives the \
            first stage's text, usually the application (A1): for a grant's claims, name the stage in docdb, \
            e.g. 'EP.3346425.B1'. Full text exists for EP, WO and AT, BE, BG, CA, CH, CY, CZ, DK, EE, ES, \
            FR, GB, GR, HR, IE, IT, LT, LU, MC, MD, ME, NO, PL, PT, RO, RS, SE, SK. When this server has a \
            USPTO key, US grants and pre-grant publications come from the USPTO Open Data Portal (English; \
            'source' says so). For other offices (e.g. CN, JP), set 'from_family': when the number has no \
            full text, the server reads its INPADOC family (one inpadoc request) and tries up to 3 members \
            that may have it, EP grants first; 'from_member' then names the publication whose text it is \
            (e.g. the amended claims of a grant).",
        service: Service::Retrieval,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": number(),
                    "reference_type": ref_type(),
                    "format": num_format(),
                    "language": { "type": "string", "pattern": "^[A-Za-z]{2}$",
                        "description": "Keep only this language, e.g. 'en' (a granted EP patent's claims come in EN, DE and FR). When the text does not exist in it, every language it has is returned, with a 'language_note'." },
                    "from_family": { "type": "boolean", "default": false,
                        "description": "When this number has no full text, take it from a family member that has (EP, WO, …). Only with reference_type 'publication'." },
                    "part": { "type": "string", "enum": ["description", "claims", "inquiry"], "default": "claims",
                        "description": "'claims' or 'description' returns that text; 'inquiry' lists which full-text parts and languages exist for the number (cheap, to check before fetching a long description)." }
                }),
                &["number"],
            )
        },
    },
    ToolDef {
        name: "published_image",
        title: "Download a document image page",
        group: "Published data",
        description: "Download one page of a patent document image (full document, drawings or first page). \
            First call published_retrieve with constituents ['images'] and pass one of the returned \
            '@link' values, e.g. 'published-data/images/EP/1000000/PA/firstpage'. To look at a page yourself, \
            ask for media 'png' where the link offers it (first pages, thumbnails): it comes back as an image. \
            'pdf' (the default) and 'tiff' come back as a file for the user, which most clients cannot show \
            you. Pages over 8 MB are refused.",
        service: Service::Images,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "link": { "type": "string", "description": "Image link from the images inquiry." },
                    "page": { "type": "integer", "minimum": 1, "default": 1,
                        "description": "Page to download, from 1 to the page count the images inquiry gives for this link." },
                    "media": { "type": "string", "enum": ["pdf", "png", "tiff"], "default": "pdf",
                        "description": "png is only available for some image types (e.g. thumbnails/first pages)." }
                }),
                &["link"],
            )
        },
    },
    ToolDef {
        name: "family",
        title: "Get INPADOC patent family",
        group: "Family & legal",
        description: "Retrieve the extended (INPADOC) patent family of a document: all publications sharing at least \
            one priority, with a 'summary' (members per country and kind, 'granted_in': the countries with a \
            granted patent, read from the kind codes, not whether it is still in force), the family's \
            priorities and 'granted_as' (the grants of the asked number's own application, e.g. \
            EP.3346425.B1 for EP3346425A1). 'include' adds bibliographic data and/or legal status (with \
            per-country status and an expiry estimate, as in the legal tool) for every member: much larger. \
            Members that do not fit are listed in the 'truncated' note's 'not_returned'. To compare many \
            families (e.g. where each of a portfolio was filed and granted), pass up to 20 'numbers': each \
            gives its summary and priorities without the members. A number already seen as a member, earlier \
            in the call or in your calls of the last minutes, costs no request ('same_family_as', \
            'from_earlier_call'). OPS allows a few dozen family requests a minute: a batch that cannot get a \
            slot stops and lists the rest in 'not_tried', with 'retry_after' (seconds). Each number that \
            needs a request counts as a call toward your daily limits.",
        service: Service::Inpadoc,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": { "type": "string",
                        "description": "A single patent reference number in the chosen format. Give exactly one of 'number' and 'numbers'." },
                    "numbers": { "type": "array", "minItems": 1, "maxItems": 20,
                        "items": { "type": "string" },
                        "description": "Instead of 'number': up to 20 numbers in the chosen format, each answered with its \
                            family's summary and priorities only (no members; 'include' is not available)." },
                    "reference_type": ref_type(),
                    "format": num_format(),
                    "include": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": ["biblio", "legal"] },
                        "description": "Extra data for every member: 'biblio' (records), 'legal' (events, status, expiry estimate). Only with 'number'; much larger." },
                    "omit": omit(),
                    "cpc_titles": cpc_titles(),
                    "language": language()
                }),
                &[],
            )
        },
    },
    ToolDef {
        name: "legal",
        title: "Get legal status events",
        group: "Family & legal",
        description: "Retrieve INPADOC worldwide legal status events (grants, lapses, oppositions, fee payments, \
            national-phase entries…) of a publication: with a kind code (docdb 'EP.3531349.B1') that \
            publication only, without one ('EP3531349') every publication with that number. For the events \
            of every family member, use family with include ['legal']. Each member has its events in date \
            order and a 'status': the countries where the last renewal or lapse event is a fee paid \
            ('renewed_in') or a lapse ('lapsed_in'), each such event once with its countries ('by_event'; a \
            granted EP patent's events name each designated state), and the office's latest status event \
            ('office_status'). 'expiry_estimate' is computed by this server, no extra request: 20 years from \
            filing (or the PCT filing; a US application from its earliest US or PCT parent; 17 years from \
            grant for some US patents filed before 8 June 1995), with the countries that lapsed early, an \
            office status ending the right, and SPC countries (up to 5 more years, not computed). It is an \
            estimate: US term adjustment and extensions are not in OPS ('not_included'), nor national rules \
            before 1995. To check many patents (e.g. where a portfolio is still renewed), pass up to 20 \
            'numbers': each gives its members' status and an event count; a batch that cannot get an inpadoc \
            slot stops and lists the rest in 'not_tried', with 'retry_after' (seconds). Each number that \
            needs a request counts as a call toward your daily limits.",
        service: Service::Inpadoc,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": { "type": "string",
                        "description": "A single patent reference number in the chosen format. Give exactly one of 'number' and 'numbers'." },
                    "numbers": { "type": "array", "minItems": 1, "maxItems": 20, "items": { "type": "string" },
                        "description": "Instead of 'number': up to 20 numbers in the chosen format, each answered with its members' status only (no event lists)." },
                    "reference_type": ref_type(),
                    "format": num_format()
                }),
                &[],
            )
        },
    },
    ToolDef {
        name: "citations",
        title: "Get citations of a patent",
        group: "Family & legal",
        description: "Show what a publication cites (backward citations) and what cites it (forward citations). \
            'cites' comes from the bibliographic records of every stage of the publication, joined, whatever \
            kind code is given (an EP patent's citations are on the record with the search report, usually \
            the A1): patents with who cited them, phase and category (X, Y, A…), and non-patent literature. \
            With 'resolve_npl', each non-patent citation is looked up in Crossref (by its DOI, else its \
            quoted title and year) for a DOI and exact date; only the citation text, already public, is \
            sent, at most 20 per call. 'cited_by' is a search for ct=<number>: like every search it counts \
            simple families and pages by 'range'. Only this publication's own citations are read: other \
            members of its family may cite and be cited differently (use family, then citations on a \
            member). Set 'direction' to fetch one side only: 'cites' uses one retrieval request, 'cited_by' \
            one search request (the scarcest quota; an identical search within minutes comes from this \
            server's cache).",
        service: Service::Search,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": { "type": "string",
                        "description": "One publication number in the chosen format, e.g. 'EP1027777' or 'EP.1027777.A1'." },
                    "format": num_format(),
                    "direction": { "type": "string", "enum": ["both", "cites", "cited_by"], "default": "both",
                        "description": "'cites': what the publication cites; 'cited_by': the families citing it; 'both'." },
                    "resolve_npl": { "type": "boolean", "default": false,
                        "description": "Look up each non-patent citation in Crossref for its DOI and exact publication date." },
                    "range": range()
                }),
                &["number"],
            )
        },
    },
    ToolDef {
        name: "register_search",
        title: "Search the EP Register",
        group: "EP Register",
        description: "Search the European Patent Register (EP applications only) with a CQL query, e.g. 'pa=\"Nokia\" \
            and ti=antenna'. Hits are compact Register records as register_retrieve gives them, plus what \
            the constituent adds; 'total' counts all matches. When a page does not fit the response limit, \
            the 'truncated' note gives 'next_range'.",
        // The OPS throttle table maps only published-data/search to "search"; register is "other".
        service: Service::Other,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string", "description": "CQL query in the EP Register's own syntax (that of register.epo.org smart search), e.g. 'pa=IBM'. Its field identifiers are not all those of published_search (nor of read_guide 'cql'): check a field before relying on it." },
                    "range": range(),
                    "constituents": { "type": "array", "uniqueItems": true, "maxItems": 1,
                        "items": { "type": "string", "enum": ["biblio", "events", "procedural-steps", "upp"] },
                        "description": "Register data to return for each hit (one constituent per search). Omit for references only." },
                    "raw": { "type": "boolean", "default": false,
                        "description": "Return the Register documents as OPS sends them (every past version of each element, addresses, internal ids): several times longer." }
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "register_retrieve",
        title: "Get EP Register data",
        group: "EP Register",
        description:
            "Retrieve European Patent Register data for an EP application or publication: status, parties and \
            representatives, designated states, lapses, events, procedural steps, or Unitary Patent (UPP) \
            data. Numbers use the epodoc format (e.g. 'EP99203729'). Only the latest version of each element \
            is kept and addresses are left out ('raw' gives everything); other elements (oppositions, \
            appeals, Unitary Patent data) are kept under their Register names. 'upp' returns the same data \
            as 'biblio' for a patent without unitary effect.",
        // "retrieval" covers published-data only; the register is throttled as "other".
        service: Service::Other,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": { "type": "string", "description": "EP number in epodoc format, e.g. 'EP99203729'." },
                    "reference_type": ref_type(),
                    "constituents": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": ["biblio", "events", "procedural-steps", "upp"] },
                        "default": ["biblio"],
                        "description": "'biblio' (status, parties, representatives, designated states), 'events' (Register events), 'procedural-steps' (examination, fees, oppositions…), 'upp' (Unitary Patent data). Several may be combined." },
                    "raw": { "type": "boolean", "default": false,
                        "description": "Return the Register document as OPS sends it (every past version of each element, addresses, internal ids): several times longer." }
                }),
                &["number"],
            )
        },
    },
    ToolDef {
        name: "cpc_retrieve",
        title: "Browse the CPC scheme",
        group: "Classification",
        description: "Retrieve entries of the Cooperative Patent Classification (CPC) scheme: symbol, level, title \
            and, where the scheme has them, notes (scope, precedence, references to other groups); not the \
            separate CPC definitions. Symbols: section 'H', class 'H01', subclass 'H01M', main group \
            'H01M10/00', subgroup 'H01M10/0525' (spaces ignored). If you only have keywords, find symbols \
            with cpc_title_search first. Pass one 'symbol', or up to 20 'symbols' to check codes scattered \
            over the scheme in one call (each counts as a call toward your daily limits). 'depth' also lists the children: '1' on any symbol; '2', '3' and \
            'all' (the whole subtree, can be large: add brief) only on groups. 'ancestors' adds the path up \
            to the section (titles only), 'navigation' the previous and next symbols, 'brief' drops notes \
            and bracketed references from titles.",
        service: Service::Other,
        sends: Sends::Classification,
        schema: || {
            obj(
                json!({
                    "symbol": { "type": "string",
                        "description": "CPC symbol: section 'H', class 'H01', subclass 'H01M', group 'H01M10/00' or subgroup 'H01M10/0525'. Give exactly one of 'symbol' and 'symbols'." },
                    "symbols": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 20,
                        "description": "Instead of 'symbol': up to 20 symbols retrieved in one call, e.g. ['A61K40/11', 'C07K14/7051']." },
                    "depth": { "type": "string", "enum": ["0", "1", "2", "3", "all"], "default": "0",
                        "description": "Levels of children to include. '0' = the entry only. '2', '3' and 'all' require a group symbol (with a slash)." },
                    "ancestors": { "type": "boolean", "default": false,
                        "description": "Also return the entries above this one, up to the section, as 'ancestors': [{symbol, level, title}], outermost first, without notes." },
                    "navigation": { "type": "boolean", "default": false,
                        "description": "Also return the previous and next symbols at the same level." },
                    "brief": { "type": "boolean", "default": false,
                        "description": "Drop notes and the bracketed references to other groups from titles: a compact view for browsing large subtrees." }
                }),
                &[],
            )
        },
    },
    ToolDef {
        name: "cpc_title_search",
        title: "Search CPC titles",
        group: "Classification",
        description: "Find CPC entries, down to the deepest subgroups, whose titles contain given words, in a local \
            copy of the official CPC title list. Each word may match the entry's own title or its parents' \
            titles, independently of the other words, so put multi-word concepts in double quotes (\"time \
            triggered\") to require the phrase, and set 'within' to a symbol prefix (e.g. 'G06F11') once you \
            know the area. There are no boolean operators: OR, NOT and NEAR are ordinary words, so run one \
            search per alternative. Words are stemmed ('redundant' finds 'redundancy'); 'word*' matches a \
            prefix. Matches in the entry's own title rank first. Fragment titles (G06F11/2294 'by remote \
            test') come with 'full_title', completed from their parents. Use general technical words from \
            the scheme's vocabulary, not acronyms or invention-specific names, and run a separate short \
            search for each aspect of the invention, then check candidates with cpc_retrieve (notes, \
            precedence, children).",
        service: Service::Other,
        sends: Sends::Nothing,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string",
                        "description": "Words that must all occur in the entry's title or its parents' titles, e.g. 'error report*' or '\"remote test\"'." },
                    "within": { "type": "string",
                        "description": "Only symbols starting with this prefix, e.g. 'G06F', 'G06F11' or 'H04L12/40'." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20,
                        "description": "Most entries to return, best match first." }
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "cpc_search",
        title: "Find CPC codes by keyword",
        group: "Classification",
        description: "Suggest CPC main groups for keywords: OPS finds documents matching the words and returns the \
            main groups (e.g. 'H01M10/00'; in practice no subgroups) most often assigned to them, with the \
            percent (0-100) of matching documents in each, so values under 1 are common. This is a \
            statistical hint, not a search of the scheme's titles (use cpc_title_search for that): results \
            are often broad or off-topic, especially for long or abstract queries. Use 2-4 concrete \
            technical words (e.g. 'lithium battery cathode'). To reach subgroups, browse the promising \
            branch with cpc_retrieve (depth 'all' on a main group). Groups that are never a main field \
            (section Y, indexing schemes numbered from 2000) are listed apart in 'tagging'. Often fewer \
            results than the range asks for.",
        service: Service::Other,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string",
                        "description": "2-4 concrete technical words, e.g. 'lithium battery cathode'." },
                    // CPC search defaults to 1-10 (OPS reference guide, 3.6.3 "Range control").
                    "range": range_from("1-10")
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "classification_map",
        title: "Map CPC to IPC",
        group: "Classification",
        description: "Find the IPC symbol that corresponds to a CPC group or subgroup (CPC to IPC concordance), e.g. \
            CPC 'A01D2085/008' gives IPC 'A01D85/00'. Only this direction is available: OPS no longer maps \
            ECLA (retired in 2013) or IPC to CPC.",
        service: Service::Other,
        sends: Sends::Classification,
        schema: || {
            obj(
                json!({
                    "symbol": { "type": "string", "description": "CPC group or subgroup with a slash, e.g. 'A01D2085/008'." }
                }),
                &["symbol"],
            )
        },
    },
    ToolDef {
        name: "literature_search",
        title: "Search scientific literature",
        group: "Prior art",
        description: "Search papers, conference proceedings, theses and preprints, as non-patent prior art. Sources: \
            OpenAlex (about 250 million works of all fields; titles, abstracts and full texts; abstracts and \
            open-access links) and arXiv (preprints in physics, computing, mathematics and engineering, \
            dated by their first version), by default; Crossref (DOI metadata, weak ranking) when chosen, or \
            instead of OpenAlex when it cannot answer; CORE (open-access papers and theses from university \
            repositories, often dated by year only) when chosen, sparingly: its allowance is small. Write \
            the query in English technical words, with \"quoted phrases\", and AND, OR, NOT in capitals with \
            parentheses if needed, e.g. '(\"silicon carbide\" OR SiC) AND trench AND MOSFET'. Set 'before' \
            to the priority date to keep only earlier publications. The query leaves this server for each \
            source (except arXiv when this server keeps a local copy of it, which the answer states under \
            sources.arxiv.local_copy): do not put confidential wording in it. A work found in several sources is listed once, \
            with the earliest date; dates are as precise as the source has them.",
        service: Service::Other,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string", "maxLength": 500,
                        "description": "English technical words, \"phrases\", AND/OR/NOT and parentheses, e.g. '\"silicon carbide\" AND trench AND MOSFET'." },
                    "before": { "type": "string", "pattern": "^[0-9]{4}-?[0-9]{2}-?[0-9]{2}$",
                        "description": "Only works published strictly before this date, e.g. the priority date '2010-01-01'." },
                    "sources": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": crate::literature::SOURCES },
                        "description": "Sources to search (default: openalex and arxiv; add core for repository papers and theses, crossref for DOI metadata)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 10,
                        "description": "Most results per source." },
                    "abstracts": { "type": "boolean", "default": true,
                        "description": "Include abstracts (about 1,000-2,000 characters each). Set false to screen titles first." }
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "web_search",
        title: "Search the web",
        group: "Prior art",
        description:
            "Search the web through this server (Brave Search, under the server's key) for grey literature as \
            non-patent prior art: product pages, datasheets, manuals, application notes, standards drafts, \
            company and university pages. Use it instead of a client-side web search when the query may \
            reveal an unpublished invention: it goes from this server to one provider under the admin's \
            contract, not tied to the user. It still leaves this server: keep confidential wording out of \
            it. Brave operators work: \"exact phrase\", -word, site:example.com, filetype:pdf. 'before' asks \
            for pages whose page date (published or last modified, as Brave reads it) is earlier: a hint, \
            not evidence. To show when a page was online, date it with date_online_content. Answers with an \
            error, sending nothing, when no Brave key is set by the admin.",
        service: Service::Other,
        sends: Sends::Content,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string", "maxLength": 400,
                        "description": "Words, \"phrases\" and Brave operators (-word, site:, filetype:pdf), at most 50 words." },
                    "before": { "type": "string", "pattern": "^[0-9]{4}-?[0-9]{2}-?[0-9]{2}$",
                        "description": "Only pages Brave dates strictly before this day, e.g. the priority date '2010-01-01'." },
                    "count": { "type": "integer", "minimum": 1, "maximum": 20, "default": 10,
                        "description": "Results per page." },
                    "offset": { "type": "integer", "minimum": 0, "maximum": 9, "default": 0,
                        "description": "Page number, from 0 (Brave serves at most 10 pages)." }
                }),
                &["query"],
            )
        },
    },
    ToolDef {
        name: "date_online_content",
        title: "Date a web page or repository",
        group: "Prior art",
        description: "Find when a web page, an online document (datasheet, manual, PDF) or a code repository was \
            publicly online, from public archives, as evidence for non-patent prior art. Give the address \
            and, to test a cut-off, 'before' (e.g. the priority date). Sources: the Internet Archive \
            (earliest capture, and the last before the date), Common Crawl (an independent capture: up to 3 \
            monthly crawls per call, slow) and, for repository addresses (GitHub, GitLab, … or '.git'), \
            Software Heritage. The page itself is not fetched: only the archives are asked, and each sees \
            the address. A capture shows the address served content no later than that day, not when the \
            content first appeared nor that it was the content seen today: open its 'link' to check the \
            archived copy; 'shows_content' is false for a redirect or error. 'proves' gives a sentence to \
            quote. Can take 30-60 s.",
        service: Service::Other,
        sends: Sends::Address,
        schema: || {
            obj(
                json!({
                    "url": { "type": "string",
                        "description": "The address to date, with http:// or https://, e.g. 'https://www.st.com/resource/en/datasheet/stm32f103c8.pdf' or 'https://github.com/owner/repo'." },
                    "before": { "type": "string", "pattern": "^[0-9]{4}-?[0-9]{2}-?[0-9]{2}$",
                        "description": "Cut-off date, e.g. '2005-01-01': whether a capture exists strictly before it, and the last one before it." },
                    "sources": { "type": "array", "uniqueItems": true,
                        "items": { "type": "string", "enum": crate::online::SOURCES },
                        "description": "Archives to ask (default: all that apply). Leave out common_crawl for a faster answer." }
                }),
                &["url"],
            )
        },
    },
    ToolDef {
        name: "number_convert",
        title: "Convert patent number formats",
        group: "Utilities",
        description: "Convert a patent reference between original (as published by the office, e.g. \
            'US.(05/948,554).19781004' or 'JP.(2006-147056).A'), docdb ('EP.1000000.A1') and epodoc \
            ('EP1000000') formats. Useful to normalise numbers before other calls; 'status' gives an OPS \
            warning code when the conversion was not a plain success.",
        service: Service::Other,
        sends: Sends::Numbers,
        schema: || {
            obj(
                json!({
                    "number": { "type": "string", "description": "A single patent reference number in 'input_format'." },
                    "reference_type": ref_type(),
                    "input_format": { "type": "string", "enum": ["original", "docdb", "epodoc"],
                        "description": "Format of 'number': 'original' as printed by the office, e.g. 'JP.(2006-147056).A'; docdb 'EP.1000000.A1'; epodoc 'EP1000000'." },
                    "output_format": { "type": "string", "enum": ["original", "docdb", "epodoc"],
                        "description": "Format to convert to. docdb or epodoc are what the other tools take." }
                }),
                &["number", "input_format", "output_format"],
            )
        },
    },
    ToolDef {
        name: "quota_status",
        title: "Show the OPS quota left",
        group: "Utilities",
        description: "Show how much OPS quota is free right now, to plan a series of calls (e.g. whether 20 searches \
            will wait). OPS limits this server per minute and per throttle bucket, shared by all its users; \
            the result also gives your key's own limits and usage today. Buckets: 'search' \
            (published_search, portfolio_stats, applicant_variants, citations for 'cited_by', watch query \
            runs), 'retrieval' (published_retrieve, published_fulltext, citations for 'cites'), 'inpadoc' \
            (family, legal, published_fulltext with 'from_family', watch number runs), 'images' \
            (published_image), 'other' (register_search, register_retrieve, cpc_retrieve, cpc_search, \
            classification_map, number_convert).",
        service: Service::Other,
        sends: Sends::Nothing,
        schema: || obj(json!({}), &[]),
    },
];

// ----- execution ----------------------------------------------------------

/// Why a tool call failed; `mcp` turns each kind into a tool error result.
pub enum ToolError {
    /// The arguments were rejected before calling OPS.
    InvalidArgs(String),
    /// OPS refused or failed (see [`OpsError`]).
    Ops(OpsError),
    /// A local resource the tool needs is missing (e.g. the CPC title index is not loaded).
    Unavailable(String),
    /// OPS does not know what was asked for, with guidance on what to try instead.
    NotFound(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::InvalidArgs(m) => write!(f, "Invalid arguments: {m}"),
            ToolError::Ops(e) => e.fmt(f),
            ToolError::Unavailable(m) | ToolError::NotFound(m) => f.write_str(m),
        }
    }
}

impl ToolError {
    /// See [`OpsError::retry_after`].
    pub fn retry_after(&self) -> Option<(&'static str, u64)> {
        match self {
            ToolError::Ops(e) => e.retry_after(),
            _ => None,
        }
    }
}

impl From<OpsError> for ToolError {
    fn from(e: OpsError) -> Self {
        ToolError::Ops(e)
    }
}

/// A CPC symbol OPS answered 404 for (retired, moved or mistyped), as reported on the dashboard.
#[derive(Clone, Debug, PartialEq)]
pub struct UnknownCpc {
    /// Normalized symbol, e.g. "A61K39/46".
    pub symbol: String,
    /// Nearest group or subclass that still exists, when one could be found.
    pub nearest: Option<String>,
    /// Whether the local title index still lists the symbol (None: no index loaded). True means
    /// the index is older than the scheme OPS serves.
    pub in_title_index: Option<bool>,
}

/// A successful tool result.
pub struct ToolOutput {
    /// MCP content blocks.
    pub content: Vec<Value>,
    /// Bytes received from OPS (for usage accounting).
    pub bytes: i64,
    /// Note for the usage log on a call that succeeded only in part (e.g. symbols that failed in
    /// a multi-symbol cpc_retrieve).
    pub detail: Option<String>,
}

impl ToolOutput {
    /// A result made of one text block.
    pub(crate) fn text(text: String, bytes: i64) -> Self {
        ToolOutput { content: vec![json!({ "type": "text", "text": text })], bytes, detail: None }
    }
}

/// A tool call's arguments.
pub(crate) type Args = Map<String, Value>;

/// An argument error with this message.
pub(crate) fn bad(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidArgs(msg.into())
}

/// String argument `key`, trimmed; `None` when absent, null or blank.
pub(crate) fn s<'a>(a: &'a Args, key: &str) -> Result<Option<&'a str>, ToolError> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) => Ok(Some(v.trim()).filter(|v| !v.is_empty())),
        Some(_) => Err(bad(format!("'{key}' must be a string"))),
    }
}

/// String argument `key`, which must be given.
fn req_s<'a>(a: &'a Args, key: &str) -> Result<&'a str, ToolError> {
    s(a, key)?.ok_or_else(|| bad(format!("'{key}' is required")))
}

/// String argument `key`, one of `allowed`; `default` when absent (required when `None`).
fn enum_s<'a>(
    a: &'a Args,
    key: &str,
    allowed: &[&'a str],
    default: Option<&'a str>,
) -> Result<&'a str, ToolError> {
    match s(a, key)? {
        Some(v) => allowed
            .iter()
            .find(|x| **x == v)
            .copied()
            .ok_or_else(|| bad(format!("'{key}' must be one of: {}", allowed.join(", ")))),
        None => default.ok_or_else(|| bad(format!("'{key}' is required"))),
    }
}

/// Boolean argument `key`; `false` when absent.
pub(crate) fn bool_arg(a: &Args, key: &str) -> Result<bool, ToolError> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad(format!("'{key}' must be a boolean"))),
    }
}

/// Argument `key` as a list of strings (a single string counts as a list of one), each in
/// `allowed` when given.
pub(crate) fn str_list(
    a: &Args,
    key: &str,
    allowed: Option<&[&str]>,
) -> Result<Vec<String>, ToolError> {
    let items = match a.get(key) {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::String(v)) => vec![v.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| bad(format!("'{key}' must contain strings")))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(bad(format!("'{key}' must be an array of strings"))),
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let item = item.trim().to_string();
        if item.is_empty() {
            continue;
        }
        if let Some(allowed) = allowed {
            if !allowed.contains(&item.as_str()) {
                return Err(bad(format!("'{key}' values must be among: {}", allowed.join(", "))));
            }
        }
        if !out.contains(&item) {
            out.push(item);
        }
    }
    Ok(out)
}

/// Validate a `first-last` range against OPS limits (≤100 per call, ≤2000 overall).
fn range_arg(a: &Args) -> Result<Option<String>, ToolError> {
    let Some(r) = s(a, "range")? else { return Ok(None) };
    let (from, to) = r
        .split_once('-')
        .and_then(|(f, t)| Some((f.trim().parse::<u32>().ok()?, t.trim().parse::<u32>().ok()?)))
        .ok_or_else(|| bad("'range' must look like '1-25'"))?;
    if from == 0 || to < from {
        return Err(bad("'range' must start at 1 or more and end after it starts"));
    }
    if to - from + 1 > 100 {
        return Err(bad("'range' can cover at most 100 results per call"));
    }
    if to > 2000 {
        return Err(bad("OPS only returns the first 2000 results of a search; refine the query"));
    }
    Ok(Some(format!("{from}-{to}")))
}

/// The number format of `numbers` (epodoc or docdb). An explicit `format` must match the numbers'
/// shape; without one it is read from them: docdb numbers have dots ('EP.1000000.A1'), epodoc
/// ones none ('EP1000000'). Results give numbers in docdb form, so a model that copies one into
/// the next call gets the right format without saying it, and a mismatch is refused here
/// instead of costing an OPS request.
pub(crate) fn number_format(a: &Args, numbers: &[&str]) -> Result<&'static str, ToolError> {
    let docdb = |n: &str| n.contains('.');
    match s(a, "format")? {
        Some("docdb") => match numbers.iter().find(|n| !docdb(n)) {
            Some(n) => Err(bad(format!(
                "'{n}' is not in docdb format (country.number.kind, e.g. 'EP.1000000.A1'): leave out 'format', or set it to 'epodoc'"
            ))),
            None => Ok("docdb"),
        },
        Some("epodoc") => match numbers.iter().find(|n| docdb(n)) {
            Some(n) => Err(bad(format!(
                "'{n}' is in docdb format (it has dots), not epodoc: leave out 'format', or set it to 'docdb'"
            ))),
            None => Ok("epodoc"),
        },
        Some(_) => Err(bad("'format' must be one of: epodoc, docdb")),
        None if numbers.iter().all(|n| docdb(n)) && !numbers.is_empty() => Ok("docdb"),
        None if numbers.iter().any(|n| docdb(n)) => Err(bad(
            "the numbers mix docdb ('EP.1000000.A1') and epodoc ('EP1000000') forms: send one form per call",
        )),
        None => Ok("epodoc"),
    }
}

/// Arguments a tool still accepts under an earlier name, besides its schema's properties.
const FORMER_ARGS: &[(&str, &str)] = &[("register_search", "constituent")];

/// Refuses an argument the tool does not have, naming the closest one it has, so that a typo
/// ('constituent' for 'constituents') is not silently dropped while the call still spends quota.
fn check_known_args(tool: &ToolDef, a: &Args) -> Result<(), ToolError> {
    let schema = (tool.schema)();
    let mut known: Vec<&str> = schema["properties"]
        .as_object()
        .map(|p| p.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if takes_max_chars(tool.name) {
        known.push("max_chars");
    }
    known.extend(FORMER_ARGS.iter().filter(|(t, _)| *t == tool.name).map(|(_, a)| *a));
    let Some(unknown) = a.keys().find(|k| !known.contains(&k.as_str())) else { return Ok(()) };
    let closest = known
        .iter()
        .min_by_key(|k| edit_distance(unknown, k))
        .filter(|k| edit_distance(unknown, k) <= 3);
    let hint = match closest {
        Some(k) => format!("did you mean '{k}'?"),
        None if known.is_empty() => "it takes no arguments".to_string(),
        None => {
            let mut names = known.clone();
            names.sort_unstable();
            format!("its arguments are: {}", names.join(", "))
        }
    };
    Err(bad(format!("'{}' has no argument '{unknown}': {hint}", tool.name)))
}

/// Levenshtein distance, for suggesting an argument name.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if ca == *cb { prev } else { 1 + prev.min(cur).min(row[j]) };
            prev = cur;
        }
    }
    row[b.len()]
}

/// Numbers travel in a POST body separated by newlines (OPS also splits on commas),
/// so a number must not contain separators or control characters.
fn check_number(n: &str) -> Result<(), ToolError> {
    if n.len() > 64 || n.chars().any(|c| c.is_control() || c == ',') {
        return Err(bad(format!("'{n}' does not look like a single patent number")));
    }
    Ok(())
}

/// Split a classification symbol like 'H01M 10/0525' into ("H01M10", Some("0525")).
fn split_symbol(sym: &str) -> Result<(String, Option<String>), ToolError> {
    let cleaned: String =
        sym.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase();
    let (class, sub) = match cleaned.split_once('/') {
        Some((c, s)) => (c.to_string(), Some(s.to_string())),
        None => (cleaned, None),
    };
    let ok =
        |p: &str| !p.is_empty() && p.len() <= 16 && p.chars().all(|c| c.is_ascii_alphanumeric());
    if !ok(&class) || sub.as_deref().is_some_and(|s| !ok(s)) {
        return Err(bad(format!("'{sym}' is not a valid classification symbol")));
    }
    Ok((class, sub))
}

/// Make OPS JSON easier for a model to read: `{"$": "x"}` becomes `"x"`, namespace
/// declarations are dropped.
pub fn simplify(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            if map.len() == 1 {
                if let Some(text) = map.get("$") {
                    return text.clone();
                }
            }
            Value::Object(
                map.into_iter()
                    .filter(|(k, _)| !k.starts_with("@xmlns"))
                    .map(|(k, v)| (k, simplify(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(simplify).collect()),
        other => other,
    }
}

/// Which OPS structures to shorten before fitting the result to the size limit.
#[derive(Clone, Default)]
struct Compact {
    /// INPADOC legal events (see `crate::legal`).
    legal: bool,
    /// INPADOC family members (see `crate::family`).
    family: bool,
    /// Bibliographic records (see `crate::biblio`), with what to leave out of them.
    biblio: Option<crate::biblio::Options>,
    /// A search's hit references (see `crate::biblio::compact_references`).
    references: bool,
    /// A search's envelope (see `crate::biblio::flatten_search`).
    search: bool,
    /// A retrieval's envelope (see `crate::biblio::flatten_retrieval`).
    retrieval: bool,
    /// A family's envelope (see `crate::family::flatten`): `Some(true)` for a `legal` result.
    family_envelope: Option<bool>,
    /// EP Register documents (see `crate::register`): `Some(true)` for a retrieval.
    register: Option<bool>,
    /// Claims, descriptions and inquiries (see `crate::fulltext`), keeping this language if given.
    fulltext: Option<Option<String>>,
    /// A number-service conversion (see [`compact_number`]).
    number: bool,
    /// Name the records' CPC symbols from the local title index (`cpc_titles` argument).
    cpc_titles: Option<Arc<TitleIndex>>,
}

impl Compact {
    /// How the result of tool `name` called with `a` is made compact.
    fn for_tool(name: &str, a: &Args) -> Result<Self, ToolError> {
        let biblio = match name {
            "published_search" | "published_retrieve" | "family" => Some(biblio_options(a)?),
            _ => None,
        };
        let raw_register =
            matches!(name, "register_search" | "register_retrieve") && bool_arg(a, "raw")?;
        Ok(Compact {
            legal: matches!(name, "legal" | "family"),
            family: matches!(name, "legal" | "family"),
            biblio,
            references: name == "published_search",
            search: matches!(name, "published_search" | "register_search")
                || (name == "register_retrieve" && !raw_register),
            retrieval: name == "published_retrieve",
            family_envelope: match name {
                "family" => Some(false),
                "legal" => Some(true),
                _ => None,
            },
            register: match name {
                _ if raw_register => None,
                "register_search" => Some(false),
                "register_retrieve" => Some(true),
                _ => None,
            },
            fulltext: match name {
                "published_fulltext" => Some(language_arg(a)?.map(str::to_string)),
                _ => None,
            },
            number: name == "number_convert",
            cpc_titles: None,
        })
    }

    /// With the `cpc_titles` argument, name the records' CPC symbols from `titles`.
    fn with_titles(mut self, a: &Args, titles: &Arc<TitleIndex>) -> Result<Self, ToolError> {
        if self.biblio.is_some() && bool_arg(a, "cpc_titles")? {
            self.cpc_titles = Some(titles.clone());
        }
        Ok(self)
    }
}

/// A CQL query argument, checked for what OPS would reject only after the search waited for one
/// of its scarce slots: a word with the `*` wildcard needs at least 3 other characters
/// (CLIENT.PrefixTooShort). `ti=ab*` and `ti="ab* battery"` fail; `ti=abc*`, `ti=a*bc` and
/// `ti=*abc` pass (checked against OPS, 2026-11-27). `?` and `#` are counted as characters, so
/// that nothing OPS accepts is refused here.
pub(crate) fn cql<'a>(q: &'a str, arg: &str) -> Result<&'a str, ToolError> {
    let separators =
        |c: char| c.is_whitespace() || matches!(c, '"' | '(' | ')' | '=' | '<' | '>' | ',');
    if let Some(w) =
        q.split(separators).find(|w| w.contains('*') && w.chars().filter(|c| *c != '*').count() < 3)
    {
        return Err(bad(format!(
            "'{w}' in '{arg}': OPS needs at least 3 characters besides '*' in a word with a wildcard \
             (e.g. 'abc*', 'a*bc' or '*abc'), and would refuse the query. Lengthen the word or drop the wildcard."
        )));
    }
    Ok(q)
}

/// The `language` argument: a two-letter language code, if given.
fn language_arg(a: &Args) -> Result<Option<&str>, ToolError> {
    let language = s(a, "language")?;
    if let Some(l) = language {
        if l.len() != 2 || !l.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(bad("'language' must be a two-letter language code such as 'en'"));
        }
    }
    Ok(language)
}

/// A number-service result as `{input, output, status?}`, each number with its `document-id`
/// fields (country, doc-number, kind, date) at the top; `status` only when OPS reports anything
/// other than SUCCESS (e.g. a warning code).
fn compact_number(v: &mut Value) {
    let Some(st) = v.pointer("/ops:world-patent-data/ops:standardization") else { return };
    let side = |k: &str| -> Option<Value> {
        let s = st.get(k)?.as_object()?;
        let reference = s.values().next()?;
        let mut d = reference.get("document-id").unwrap_or(reference).as_object()?.clone();
        d.retain(|k, _| !k.starts_with('@'));
        Some(Value::Object(d))
    };
    let mut out = Map::new();
    for (from, to) in [("ops:input", "input"), ("ops:output", "output")] {
        if let Some(x) = side(from) {
            out.insert(to.into(), x);
        }
    }
    if let Some(f) = st.get("@outputFormat") {
        out.insert("output_format".into(), f.clone());
    }
    let status = v.pointer("/ops:world-patent-data/ops:meta/@value").and_then(Value::as_str);
    if let Some(s) = status.filter(|s| *s != "SUCCESS") {
        out.insert("status".into(), json!(s));
    }
    if !out.contains_key("output") {
        return;
    }
    *v = Value::Object(out);
}

/// The `omit` and `language` arguments of the tools that return bibliographic records.
fn biblio_options(a: &Args) -> Result<crate::biblio::Options, ToolError> {
    let omit = str_list(a, "omit", Some(crate::biblio::OMIT))?;
    let language = language_arg(a)?;
    Ok(crate::biblio::Options::new(&omit, language))
}

/// Members added to the top of a JSON result (e.g. `paced`, `from_cache`, `total_counts`).
type Extra = Vec<(&'static str, Value)>;

/// `paced` for a result whose requests waited for this server's pacing.
fn paced_extra(paced: Option<PaceInfo>) -> Extra {
    paced.map(|p| vec![("paced", p.to_json())]).unwrap_or_default()
}

/// A tool result from an OPS answer: compacted as `compact` says, with the `extra` members, then
/// shrunk to the call's limit.
fn text_output(
    body: &[u8],
    content_type: &str,
    fit: &Fitter,
    compact: Compact,
    extra: Extra,
) -> ToolOutput {
    let bytes = body.len() as i64;
    // Over-long results are shrunk without breaking them: see `crate::fit`.
    let parsed =
        content_type.contains("json").then(|| serde_json::from_slice::<Value>(body).ok()).flatten();
    let text = match parsed {
        Some(v) => {
            let mut v = compact_json(v, &compact);
            if let Value::Object(m) = &mut v {
                for (k, x) in extra {
                    m.insert(k.into(), x);
                }
            }
            fit.json(v)
        }
        None => fit.text(&String::from_utf8_lossy(body)),
    };
    ToolOutput::text(text, bytes)
}

/// An OPS JSON response made compact for a model, as `compact` says.
fn compact_json(v: Value, compact: &Compact) -> Value {
    let mut v = simplify(v);
    if compact.legal {
        crate::legal::compact(&mut v);
    }
    if compact.family {
        crate::family::compact(&mut v);
    }
    if compact.legal {
        crate::legal::summarize(&mut v);
    }
    if let Some(opts) = &compact.biblio {
        crate::biblio::compact_with(&mut v, opts);
    }
    if compact.references {
        crate::biblio::compact_references(&mut v);
    }
    if compact.search {
        crate::biblio::flatten_search(&mut v);
    }
    if compact.retrieval {
        crate::biblio::flatten_retrieval(&mut v);
    }
    if let Some(retrieve) = compact.register {
        crate::register::compact(&mut v, retrieve);
    }
    if let Some(language) = &compact.fulltext {
        crate::fulltext::compact(&mut v, language.as_deref());
    }
    if compact.number {
        compact_number(&mut v);
    }
    // Last: it renames the members' `exchange-document` and `ops:legal`.
    if let Some(legal) = compact.family_envelope {
        crate::family::flatten(&mut v, legal);
    }
    if let Some(titles) = &compact.cpc_titles {
        add_cpc_titles(&mut v, titles);
    }
    v
}

/// Add `cpc_titles: {symbol: title}` for the symbols in every `cpc` and `cpc_additional` list of
/// `v`, in the order first met (see [`TitleIndex::describe`]).
fn add_cpc_titles(v: &mut Value, titles: &TitleIndex) {
    fn collect<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    match (k.as_str(), x) {
                        ("cpc" | "cpc_additional", Value::Array(a)) => {
                            out.extend(a.iter().filter_map(Value::as_str))
                        }
                        _ => collect(x, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| collect(x, out)),
            _ => {}
        }
    }
    let mut symbols = Vec::new();
    collect(v, &mut symbols);
    if symbols.is_empty() || !v.is_object() {
        return;
    }
    let found = titles.describe(symbols.iter().copied());
    match found {
        Some(m) => v["cpc_titles"] = Value::Object(m),
        None => {
            v["cpc_titles_note"] =
                json!("The CPC title index is not loaded on this server: no titles.")
        }
    }
}

/// A POST to OPS asking for JSON.
fn post(path: String, body: String, service: Service) -> OpsRequest {
    OpsRequest {
        method: Method::POST,
        path,
        query: vec![],
        body: Some(body),
        accept: "application/json",
        service,
    }
}

/// A GET to OPS asking for JSON.
pub(crate) fn get(
    path: String,
    query: Vec<(&'static str, String)>,
    service: Service,
) -> OpsRequest {
    OpsRequest { method: Method::GET, path, query, body: None, accept: "application/json", service }
}

/// Build the OPS request for a tool call. Separated from `call` so it can be unit-tested.
pub fn build_request(tool: &ToolDef, a: &Args) -> Result<OpsRequest, ToolError> {
    const REF: &[&str] = &["publication", "application", "priority"];
    let svc = tool.service;

    Ok(match tool.name {
        "published_search" => {
            let q = cql(req_s(a, "query")?, "query")?.to_string();
            let c = str_list(a, "constituents", Some(&["biblio", "abstract", "full-cycle"]))?;
            let path = if c.is_empty() {
                "published-data/search".into()
            } else {
                format!("published-data/search/{}", c.join(","))
            };
            let mut query = vec![("q", q)];
            if let Some(r) = range_arg(a)? {
                query.push(("Range", r));
            }
            get(path, query, svc)
        }
        "published_retrieve" => {
            let numbers = str_list(a, "numbers", None)?;
            if numbers.is_empty() {
                return Err(bad("'numbers' needs at least one number"));
            }
            if numbers.len() > 100 {
                return Err(bad("OPS accepts at most 100 numbers per call"));
            }
            numbers.iter().try_for_each(|n| check_number(n))?;
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let f = number_format(a, &numbers.iter().map(String::as_str).collect::<Vec<_>>())?;
            let mut c =
                str_list(a, "constituents", Some(&["biblio", "abstract", "full-cycle", "images"]))?;
            if c.contains(&"images".to_string()) && c.len() > 1 {
                return Err(bad("'images' cannot be combined with other constituents"));
            }
            let equivalents = bool_arg(a, "equivalents")?;
            if c.is_empty() && !equivalents {
                c.push("biblio".into());
            }
            let mut path = format!("published-data/{t}/{f}");
            if equivalents {
                path.push_str("/equivalents");
            }
            if !c.is_empty() {
                path.push('/');
                path.push_str(&c.join(","));
            }
            post(path, numbers.join("\n"), svc)
        }
        "published_fulltext" => {
            let n = req_s(a, "number")?;
            check_number(n)?;
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let f = number_format(a, &[n])?;
            let part =
                match enum_s(a, "part", &["description", "claims", "inquiry"], Some("claims"))? {
                    "inquiry" => "fulltext",
                    p => p,
                };
            post(format!("published-data/{t}/{f}/{part}"), n.to_string(), svc)
        }
        "published_image" => {
            let link = req_s(a, "link")?;
            const PREFIX: &str = "published-data/images/";
            let rel = link
                .find(PREFIX)
                .map(|i| &link[i + PREFIX.len()..])
                .unwrap_or(link)
                .trim_matches('/');
            let segs: Vec<&str> = rel.split('/').collect();
            if segs.len() != 4
                || segs.iter().any(|s| {
                    s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
            {
                return Err(bad(
                    "'link' must look like 'published-data/images/EP/1000000/PA/firstpage'",
                ));
            }
            let page = match a.get("page") {
                None | Some(Value::Null) => 1,
                Some(v) => v
                    .as_u64()
                    .filter(|p| *p >= 1 && *p <= 10_000)
                    .ok_or_else(|| bad("'page' must be a positive integer"))?,
            };
            let accept = match enum_s(a, "media", &["pdf", "png", "tiff"], Some("pdf"))? {
                "png" => "image/png",
                "tiff" => "image/tiff",
                _ => "application/pdf",
            };
            OpsRequest {
                method: Method::GET,
                path: format!("published-data/images/{}", segs.join("/")),
                query: vec![("Range", page.to_string())],
                body: None,
                accept,
                service: svc,
            }
        }
        "family" => {
            let n = req_s(a, "number")?;
            check_number(n)?;
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let f = number_format(a, &[n])?;
            let inc = str_list(a, "include", Some(&["biblio", "legal"]))?;
            // OPS expects biblio before legal.
            let mut inc = inc;
            inc.sort();
            let suffix = if inc.is_empty() { String::new() } else { format!("/{}", inc.join(",")) };
            // OPS ignores the biblio/legal constituent on the POST form of the family service and
            // returns the bare family, so use GET with the number in the path when the number is
            // path-safe. Numbers with '/', '(' etc. still go by POST (family only, no constituents).
            if n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')) {
                get(format!("family/{t}/{f}/{}{suffix}", encode_segment(n)), vec![], svc)
            } else if inc.is_empty() {
                post(format!("family/{t}/{f}"), n.to_string(), svc)
            } else {
                return Err(bad(format!(
                    "'include' needs a number made of letters, digits, '.' and '-' only; convert '{n}' \
                     with number_convert (e.g. to epodoc) first"
                )));
            }
        }
        "legal" => {
            let n = req_s(a, "number")?;
            check_number(n)?;
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let f = number_format(a, &[n])?;
            post(format!("legal/{t}/{f}"), n.to_string(), svc)
        }
        "register_search" => {
            let q = cql(req_s(a, "query")?, "query")?.to_string();
            const REG: &[&str] = &["biblio", "events", "procedural-steps", "upp"];
            // 'constituent' (a single string) is the name this argument had before.
            let mut c = str_list(a, "constituents", Some(REG))?;
            if s(a, "constituent")?.is_some() {
                let one = enum_s(a, "constituent", REG, None)?.to_string();
                if !c.contains(&one) {
                    c.push(one);
                }
            }
            let path = match c.as_slice() {
                [] => "register/search".into(),
                [one] => format!("register/search/{one}"),
                _ => return Err(bad("'constituents' takes one constituent per register search")),
            };
            let mut query = vec![("q", q)];
            if let Some(r) = range_arg(a)? {
                query.push(("Range", r));
            }
            get(path, query, svc)
        }
        "register_retrieve" => {
            let n = req_s(a, "number")?;
            check_number(n)?;
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let mut c = str_list(
                a,
                "constituents",
                Some(&["biblio", "events", "procedural-steps", "upp"]),
            )?;
            if c.is_empty() {
                c.push("biblio".into());
            }
            post(format!("register/{t}/epodoc/{}", c.join(",")), n.to_string(), svc)
        }
        "cpc_retrieve" => cpc_retrieve_request(req_s(a, "symbol")?, a, svc)?,
        "cpc_search" => {
            let mut query = vec![("q", req_s(a, "query")?.to_string())];
            if let Some(r) = range_arg(a)? {
                query.push(("Range", r));
            }
            // XML keeps the order of mixed title text, which OPS's JSON loses (see `crate::cpc`).
            OpsRequest {
                accept: "application/xml",
                ..get("classification/cpc/search".into(), query, svc)
            }
        }
        "classification_map" => {
            let (class, sub) = split_symbol(req_s(a, "symbol")?)?;
            let sub =
                sub.ok_or_else(|| bad("'symbol' must include a group, e.g. 'A01D2085/008'"))?;
            // OPS answers every classification/map request with a CPC to IPC mapping, whatever
            // formats the path names (ECLA, retired in 2013, is no longer served), and ignores
            // `additional`. Request the one mapping it still performs.
            get(
                format!(
                    "classification/map/cpc/{}/{}/ipc",
                    encode_segment(&class),
                    encode_segment(&sub)
                ),
                vec![],
                svc,
            )
        }
        "number_convert" => {
            let n = req_s(a, "number")?;
            if n.len() > 64 || n.contains('\n') {
                return Err(bad("'number' must be a single reference"));
            }
            let t = enum_s(a, "reference_type", REF, Some("publication"))?;
            let fmts = &["original", "docdb", "epodoc"];
            let i = enum_s(a, "input_format", fmts, None)?;
            let o = enum_s(a, "output_format", fmts, None)?;
            post(format!("number-service/{t}/{i}/{o}"), n.to_string(), svc)
        }
        other => return Err(bad(format!("unknown tool '{other}'"))),
    })
}

/// The OPS request for one CPC symbol, with the depth/ancestors/navigation options in `a`.
fn cpc_retrieve_request(symbol: &str, a: &Args, svc: Service) -> Result<OpsRequest, ToolError> {
    let (class, sub) = split_symbol(symbol)?;
    let mut path = format!("classification/cpc/{}", encode_segment(&class));
    let is_group = sub.is_some();
    if let Some(sub) = sub {
        path.push('/');
        path.push_str(&encode_segment(&sub));
    }
    let mut query = vec![];
    // Models often send depth as a number; accept both.
    let depth = match a.get("depth") {
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => s(a, "depth")?.map(str::to_lowercase),
    };
    if let Some(depth) = depth {
        if !["0", "1", "2", "3", "all"].contains(&depth.as_str()) {
            return Err(bad("'depth' must be one of: 0, 1, 2, 3, all"));
        }
        if !is_group && !["0", "1"].contains(&depth.as_str()) {
            return Err(bad("'depth' above 1 is only allowed on groups (symbols with a slash, e.g. 'H01M10/00'); \
                 use depth '1' on sections, classes and subclasses"));
        }
        query.push(("depth", depth));
    }
    if bool_arg(a, "ancestors")? {
        query.push(("ancestors", "true".into()));
    }
    if bool_arg(a, "navigation")? {
        query.push(("navigation", "true".into()));
    }
    // OPS's classification back end rejects the JSON media type (RESTEASY003515), so ask
    // for XML directly instead of paying for a failed JSON request on every call.
    Ok(OpsRequest { accept: "application/xml", ..get(path, query, svc) })
}

/// The symbols of a `cpc_retrieve` call: `symbols` (1-20) or `symbol`, not both. The flag is
/// true for the `symbols` form, which answers with `{results: [...]}`. A null `symbols` counts
/// as absent, like any other optional argument.
fn cpc_symbols(a: &Args) -> Result<(Vec<String>, bool), ToolError> {
    one_or_many(a, "symbol", "symbols", 20)
}

/// The values of a tool that takes one `one` or up to `max` in `many`, not both; `many` is
/// named after what it holds ('symbols' holds symbols). The flag is true for the `many` form.
fn one_or_many(
    a: &Args,
    one: &str,
    many: &str,
    max: usize,
) -> Result<(Vec<String>, bool), ToolError> {
    match (s(a, one)?, a.get(many)) {
        (Some(_), Some(Value::Array(_))) => {
            Err(bad(format!("pass either '{one}' or '{many}', not both")))
        }
        (_, Some(Value::Array(items))) => {
            if items.is_empty() || items.len() > max {
                return Err(bad(format!("'{many}' must hold 1 to {max} {many}")));
            }
            let values = items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .ok_or_else(|| bad(format!("'{many}' must contain {many} as strings")))
                })
                .collect::<Result<_, _>>()?;
            Ok((values, true))
        }
        (_, Some(v)) if !v.is_null() => Err(bad(format!("'{many}' must be an array of strings"))),
        (Some(x), _) => Ok((vec![x.to_string()], false)),
        (None, _) => Err(bad(format!("'{one}' (or '{many}') is required"))),
    }
}

/// One CPC entry as compact JSON (see `crate::cpc`), plus the bytes OPS sent.
async fn retrieve_cpc(
    ops: &OpsClient,
    titles: &TitleIndex,
    symbol: &str,
    a: &Args,
    brief: bool,
    unknown: &mut Vec<UnknownCpc>,
) -> Result<(Value, i64), ToolError> {
    let req = cpc_retrieve_request(symbol, a, Service::Other)?;
    let resp = match ops.send(&req).await {
        Ok(r) => r,
        Err(OpsError::Api { status: 404, .. }) => {
            let u = unknown_cpc(titles, symbol);
            let msg = u.message();
            unknown.push(u);
            return Err(ToolError::NotFound(msg));
        }
        Err(e) => return Err(e.into()),
    };
    let bytes = resp.body.len() as i64;
    let mut v = match crate::cpc::compact(&resp.body) {
        Some(v) => v,
        // Not a scheme document: hand back the text rather than nothing.
        None => json!({ "raw": String::from_utf8_lossy(&resp.body) }),
    };
    if bool_arg(a, "ancestors")? {
        crate::cpc::lift_entry(&mut v, symbol);
    }
    if brief {
        crate::cpc::brief(&mut v);
    }
    Ok((v, bytes))
}

/// `cpc_retrieve`: one symbol, or several in one call. Each symbol is its own OPS request (paced
/// like any other); a symbol that fails becomes an `{symbol, error}` entry instead of failing
/// the whole call.
async fn cpc_retrieve(
    ops: &OpsClient,
    titles: &TitleIndex,
    a: &Args,
    fit: &Fitter<'_>,
    unknown: &mut Vec<UnknownCpc>,
) -> Result<ToolOutput, ToolError> {
    let (symbols, several) = cpc_symbols(a)?;
    // Checked before any OPS request: a bad value must not cost a request per symbol.
    let brief = bool_arg(a, "brief")?;
    if !several {
        let (v, bytes) = retrieve_cpc(ops, titles, &symbols[0], a, brief, unknown).await?;
        return Ok(ToolOutput::text(fit.json(v), bytes));
    }
    let mut results = Vec::with_capacity(symbols.len());
    let mut failures = Vec::new();
    let mut bytes = 0;
    for sym in &symbols {
        match retrieve_cpc(ops, titles, sym, a, brief, unknown).await {
            Ok((v, b)) => {
                bytes += b;
                let mut entry = serde_json::Map::new();
                entry.insert("symbol".into(), json!(sym));
                if let Value::Object(m) = v {
                    entry.extend(m);
                }
                results.push(Value::Object(entry));
            }
            // OPS refusing the service for this server: later symbols would fail the same way.
            Err(ToolError::Ops(
                e @ (OpsError::Suspended { .. }
                | OpsError::Paced { .. }
                | OpsError::QuotaRejected(_)
                | OpsError::DailyLimit(_)),
            )) => {
                failures.push(format!("{sym} {e}"));
                results.push(json!({ "symbol": sym, "error": e.to_string() }));
                break;
            }
            Err(e) => {
                // The model gets the full guidance; the log only needs the reason.
                failures.push(match &e {
                    ToolError::NotFound(_) => format!("{sym} not in the current CPC scheme"),
                    other => format!("{sym} {other}"),
                });
                results.push(json!({ "symbol": sym, "error": e.to_string() }));
            }
        }
    }
    let detail = (!failures.is_empty()).then(|| {
        let mut d = format!(
            "{} of {} symbols failed: {}",
            failures.len(),
            symbols.len(),
            failures.join("; ")
        );
        let skipped = symbols.len() - results.len();
        if skipped > 0 {
            d.push_str(&format!(" ({skipped} not tried)"));
        }
        d
    });
    let text = fit.json(json!({ "results": results }));
    Ok(ToolOutput { detail, ..ToolOutput::text(text, bytes) })
}

/// How long a `family` batch may wait in all, beyond each request's own hold (`ops::max_hold()`),
/// for this server's pacing to free an `inpadoc` slot, when its client gets no progress messages.
/// OPS allows a few dozen `inpadoc` requests a minute and a batch holds up to 20, so a batch sent
/// right after another would otherwise stop after a few numbers.
const BATCH_HOLD: Duration = Duration::from_secs(45);
/// The same when the client gets progress messages: more than a pacing window, so that a batch
/// sent right after another (the next slots about 50 s away) completes instead of stopping with
/// most of its numbers in `not_tried`.
const BATCH_HOLD_STREAMING: Duration = Duration::from_secs(90);

/// How long a batch should wait before trying the same number again after `e`, having waited
/// `waited` already: only for this server's own pacing, and only within `limit` ([`BATCH_HOLD`]
/// or [`BATCH_HOLD_STREAMING`]). A suspension by OPS lasts minutes and a quota rejection longer,
/// so they stop the batch.
fn batch_wait(e: &OpsError, waited: Duration, limit: Duration) -> Option<Duration> {
    match e {
        OpsError::Paced { retry_after, .. } => {
            let wait = Duration::from_secs((*retry_after).max(1));
            (waited + wait <= limit).then_some(wait)
        }
        _ => None,
    }
}

/// One kind of numbers batch (`family` or `legal` with `numbers`): how a number is answered
/// without a request, and how a response becomes the number's entry.
trait BatchStep {
    /// The number's entry when it needs no OPS request.
    fn known(&mut self, _n: &str) -> Option<Value> {
        None
    }
    /// The number's entry from OPS's response, or what was wrong with the response.
    fn answer(&mut self, n: &str, body: &[u8]) -> Result<Value, &'static str>;
}

/// Send one prepared request per number, in order, as `{results: [...]}`. A number that fails
/// becomes a `{number, error}` entry instead of failing the whole call. When this server's pacing
/// holds a request, the batch waits for a slot (within [`BATCH_HOLD`], or [`BATCH_HOLD_STREAMING`]
/// for a client that gets progress messages); when OPS refuses the service, or the wait would be
/// longer, it stops: the numbers left are listed in `not_tried`, with `retry_after` (seconds) when
/// known.
async fn run_batch(
    ops: &OpsClient,
    label: &str,
    service: &str,
    numbers: &[String],
    requests: &[OpsRequest],
    step: &mut (dyn BatchStep + Send),
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let mut results = Vec::with_capacity(numbers.len());
    let mut failures = Vec::new();
    let mut bytes = 0;
    let mut waited = Duration::ZERO;
    let batch_hold = if crate::progress::listening() { BATCH_HOLD_STREAMING } else { BATCH_HOLD };
    let mut retry_after = None;
    let mut stopped = false;
    let mut paced: Option<PaceInfo> = None;
    for (n, req) in numbers.iter().zip(requests) {
        if let Some(e) = step.known(n) {
            results.push(e);
            continue;
        }
        let sent = loop {
            match ops.send(req).await {
                Err(e) => match batch_wait(&e, waited, batch_hold) {
                    Some(wait) => {
                        tracing::info!(
                            wait_s = wait.as_secs(),
                            "{label} batch waiting for a {service} slot"
                        );
                        crate::progress::report(format!(
                            "{label} batch: {} of {} numbers done, waiting about {} s for an OPS '{service}' slot.",
                            results.len(),
                            numbers.len(),
                            wait.as_secs().max(1)
                        ));
                        tokio::time::sleep(wait + Duration::from_millis(20)).await;
                        waited += wait;
                        if let OpsError::Paced { service, per_minute, .. } = &e {
                            paced = PaceInfo::add(
                                paced,
                                Some(PaceInfo { service, waited: wait, per_minute: *per_minute }),
                            );
                        }
                    }
                    None => break Err(e),
                },
                ok => break ok,
            }
        };
        match sent {
            Ok(resp) => {
                bytes += resp.body.len() as i64;
                paced = PaceInfo::add(paced, resp.paced);
                match step.answer(n, &resp.body) {
                    Ok(e) => results.push(e),
                    Err(why) => {
                        failures.push(format!("{n} unexpected response"));
                        results.push(json!({ "number": n, "error": why }));
                    }
                }
            }
            // OPS refusing the service for this server: later numbers would fail the same way.
            Err(
                e @ (OpsError::Suspended { .. }
                | OpsError::Paced { .. }
                | OpsError::QuotaRejected(_)
                | OpsError::DailyLimit(_)),
            ) => {
                retry_after = match &e {
                    OpsError::Paced { retry_after, .. } => Some(*retry_after as i64),
                    OpsError::Suspended { retry_after, .. } => Some(*retry_after),
                    _ => None,
                };
                failures.push(format!("{n} {e}"));
                results.push(json!({ "number": n, "error": e.to_string() }));
                stopped = true;
                break;
            }
            Err(e) => {
                failures.push(format!("{n} {e}"));
                results.push(json!({ "number": n, "error": e.to_string() }));
            }
        }
    }
    let skipped = numbers.len() - results.len();
    let detail = (!failures.is_empty()).then(|| {
        let mut d = format!(
            "{} of {} numbers failed: {}",
            failures.len(),
            numbers.len(),
            failures.join("; ")
        );
        if skipped > 0 {
            d.push_str(&format!(" ({skipped} not tried)"));
        }
        d
    });
    let mut out = json!({ "results": results });
    if stopped {
        // What to send again: the number OPS (or the pacing) refused, and those after it.
        out["not_tried"] = json!(numbers[numbers.len() - skipped - 1..]);
        if let Some(s) = retry_after {
            out["retry_after"] = json!(s.max(1));
        }
    }
    if let Some(p) = paced.filter(|p| p.waited >= PaceInfo::NOTABLE) {
        out["paced"] = p.to_json();
    }
    let text = fit.json(out);
    Ok(ToolOutput { detail, ..ToolOutput::text(text, bytes) })
}

/// One request per number of a batch, every argument checked before the first one is sent.
fn batch_requests(
    tool: &ToolDef,
    a: &Args,
    numbers: &[String],
) -> Result<Vec<OpsRequest>, ToolError> {
    numbers
        .iter()
        .map(|n| {
            let mut one = a.clone();
            one.remove("numbers");
            one.insert("number".into(), json!(n));
            build_request(tool, &one)
        })
        .collect()
}

/// `family` with `numbers`: the summary and priorities of each number's family, without the
/// member list, as `{results: [{number, family_id, granted_as, summary, priorities}, …]}`
/// (`granted_as`: the grants of the number's own application, when it has any). Each number is
/// its own OPS request (paced like any other, see [`run_batch`]), except a publication number
/// that is already a member of a family fetched earlier: earlier in the call, it is answered with
/// `same_family_as` only; in an earlier call of the same user (kept in [`FamilyMemo`]), also with
/// that family's summary and priorities and `from_earlier_call`.
async fn family_summaries(
    ops: &OpsClient,
    tool: &ToolDef,
    a: &Args,
    numbers: &[String],
    fit: &Fitter<'_>,
    memo: &FamilyMemo,
) -> Result<ToolOutput, ToolError> {
    if !str_list(a, "include", Some(&["biblio", "legal"]))?.is_empty() {
        return Err(bad("'include' is not available with 'numbers': call family with one 'number' for members' biblio or legal data"));
    }
    let requests = batch_requests(tool, a, numbers)?;
    let by_publication = enum_s(
        a,
        "reference_type",
        &["publication", "application", "priority"],
        Some("publication"),
    )? == "publication";
    let mut step = FamilyStep { memo, user_id: fit.user_id, by_publication, fetched: Vec::new() };
    run_batch(ops, "Family", "inpadoc", numbers, &requests, &mut step, fit).await
}

/// The `family` step of a batch call (`numbers`): answers numbers already seen as members of a
/// fetched family with `same_family_as`, and remembers each family fetched.
struct FamilyStep<'a> {
    /// The families fetched recently, shared with other calls.
    memo: &'a FamilyMemo,
    /// The user, whose memo entries are used.
    user_id: i64,
    /// Whether the numbers are publication numbers (only those can be matched to members).
    by_publication: bool,
    /// (number asked for, family id, member publications as comparable keys, filings) of each
    /// family answered.
    fetched: Vec<(String, Value, Vec<String>, Vec<Filing>)>,
}

/// `entry` with the `granted_as` of number `n`, when its application has a grant.
fn with_grants(mut e: Value, filings: &[Filing], n: &str) -> Value {
    let g = crate::family::granted_as(filings, n);
    if !g.is_empty() {
        e["granted_as"] = json!(g);
    }
    e
}

impl BatchStep for FamilyStep<'_> {
    fn known(&mut self, n: &str) -> Option<Value> {
        if !self.by_publication {
            return None;
        }
        let key = number_key(n);
        if let Some((first, fid, _, filings)) =
            self.fetched.iter().find(|(_, _, members, _)| members.contains(&key))
        {
            return Some(with_grants(
                json!({ "number": n, "family_id": fid, "same_family_as": first }),
                filings,
                n,
            ));
        }
        let f = self.memo.get(self.user_id, &key)?;
        let mut e = json!({ "number": n, "family_id": f.family_id, "same_family_as": f.number,
            "from_earlier_call": true, "summary": f.summary });
        if let Some(p) = &f.priorities {
            e["priorities"] = p.clone();
        }
        // Later numbers of this family point to this entry, which is in this response.
        self.fetched.push((n.to_string(), f.family_id.clone(), f.keys.clone(), f.filings.clone()));
        Some(with_grants(e, &f.filings, n))
    }

    fn answer(&mut self, n: &str, body: &[u8]) -> Result<Value, &'static str> {
        let f = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| family_summary(n, simplify(v)))
            .ok_or("OPS returned no family for this number")?;
        let mut e = json!({ "number": n, "family_id": f.family_id, "summary": f.summary });
        if let Some(p) = &f.priorities {
            e["priorities"] = p.clone();
        }
        let e = with_grants(e, &f.filings, n);
        self.fetched.push((n.to_string(), f.family_id.clone(), f.keys.clone(), f.filings.clone()));
        self.memo.put(self.user_id, f);
        Ok(e)
    }
}

/// `legal` with `numbers`: for each number, its publications with their per-country `status`
/// (renewed or lapsed, see `crate::legal`), without the event lists, as
/// `{results: [{number, family_id, members: [{publication, publication_date, application, status?}]}]}`.
/// Paced and stopped like a family batch (see [`run_batch`]).
async fn legal_statuses(
    ops: &OpsClient,
    tool: &ToolDef,
    a: &Args,
    numbers: &[String],
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let requests = batch_requests(tool, a, numbers)?;
    run_batch(ops, "Legal", "inpadoc", numbers, &requests, &mut LegalStep, fit).await
}

/// The `legal` step of a batch call.
struct LegalStep;

impl BatchStep for LegalStep {
    fn answer(&mut self, n: &str, body: &[u8]) -> Result<Value, &'static str> {
        let v = serde_json::from_slice::<Value>(body)
            .map_err(|_| "OPS returned no legal data for this number")?;
        Ok(legal_status_entry(n, v))
    }
}

/// A `legal` result (as OPS sends it) as the `legal` tool returns it: `{number, family_id,
/// members}`, each member with its events, `status` and `expiry_estimate`.
pub(crate) fn legal_view(v: Value) -> Value {
    let mut v = simplify(v);
    crate::legal::compact(&mut v);
    crate::family::compact(&mut v);
    crate::legal::summarize(&mut v);
    crate::family::flatten(&mut v, true);
    v
}

/// A `legal` result (as OPS sends it) reduced to a batch entry: each member's status, no events.
fn legal_status_entry(n: &str, v: Value) -> Value {
    let v = legal_view(v);
    let members: Vec<Value> = v["members"]
        .as_array()
        .map(|ms| {
            ms.iter()
                .map(|m| {
                    let mut e = json!({});
                    for k in [
                        "publication",
                        "publication_date",
                        "application",
                        "status",
                        "expiry_estimate",
                    ] {
                        if let Some(x) = m.get(k) {
                            e[k] = x.clone();
                        }
                    }
                    e["events"] = json!(m["legal"].as_array().map_or(0, Vec::len));
                    e
                })
                .collect()
        })
        .unwrap_or_default();
    let mut e = json!({ "number": n, "members": members });
    if let Some(f) = v.get("family_id") {
        e["family_id"] = f.clone();
    }
    e
}

/// `quota_status`: this server's pacing of each OPS throttle bucket, what OPS last reported, and
/// the caller's own key limits (`key`).
fn quota_status(ops: &OpsClient, key: Option<Value>) -> Value {
    let status = ops.status();
    let now = chrono::Utc::now().timestamp();
    let mut services = Map::new();
    for name in crate::ops::SERVICES {
        let p = ops.pacing(name);
        let mut e = json!({
            "per_minute": p.budget,
            "used_last_minute": p.sent,
            "free_now": p.budget.saturating_sub(p.sent),
            "next_slot_s": p.next_slot.as_secs_f64().ceil() as u64,
            "waiting": p.waiting,
        });
        if let Some(light) =
            status.throttling.as_ref().and_then(|t| t.services.iter().find(|l| l.name == name))
        {
            e["ops_light"] = json!(light.color);
        }
        if let Some(until) = status.suspended_until.get(name).filter(|u| **u > now) {
            e["suspended_for_s"] = json!(until - now);
        }
        services.insert(name.into(), e);
    }
    let mut out = json!({ "services": services });
    if let Some(t) = &status.throttling {
        out["ops_state"] = json!(t.state);
    }
    if let Some(k) = key {
        out["your_key"] = k;
    }
    out
}

/// A patent number reduced for comparison: upper case, without dots or spaces
/// ("EP.3748378.A1" and "EP3748378A1" give the same key).
pub(crate) fn number_key(n: &str) -> String {
    n.chars().filter(|c| !matches!(c, '.' | ' ')).flat_map(char::to_uppercase).collect()
}

/// From an OPS family response (after `simplify`) for `number`: the family id, its `summary`,
/// its `priorities`, the keys of its members' publications (with and without kind code) and
/// their publication and application numbers.
fn family_summary(number: &str, mut v: Value) -> Option<KnownFamily> {
    crate::family::compact(&mut v);
    let fam = v.get_mut("ops:world-patent-data")?.get_mut("ops:patent-family")?.as_object_mut()?;
    let members = fam.get("ops:family-member")?.as_array()?;
    let filings = crate::family::filings(members);
    let fid = members.iter().find_map(|m| m.get("family_id").cloned())?;
    let mut keys = Vec::new();
    for m in members {
        if let Some(p) = m.get("publication").and_then(Value::as_str) {
            keys.push(number_key(p));
            if let Some((without_kind, _)) = p.rsplit_once('.') {
                keys.push(number_key(without_kind));
            }
        }
    }
    let summary = fam.remove("summary")?;
    Some(KnownFamily::new(number, fid, summary, fam.remove("priorities"), keys, filings))
}

/// A CPC symbol OPS does not know, usually a group retired in a scheme revision (e.g.
/// A61K39/46, moved to A61K40), with the nearest group that still exists according to the local
/// title index when it is loaded.
fn unknown_cpc(titles: &TitleIndex, symbol: &str) -> UnknownCpc {
    let (class, sub) = split_symbol(symbol).unwrap_or_else(|_| (symbol.to_string(), None));
    let mut candidates = Vec::new();
    if sub.as_deref().is_some_and(|s| s != "00") {
        candidates.push(format!("{class}/00"));
    }
    let subclass: String = class.chars().take(4).collect();
    if subclass != class || sub.is_some() {
        candidates.push(subclass);
    }
    // Only a group the index confirms counts: without an index, nothing is known to exist.
    let nearest = candidates.into_iter().find(|c| titles.contains(c) == Some(true));
    let symbol = match &sub {
        Some(s) => format!("{class}/{s}"),
        None => class.clone(),
    };
    let in_title_index = titles.contains(&symbol);
    UnknownCpc { symbol, nearest, in_title_index }
}

impl UnknownCpc {
    /// What the model is told.
    fn message(&self) -> String {
        let shown = &self.symbol;
        match &self.nearest {
            Some(n) => format!(
                "'{shown}' is not in the current CPC scheme: it may have been retired or moved to another group in a \
                 scheme revision. Browse '{n}' with cpc_retrieve (depth 1) to find where its subject is classified now, \
                 or search for the subject by title."
            ),
            None => {
                let subclass: String = shown.chars().take(4).collect();
                let lead = format!("'{shown}' is not in the current CPC scheme: it may have been retired, moved, or mistyped.");
                match self.in_title_index {
                    // The index was checked and has neither the group nor its subclass.
                    Some(_) if subclass != *shown => format!(
                        "{lead} Its subclass '{subclass}' does not exist either, so check the symbol, \
                         or search for its subject by title."
                    ),
                    Some(_) => format!("{lead} Check the symbol, or search for its subject by title."),
                    // No index: the subclass may exist, but nothing here can confirm it.
                    None if subclass != *shown => format!(
                        "{lead} Search for its subject by title, or browse its subclass '{subclass}' with \
                         cpc_retrieve (depth 1), if that subclass exists."
                    ),
                    None => format!("{lead} Search for its subject by title."),
                }
            }
        }
    }
}

/// `cpc_title_search`: answered from the local index (see `crate::cpc_titles`), not by OPS.
async fn title_search(
    titles: &Arc<TitleIndex>,
    a: &Args,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let query = req_s(a, "query")?.to_string();
    let within = s(a, "within")?.map(str::to_string);
    let limit = match a.get("limit") {
        None | Some(Value::Null) => 20,
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|n| (1..=50).contains(n))
            .ok_or_else(|| bad("'limit' must be 1 to 50"))?,
        Some(Value::String(v)) => v
            .trim()
            .parse()
            .ok()
            .filter(|n| (1..=50).contains(n))
            .ok_or_else(|| bad("'limit' must be 1 to 50"))?,
        Some(_) => return Err(bad("'limit' must be a number")),
    } as usize;
    let index = titles.clone();
    let found = tokio::task::spawn_blocking(move || index.search(&query, within.as_deref(), limit))
        .await
        .map_err(|e| ToolError::Unavailable(format!("CPC title search failed: {e}")))?;
    let v = found.map_err(|e| match e {
        SearchError::NotLoaded => ToolError::Unavailable(
            "The CPC title index is not loaded on this server; an administrator can load it under Settings. \
             Meanwhile use cpc_search and cpc_retrieve."
                .into(),
        ),
        SearchError::BadQuery(m) => bad(m),
        SearchError::Internal(e) => {
            tracing::error!("CPC title search failed: {e:#}");
            ToolError::Unavailable("CPC title search failed on the server.".into())
        }
    })?;
    Ok(ToolOutput::text(fit.json(v), 0))
}

/// Reduce an OPS classification/map JSON response to `{"mappings": [{"cpc": …, "ipc": …}]}`.
/// The constant `additional-only` attribute, links and timing metadata are dropped.
fn compact_mappings(body: &[u8]) -> Option<Value> {
    let v = simplify(serde_json::from_slice::<Value>(body).ok()?);
    let m =
        v.pointer("/ops:world-patent-data/ops:classification-scheme/ops:mappings/ops:mapping")?;
    let items = match m {
        Value::Array(items) => items.clone(),
        one => vec![one.clone()],
    };
    let text = |x: Option<&Value>| match x {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("$").and_then(Value::as_str).map(str::to_string),
        _ => None,
    };
    let mappings: Vec<Value> = items
        .iter()
        .filter_map(|i| {
            Some(json!({ "cpc": text(i.get("ops:cpc"))?, "ipc": text(i.get("ops:ipc"))? }))
        })
        .collect();
    (!mappings.is_empty()).then(|| json!({ "mappings": mappings }))
}

/// `continue_result`: the next part of a result kept in the cache, fitted (and kept) again.
fn continue_result(a: &Args, fit: &Fitter<'_>) -> Result<ToolOutput, ToolError> {
    let token = req_s(a, "continuation")?;
    let rest = fit.cache.get(fit.user_id, token).ok_or_else(|| {
        ToolError::NotFound(format!(
            "The continuation '{token}' is unknown or has expired: parts are kept for about {} minutes, \
             and are lost when the server restarts. Repeat the original call; its 'truncated' note also says \
             how to get the rest from OPS (e.g. 'next_range' or 'not_returned').",
            fit.cache.minutes()
        ))
    })?;
    let text = match rest {
        Rest::Json(v) => fit.json(v),
        Rest::Text(t) => fit.text(&t),
    };
    // Nothing was received from OPS.
    Ok(ToolOutput::text(text, 0))
}

/// `read_guide`: one guide as {uri, title, text}, or without a name the list of guides.
async fn read_guide(
    db: &crate::db::Db,
    a: &Args,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let internal = |e: anyhow::Error| {
        tracing::error!("reading the guides failed: {e:#}");
        ToolError::Unavailable("The guides could not be read on this server.".into())
    };
    let list = crate::guides::list_all(db).await.map_err(internal)?;
    let Some(name) = s(a, "name")? else {
        let guides: Vec<Value> = list
            .iter()
            .map(|g| json!({ "name": g["name"], "title": g["title"], "description": g["description"] }))
            .collect();
        return Ok(ToolOutput::text(fit.json(json!({ "guides": guides })), 0));
    };
    let uri = crate::guides::uri_of(name.trim_start_matches(crate::guides::PREFIX));
    let found = crate::guides::read(db, &uri).await.map_err(internal)?;
    let Some(text) = found.as_ref().and_then(|v| v["contents"][0]["text"].as_str()) else {
        let names: Vec<&str> = list.iter().filter_map(|g| g["name"].as_str()).collect();
        return Err(ToolError::NotFound(format!(
            "There is no guide '{name}'. The guides are: {}.",
            names.join(", ")
        )));
    };
    let title = list
        .iter()
        .find(|g| g["uri"] == uri.as_str())
        .map(|g| g["title"].clone())
        .unwrap_or(Value::Null);
    Ok(ToolOutput::text(fit.json(json!({ "uri": uri, "title": title, "text": text })), 0))
}

/// Largest document image returned (its base64 is a third larger).
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// OPS's REST address, as the identifier of a document image.
const OPS_REST: &str = "https://ops.epo.org/3.2/rest-services";

/// What `total` counts in a `published_search` result.
pub const TOTAL_COUNTS: &str = "simple families";

/// A search response, from OPS or from the [`SearchCache`].
pub(crate) struct SearchResponse {
    /// Its `Content-Type`.
    pub content_type: String,
    /// Its body.
    pub body: Arc<Vec<u8>>,
    /// How long pacing held it, when it came from OPS.
    pub paced: Option<PaceInfo>,
    /// Age of the cached response, when it did not come from OPS.
    pub cached: Option<Duration>,
}

impl SearchResponse {
    /// `paced` or `from_cache`, for the result.
    fn extra(&self) -> Extra {
        let mut e = paced_extra(self.paced);
        if let Some(age) = self.cached {
            e.push(("from_cache", json!({ "age_s": age.as_secs() })));
        }
        e
    }
}

/// The cache key of a search request: its path (with constituents) and query (with range).
pub(crate) fn search_key(req: &OpsRequest) -> String {
    let q: Vec<String> = req.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{}?{}", req.path, q.join("&"))
}

/// The `q` of a search request.
fn search_query(req: &OpsRequest) -> &str {
    req.query.iter().find(|(k, _)| *k == "q").map_or("", |(_, v)| v.as_str())
}

/// `@total-result-count` of an OPS search response.
pub(crate) fn search_total(body: &[u8]) -> Option<u64> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let t = v.pointer("/ops:world-patent-data/ops:biblio-search/@total-result-count")?;
    match t {
        Value::String(s) => s.trim().parse().ok(),
        other => other.as_u64(),
    }
}

/// Send a `published_search` request, or answer it from `cache` when the same user sent the same
/// request within the cache's time. A response from OPS is kept, and so is its total.
pub(crate) async fn send_search(
    ops: &OpsClient,
    cache: &SearchCache,
    user_id: i64,
    req: &OpsRequest,
) -> Result<SearchResponse, OpsError> {
    let key = search_key(req);
    if let Some((page, age)) = cache.page(user_id, &key) {
        return Ok(SearchResponse {
            content_type: page.content_type.clone(),
            body: Arc::new(page.body.clone()),
            paced: None,
            cached: Some(age),
        });
    }
    let resp = match ops.send(req).await {
        Ok(r) => r,
        Err(e) => {
            // No results is a total too.
            if no_results(&e) {
                cache.put_total(user_id, search_query(req), 0);
            }
            return Err(e);
        }
    };
    if let Some(total) = search_total(&resp.body) {
        cache.put_total(user_id, search_query(req), total);
        cache.put_page(user_id, &key, &resp.content_type, &resp.body);
    }
    Ok(SearchResponse {
        content_type: resp.content_type,
        body: Arc::new(resp.body),
        paced: resp.paced,
        cached: None,
    })
}

/// The total of a CQL query, as `published_search` with `count_only` gives it: from the cache when
/// the same user saw the query within its time, else with one search request for range 1-1.
pub(crate) async fn count(
    ops: &OpsClient,
    cache: &SearchCache,
    user_id: i64,
    query: &str,
) -> Result<(u64, SearchResponse), ToolError> {
    if let Some((n, age)) = cache.total(user_id, query) {
        let resp = SearchResponse {
            content_type: String::new(),
            body: Arc::new(vec![]),
            paced: None,
            cached: Some(age),
        };
        return Ok((n, resp));
    }
    let req = get(
        "published-data/search".into(),
        vec![("q", query.to_string()), ("Range", "1-1".into())],
        Service::Search,
    );
    let resp = send_search(ops, cache, user_id, &req).await?;
    // OPS answers a search without results with 404 (an error), so a body here has a total.
    let n = search_total(&resp.body)
        .ok_or_else(|| ToolError::Unavailable("OPS returned no total for this query".into()))?;
    Ok((n, resp))
}

/// Whether `e` is OPS's answer to a search without results ("No results found", 404).
pub(crate) fn no_results(e: &OpsError) -> bool {
    matches!(e, OpsError::Api { status: 404, .. })
}

/// Offices whose publications OPS has full text for (see the published_fulltext description).
const FULLTEXT_OFFICES: &[&str] = &[
    "EP", "WO", "AT", "BE", "BG", "CA", "CH", "CY", "CZ", "DK", "EE", "ES", "FR", "GB", "GR", "HR",
    "IE", "IT", "LT", "LU", "MC", "MD", "ME", "NO", "PL", "PT", "RO", "RS", "SE", "SK",
];

/// The family members (docdb publication numbers) worth asking for full text instead of
/// `asked`, best first: EP grants, EP applications, WO, then the other full-text offices.
fn fulltext_candidates(members: &[String], asked: &str) -> Vec<String> {
    let asked = number_key(asked);
    let rank = |p: &str| {
        let mut parts = p.split('.');
        let country = parts.next().unwrap_or("");
        let kind = parts.nth(1).unwrap_or("");
        match (country, kind.chars().next()) {
            ("EP", Some('B')) => Some(0),
            ("EP", _) => Some(1),
            ("WO", _) => Some(2),
            (c, _) if FULLTEXT_OFFICES.contains(&c) => Some(3),
            _ => None,
        }
    };
    let mut c: Vec<(usize, &String)> = members
        .iter()
        .filter(|m| {
            let k = number_key(m);
            k != asked && m.rsplit_once('.').is_none_or(|(base, _)| number_key(base) != asked)
        })
        .filter_map(|m| rank(m).map(|r| (r, m)))
        .collect();
    c.sort_by_key(|(r, _)| *r);
    c.dedup_by(|a, b| a.1 == b.1);
    c.into_iter().map(|(_, m)| m.clone()).take(3).collect()
}

/// `published_fulltext` with `from_family`: the number's own full text, else that of the first
/// member of its family (see [`fulltext_candidates`]) that has one.
async fn fulltext_from_family(
    ops: &OpsClient,
    tool: &ToolDef,
    a: &Args,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let n = req_s(a, "number")?;
    if enum_s(
        a,
        "reference_type",
        &["publication", "application", "priority"],
        Some("publication"),
    )? != "publication"
    {
        return Err(bad("'from_family' needs reference_type 'publication'"));
    }
    let req = build_request(tool, a)?;
    let compact = Compact::for_tool(tool.name, a)?;
    match ops.send(&req).await {
        Ok(resp) => {
            return Ok(text_output(
                &resp.body,
                &resp.content_type,
                fit,
                compact,
                paced_extra(resp.paced),
            ))
        }
        Err(e) if no_results(&e) => {}
        Err(e) => return Err(e.into()),
    }
    let family = find("family").ok_or_else(|| bad("the family tool is missing"))?;
    let mut fa = Map::new();
    for k in ["number", "format"] {
        if let Some(v) = a.get(k) {
            fa.insert(k.into(), v.clone());
        }
    }
    let fam_resp = match ops.send(&build_request(family, &fa)?).await {
        Ok(r) => r,
        Err(e) if no_results(&e) => {
            return Err(ToolError::NotFound(format!(
                "{n} has no full text, and OPS knows no family for it."
            )))
        }
        Err(e) => return Err(e.into()),
    };
    let mut v =
        serde_json::from_slice::<Value>(&fam_resp.body).map(simplify).unwrap_or(Value::Null);
    crate::family::compact(&mut v);
    let members: Vec<String> = v
        .pointer("/ops:world-patent-data/ops:patent-family/ops:family-member")
        .and_then(Value::as_array)
        .map(|ms| ms.iter().filter_map(|m| m["publication"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let candidates = fulltext_candidates(&members, n);
    let part = enum_s(a, "part", &["description", "claims", "inquiry"], Some("claims"))?;
    let mut tried = Vec::new();
    for m in &candidates {
        let mut one = Map::new();
        one.insert("number".into(), json!(m));
        one.insert("format".into(), json!("docdb"));
        one.insert("part".into(), json!(part));
        match ops.send(&build_request(tool, &one)?).await {
            Ok(resp) => {
                let extra = vec![
                    ("from_member", json!(m)),
                    ("asked_for", json!(n)),
                    ("tried", json!(tried)),
                ];
                let mut out = text_output(
                    &resp.body,
                    &resp.content_type,
                    fit,
                    Compact::for_tool(tool.name, a)?,
                    extra,
                );
                out.bytes += fam_resp.body.len() as i64;
                return Ok(out);
            }
            Err(e) if no_results(&e) => tried.push(m.clone()),
            Err(e) => return Err(e.into()),
        }
    }
    Err(ToolError::NotFound(format!(
        "Neither {n} nor the family members tried ({}) have this full text in OPS.",
        if tried.is_empty() {
            "none of its members is from an office with full text".to_string()
        } else {
            tried.join(", ")
        }
    )))
}

/// The number `ct=` searches for: country and serial number, without dots or kind code
/// ('EP.1027777.A1' and 'EP1027777A1' give 'EP1027777').
fn cited_number(n: &str) -> String {
    let n: String = n.trim().to_uppercase();
    if n.contains('.') {
        let mut parts = n.split('.');
        return format!("{}{}", parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    }
    // epodoc: a country code, the serial digits, then perhaps a kind code ('A1', 'B').
    let digits = n.get(2..).map_or(0, |r| r.bytes().take_while(u8::is_ascii_digit).count());
    let (head, kind) = n.split_at((2 + digits).min(n.len()));
    let is_kind = |k: &str| {
        let k = k.as_bytes();
        matches!(k.len(), 1 | 2)
            && k[0].is_ascii_alphabetic()
            && (k.len() == 1 || k[1].is_ascii_digit())
    };
    if digits > 0 && (kind.is_empty() || is_kind(kind)) {
        head.to_string()
    } else {
        n
    }
}

/// The citations of every record of a retrieval (one per publication stage), each listed once
/// with the `stages` (kind codes) whose record has it: `(patents, npl)`.
fn joined_citations(records: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut patents: Vec<Value> = Vec::new();
    let mut npl: Vec<Value> = Vec::new();
    for r in records {
        let stage =
            r["publication"].as_str().and_then(|p| p.rsplit('.').next()).unwrap_or("").to_string();
        for c in r["citations"].as_array().into_iter().flatten() {
            let list = if c.get("patent").is_some() { &mut patents } else { &mut npl };
            let same = |o: &Value| {
                let strip = |v: &Value| {
                    let mut v = v.clone();
                    if let Value::Object(m) = &mut v {
                        m.remove("stages");
                    }
                    v
                };
                strip(o) == *c
            };
            match list.iter_mut().find(|o| same(o)) {
                Some(o) => {
                    if let Some(st) = o["stages"].as_array_mut() {
                        if !stage.is_empty() && !st.contains(&json!(stage)) {
                            st.push(json!(stage));
                        }
                    }
                }
                None => {
                    let mut c = c.clone();
                    if !stage.is_empty() {
                        c["stages"] = json!([stage]);
                    }
                    list.push(c);
                }
            }
        }
    }
    (patents, npl)
}

/// How many non-patent citations one `citations` call looks up in Crossref.
const MAX_NPL_RESOLVED: usize = 20;

/// `citations`: the publication's backward citations from its biblio records, and a `ct=` search
/// for the families citing it.
async fn citations(
    ops: &OpsClient,
    a: &Args,
    caller: &Caller<'_>,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    let n = req_s(a, "number")?;
    check_number(n)?;
    // Checked like everywhere, though both forms are read as the epodoc number without kind.
    number_format(a, &[n])?;
    let direction = enum_s(a, "direction", &["both", "cites", "cited_by"], Some("both"))?;
    let range = range_arg(a)?;
    if direction == "cites" && range.is_some() {
        return Err(bad(
            "'range' pages the citing families: it needs direction 'cited_by' or 'both'",
        ));
    }
    let resolve = bool_arg(a, "resolve_npl")?;
    if resolve && direction == "cited_by" {
        return Err(bad("'resolve_npl' reads the publication's own citations: it needs direction 'cites' or 'both'"));
    }
    let mut out = json!({ "number": n });
    let mut bytes = 0;
    let mut paced: Option<PaceInfo> = None;
    if direction != "cited_by" {
        // Every stage, whatever kind code was given: an EP patent's citations are on the record
        // that carries the search report (usually the A1), not on the B1.
        let req = post(
            "published-data/publication/epodoc/biblio".into(),
            cited_number(n),
            Service::Retrieval,
        );
        let resp = ops.send(&req).await?;
        bytes += resp.body.len() as i64;
        paced = PaceInfo::add(paced, resp.paced);
        let compact = Compact {
            biblio: Some(crate::biblio::Options::new(&[], None)),
            retrieval: true,
            ..Compact::default()
        };
        let v = serde_json::from_slice::<Value>(&resp.body)
            .map(|v| compact_json(v, &compact))
            .map_err(|_| {
                ToolError::Ops(OpsError::Transport("OPS sent no bibliographic data".into()))
            })?;
        let records = v["records"].as_array().cloned().unwrap_or_default();
        let (patents, mut npl) = joined_citations(&records);
        let mut skipped = 0;
        if resolve {
            for (i, c) in npl.iter_mut().enumerate() {
                let Some(text) = c["npl"].as_str().map(str::to_string) else { continue };
                if i >= MAX_NPL_RESOLVED {
                    skipped += 1;
                    continue;
                }
                c["resolved"] = if (caller.may_reach)(CROSSREF.id) {
                    caller.sources.literature.resolve_citation(&text).await
                } else {
                    json!({ "unresolved": "not looked up: this key may not send requests to Crossref" })
                };
            }
        }
        let stages: Vec<Value> =
            records.iter().filter_map(|r| r.get("publication").cloned()).collect();
        out["cites"] = json!({ "publications_read": stages, "patents": patents, "npl": npl });
        if skipped > 0 {
            out["cites"]["npl_not_resolved"] = json!(format!(
                "only the first {MAX_NPL_RESOLVED} non-patent citations were looked up; {skipped} more were not"
            ));
        }
    }
    if direction != "cites" {
        let q = format!("ct={}", cited_number(n));
        let mut query = vec![("q", q.clone())];
        if let Some(r) = range {
            query.push(("Range", r));
        }
        let req = get("published-data/search".into(), query, Service::Search);
        out["cited_by"] = match send_search(ops, caller.searches, caller.user_id, &req).await {
            Ok(resp) => {
                if resp.cached.is_none() {
                    bytes += resp.body.len() as i64;
                }
                paced = PaceInfo::add(paced, resp.paced);
                let compact = Compact { references: true, search: true, ..Compact::default() };
                let mut v = serde_json::from_slice::<Value>(&resp.body)
                    .map(|v| compact_json(v, &compact))
                    .unwrap_or_else(|_| json!({ "query": q }));
                v["total_counts"] = json!(TOTAL_COUNTS);
                if let Some(age) = resp.cached {
                    v["from_cache"] = json!({ "age_s": age.as_secs() });
                }
                v
            }
            Err(e) if no_results(&e) => json!({ "query": q, "total": 0, "hits": [] }),
            // The first half was paid for: return it.
            Err(e @ OpsError::DailyLimit(_)) if direction == "both" => {
                json!({ "query": q, "error": e.to_string() })
            }
            Err(e) => return Err(e.into()),
        };
    }
    if let Some(p) = paced.filter(|p| p.waited >= PaceInfo::NOTABLE) {
        out["paced"] = p.to_json();
    }
    Ok(ToolOutput::text(fit.json(out), bytes))
}

/// `published_search`: through the [`SearchCache`], with `total_counts`, and `count_only`.
async fn published_search(
    ops: &OpsClient,
    titles: &Arc<TitleIndex>,
    tool: &ToolDef,
    a: &Args,
    caller: &Caller<'_>,
    fit: &Fitter<'_>,
) -> Result<ToolOutput, ToolError> {
    if bool_arg(a, "count_only")? {
        if s(a, "range")?.is_some() || !str_list(a, "constituents", None)?.is_empty() {
            return Err(bad(
                "'count_only' returns only the total: leave out 'range' and 'constituents'",
            ));
        }
        let q = cql(req_s(a, "query")?, "query")?;
        let (total, resp) = match count(ops, caller.searches, caller.user_id, q).await {
            Ok(x) => x,
            Err(ToolError::Ops(e)) if no_results(&e) => (
                0,
                SearchResponse {
                    content_type: String::new(),
                    body: Arc::new(vec![]),
                    paced: None,
                    cached: None,
                },
            ),
            Err(e) => return Err(e),
        };
        let mut out = json!({ "query": q, "total": total, "total_counts": TOTAL_COUNTS });
        for (k, v) in resp.extra() {
            out[k] = v;
        }
        return Ok(ToolOutput::text(fit.json(out), resp.body.len() as i64));
    }
    let req = build_request(tool, a)?;
    let compact = Compact::for_tool(tool.name, a)?.with_titles(a, titles)?;
    let resp = send_search(ops, caller.searches, caller.user_id, &req).await?;
    let mut extra = resp.extra();
    extra.push(("total_counts", json!(TOTAL_COUNTS)));
    let mut out = text_output(&resp.body, &resp.content_type, fit, compact, extra);
    if resp.cached.is_some() {
        // Nothing was received from OPS.
        out.bytes = 0;
    }
    Ok(out)
}

/// Run one tool call: check the arguments, answer locally or build the OPS request, send it, and
/// make the answer compact and fit the caller's limit. `cpc_retrieve` adds the symbols OPS did
/// not know to `unknown_cpc`, for the dashboard.
pub async fn call(
    ops: &Arc<OpsClient>,
    titles: &Arc<TitleIndex>,
    tool: &ToolDef,
    args: &Args,
    caller: &Caller<'_>,
    unknown_cpc: &mut Vec<UnknownCpc>,
) -> Result<ToolOutput, ToolError> {
    check_known_args(tool, args)?;
    // Checked before any OPS request, like every other argument.
    let fit = Fitter {
        max: caller.limits.resolve(args)?,
        cache: caller.results,
        user_id: caller.user_id,
    };
    if tool.name == CONTINUE.name {
        return continue_result(args, &fit);
    }
    if tool.name == GUIDE.name {
        return read_guide(caller.db, args, &fit).await;
    }
    if tool.name == "cpc_title_search" {
        return title_search(titles, args, &fit).await;
    }
    if tool.name == "published_fulltext" {
        // US text from the USPTO when the server has its key and the caller may reach it; OPS has none.
        if (caller.may_reach)(USPTO.id) {
            if let Some(out) = crate::uspto::fulltext(&caller.sources.uspto, args, &fit).await? {
                return Ok(out);
            }
        }
    }
    if tool.name == "published_fulltext" && bool_arg(args, "from_family")? {
        return fulltext_from_family(ops, tool, args, &fit).await;
    }
    if tool.name == "citations" {
        return citations(ops, args, caller, &fit).await;
    }
    if tool.name == "quota_status" {
        let v = quota_status(ops, caller.key.clone());
        return Ok(ToolOutput::text(v.to_string(), 0));
    }
    if tool.name == "cpc_retrieve" {
        // Trimmed to the scheme content; see `crate::cpc` for the format.
        return cpc_retrieve(ops, titles, args, &fit, unknown_cpc).await;
    }
    if tool.name == "published_search" {
        return published_search(ops, titles, tool, args, caller, &fit).await;
    }
    if tool.name == "portfolio_stats" {
        return crate::portfolio::stats(ops, titles, args, caller, &fit).await;
    }
    if tool.name == "watch" {
        return crate::watch::tool(args, caller, &fit, caller.watch_hours).await;
    }
    if tool.name == "date_online_content" {
        return crate::online::tool(caller.archives, args, caller.may_reach).await;
    }
    if tool.name == "literature_search" {
        return crate::literature::tool(&caller.sources.literature, args, &fit, caller.may_reach)
            .await;
    }
    if tool.name == "web_search" {
        return crate::websearch::tool(&caller.sources.web, args, &fit).await;
    }
    if tool.name == "applicant_variants" {
        return crate::portfolio::variants(ops, args, caller, &fit).await;
    }
    if tool.name == "family" {
        let (numbers, several) = one_or_many(args, "number", "numbers", 20)?;
        if several {
            return family_summaries(ops, tool, args, &numbers, &fit, caller.families).await;
        }
    }
    if tool.name == "legal" {
        let (numbers, several) = one_or_many(args, "number", "numbers", 20)?;
        if several {
            return legal_statuses(ops, tool, args, &numbers, &fit).await;
        }
    }
    let req = build_request(tool, args)?;
    // Checked before the OPS call, so a bad 'omit' or 'language' costs no quota.
    let compact = Compact::for_tool(tool.name, args)?.with_titles(args, titles)?;
    let resp = ops.send(&req).await?;
    if tool.name == "cpc_search" {
        // Same compact style as cpc_retrieve; see `crate::cpc::compact_search`.
        if let Some(v) = crate::cpc::compact_search(&resp.body) {
            let text = fit.json(v);
            return Ok(ToolOutput::text(text, resp.body.len() as i64));
        }
    }
    if tool.name == "classification_map" {
        if let Some(v) = compact_mappings(&resp.body) {
            return Ok(ToolOutput::text(v.to_string(), resp.body.len() as i64));
        }
    }
    if tool.name != "published_image" {
        return Ok(text_output(
            &resp.body,
            &resp.content_type,
            &fit,
            compact,
            paced_extra(resp.paced),
        ));
    }

    let bytes = resp.body.len() as i64;
    if resp.body.len() > MAX_IMAGE_BYTES {
        return Err(ToolError::Unavailable(format!(
            "This page is {:.1} MB, more than the {} MB an image result may be here. Ask for media 'png' if the \
             link offers it (drawings, first pages), or give the user the link to open in Espacenet.",
            resp.body.len() as f64 / 1_048_576.0,
            MAX_IMAGE_BYTES / 1_048_576
        )));
    }
    let mime = resp
        .content_type
        .split(';')
        .next()
        .unwrap_or("application/octet-stream")
        .trim()
        .to_string();
    let data = base64::engine::general_purpose::STANDARD.encode(&resp.body);
    let block = if mime.starts_with("image/png")
        || mime.starts_with("image/jpeg")
        || mime.starts_with("image/gif")
    {
        json!({ "type": "image", "data": data, "mimeType": mime })
    } else {
        // The document's address at OPS (which needs this server's OPS credentials), not a
        // resource this server serves: the file is in the block itself.
        json!({ "type": "resource", "resource": {
            "uri": format!("{OPS_REST}/{}?Range={}", req.path, req.query.first().map(|q| q.1.as_str()).unwrap_or("1")),
            "mimeType": mime,
            "blob": data
        }})
    };
    Ok(ToolOutput {
        content: vec![
            json!({ "type": "text", "text": format!("Page {} of {} ({mime}, {bytes} bytes), in the next block; it cannot be read again with resources/read.",
            req.query.first().map(|q| q.1.as_str()).unwrap_or("1"), req.path) }),
            block,
        ],
        bytes,
        detail: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Args {
        v.as_object().unwrap().clone()
    }

    const LIMITS: ResponseLimits = ResponseLimits { default: 100_000, ceiling: 100_000 };

    #[test]
    fn response_limits() {
        // A user's ceiling is capped by the server's, and lowers the default when below it.
        assert_eq!(
            ResponseLimits::new(100_000, 400_000, None),
            ResponseLimits { default: 100_000, ceiling: 400_000 }
        );
        assert_eq!(
            ResponseLimits::new(100_000, 400_000, Some(1_000_000)),
            ResponseLimits { default: 100_000, ceiling: 400_000 }
        );
        assert_eq!(
            ResponseLimits::new(100_000, 400_000, Some(50_000)),
            ResponseLimits { default: 50_000, ceiling: 50_000 }
        );
        assert_eq!(
            ResponseLimits::new(100_000, 100_000, Some(-3)),
            ResponseLimits { default: 5_000, ceiling: 5_000 }
        );

        let l = ResponseLimits::new(100_000, 400_000, None);
        assert_eq!(l.resolve(&args(json!({}))).ok(), Some(100_000));
        assert_eq!(l.resolve(&args(json!({"max_chars": null}))).ok(), Some(100_000));
        assert_eq!(l.resolve(&args(json!({"max_chars": 250_000}))).ok(), Some(250_000));
        assert_eq!(l.resolve(&args(json!({"max_chars": "20000"}))).ok(), Some(20_000));
        assert_eq!(l.resolve(&args(json!({"max_chars": 5_000}))).ok(), Some(5_000));
        for bad in [json!(4_999), json!(400_001), json!(-1), json!(1.5), json!("lots"), json!(true)]
        {
            let e = l.resolve(&args(json!({"max_chars": bad}))).err().unwrap().to_string();
            assert!(e.contains("from 5000 to 400000 for your key (default 100000)"), "{bad}: {e}");
        }
        // A server ceiling below the usual floor (a tiny test server) still leaves one valid value.
        let tiny = ResponseLimits::new(2_000, 2_000, None);
        assert_eq!(tiny.resolve(&args(json!({"max_chars": 2_000}))).ok(), Some(2_000));

        // Listed with the user's own numbers, on the tools whose results can be long.
        let p = find("published_search").unwrap().to_mcp(&|_| true, &l)["inputSchema"]
            ["properties"]["max_chars"]
            .clone();
        assert_eq!(
            (p["minimum"].clone(), p["maximum"].clone(), p["default"].clone()),
            (json!(5_000), json!(400_000), json!(100_000))
        );
        assert!(p["description"].as_str().unwrap().contains("at most 400000 for your key"), "{p}");
        for t in ["published_image", "number_convert", "classification_map"] {
            assert!(
                find(t).unwrap().to_mcp(&|_| true, &l)["inputSchema"]["properties"]
                    .get("max_chars")
                    .is_none(),
                "{t}"
            );
        }
    }

    #[test]
    fn family_batches_wait_only_for_short_pacing() {
        let paced = |s| OpsError::Paced { service: "inpadoc", per_minute: 24, retry_after: s };
        let (short, long) = (BATCH_HOLD, BATCH_HOLD_STREAMING);
        assert_eq!(batch_wait(&paced(20), Duration::ZERO, short), Some(Duration::from_secs(20)));
        assert_eq!(
            batch_wait(&paced(20), Duration::from_secs(25), short),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            batch_wait(&paced(20), Duration::from_secs(26), short),
            None,
            "over BATCH_HOLD in all"
        );
        assert_eq!(batch_wait(&paced(60), Duration::ZERO, short), None);
        // Right after a burst the next slot is about 50 s away: a streamed batch waits for it.
        assert_eq!(batch_wait(&paced(51), Duration::ZERO, short), None);
        assert_eq!(batch_wait(&paced(51), Duration::ZERO, long), Some(Duration::from_secs(51)));
        assert_eq!(
            batch_wait(&paced(51), Duration::from_secs(40), long),
            None,
            "over BATCH_HOLD_STREAMING in all"
        );
        assert_eq!(batch_wait(&paced(0), Duration::ZERO, short), Some(Duration::from_secs(1)));
        assert_eq!(
            batch_wait(
                &OpsError::Suspended { service: "inpadoc", retry_after: 5 },
                Duration::ZERO,
                long
            ),
            None
        );
        assert_eq!(batch_wait(&OpsError::QuotaRejected("x".into()), Duration::ZERO, long), None);
    }

    fn build(name: &str, v: Value) -> Result<OpsRequest, ToolError> {
        build_request(find(name).unwrap(), &args(v))
    }

    #[test]
    fn refuses_short_wildcards_before_ops() {
        for ok in [
            "ti=abc*",
            "ti=a*bc",
            "ti=*abc",
            "ti=\"abc* battery\"",
            "pa=siemens and pd>=2020",
            "ti=ab?*",
        ] {
            assert!(cql(ok, "query").is_ok(), "{ok}");
        }
        for (q, word) in [
            ("ti=ab*", "ab*"),
            ("ti=\"ab* battery\"", "ab*"),
            ("pa=siemens or (ti=*x)", "*x"),
            ("ta=a**", "a**"),
        ] {
            let ToolError::InvalidArgs(m) = cql(q, "query").unwrap_err() else { panic!("{q}") };
            assert!(m.starts_with(&format!("'{word}' in 'query'")), "{q}: {m}");
        }
        // Checked while the request is built, before any search slot is taken.
        assert!(build("published_search", json!({"query": "ti=ab*"})).is_err());
        assert!(build("register_search", json!({"query": "ti=ab*"})).is_err());
    }

    #[test]
    fn names_the_cpc_symbols_of_records() {
        use crate::cpc_titles::tests::{sample_zip, temp_path};
        let path = temp_path("record-titles");
        let titles = Arc::new(TitleIndex::open(&path));
        let mut v = json!({"records": [
            {"publication": "EP.1.A1", "cpc": ["G06F11/2294", "G06F11/16"], "cpc_additional": ["G06F2201/805"]},
            {"publication": "EP.2.A1", "cpc": ["G06F11/16", "H01L21/00"]}
        ]});
        let mut unloaded = v.clone();
        add_cpc_titles(&mut unloaded, &titles);
        assert!(unloaded["cpc_titles_note"].is_string());
        titles.load_zip(&sample_zip(), 1).unwrap();
        add_cpc_titles(&mut v, &titles);
        let t = v["cpc_titles"].as_object().unwrap();
        assert_eq!(t.len(), 4, "each symbol once");
        assert!(t["G06F11/2294"].as_str().unwrap().ends_with(" > by remote test"));
        assert_eq!(t["G06F2201/805"], "Real-time");
        assert_eq!(t["H01L21/00"], Value::Null, "not in the scheme");

        // Asked for only where records are returned, and checked before any OPS request.
        let a = args(json!({"numbers": ["EP1"], "cpc_titles": true}));
        let with =
            |tool: &str, a: &Args| Compact::for_tool(tool, a).ok().unwrap().with_titles(a, &titles);
        assert!(with("published_retrieve", &a).ok().unwrap().cpc_titles.is_some());
        assert!(with("legal", &a).ok().unwrap().cpc_titles.is_none());
        let bad = args(json!({"numbers": ["EP1"], "cpc_titles": "maybe"}));
        assert!(with("published_retrieve", &bad).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unknown_cpc_only_points_to_groups_that_exist() {
        use crate::cpc_titles::tests::{sample_zip, temp_path};
        let titles = TitleIndex::open(temp_path("unknown"));
        // No index: nothing is confirmed, and the subclass is only offered as a guess.
        let u = unknown_cpc(&titles, "Z99Z1/00");
        assert_eq!((u.nearest.as_deref(), u.in_title_index), (None, None));
        assert!(
            u.message().contains("browse its subclass 'Z99Z'")
                && u.message().contains("if that subclass exists"),
            "{}",
            u.message()
        );

        titles.load_zip(&sample_zip(), 1).unwrap();
        let u = unknown_cpc(&titles, "G06F11/9999");
        assert_eq!(u.nearest.as_deref(), Some("G06F11/00"));
        let u = unknown_cpc(&titles, "G06F99/12");
        assert_eq!(u.nearest.as_deref(), Some("G06F"));
        // The index has neither the group nor the subclass: no subclass to browse.
        let u = unknown_cpc(&titles, "Z99Z1/00");
        assert_eq!((u.nearest.as_deref(), u.in_title_index), (None, Some(false)));
        assert!(
            u.message().contains("Its subclass 'Z99Z' does not exist either"),
            "{}",
            u.message()
        );
        assert!(
            !u.message().contains("Browse") && !u.message().contains("browse"),
            "{}",
            u.message()
        );
    }

    #[test]
    fn tools_have_the_kind_of_what_they_search() {
        let of = |k: Kind| {
            catalog().iter().filter(|t| t.kind() == k).map(|t| t.name).collect::<Vec<_>>()
        };
        assert_eq!(of(Kind::Literature), ["literature_search"]);
        assert_eq!(of(Kind::Web), ["web_search", "date_online_content"]);
        assert_eq!(of(Kind::Local), ["cpc_title_search", "quota_status"]);
        assert!(
            of(Kind::Patent).contains(&"citations")
                && of(Kind::Patent).contains(&"published_fulltext")
        );
        let mut marks = crate::trust::Marks::default();
        assert!(find("quota_status").unwrap().all_trusted(&marks), "nothing leaves the server");
        assert!(!find("citations").unwrap().all_trusted(&marks));
        marks.insert_for_test(&EPO_OPS);
        assert!(find("family").unwrap().all_trusted(&marks));
        assert!(!find("citations").unwrap().all_trusted(&marks), "Crossref is not marked");
    }

    #[test]
    fn data_flow_matches_where_tools_run() {
        for t in catalog().iter().chain(companions()) {
            assert_eq!(t.sends == Sends::Nothing, answered_locally(t.name), "{}", t.name);
            assert_eq!(t.external_services().is_empty(), answered_locally(t.name), "{}", t.name);
        }
        let outside: Vec<_> = catalog()
            .iter()
            .filter(|t| !uses_ops(t.name) && !answered_locally(t.name))
            .map(|t| t.name)
            .collect();
        assert_eq!(outside, ["literature_search", "web_search", "date_online_content"]);
        let names = |t: &str| {
            find(t).unwrap().external_services().iter().map(|s| s.name).collect::<Vec<_>>()
        };
        assert_eq!(
            names("date_online_content"),
            WEB_ARCHIVES.iter().map(|s| s.name).collect::<Vec<_>>()
        );
        assert_eq!(
            names("literature_search"),
            ["OpenAlex", "arXiv API", "Crossref REST API", "CORE API"]
        );
        for t in catalog() {
            assert!(
                t.external_services()
                    .iter()
                    .all(|s| EXTERNAL_SERVICES.iter().any(|x| x.name == s.name)),
                "{}",
                t.name
            );
        }
        assert!(find("published_search")
            .unwrap()
            .external_services()
            .iter()
            .all(|s| s.name == EPO_OPS.name));
        let content: Vec<_> =
            catalog().iter().filter(|t| t.sends == Sends::Content).map(|t| t.name).collect();
        assert_eq!(
            content,
            [
                "published_search",
                "portfolio_stats",
                "watch",
                "applicant_variants",
                "register_search",
                "cpc_search",
                "literature_search",
                "web_search"
            ]
        );
    }

    #[test]
    fn catalogue_is_consistent() {
        let mut names: Vec<_> = catalog().iter().map(|t| t.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), catalog().len());
        for t in catalog() {
            let schema = t.to_mcp(&|_| true, &LIMITS);
            assert_eq!(schema["inputSchema"]["type"], "object", "{}", t.name);
        }
    }

    #[test]
    fn cross_references_follow_permissions() {
        for (tool, referenced, passage) in CROSS_REFS {
            let t = find(tool).unwrap();
            assert!(find(referenced).is_some(), "{referenced}");
            assert!(
                t.description.contains(passage),
                "{tool}: passage no longer in the description: {passage}"
            );
            let with = t.to_mcp(&|_| true, &LIMITS)["description"].as_str().unwrap().to_string();
            let without = t.to_mcp(&|n| n != *referenced, &LIMITS)["description"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(with.contains(referenced) && !without.contains(passage), "{tool}");
        }
        let d = find("cpc_search").unwrap().to_mcp(&|n| n == "cpc_search", &LIMITS)["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!d.contains("cpc_title_search") && !d.contains("cpc_retrieve"), "{d}");
        assert!(
            d.contains("statistical hint") && d.contains("range asks for. Quota: OPS 'other'"),
            "{d}"
        );
    }

    /// Throttle buckets as mapped in the OPS reference guide (v1.3.20, section 2.3.3, Table 16):
    /// published-data/search -> search, other published-data -> retrieval, family and legal ->
    /// inpadoc, images -> images, everything else (register, classification, number-service) -> other.
    #[test]
    fn services_follow_the_ops_throttle_table() {
        let expected = [
            ("published_search", Service::Search),
            ("portfolio_stats", Service::Search),
            ("watch", Service::Search),
            ("applicant_variants", Service::Search),
            ("published_retrieve", Service::Retrieval),
            ("published_fulltext", Service::Retrieval),
            ("published_image", Service::Images),
            ("family", Service::Inpadoc),
            ("legal", Service::Inpadoc),
            ("register_search", Service::Other),
            ("register_retrieve", Service::Other),
            ("cpc_retrieve", Service::Other),
            ("cpc_title_search", Service::Other),
            ("cpc_search", Service::Other),
            ("classification_map", Service::Other),
            ("number_convert", Service::Other),
            ("quota_status", Service::Other),
            ("citations", Service::Search),
            // Calls web archives, not OPS (see `uses_ops`).
            ("date_online_content", Service::Other),
            ("literature_search", Service::Other),
            ("web_search", Service::Other),
        ];
        assert_eq!(expected.len(), catalog().len());
        for (name, service) in expected {
            assert_eq!(find(name).unwrap().service, service, "{name}");
        }
    }

    #[test]
    fn range_defaults_match_ops() {
        let default = |tool: &str| {
            find(tool).unwrap().to_mcp(&|_| true, &LIMITS)["inputSchema"]["properties"]["range"]
                ["default"]
                .clone()
        };
        assert_eq!(default("published_search"), "1-25");
        assert_eq!(default("register_search"), "1-25");
        assert_eq!(default("cpc_search"), "1-10");
    }

    #[test]
    fn search_request() {
        let r = build(
            "published_search",
            json!({"query": "ti=plastic", "range": "26-50", "constituents": ["biblio", "abstract"]}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "published-data/search/biblio,abstract");
        assert_eq!(r.query, vec![("q", "ti=plastic".to_string()), ("Range", "26-50".to_string())]);
        assert!(build("published_search", json!({"query": "x", "range": "1-200"})).is_err());
        assert!(build("published_search", json!({"query": "x", "range": "1990-2010"})).is_err());
        assert!(
            build("published_search", json!({"query": "x", "constituents": ["claims"]})).is_err()
        );
    }

    #[test]
    fn retrieve_request() {
        let r = build(
            "published_retrieve",
            json!({"numbers": ["EP1000000", "EP1000001"], "constituents": ["biblio", "full-cycle"]}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.method, Method::POST);
        assert_eq!(r.path, "published-data/publication/epodoc/biblio,full-cycle");
        assert_eq!(r.body.as_deref(), Some("EP1000000\nEP1000001"));

        let r = build(
            "published_retrieve",
            json!({"numbers": ["EP.1000000.A1"], "format": "docdb", "equivalents": true}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "published-data/publication/docdb/equivalents");
        assert!(build(
            "published_retrieve",
            json!({"numbers": ["EP1"], "constituents": ["images", "biblio"]})
        )
        .is_err());
    }

    #[test]
    fn image_request() {
        let r = build(
            "published_image",
            json!({"link": "published-data/images/EP/1000000/PA/firstpage", "page": 2, "media": "png"}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "published-data/images/EP/1000000/PA/firstpage");
        assert_eq!(r.query, vec![("Range", "2".to_string())]);
        assert_eq!(r.accept, "image/png");
        let r = build(
            "published_image",
            json!({"link": "https://ops.epo.org/3.2/rest-services/published-data/images/EP/1000000/A1/fullimage"}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "published-data/images/EP/1000000/A1/fullimage");
        assert!(build("published_image", json!({"link": "published-data/images/../../auth/x/y"}))
            .is_err());
        assert!(build("published_image", json!({"link": "EP/1/2"})).is_err());
    }

    #[test]
    fn classification_requests() {
        let r = build(
            "cpc_retrieve",
            json!({"symbol": "h01m 10/0525", "depth": "1", "ancestors": true}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "classification/cpc/H01M10/0525");
        assert_eq!(r.query, vec![("depth", "1".to_string()), ("ancestors", "true".to_string())]);
        assert_eq!(r.accept, "application/xml");
        let r = build("cpc_retrieve", json!({"symbol": "G06F11/00", "depth": 2})).ok().unwrap();
        assert_eq!(r.query, vec![("depth", "2".to_string())]);
        assert!(build("cpc_retrieve", json!({"symbol": "H01M", "depth": "all"})).is_err());
        assert!(build("cpc_retrieve", json!({"symbol": "H01M", "depth": "5"})).is_err());
        assert!(build("cpc_retrieve", json!({"symbol": "H01M", "depth": 1})).is_ok());
        let r = build("classification_map", json!({"symbol": "A01D2085/008"})).ok().unwrap();
        assert_eq!(r.path, "classification/map/cpc/A01D2085/008/ipc");
        assert!(r.query.is_empty());
        let body = br#"{"ops:world-patent-data":{"ops:classification-scheme":{"ops:mappings":{"@inputSchema":"CPC","@outputSchema":"IPC","ops:mapping":{"@additional-only":"true","ops:cpc":{"$":"A01D2085/008","@xlink:href":"classification/cpc/A01D2085/008"},"ops:ipc":{"$":"A01D85/00"}}}},"ops:meta":{"@name":"elapsed-time","@value":"28"}}}"#;
        assert_eq!(
            compact_mappings(body),
            Some(json!({"mappings": [{"cpc": "A01D2085/008", "ipc": "A01D85/00"}]}))
        );
        assert!(build("cpc_retrieve", json!({"symbol": "H01M/../x"})).is_err());
        assert!(build("classification_map", json!({"symbol": "A01D"})).is_err());
    }

    #[test]
    fn biblio_options_are_checked() {
        let ok = Compact::for_tool(
            "published_search",
            &args(json!({"query": "x", "omit": ["citations"], "language": "en"})),
        )
        .ok()
        .unwrap();
        assert_eq!(ok.biblio, Some(crate::biblio::Options::new(&["citations".into()], Some("en"))));
        assert!(ok.references && !ok.family);
        let f = Compact::for_tool("legal", &args(json!({"number": "EP1"}))).ok().unwrap();
        assert!(f.family && f.legal && f.biblio.is_none());
        for bad in
            [json!({"omit": ["abstract"]}), json!({"language": "english"}), json!({"language": 1})]
        {
            assert!(Compact::for_tool("published_retrieve", &args(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn family_number_register() {
        let r = build("family", json!({"number": "EP1000000", "include": ["legal", "biblio"]}))
            .ok()
            .unwrap();
        assert_eq!(r.path, "family/publication/epodoc/EP1000000/biblio,legal");
        assert_eq!(r.method, Method::GET);
        let r =
            build("family", json!({"number": "EP.1000000.A1", "format": "docdb"})).ok().unwrap();
        assert_eq!(r.path, "family/publication/docdb/EP.1000000.A1");
        let r = build("family", json!({"number": "US.(05/948554).19781004", "format": "docdb"}))
            .ok()
            .unwrap();
        assert_eq!((r.method, r.path.as_str()), (Method::POST, "family/publication/docdb"));
        assert!(build(
            "family",
            json!({"number": "US.(05/948554).19781004", "format": "docdb", "include": ["legal"]})
        )
        .is_err());
        let r = build("number_convert", json!({"number": "US.(05/948,554).19781004", "reference_type": "application", "input_format": "original", "output_format": "docdb"})).ok().unwrap();
        assert_eq!(r.path, "number-service/application/original/docdb");
        assert_eq!(r.body.as_deref(), Some("US.(05/948,554).19781004"));
        let r = build(
            "register_retrieve",
            json!({"number": "EP99203729", "reference_type": "application", "constituents": ["events"]}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "register/application/epodoc/events");
        let r = build(
            "number_convert",
            json!({"number": "EP1000000", "input_format": "epodoc", "output_format": "docdb"}),
        )
        .ok()
        .unwrap();
        assert_eq!(r.path, "number-service/publication/epodoc/docdb");
    }

    #[test]
    fn number_conversions_are_compact() {
        let load = |f: &str| -> Value {
            let path = format!("{}/fixtures/ops/{f}", env!("CARGO_MANIFEST_DIR"));
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };
        let mut v = load("number_original_to_docdb.json");
        compact_number(&mut v);
        assert_eq!(
            v,
            json!({"input": {"country": "US", "doc-number": "05/948,554", "date": "19781004"},
                "output": {"country": "US", "doc-number": "94855478", "kind": "A", "date": "19781004"},
                "output_format": "docdb"})
        );
        let mut v = load("number_docdb_to_epodoc.json");
        compact_number(&mut v);
        assert_eq!(
            v["output"],
            json!({"doc-number": "EP1000000", "kind": "A1", "date": "20000517"})
        );
        assert!(v.get("status").is_none());
        let mut v = load("number_epodoc_to_original.json");
        compact_number(&mut v);
        assert_eq!(
            (v["output"]["doc-number"].clone(), v["status"].clone()),
            (json!("2006147056"), json!("pBRE999"))
        );
    }

    #[test]
    fn fulltext_candidates_prefer_ep_grants() {
        let m = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let members =
            m(&["CN.1.A", "US.2.B2", "WO.3.A1", "EP.4.A1", "EP.4.B1", "FR.5.A1", "JP.6.A"]);
        assert_eq!(fulltext_candidates(&members, "CN1"), m(&["EP.4.B1", "EP.4.A1", "WO.3.A1"]));
        // The number asked for is not tried again, with or without kind code.
        assert_eq!(fulltext_candidates(&m(&["EP.4.A1", "FR.5.A1"]), "EP4"), m(&["FR.5.A1"]));
        assert_eq!(fulltext_candidates(&m(&["EP.4.A1", "FR.5.A1"]), "EP.4.A1"), m(&["FR.5.A1"]));
        assert!(fulltext_candidates(&m(&["US.2.B2", "JP.6.A"]), "US2").is_empty());
    }

    #[test]
    fn citations_helpers() {
        for (n, want) in [
            ("EP.1027777.A1", "EP1027777"),
            ("EP1027777A1", "EP1027777"),
            ("EP1027777", "EP1027777"),
            ("JP3000014B", "JP3000014"),
            ("us2008123747", "US2008123747"),
            ("US.(05/948,554).19781004", "US(05/948,554)"),
        ] {
            assert_eq!(cited_number(n), want, "{n}");
        }
        let x = json!({"patent": "US.1.A1", "by": "examiner", "category": "X"});
        let y = json!({"patent": "US.2.B2", "by": "applicant"});
        let npl = json!({"npl": "SMITH: A paper", "by": "examiner"});
        let records = [
            json!({"publication": "EP.9.A1", "citations": [x, npl]}),
            json!({"publication": "EP.9.B1", "citations": [x, y]}),
            json!({"publication": "EP.9.A3"}),
        ];
        let (patents, npls) = joined_citations(&records);
        assert_eq!(patents.len(), 2);
        assert_eq!(patents[0]["stages"], json!(["A1", "B1"]));
        assert_eq!(
            (patents[1]["patent"].clone(), patents[1]["stages"].clone()),
            (json!("US.2.B2"), json!(["B1"]))
        );
        assert_eq!(
            npls,
            vec![json!({"npl": "SMITH: A paper", "by": "examiner", "stages": ["A1"]})]
        );
    }

    #[test]
    fn register_search_constituents() {
        let path = |a: Value| build("register_search", a).map(|r| r.path);
        assert_eq!(path(json!({"query": "pa=IBM"})).ok().unwrap(), "register/search");
        assert_eq!(
            path(json!({"query": "pa=IBM", "constituents": ["events"]})).ok().unwrap(),
            "register/search/events"
        );
        // The argument's former name still works.
        assert_eq!(
            path(json!({"query": "pa=IBM", "constituent": "upp"})).ok().unwrap(),
            "register/search/upp"
        );
        assert!(path(json!({"query": "pa=IBM", "constituents": ["biblio", "events"]})).is_err());
        assert!(path(json!({"query": "pa=IBM", "constituents": ["claims"]})).is_err());
    }

    #[test]
    fn number_format_is_read_from_the_numbers() {
        let f = |v: Value, n: &[&str]| number_format(&args(v), n).map_err(|e| e.to_string());
        assert_eq!(f(json!({}), &["EP.1000000.B1"]), Ok("docdb"));
        assert_eq!(f(json!({}), &["EP1000000", "US2019123456"]), Ok("epodoc"));
        assert_eq!(f(json!({"format": "docdb"}), &["EP.1.A1"]), Ok("docdb"));
        assert!(f(json!({"format": "epodoc"}), &["EP.1.A1"])
            .unwrap_err()
            .contains("is in docdb format"));
        assert!(f(json!({"format": "docdb"}), &["EP1"])
            .unwrap_err()
            .contains("not in docdb format"));
        assert!(f(json!({}), &["EP.1.A1", "EP2"]).unwrap_err().contains("mix"));
        assert!(f(json!({"format": "original"}), &["EP1"]).is_err());
        // The request takes the inferred format.
        let r = build("legal", json!({"number": "EP.3531349.B1"})).ok().unwrap();
        assert_eq!(r.path, "legal/publication/docdb");
        let r = build("published_retrieve", json!({"numbers": ["EP1000000"]})).ok().unwrap();
        assert!(r.path.starts_with("published-data/publication/epodoc/"), "{}", r.path);
    }

    #[test]
    fn unknown_arguments_are_refused_with_the_closest_name() {
        let check = |tool: &str, v: Value| {
            check_known_args(find_any(tool).unwrap(), &args(v)).map_err(|e| e.to_string())
        };
        assert!(check(
            "published_search",
            json!({"query": "x", "constituents": ["biblio"], "max_chars": 9000})
        )
        .is_ok());
        let e = check("published_search", json!({"query": "x", "constituent": ["biblio"]}))
            .unwrap_err();
        assert!(e.contains("no argument 'constituent': did you mean 'constituents'?"), "{e}");
        // The former name of register_search's argument still works.
        assert!(check("register_search", json!({"query": "x", "constituent": "upp"})).is_ok());
        // Tools without max_chars refuse it.
        assert!(check("number_convert", json!({"number": "EP1", "max_chars": 9000})).is_err());
        assert!(check("quota_status", json!({"x": 1}))
            .unwrap_err()
            .contains("it takes no arguments"));
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn quota_status_names_every_tool_of_each_bucket() {
        // Its bucket list is how a model plans calls: every tool that draws on OPS is in it.
        let d = find("quota_status").unwrap().description;
        for t in catalog() {
            if uses_ops(t.name) && t.name != "quota_status" {
                assert!(d.contains(t.name), "quota_status does not name {}", t.name);
            }
        }
    }

    #[test]
    fn tool_list_stays_short() {
        // Every description is read before the first question: keep the whole list in bounds.
        let limits = ResponseLimits::new(100_000, 400_000, None);
        let total: usize = catalog()
            .iter()
            .chain(companions())
            .map(|t| {
                let m = t.to_mcp(&|_| true, &limits);
                m["description"].as_str().unwrap().len() + m["inputSchema"].to_string().len()
            })
            .sum();
        // 54,000 characters before the descriptions were cut down (2026-11-28).
        assert!(total < 43_000, "the tool list takes {total} characters");
        for t in catalog() {
            assert!(t.description.len() < 1_600, "{}: {} characters", t.name, t.description.len());
        }
    }

    #[test]
    fn descriptions_end_with_the_quota_and_annotations_match() {
        for t in catalog().iter().chain(companions()) {
            let m = t.to_mcp(&|_| true, &LIMITS);
            let d = m["description"].as_str().unwrap();
            assert!(d.contains(" Quota: ") && d.ends_with(")."), "{}: {d}", t.name);
            assert!(!d.contains("  "), "{}: double space in {d}", t.name);
            let local = matches!(
                t.name,
                "cpc_title_search" | "continue_result" | "quota_status" | "read_guide"
            );
            assert_eq!(m["annotations"]["openWorldHint"], !local, "{}", t.name);
            assert_eq!(
                m["annotations"]["idempotentHint"],
                !matches!(t.name, "portfolio_stats" | "watch"),
                "{}",
                t.name
            );
            assert_eq!(
                m["annotations"]["readOnlyHint"],
                !matches!(t.name, "watch" | "portfolio_stats"),
                "{}",
                t.name
            );
            assert_eq!(m["annotations"]["destructiveHint"], t.name == "watch", "{}", t.name);
            assert_eq!(
                m.get("outputSchema").is_some(),
                crate::outputs::schema(t.name).is_some(),
                "{}",
                t.name
            );
            // Every argument says what it is for.
            for (arg, s) in m["inputSchema"]["properties"].as_object().unwrap() {
                assert!(
                    s["description"].as_str().is_some_and(|d| !d.is_empty()),
                    "{}.{arg}",
                    t.name
                );
            }
        }
    }

    #[test]
    fn simplify_collapses_text_nodes() {
        let v = json!({"@xmlns": "x", "a": {"$": "1"}, "b": [{"$": "2"}, {"@k": "v", "$": "3"}]});
        assert_eq!(simplify(v), json!({"a": "1", "b": ["2", {"@k": "v", "$": "3"}]}));
    }

    #[test]
    fn oversized_results_stay_valid_json() {
        let hits: Vec<Value> = (0..300)
            .map(|i| json!({"@family-id": i.to_string(), "title": {"$": "x".repeat(300)}}))
            .collect();
        let body = json!({"ops:world-patent-data": {"ops:biblio-search": {"ops:search-result": {"ops:publication-reference": hits}}}});
        let off = ResultCache::new(0, std::time::Duration::ZERO);
        let out = text_output(
            body.to_string().as_bytes(),
            "application/json",
            &Fitter { max: 20_000, cache: &off, user_id: 1 },
            Compact::default(),
            vec![],
        );
        let text = out.content[0]["text"].as_str().unwrap();
        assert!(text.len() <= 20_000);
        let v: Value = serde_json::from_str(text).expect("valid JSON");
        assert!(v["truncated"]["removed"][0]
            .as_str()
            .unwrap()
            .starts_with("ops:publication-reference: kept the first"));
        // Non-JSON bodies are cut as text, at a boundary, with a note.
        let out = text_output(
            "<a>é</a>\n".repeat(5000).as_bytes(),
            "application/xml",
            &Fitter { max: 1000, cache: &off, user_id: 1 },
            Compact::default(),
            vec![],
        );
        assert!(out.content[0]["text"].as_str().unwrap().contains("[Truncated: showing"));
    }
}
