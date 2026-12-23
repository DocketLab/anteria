//! The dashboard: usage statistics in three tabs (overview, outside services, tools), each with a
//! detail view per service and per tool, filtered by account, token and period. An admin sees
//! every account and may pick one; any other account sees the same pages limited to its own calls.
//!
//! Calls are counted from the `usage` log (one row per tool call) and requests to the outside
//! services from `service_usage` (one row per call and service, see `crate::progress::Meter`). A
//! service that reports a quota (OPS's fair use, OpenAlex's budget, CORE's rate limit, Brave's
//! monthly quota) shows it in its own view, as the last answer gave it.

use super::*;
use crate::db::{GroupRow, ServiceRow, ServiceUseRow, TokenChoice, UsageFilter};
use crate::tools::ExternalService;

/// The dashboard's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// Totals, a chart per day, and the top services and tools.
    Overview,
    /// Every outside service, or one service's detail.
    Services,
    /// Every tool, or one tool's detail.
    Tools,
}

impl Tab {
    /// The tab named in `?tab=` (the overview by default).
    pub fn parse(v: Option<&str>) -> Tab {
        match v {
            Some("services") => Tab::Services,
            Some("tools") => Tab::Tools,
            _ => Tab::Overview,
        }
    }

    /// The tab's `?tab=` value; `None` for the overview, the default.
    fn slug(self) -> Option<&'static str> {
        match self {
            Tab::Overview => None,
            Tab::Services => Some("services"),
            Tab::Tools => Some("tools"),
        }
    }
}

/// The periods offered, as (query value, days, label).
pub const PERIODS: [(&str, i64, &str); 3] =
    [("today", 1, "Today (UTC)"), ("7d", 7, "Last 7 days"), ("30d", 30, "Last 30 days")];

/// The days the per-day charts cover.
pub const CHART_DAYS: i64 = 30;

/// What the dashboard shows: the tab, the detail (a service or a tool) and the filters.
#[derive(Clone)]
pub struct Scope {
    /// The tab shown.
    pub tab: Tab,
    /// The account the figures are for: chosen by an admin, always the viewer's own otherwise.
    pub user: Option<(i64, String)>,
    /// The token chosen, if any.
    pub token: Option<TokenChoice>,
    /// The period, in days (see [`PERIODS`]).
    pub days: i64,
    /// The service whose detail is shown, on the Services tab.
    pub service: Option<&'static ExternalService>,
    /// The tool whose detail is shown, on the Tools tab.
    pub tool: Option<String>,
    /// The viewer is an admin: may choose the account, and sees server matters.
    pub admin: bool,
}

impl Scope {
    /// The first second of the period, in Unix seconds.
    pub fn since(&self) -> i64 {
        crate::db::start_of_utc_day() - (self.days - 1) * 86_400
    }

    /// The usage filter of the scope (the detail's service or tool included).
    pub fn filter(&self) -> UsageFilter {
        UsageFilter {
            user_id: self.user.as_ref().map(|u| u.0),
            token_id: self.token.as_ref().map(|t| t.id),
            tool: self.tool.clone(),
            service: self.service.map(|s| s.id.to_string()),
            since: self.since(),
        }
    }

    /// The period's `?period=` value.
    fn period(&self) -> &'static str {
        PERIODS.iter().find(|p| p.1 == self.days).map(|p| p.0).unwrap_or("today")
    }

    /// The period in words, for headings.
    fn period_label(&self) -> &'static str {
        match self.days {
            1 => "today (UTC)",
            7 => "the last 7 days",
            _ => "the last 30 days",
        }
    }

    /// A dashboard link with the scope's filters, for `tab` and an optional detail.
    fn href(&self, tab: Tab, service: Option<&str>, tool: Option<&str>) -> String {
        self.href_for(
            tab,
            service,
            tool,
            self.user.as_ref().map(|u| u.0),
            self.token.as_ref().map(|t| t.id),
        )
    }

    /// The current view (tab and detail) for another account or token.
    fn href_owner(&self, user: Option<i64>, token: Option<i64>) -> String {
        self.href_for(self.tab, self.service.map(|s| s.id), self.tool.as_deref(), user, token)
    }

    /// The dashboard address for `tab` with these service, tool, account and token filters.
    fn href_for(
        &self,
        tab: Tab,
        service: Option<&str>,
        tool: Option<&str>,
        user: Option<i64>,
        token: Option<i64>,
    ) -> String {
        let mut q: Vec<(&str, String)> = vec![];
        if let Some(t) = tab.slug() {
            q.push(("tab", t.into()));
        }
        if let Some(s) = service {
            q.push(("service", s.into()));
        }
        if let Some(t) = tool {
            q.push(("tool", t.into()));
        }
        if self.admin {
            if let Some(u) = user {
                q.push(("user", u.to_string()));
            }
        }
        if let Some(t) = token {
            q.push(("token", t.to_string()));
        }
        if self.days != 1 {
            q.push(("period", self.period().into()));
        }
        if q.is_empty() {
            return "/admin".into();
        }
        let qs: Vec<String> = q
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC)
                )
            })
            .collect();
        format!("/admin?{}", qs.join("&"))
    }

    /// Whose calls the figures count, in words.
    fn whose(&self) -> String {
        match (&self.user, &self.token, self.admin) {
            (_, Some(t), _) => format!("token {} of {}", t.name, t.user_name),
            (Some((_, name)), None, true) => format!("account {name}"),
            (_, None, false) => "your account, all its tokens".into(),
            (None, None, true) => "all accounts".into(),
        }
    }

    /// How the owner breakdown groups the calls: by account for an admin looking at every
    /// account, by token for one account, none for one token.
    pub fn owner_group(&self) -> Option<crate::db::Group> {
        if self.token.is_some() {
            None
        } else if self.user.is_none() {
            Some(crate::db::Group::Account)
        } else {
            Some(crate::db::Group::Token)
        }
    }
}

/// What the outside services last said about their quotas.
pub struct Quotas {
    /// What OPS reported lately.
    pub ops: OpsStatus,
    /// Whether OPS credentials are entered.
    pub ops_configured: bool,
    /// OpenAlex's budget from its last answer.
    pub openalex: Option<crate::literature::Budget>,
    /// CORE's allowance from its last answer.
    pub core: Option<crate::literature::CoreLimit>,
    /// Brave's monthly quota from its last answer.
    pub brave: Option<crate::websearch::WebLimit>,
}

/// OPS's fair-use guide: the hourly quota is about 450 MB (1 Mbps).
const OPS_HOURLY: i64 = 450 * 1_048_576;
/// OPS's free weekly allowance for a registered (non-paying) account: 4 GB.
const OPS_WEEKLY: i64 = 4 * 1_073_741_824;

/// Everything the dashboard shows.
pub struct StatsPage {
    /// The tab and filters.
    pub scope: Scope,
    /// The accounts an admin may choose (id, name).
    pub accounts: Vec<(i64, String)>,
    /// The tokens offered in the filter: the chosen account's, or every account's.
    pub tokens: Vec<TokenChoice>,
    /// The outside services' quotas.
    pub quotas: Quotas,
    /// The state of every outside service, in the catalogue's order.
    pub states: Vec<(&'static ExternalService, SvcState)>,
    /// What the tab shows.
    pub body: StatsBody,
}

/// The figures of one tab or detail view.
pub enum StatsBody {
    /// The overview tab.
    Overview {
        /// Calls in the period.
        summary: UsageSummary,
        /// Accounts that made calls in the period.
        accounts_active: i64,
        /// Tokens used in the period.
        tokens_active: i64,
        /// All accounts and the enabled ones (admin, all accounts only).
        accounts: Option<(usize, usize)>,
        /// Calls and bytes per day.
        series: Vec<DayPoint>,
        /// Use of each outside service.
        services: Vec<ServiceRow>,
        /// Calls of each tool.
        tools: Vec<GroupRow>,
        /// The latest calls.
        recent: Vec<UsageRow>,
        /// Admin only.
        unknown_cpc: Vec<UnknownCpcRow>,
    },
    /// The Services tab.
    Services {
        /// One row per service.
        rows: Vec<ServiceRow>,
    },
    /// One service's detail.
    Service {
        /// The service.
        svc: &'static ExternalService,
        /// Its requests per day.
        series: Vec<DayPoint>,
        /// Its totals in the period.
        total: Option<ServiceRow>,
        /// By tool.
        by_tool: Vec<ServiceRow>,
        /// By account or token.
        by_owner: Vec<ServiceRow>,
        /// The latest calls that used it.
        recent: Vec<ServiceUseRow>,
    },
    /// The Tools tab.
    Tools {
        /// One row per tool.
        rows: Vec<GroupRow>,
    },
    /// One tool's detail.
    Tool {
        /// The tool.
        name: String,
        /// Its calls in the period.
        summary: UsageSummary,
        /// Its calls per day.
        series: Vec<DayPoint>,
        /// The outside services it used.
        by_service: Vec<ServiceRow>,
        /// By account or token.
        by_owner: Vec<GroupRow>,
        /// Its latest calls.
        recent: Vec<UsageRow>,
    },
}

/// The dashboard page.
pub fn dashboard(s: &Session, d: &StatsPage) -> Markup {
    let now = crate::db::now();
    let sc = &d.scope;
    layout(
        "Dashboard",
        Some(s),
        "dashboard",
        html! {
            div.head {
                div {
                    h1 { "Dashboard" }
                    p.sub style="margin:0" {
                        @if sc.admin { "Calls to the tools and requests to the outside services, for all accounts or the one you choose." }
                        @else { "Your calls to the tools and the requests they sent to the outside services." }
                    }
                }
                div.actions {
                    span.muted.mono #dash-updated aria-live="polite" { "updated " (chrono::DateTime::from_timestamp(now, 0).map(|d| d.format("%H:%M:%S UTC").to_string()).unwrap_or_default()) }
                    a.btn href=(sc.href(sc.tab, sc.service.map(|s| s.id), sc.tool.as_deref())) data-dash-refresh title="Reload the figures" { (icon("refresh")) "Refresh" }
                }
            }
            (filters(d))
            div.tabs role="navigation" aria-label="Statistics" {
                @for (tab, label, ic) in [(Tab::Overview, "Overview", "dashboard"), (Tab::Services, "Services", "services"), (Tab::Tools, "Tools", "tool")] {
                    a.on[sc.tab == tab] href=(sc.href(tab, None, None)) aria-current=[(sc.tab == tab).then_some("page")] { (icon(ic)) (label) }
                }
            }
            div #dash-live { (dashboard_live(s, d)) }
            script { (pre_escaped(DASHBOARD_JS)) }
        },
    )
}

/// The filter bar: account (admin), token and period. It keeps the tab and the detail.
fn filters(d: &StatsPage) -> Markup {
    let sc = &d.scope;
    html! {
        form.filters method="get" action="/admin" data-autosubmit {
            @if let Some(t) = sc.tab.slug() { input type="hidden" name="tab" value=(t); }
            @if let Some(svc) = sc.service { input type="hidden" name="service" value=(svc.id); }
            @if let Some(t) = &sc.tool { input type="hidden" name="tool" value=(t); }
            @if sc.admin {
                div {
                    label for="f-user" { "Account" }
                    select #f-user name="user" {
                        option value="" selected[sc.user.is_none()] { "All accounts" }
                        @for (id, name) in &d.accounts {
                            option value=(id) selected[sc.user.as_ref().is_some_and(|u| u.0 == *id)] { (name) }
                        }
                    }
                }
            }
            div {
                label for="f-token" { "Token" }
                select #f-token name="token" {
                    option value="" selected[sc.token.is_none()] { "All tokens" }
                    @if sc.admin && sc.user.is_none() {
                        @for (i, t) in d.tokens.iter().enumerate() {
                            @if i == 0 || d.tokens[i - 1].user_id != t.user_id {
                                // maud has no optgroup nesting helper: close and open by hand.
                                (pre_escaped(if i == 0 { "" } else { "</optgroup>" }))
                                (pre_escaped(format!("<optgroup label=\"{}\">", html! { (t.user_name) }.into_string())))
                            }
                            option value=(t.id) selected[sc.token.as_ref().is_some_and(|x| x.id == t.id)] { (t.name) }
                        }
                        @if !d.tokens.is_empty() { (pre_escaped("</optgroup>")) }
                    } @else {
                        @for t in &d.tokens {
                            option value=(t.id) selected[sc.token.as_ref().is_some_and(|x| x.id == t.id)] { (t.name) }
                        }
                    }
                }
            }
            div {
                label for="f-period" { "Period" }
                select #f-period name="period" {
                    @for (v, days, label) in PERIODS {
                        option value=(v) selected[sc.days == days] { (label) }
                    }
                }
            }
            div { button.btn type="submit" data-filter-apply { (icon("check")) "Apply" } }
        }
    }
}

/// The dashboard below the tabs: the whole page renders it, and `/admin/dashboard/live` sends it
/// alone for [`DASHBOARD_JS`] to swap in.
pub fn dashboard_live(s: &Session, d: &StatsPage) -> Markup {
    let sc = &d.scope;
    html! {
        p.muted style="margin:0 0 14px;font-size:13px" { "Showing " strong { (sc.whose()) } ", " (sc.period_label()) "." }
        @match &d.body {
            StatsBody::Overview { summary, accounts_active, tokens_active, accounts, series, services, tools: tool_rows, recent, unknown_cpc } => {
                (overview(s, d, summary, *accounts_active, *tokens_active, *accounts, series, services, tool_rows, recent, unknown_cpc))
            }
            StatsBody::Services { rows } => { (services_tab(d, rows)) }
            StatsBody::Service { svc, series, total, by_tool, by_owner, recent } => {
                (service_view(d, svc, series, total.as_ref(), by_tool, by_owner, recent))
            }
            StatsBody::Tools { rows } => { (tools_tab(d, rows)) }
            StatsBody::Tool { name, summary, series, by_service, by_owner, recent } => {
                (tool_view(d, name, summary, series, by_service, by_owner, recent))
            }
        }
    }
}

/// The overview tab's content.
#[allow(clippy::too_many_arguments)]
fn overview(
    s: &Session,
    d: &StatsPage,
    t: &UsageSummary,
    accounts_active: i64,
    tokens_active: i64,
    accounts: Option<(usize, usize)>,
    series: &[DayPoint],
    services: &[ServiceRow],
    tool_rows: &[GroupRow],
    recent: &[UsageRow],
    unknown_cpc: &[UnknownCpcRow],
) -> Markup {
    let sc = &d.scope;
    let requests: i64 = services.iter().map(|r| r.requests).sum();
    let failures: i64 = services.iter().map(|r| r.failures).sum();
    let svc_bytes: i64 = services.iter().map(|r| r.bytes).sum();
    let states: Vec<SvcState> = d.states.iter().map(|x| x.1).collect();
    html! {
        @if sc.admin && !d.quotas.ops_configured {
            (flash_box(false, html! { "The EPO OPS credentials are not set, so the tools that need OPS fail; the others work. " a href="/admin/services#ops-credentials" { "Set them on the Services page →" } }))
        }
        p.muted style="margin:0 0 12px" { (icon("services")) " "
            a href=(sc.href(Tab::Services, None, None)) { (services_summary(&states)) } }
        div.strip {
            div.stat { div.l { (icon("calls")) "Tool calls" } div.v { (t.requests) } div.h { (t.errors) @if t.errors == 1 { " error" } @else { " errors" } } }
            div.stat { div.l { (icon("services")) "Service requests" } div.v { (requests) }
                div.h { (failures) " failed · " (fmt_bytes(svc_bytes)) " received" } }
            div.stat { div.l { (icon("refused")) "Refused" } div.v.warn[t.refused > 0] { (t.refused) } div.h { "permission or limit" } }
            @if sc.token.is_some() {
                div.stat { div.l { (icon("data")) "Data" } div.v { (fmt_bytes(t.bytes)) } div.h { "counted by the data limits" } }
            } @else if sc.user.is_some() || !sc.admin {
                div.stat { div.l { (icon("key")) "Tokens used" } div.v { (tokens_active) } div.h { (fmt_bytes(t.bytes)) " counted by the data limits" } }
            } @else {
                div.stat { div.l { (icon("active")) "Active accounts" } div.v { (accounts_active) }
                    div.h { @if let Some((total, enabled)) = accounts { (enabled) " enabled of " (total) } } }
            }
        }
        div.grid.g2 style="margin-top:20px" {
            div.card {
                h2 { (icon("chart")) "Tool calls per day" span.aside { "last " (CHART_DAYS) " days" } }
                (bar_chart(series))
            }
            div.card {
                h2 { (icon("services")) "Outside services" a.aside href=(sc.href(Tab::Services, None, None)) { "all services →" } }
                (service_rows_table(sc, services, Column::Service, None, 6))
            }
        }
        div.grid.g2 style="margin-top:20px" {
            div.card {
                h2 { (icon("tool")) "Tools" a.aside href=(sc.href(Tab::Tools, None, None)) { "all tools →" } }
                (tool_rows_table(sc, tool_rows, 8))
            }
            div.card {
                h2 { (icon("terminal")) "Recent calls" @if sc.admin { a.aside href="/admin/activity" { "all activity →" } } }
                (recent_log(sc, recent))
            }
        }
        @if sc.admin {
            div.card #unknown-cpc style="margin-top:20px" {
                h2 { (icon("alert")) "Retired CPC symbols"
                    span.aside { @if !unknown_cpc.is_empty() { (unknown_cpc.len()) " · " } "all accounts, last 30 days" } }
                (unknown_cpc_table(s, unknown_cpc))
            }
        }
    }
}

/// The Services tab's content.
fn services_tab(d: &StatsPage, rows: &[ServiceRow]) -> Markup {
    let sc = &d.scope;
    html! {
        div.card {
            h2 { (icon("services")) "Outside services" span.aside { "requests the tools sent, " (sc.period_label()) } }
            p.muted style="margin:-6px 0 12px;font-size:13px" {
                "Each tool call can send several requests, to one or more services; a result served from this server's "
                "caches sends none. Watch runs count for the account that owns the watch. Quotas are the services' own, "
                "for the whole server, as their last answer gave them."
            }
            div.scroll { table.num {
                thead { tr { th { "Service" } th.r { "Calls" } th.r { "Requests" } th.r { "Failed" } th.r { "Received" } th { "Quota" } th { "Last request" } } }
                tbody {
                    @for (svc, st) in &d.states {
                        @let r = rows.iter().find(|r| r.key == svc.id);
                        tr {
                            td { (st.dot()) " " a href=(sc.href(Tab::Services, Some(svc.id), None)) { (short_name(svc)) } }
                            td.r { (r.map_or(0, |r| r.calls)) }
                            td.r { (r.map_or(0, |r| r.requests)) }
                            td.r { @match r.map_or(0, |r| r.failures) { 0 => span.muted { "0" }, n => span.warn { (n) } } }
                            td.r { (fmt_bytes(r.map_or(0, |r| r.bytes))) }
                            td { (quota_short(svc, &d.quotas)) }
                            td.muted { (r.map(|r| ago(r.last_ts)).unwrap_or_else(|| "—".into())) }
                        }
                    }
                }
            }}
        }
    }
}

/// One service's detail: its quota, chart and breakdowns.
fn service_view(
    d: &StatsPage,
    svc: &'static ExternalService,
    series: &[DayPoint],
    total: Option<&ServiceRow>,
    by_tool: &[ServiceRow],
    by_owner: &[ServiceRow],
    recent: &[ServiceUseRow],
) -> Markup {
    let sc = &d.scope;
    let st = d.states.iter().find(|x| std::ptr::eq(x.0, svc)).map(|x| x.1);
    html! {
        div.head style="margin-bottom:14px" {
            div {
                a.back href=(sc.href(Tab::Services, None, None)) { (icon("back")) "Services" }
                h1 { (icon("services")) (svc.name) @if let Some(st) = st { (st.badge()) } }
                p.sub style="margin:0" { "Operated by " (svc.operator) "." }
            }
            @if sc.admin { a.btn href=(format!("/admin/services#{}", service_anchor(svc))) { (icon("settings")) "Configure" } }
        }
        div.strip {
            div.stat { div.l { (icon("calls")) "Calls" } div.v { (total.map_or(0, |t| t.calls)) } div.h { "that sent requests" } }
            div.stat { div.l { (icon("services")) "Requests" } div.v { (total.map_or(0, |t| t.requests)) }
                div.h { (total.map_or(0, |t| t.failures)) " failed" } }
            div.stat { div.l { (icon("data")) "Received" } div.v { (fmt_bytes(total.map_or(0, |t| t.bytes))) } div.h { "answers read" } }
        }
        div.grid.g2 style="margin-top:20px" {
            (quota_card(svc, &d.quotas))
            div.card {
                h2 { (icon("chart")) "Requests per day" span.aside { "last " (CHART_DAYS) " days" } }
                (bar_chart_of(series, "requests"))
            }
        }
        div.grid.g2 style="margin-top:20px" {
            div.card {
                h2 { (icon("tool")) "By tool" }
                (service_rows_table(sc, by_tool, Column::Tool, None, usize::MAX))
            }
            @if let Some(g) = sc.owner_group() {
                div.card {
                    h2 { (icon(if g == crate::db::Group::Account { "users" } else { "key" }))
                        @if g == crate::db::Group::Account { "By account" } @else { "By token" } }
                    (service_rows_table(sc, by_owner, Column::Owner(g), None, usize::MAX))
                }
            }
        }
        div.card style="margin-top:20px" {
            h2 { (icon("terminal")) "Recent requests" span.aside { "one line per call" } }
            (recent_service_log(sc, recent))
        }
    }
}

/// The Tools tab's content.
fn tools_tab(d: &StatsPage, rows: &[GroupRow]) -> Markup {
    let sc = &d.scope;
    html! {
        div.card {
            h2 { (icon("tool")) "Tools" span.aside { "calls, " (sc.period_label()) } }
            p.muted style="margin:-6px 0 12px;font-size:13px" {
                "Calls are counted by outcome: answered (with or without an error) or refused before running "
                "(a permission or a limit). Data is what the daily data limits count. Tools not called in the period are not listed."
            }
            (tool_rows_table(sc, rows, usize::MAX))
        }
    }
}

/// One tool's detail: its chart and breakdowns.
fn tool_view(
    d: &StatsPage,
    name: &str,
    t: &UsageSummary,
    series: &[DayPoint],
    by_service: &[ServiceRow],
    by_owner: &[GroupRow],
    recent: &[UsageRow],
) -> Markup {
    let sc = &d.scope;
    let def = tools::find_any(name);
    html! {
        div.head style="margin-bottom:14px" {
            div {
                a.back href=(sc.href(Tab::Tools, None, None)) { (icon("back")) "Tools" }
                h1 { (icon("tool")) span.mono { (name) } }
                @if let Some(def) = def { p.sub style="margin:0" { (def.title) } }
            }
            @if sc.admin && def.is_some() { a.btn href=(format!("/admin/tools/{name}")) { (icon("settings")) "Configure" } }
        }
        div.strip {
            div.stat { div.l { (icon("calls")) "Calls" } div.v { (t.requests) } div.h { (t.errors) @if t.errors == 1 { " error" } @else { " errors" } } }
            div.stat { div.l { (icon("refused")) "Refused" } div.v.warn[t.refused > 0] { (t.refused) } div.h { "permission or limit" } }
            div.stat { div.l { (icon("data")) "Data" } div.v { (fmt_bytes(t.bytes)) } div.h { "counted by the data limits" } }
        }
        div.grid.g2 style="margin-top:20px" {
            div.card {
                h2 { (icon("chart")) "Calls per day" span.aside { "last " (CHART_DAYS) " days" } }
                (bar_chart(series))
            }
            div.card {
                h2 { (icon("services")) "Outside services it reached" }
                @if def.is_some_and(|d| d.external_services().is_empty()) {
                    p.muted { "Answered on this server: it sends nothing outside." }
                } @else {
                    (service_rows_table(sc, by_service, Column::Service, Some(&d.quotas), usize::MAX))
                }
            }
        }
        @if let Some(g) = sc.owner_group() {
            div.card style="margin-top:20px" {
                h2 { (icon(if g == crate::db::Group::Account { "users" } else { "key" }))
                    @if g == crate::db::Group::Account { "By account" } @else { "By token" } }
                (owner_table(sc, by_owner))
            }
        }
        div.card style="margin-top:20px" {
            h2 { (icon("terminal")) "Recent calls" }
            (recent_log(sc, recent))
        }
    }
}

/// What the first column of a table of service requests shows.
#[derive(Clone, Copy, PartialEq)]
enum Column {
    /// The outside service.
    Service,
    /// The tool.
    Tool,
    /// The account or token, by the grouping.
    Owner(crate::db::Group),
}

/// Requests grouped by service, tool or owner, at most `max` rows; with `quotas`, a column says
/// what each service has left.
fn service_rows_table(
    sc: &Scope,
    rows: &[ServiceRow],
    col: Column,
    quotas: Option<&Quotas>,
    max: usize,
) -> Markup {
    html! {
        @if rows.is_empty() {
            p.muted { "No requests to outside services in this period." }
        } @else {
            div.scroll { table.num {
                thead { tr {
                    th { @match col { Column::Service => "Service", Column::Tool => "Tool",
                        Column::Owner(crate::db::Group::Account) => "Account", Column::Owner(_) => "Token" } }
                    th.r { "Calls" } th.r { "Requests" } th.r { "Failed" } th.r { "Received" }
                    @if quotas.is_some() { th { "Quota" } }
                }}
                tbody { @for r in rows.iter().take(max) { tr {
                    td { @match col {
                        Column::Service => {
                            @match crate::tools::EXTERNAL_SERVICES.iter().find(|s| s.id == r.key) {
                                Some(svc) => a href=(sc.href(Tab::Services, Some(svc.id), None)) { (short_name(svc)) },
                                None => span.mono { (r.key) },
                            }
                        }
                        Column::Tool => { (tool_stats_link(sc, &r.key)) }
                        Column::Owner(g) => { (owner_link(sc, g, &r.key, &r.label, r.user_id)) }
                    }}
                    td.r { (r.calls) } td.r { (r.requests) }
                    td.r { @match r.failures { 0 => span.muted { "0" }, n => span.warn { (n) } } }
                    td.r { (fmt_bytes(r.bytes)) }
                    @if let Some(q) = quotas {
                        td { @if let Some(svc) = crate::tools::EXTERNAL_SERVICES.iter().find(|s| s.id == r.key) { (quota_short(svc, q)) } }
                    }
                }}}
            }}
            @if rows.len() > max { p.muted style="margin:6px 0 0;font-size:13px" { (rows.len() - max) " more" } }
        }
    }
}

/// Calls grouped by tool, at most `max` rows (and then without the mean duration and the last
/// call, for a half-width card).
fn tool_rows_table(sc: &Scope, rows: &[GroupRow], max: usize) -> Markup {
    let full = max == usize::MAX;
    html! {
        @if rows.is_empty() { p.muted { "No calls in this period." } } @else {
            div.scroll { table.num {
                thead { tr { th { "Tool" } th.r { "Calls" } th.r { "Errors" } th.r { "Refused" } th.r { "Data" } @if full { th.r { "Mean" } th { "Last" } } } }
                tbody { @for r in rows.iter().take(max) { tr {
                    td.mono { (tool_stats_link(sc, &r.key)) }
                    td.r { (r.summary.requests) }
                    td.r { @match r.summary.errors { 0 => span.muted { "0" }, n => span.warn { (n) } } }
                    td.r { @match r.summary.refused { 0 => span.muted { "0" }, n => span.warn { (n) } } }
                    td.r { (fmt_bytes(r.summary.bytes)) }
                    @if full {
                        td.r.muted { (r.avg_ms) " ms" }
                        td.muted title=(fmt_ts(r.last_ts)) { (ago(r.last_ts)) }
                    }
                }}}
            }}
            @if rows.len() > max { p.muted style="margin:6px 0 0;font-size:13px" { (rows.len() - max) " more" } }
        }
    }
}

/// Calls grouped by account or token.
fn owner_table(sc: &Scope, rows: &[GroupRow]) -> Markup {
    let g = sc.owner_group().unwrap_or(crate::db::Group::Account);
    html! {
        @if rows.is_empty() { p.muted { "No calls in this period." } } @else {
            div.scroll { table.num {
                thead { tr { th { @if g == crate::db::Group::Account { "Account" } @else { "Token" } }
                    th.r { "Calls" } th.r { "Errors" } th.r { "Refused" } th.r { "Data" } th.r { "Mean" } th { "Last" } } }
                tbody { @for r in rows { tr {
                    td { (owner_link(sc, g, &r.key, &r.label, r.user_id)) }
                    td.r { (r.summary.requests) }
                    td.r { (r.summary.errors) }
                    td.r { (r.summary.refused) }
                    td.r { (fmt_bytes(r.summary.bytes)) }
                    td.r.muted { (r.avg_ms) " ms" }
                    td.muted title=(fmt_ts(r.last_ts)) { (ago(r.last_ts)) }
                }}}
            }}
        }
    }
}

/// A link that narrows the current view to an account or a token (`key`: its id, or
/// `none-<account>` for the calls without a token, which cannot be chosen).
fn owner_link(
    sc: &Scope,
    g: crate::db::Group,
    key: &str,
    label: &str,
    user_id: Option<i64>,
) -> Markup {
    let id = key.parse::<i64>().ok();
    html! {
        @match (g, id) {
            (crate::db::Group::Account, Some(u)) => a href=(sc.href_owner(Some(u), None)) { (label) },
            (crate::db::Group::Token, Some(t)) => a href=(sc.href_owner(user_id, Some(t))) { (label) },
            _ => span.muted { (label) },
        }
    }
}

/// A tool's name, linking to its detail.
fn tool_stats_link(sc: &Scope, name: &str) -> Markup {
    html! { a.mono href=(sc.href(Tab::Tools, None, Some(name))) { (name) } }
}

/// Recent calls as compact log lines.
fn recent_log(sc: &Scope, rows: &[UsageRow]) -> Markup {
    html! {
        @if rows.is_empty() { p.muted { "No calls in this period." } } @else {
            div.log { @for r in rows { div {
                span.t title=(fmt_ts(r.ts)) { (clock(r.ts)) }
                "  " span class=(r.outcome) { (format!("{:<7}", r.outcome)) } " " a href=(sc.href(Tab::Tools, None, Some(&r.tool))) { (r.tool) } "  "
                span.t { @if sc.admin && sc.user.is_none() { (r.user_name) " · " } (fmt_bytes(r.bytes)) " · " (r.duration_ms) " ms" @if let Some(d) = &r.detail { " · " (d) } }
            }}}
        }
    }
}

/// A table of the latest calls that used a service.
fn recent_service_log(sc: &Scope, rows: &[ServiceUseRow]) -> Markup {
    html! {
        @if rows.is_empty() { p.muted { "No requests in this period." } } @else {
            div.log { @for r in rows { div {
                span.t title=(fmt_ts(r.ts)) { (clock(r.ts)) }
                "  " a href=(sc.href(Tab::Tools, None, Some(&r.tool))) { (r.tool) } "  "
                (r.usage.requests) @if r.usage.requests == 1 { " request" } @else { " requests" }
                @if r.usage.failures > 0 { ", " span.error { (r.usage.failures) " failed" } }
                "  " span.t {
                    @if sc.admin && sc.user.is_none() { (r.user_name) " · " }
                    @if sc.token.is_none() { (r.token_name.as_deref().unwrap_or("no token")) " · " }
                    (fmt_bytes(r.usage.bytes))
                }
            }}}
        }
    }
}

/// `ts` as "MM-DD HH:MM:SS" (UTC).
fn clock(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

/// A service's quota in a few words, for the tables.
fn quota_short(svc: &ExternalService, q: &Quotas) -> Markup {
    use crate::tools::{BRAVE, CORE, EPO_OPS, OPENALEX};
    html! {
        @if svc.id == EPO_OPS.id {
            @match (q.ops.week_used, q.ops.hour_used) {
                (Some(w), _) => { span title="Used this week, of the free weekly allowance" { (fmt_bytes(w)) " / 4 GB week" } (meter(w, Some(OPS_WEEKLY))) }
                (None, Some(h)) => { (fmt_bytes(h)) " this hour" }
                _ => span.muted { "not known yet" },
            }
        } @else if svc.id == OPENALEX.id {
            @match &q.openalex {
                Some(b) => { "$" (format!("{:.2}", b.left_usd)) " of $" (format!("{:.2}", b.of_usd)) " left"
                    (meter(((b.of_usd - b.left_usd) * 1000.0) as i64, Some((b.of_usd * 1000.0) as i64))) }
                None => span.muted { "not known yet" },
            }
        } @else if svc.id == CORE.id {
            @match &q.core {
                Some(l) => { (l.remaining) " of " (l.of) " tokens left" (meter((l.of - l.remaining.min(l.of)) as i64, Some(l.of as i64))) }
                None => span.muted { "not known yet" },
            }
        } @else if svc.id == BRAVE.id {
            @match q.brave.as_ref().map(|l| (l.month_left, l.month_of)) {
                Some((Some(left), Some(of))) => { (left) " of " (of) " left this month" (meter((of - left.min(of)) as i64, Some(of as i64))) }
                Some((Some(left), None)) => { (left) " left this month" }
                Some(_) => span.muted { "no monthly quota" },
                None => span.muted { "not known yet" },
            }
        } @else {
            span.muted title="This service reports no quota" { "—" }
        }
    }
}

/// A service's quota in full, for its view.
fn quota_card(svc: &ExternalService, q: &Quotas) -> Markup {
    use crate::tools::{BRAVE, CORE, EPO_OPS, OPENALEX};
    html! {
        div.card {
            @if svc.id == EPO_OPS.id { (ops_fair_use(q)) }
            @else {
                h2 { (icon("server")) "Quota" span.aside { "the whole server" } }
                @if svc.id == OPENALEX.id {
                    @match &q.openalex {
                        Some(b) => {
                            p { "Daily budget: " strong { "$" (format!("{:.3}", b.left_usd)) } " left of $" (format!("{:.2}", b.of_usd)) }
                            (meter(((b.of_usd - b.left_usd) * 1000.0) as i64, Some((b.of_usd * 1000.0) as i64)))
                            div.facts { span { "seen " (ago(b.seen_at)) } span { "resets " (fmt_ts(b.resets_at)) } }
                        }
                        None => p.muted { "OpenAlex gives its budget with each answer: it shows after the next search." },
                    }
                } @else if svc.id == CORE.id {
                    @match &q.core {
                        Some(l) => {
                            p { "Rate limit: " strong { (l.remaining) } " of " (l.of) " tokens left in the current window" }
                            (meter((l.of - l.remaining.min(l.of)) as i64, Some(l.of as i64)))
                            div.facts { span { "seen " (ago(l.seen_at)) }
                                @if let Some(t) = l.retry_after { span.warn { "refused until " (fmt_ts(t)) } } }
                            p.muted style="margin:10px 0 0;font-size:13px" { "A simple search costs 1 token, a complex one 3 to 5." }
                        }
                        None => p.muted { "CORE gives its rate limit with each answer: it shows after the next search." },
                    }
                } @else if svc.id == BRAVE.id {
                    @match &q.brave {
                        Some(l) => {
                            @match (l.month_left, l.month_of) {
                                (Some(left), Some(of)) => {
                                    p { "Monthly quota: " strong { (left) } " of " (of) " requests left" }
                                    (meter((of - left.min(of)) as i64, Some(of as i64)))
                                }
                                (Some(left), None) => p { strong { (left) } " requests left this month" },
                                _ => p { "No monthly quota on this plan." },
                            }
                            div.facts { span { "seen " (ago(l.seen_at)) }
                                @if let Some(r) = l.month_resets_in { span { "resets " (fmt_ts(l.seen_at + r)) } } }
                        }
                        None => p.muted { "Brave gives its quotas with each answer: they show after the next search." },
                    }
                } @else {
                    p.muted { "This service reports no quota. Its use is limited by the accounts' and tokens' own limits." }
                }
            }
        }
    }
}

/// OPS's fair-use signals: the per-service traffic lights, suspensions, rejections and quotas.
fn ops_fair_use(q: &Quotas) -> Markup {
    let ops = &q.ops;
    let now = crate::db::now();
    html! {
        h2 { (icon("server")) "Fair use"
            @if let Some(t) = &ops.throttling { span.aside { (t.state) " · " (ops.throttling_at.map(ago).unwrap_or_default()) } }
        }
        @if !q.ops_configured { p.warn { "The credentials are not set: the tools that need OPS fail." } }
        @match &ops.throttling {
            Some(t) => {
                div.svc {
                    @for l in &t.services {
                        span.n { span class={ "dot " (l.color) } {} (l.name) }
                        span.c { (l.color) }
                        span.lim title="requests per minute OPS allows now" { (l.limit) "/min" }
                    }
                }
            }
            None => p.muted { "No answer from OPS since the server started: its per-service limits show after the first request." }
        }
        @for (svc, until) in &ops.suspended_until {
            @if *until > now { div style="margin-top:12px" { (flash_box(false, html! { "OPS suspended '" (svc) "' for " (until - now) " s more." })) } }
        }
        @if let Some((ts, r)) = &ops.last_rejection { div style="margin-top:12px" { (flash_box(false, html! { "Quota rejection " (ago(*ts)) ": " (r) })) } }
        @if let Some(h) = ops.hour_used {
            div style="margin-top:14px" {
                span.muted { "hourly quota " } strong { (fmt_bytes(h)) } span.muted { " / ≈450 MB" }
                (meter(h, Some(OPS_HOURLY)))
            }
        }
        @if let Some(w) = ops.week_used {
            div style="margin-top:10px" {
                span.muted { "weekly quota " } strong { (fmt_bytes(w)) } span.muted { " / 4 GB free" }
                (meter(w, Some(OPS_WEEKLY)))
            }
        }
        div.facts {
            @if let Some(w) = ops.paying_week_used { span { "paid week " strong { (fmt_bytes(w)) } } }
            span {
                @match ops.counted_since { Some(t) => { "since reset " (ago(t)) " " }, None => "since start " }
                strong { (ops.requests) } " requests, " strong { (fmt_bytes(ops.bytes as i64)) }
            }
            span { "paced at " strong { (format!("{:.0}%", crate::ops::PACE_SHARE * 100.0)) } " of limits" }
        }
        p.muted style="margin:10px 0 0;font-size:13px" { "Quotas are for the whole server: OPS counts every account's requests together." }
        @if let Some((ts, e)) = &ops.last_error { p.muted style="margin:8px 0 0;font-size:13px" { "Last OPS error (" (ago(*ts)) "): " (e) } }
    }
}
