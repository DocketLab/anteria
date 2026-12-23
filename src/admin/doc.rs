//! `GET /doc`: the server's own documentation, readable without signing in, and `GET /doc/<name>`,
//! each built-in guide (the `anteria://guides/<name>` resources) rendered from its Markdown.
//!
//! The tool, prompt and resource reference is generated from the same catalogues the MCP
//! endpoint lists (`tools`, `prompts`, `guides`), so it cannot drift from what clients see; the
//! figures in the text (response limits, cache, pacing) are this server's current ones. The pages
//! show no account, key or usage data, and nothing an admin sets in the Settings page.
//!
//! The pages have their own style sheet (light and dark, following the system unless the reader
//! picks one) and load nothing from elsewhere, so they work on a server without internet access.
//! The small script only adds conveniences: theme switch, copy buttons, sidebar filter and
//! highlighting, the mobile menu. Without it, the pages read the same.

use super::views::{self, param_type, pre_escaped};
use crate::ops::{self, Service};
use crate::prompts::{self, PromptDef};
use crate::skills;
use crate::tools::{self, Sends, ToolDef};
use crate::{guides, portfolio, watch, AppState};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};
use maud::{html, Html as Markup, DOCTYPE};
use std::sync::Arc;

/// The style sheet of `/doc` and the guide pages (light and dark themes).
const CSS: &str = r#"
:root{
  --bg:#ffffff;--bg-soft:#f7f8fa;--surface:#ffffff;--surface-2:#f3f5f8;--border:#e5e8ee;--border-strong:#d3d8e0;
  --text:#121721;--text-2:#3b4452;--muted:#667085;--accent:#2563eb;--accent-soft:rgba(37,99,235,.08);--accent-line:rgba(37,99,235,.28);
  --code-bg:#f4f6f9;--code-text:#1f2937;--pre-bg:#0f1520;--pre-text:#dce3ee;--pre-muted:#8391a7;
  --ok:#0f8a5f;--ok-soft:rgba(15,138,95,.09);--warn:#b45309;--warn-soft:rgba(180,83,9,.09);--hot:#c2410c;--hot-soft:rgba(194,65,12,.09);
  --bad:#c0362c;--bad-soft:rgba(192,54,44,.08);--local:#7c3aed;--local-soft:rgba(124,58,237,.09);
  --shadow:0 1px 2px rgba(16,24,40,.04),0 1px 3px rgba(16,24,40,.06);--shadow-lg:0 12px 32px -12px rgba(16,24,40,.18);
  --sans:-apple-system,BlinkMacSystemFont,"Segoe UI Variable Text","Segoe UI",Inter,Roboto,"Helvetica Neue",Arial,sans-serif;
  --mono:ui-monospace,"SF Mono","JetBrains Mono","Cascadia Code",Menlo,Consolas,monospace;
  --top:60px;color-scheme:light
}
@media (prefers-color-scheme:dark){:root:not([data-theme="light"]){
  --bg:#0b0e14;--bg-soft:#0f131a;--surface:#11161e;--surface-2:#161c26;--border:#1f2733;--border-strong:#2b3544;
  --text:#e8ecf2;--text-2:#c3cad6;--muted:#8b96a8;--accent:#7cb8ff;--accent-soft:rgba(124,184,255,.10);--accent-line:rgba(124,184,255,.32);
  --code-bg:#171e29;--code-text:#dbe3ef;--pre-bg:#0a0d13;--pre-text:#dce3ee;--pre-muted:#7c8aa0;
  --ok:#4ccf98;--ok-soft:rgba(76,207,152,.10);--warn:#f2b84b;--warn-soft:rgba(242,184,75,.10);--hot:#ff9a62;--hot-soft:rgba(255,154,98,.10);
  --bad:#ff8a80;--bad-soft:rgba(255,138,128,.09);--local:#b69cff;--local-soft:rgba(182,156,255,.10);
  --shadow:0 1px 2px rgba(0,0,0,.3);--shadow-lg:0 16px 40px -12px rgba(0,0,0,.6);color-scheme:dark}}
:root[data-theme="dark"]{
  --bg:#0b0e14;--bg-soft:#0f131a;--surface:#11161e;--surface-2:#161c26;--border:#1f2733;--border-strong:#2b3544;
  --text:#e8ecf2;--text-2:#c3cad6;--muted:#8b96a8;--accent:#7cb8ff;--accent-soft:rgba(124,184,255,.10);--accent-line:rgba(124,184,255,.32);
  --code-bg:#171e29;--code-text:#dbe3ef;--pre-bg:#0a0d13;--pre-text:#dce3ee;--pre-muted:#7c8aa0;
  --ok:#4ccf98;--ok-soft:rgba(76,207,152,.10);--warn:#f2b84b;--warn-soft:rgba(242,184,75,.10);--hot:#ff9a62;--hot-soft:rgba(255,154,98,.10);
  --bad:#ff8a80;--bad-soft:rgba(255,138,128,.09);--local:#b69cff;--local-soft:rgba(182,156,255,.10);
  --shadow:0 1px 2px rgba(0,0,0,.3);--shadow-lg:0 16px 40px -12px rgba(0,0,0,.6);color-scheme:dark}
*{box-sizing:border-box}
html{background:var(--bg);scroll-padding-top:calc(var(--top) + 20px);-webkit-text-size-adjust:100%}
@media (prefers-reduced-motion:no-preference){html{scroll-behavior:smooth}}
body{margin:0;background:var(--bg);color:var(--text);font:15.5px/1.7 var(--sans);-webkit-font-smoothing:antialiased;text-rendering:optimizeLegibility}
a{color:var(--accent);text-decoration:none}a:hover{text-decoration:underline;text-underline-offset:3px}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px;border-radius:6px}
svg.i{width:16px;height:16px;flex:none;fill:none;stroke:currentColor;stroke-width:1.8;stroke-linecap:round;stroke-linejoin:round}
code,kbd,pre{font-family:var(--mono)}
.skip{position:absolute;left:-9999px}.skip:focus{left:16px;top:12px;z-index:100;background:var(--surface);padding:8px 12px;border-radius:8px}

/* top bar */
.topbar{position:sticky;top:0;z-index:40;height:var(--top);background:color-mix(in srgb,var(--bg) 82%,transparent);backdrop-filter:saturate(1.6) blur(14px);-webkit-backdrop-filter:saturate(1.6) blur(14px);border-bottom:1px solid var(--border)}
.topbar .in{max-width:1440px;height:100%;margin:0 auto;padding:0 24px;display:flex;align-items:center;gap:14px}
.logo{display:flex;align-items:center;gap:10px;color:var(--text);font-weight:650;letter-spacing:-.01em;font-size:15.5px}.logo:hover{text-decoration:none}
.logo .mark{display:block}.logo .mark.dark{display:none}
:root[data-theme="dark"] .logo .mark.light{display:none}:root[data-theme="dark"] .logo .mark.dark{display:block}
@media (prefers-color-scheme:dark){:root:not([data-theme="light"]) .logo .mark.light{display:none}:root:not([data-theme="light"]) .logo .mark.dark{display:block}}
.crumb{color:var(--muted);font-size:14px;display:flex;align-items:center;gap:10px}.crumb::before{content:"";width:1px;height:18px;background:var(--border-strong)}
.topbar .sp{flex:1}
.tlink{display:inline-flex;align-items:center;gap:7px;height:34px;padding:0 12px;border-radius:8px;color:var(--text-2);font-size:14px;font-weight:500}
.tlink:hover{background:var(--surface-2);color:var(--text);text-decoration:none}
.ibtn{display:inline-grid;place-items:center;width:36px;height:36px;border-radius:8px;border:1px solid var(--border);background:var(--surface);color:var(--text-2);cursor:pointer}
.ibtn:hover{color:var(--text);border-color:var(--border-strong)}
.ibtn .moon{display:none}
:root[data-theme="dark"] .ibtn .sun{display:none}:root[data-theme="dark"] .ibtn .moon{display:block}
@media (prefers-color-scheme:dark){:root:not([data-theme="light"]) .ibtn .sun{display:none}:root:not([data-theme="light"]) .ibtn .moon{display:block}}
.menu{display:none}

/* shell */
.shell{max-width:1440px;margin:0 auto;display:grid;grid-template-columns:272px minmax(0,1fr);gap:0}
.side{position:sticky;top:var(--top);height:calc(100vh - var(--top));overflow-y:auto;padding:24px 16px 40px 24px;border-right:1px solid var(--border);font-size:14px;scrollbar-width:thin}
.filter{position:relative;margin:0 0 18px}.filter svg{position:absolute;left:10px;top:50%;transform:translateY(-50%);color:var(--muted)}
.filter input{width:100%;height:36px;padding:0 10px 0 32px;border:1px solid var(--border);border-radius:8px;background:var(--bg-soft);color:var(--text);font:inherit;font-size:13.5px}
.filter input:focus{outline:none;border-color:var(--accent);box-shadow:0 0 0 3px var(--accent-soft)}
.side .grp{margin:18px 0 6px;padding:0 10px;font-size:11.5px;font-weight:650;letter-spacing:.06em;text-transform:uppercase;color:var(--muted)}
.side .grp:first-of-type{margin-top:4px}
.side a{display:block;padding:5px 10px;border-radius:7px;color:var(--text-2);line-height:1.45}
.side a:hover{background:var(--surface-2);color:var(--text);text-decoration:none}
.side a.on{background:var(--accent-soft);color:var(--accent);font-weight:550}
.side a.t{font:13px/1.5 var(--mono);padding-left:20px;color:var(--muted)}.side a.t.on{color:var(--accent)}
.side .sub{margin:8px 0 2px;padding:0 10px 0 20px;font-size:12px;color:var(--muted);font-weight:550}
.content{min-width:0;padding:48px 56px 96px}
.prose{max-width:820px;margin:0 auto}

/* typography */
.prose h1{font-size:40px;line-height:1.15;letter-spacing:-.025em;font-weight:700;margin:0 0 14px}
.prose h2{font-size:26px;line-height:1.3;letter-spacing:-.018em;font-weight:680;margin:72px 0 14px;padding-top:4px}
.prose h3{font-size:18.5px;line-height:1.4;letter-spacing:-.01em;font-weight:650;margin:40px 0 10px}
.prose h4{font-size:13px;letter-spacing:.06em;text-transform:uppercase;color:var(--muted);font-weight:650;margin:22px 0 10px}
.prose p{margin:0 0 16px;color:var(--text-2)}.prose li{color:var(--text-2)}
.prose strong{color:var(--text);font-weight:620}
.prose ul,.prose ol{margin:0 0 18px;padding-left:22px}.prose li{margin:6px 0}.prose li::marker{color:var(--muted)}
.prose :not(pre)>code{font-size:.86em;background:var(--code-bg);color:var(--code-text);border:1px solid var(--border);border-radius:5px;padding:.1em .38em;overflow-wrap:anywhere}
.prose a code{color:var(--accent);border-color:var(--accent-line)}
.prose hr{border:0;border-top:1px solid var(--border);margin:32px 0}
.anchor{position:relative}.anchor .hash{position:absolute;left:-1.1em;top:0;padding-right:.3em;color:var(--muted);opacity:0;font-weight:400}
.anchor:hover .hash{opacity:1;text-decoration:none}
.eyebrow{display:inline-flex;align-items:center;gap:8px;font-size:13px;font-weight:600;color:var(--accent);margin-bottom:14px;letter-spacing:.01em}
.eyebrow .dot{width:6px;height:6px;border-radius:50%;background:var(--accent);box-shadow:0 0 0 4px var(--accent-soft)}
.lead{font-size:18.5px;line-height:1.65;color:var(--text-2);margin:0 0 28px;max-width:720px}
.prose .lead{color:var(--text-2)}
.section-intro{font-size:16.5px}

/* hero */
.stats{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:12px;margin:0 0 20px}
.stat{background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:14px 16px;box-shadow:var(--shadow)}
.stat .v{font-size:24px;font-weight:680;letter-spacing:-.02em;line-height:1.2;font-variant-numeric:tabular-nums;color:var(--text)}
.stat .v small{font-size:13px;font-weight:500;color:var(--muted);letter-spacing:0;margin-left:3px}
.stat .l{font-size:12.5px;color:var(--muted);margin-top:2px}
.endpoint{display:flex;align-items:center;gap:12px;background:var(--surface);border:1px solid var(--border);border-radius:12px;padding:8px 8px 8px 16px;box-shadow:var(--shadow)}
.endpoint .k{font-size:12px;font-weight:650;letter-spacing:.06em;text-transform:uppercase;color:var(--muted);white-space:nowrap}
.prose .endpoint code{flex:1;min-width:0;font-size:14px;color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;background:none;border:0;padding:0}
.btn{display:inline-flex;align-items:center;gap:7px;height:32px;padding:0 12px;border-radius:8px;border:1px solid var(--border);background:var(--surface-2);color:var(--text-2);font:500 13px var(--sans);cursor:pointer;white-space:nowrap}
.btn:hover{color:var(--text);border-color:var(--border-strong)}.btn.done{color:var(--ok);border-color:var(--ok)}

/* cards and grids */
.grid{display:grid;gap:14px;margin:0 0 20px}.g2{grid-template-columns:repeat(2,minmax(0,1fr))}
.card{background:var(--surface);border:1px solid var(--border);border-radius:14px;padding:20px 22px;box-shadow:var(--shadow);min-width:0}
.card h3,.card h4{margin-top:0}.card p:last-child,.card ul:last-child{margin-bottom:0}
.feature{display:flex;gap:14px;align-items:flex-start}
.feature .ic{flex:none;width:34px;height:34px;border-radius:9px;display:grid;place-items:center;background:var(--accent-soft);color:var(--accent)}
.feature .ic svg{width:17px;height:17px}
.feature .tt{font-weight:620;color:var(--text);margin:4px 0 4px;font-size:15px}
.prose .feature p{font-size:14.5px;margin:0;line-height:1.65}

/* code blocks */
.code{margin:0 0 20px;border-radius:12px;overflow:hidden;background:var(--pre-bg);border:1px solid var(--border);box-shadow:var(--shadow)}
.code .bar{display:flex;align-items:center;justify-content:space-between;padding:6px 8px 6px 14px;border-bottom:1px solid rgba(255,255,255,.07);color:var(--pre-muted);font:600 11.5px var(--sans);letter-spacing:.05em;text-transform:uppercase}
.code .bar .btn{height:26px;padding:0 9px;font-size:12px;background:transparent;border-color:rgba(255,255,255,.12);color:var(--pre-muted);text-transform:none;letter-spacing:0}
.code .bar .btn:hover{color:#fff;border-color:rgba(255,255,255,.3)}.code .bar .btn.done{color:#4ccf98;border-color:#4ccf98}
.code pre{margin:0;padding:14px 16px;overflow-x:auto;color:var(--pre-text);font-size:13px;line-height:1.7}

/* callouts */
.callout{display:flex;gap:12px;padding:14px 16px;border-radius:12px;border:1px solid var(--accent-line);background:var(--accent-soft);margin:18px 0 22px;font-size:14.5px}
.callout svg{color:var(--accent);margin-top:4px}.prose .callout p{margin:0}
.callout.tip{border-color:color-mix(in srgb,var(--ok) 35%,transparent);background:var(--ok-soft)}.callout.tip svg{color:var(--ok)}

/* tables */
.table{border:1px solid var(--border);border-radius:12px;overflow:hidden;overflow-x:auto;margin:0 0 22px;background:var(--surface);box-shadow:var(--shadow)}
.table table{width:100%;border-collapse:collapse;font-size:14px}
.table th{text-align:left;font-size:12px;font-weight:650;letter-spacing:.04em;text-transform:uppercase;color:var(--muted);background:var(--bg-soft);padding:10px 14px;border-bottom:1px solid var(--border);white-space:nowrap}
.table td{padding:11px 14px;border-top:1px solid var(--border);vertical-align:top;color:var(--text-2)}
.table tr:first-child td{border-top:0}.table td.n{white-space:nowrap;font-variant-numeric:tabular-nums}
.table td code{white-space:nowrap}.table td.wrap code{white-space:normal}

/* pills */
.pill{display:inline-flex;align-items:center;gap:6px;height:22px;padding:0 9px;border-radius:999px;font:600 11.5px/1 var(--sans);letter-spacing:.01em;white-space:nowrap;border:1px solid transparent;vertical-align:middle}
.pill::before{content:"";width:6px;height:6px;border-radius:50%;background:currentColor}
.pill.plain::before{display:none}
.p-search{color:var(--warn);background:var(--warn-soft);border-color:color-mix(in srgb,var(--warn) 30%,transparent)}
.p-inpadoc{color:var(--hot);background:var(--hot-soft);border-color:color-mix(in srgb,var(--hot) 28%,transparent)}
.p-retrieval,.p-images,.p-other,.p-ok{color:var(--ok);background:var(--ok-soft);border-color:color-mix(in srgb,var(--ok) 28%,transparent)}
.p-local{color:var(--local);background:var(--local-soft);border-color:color-mix(in srgb,var(--local) 28%,transparent)}
.p-bad{color:var(--bad);background:var(--bad-soft);border-color:color-mix(in srgb,var(--bad) 28%,transparent)}
.p-mute{color:var(--muted);background:var(--surface-2);border-color:var(--border)}
.chips{display:flex;flex-wrap:wrap;gap:6px}
.chip{display:inline-flex;align-items:center;height:24px;padding:0 8px;border-radius:6px;font:12.5px var(--mono);background:var(--surface-2);border:1px solid var(--border);color:var(--text-2)}
a.chip:hover{border-color:var(--accent-line);color:var(--accent);text-decoration:none}

/* diagram */
.diagram{margin:6px 0 22px;padding:18px;border:1px solid var(--border);border-radius:14px;background:radial-gradient(circle at 1px 1px,var(--border) 1px,transparent 0) 0 0/18px 18px,var(--bg-soft);overflow-x:auto}
.diagram svg{display:block;width:100%;min-width:640px;height:auto}
.diagram .bx{fill:var(--surface);stroke:var(--border-strong);stroke-width:1}
.diagram .bx.acc{stroke:var(--accent);stroke-width:1.5}
.diagram .srv{fill:var(--accent-soft);stroke:var(--accent-line);stroke-dasharray:4 4}
.diagram .row{fill:var(--surface-2);stroke:none}
.diagram .t{fill:var(--text);font:600 13px var(--sans)}.diagram .s{fill:var(--muted);font:11.5px var(--sans)}
.diagram .m{fill:var(--text-2);font:600 12px var(--mono)}.diagram .lbl{fill:var(--accent);font:650 11px var(--sans);letter-spacing:.08em}
.diagram .ln{stroke:var(--muted);stroke-width:1.3;fill:none}.diagram .ln.d{stroke-dasharray:4 4}
.diagram .ah{fill:var(--muted)}

/* steps */
.steps{list-style:none;padding:0;margin:8px 0 24px;counter-reset:s}
.prose .steps li{position:relative;padding:0 0 20px 52px;margin:0;counter-increment:s}
.steps li::before{content:counter(s);position:absolute;left:0;top:0;width:32px;height:32px;border-radius:50%;display:grid;place-items:center;background:var(--surface);border:1px solid var(--border-strong);color:var(--text);font:650 13px var(--sans);z-index:1}
.steps li::after{content:"";position:absolute;left:16px;top:32px;bottom:0;width:1px;background:var(--border)}
.steps li:last-child::after{display:none}.prose .steps li:last-child{padding-bottom:0}
.steps .h{display:flex;align-items:center;gap:10px;flex-wrap:wrap;margin:4px 0 2px}.steps .h b{color:var(--text);font-weight:620}
.prose .steps p{margin:0;font-size:14.5px}

/* buckets */
.buckets{display:grid;grid-template-columns:repeat(auto-fill,minmax(240px,1fr));gap:12px;margin:0 0 14px}
.bucket{background:var(--surface);border:1px solid var(--border);border-radius:14px;padding:16px 18px;box-shadow:var(--shadow);display:flex;flex-direction:column;gap:10px}
.bucket .top{display:flex;align-items:center;justify-content:space-between;gap:8px}
.bucket .name{font:650 14px var(--mono);color:var(--text)}
.bucket .v{font-size:28px;font-weight:700;letter-spacing:-.02em;line-height:1;color:var(--text);font-variant-numeric:tabular-nums}
.bucket .v small{font-size:13px;font-weight:500;color:var(--muted);margin-left:4px;letter-spacing:0}
.bucket .meta{font-size:12.5px;color:var(--muted)}
.meter{height:6px;border-radius:999px;background:var(--surface-2);overflow:hidden}.meter span{display:block;height:100%;border-radius:999px;background:currentColor}
.meter.p-search{color:var(--warn)}.meter.p-inpadoc{color:var(--hot)}.meter.p-ok{color:var(--ok)}.meter.p-local{color:var(--local)}

/* tool reference */
.tool{background:var(--surface);border:1px solid var(--border);border-radius:16px;margin:16px 0;box-shadow:var(--shadow);overflow:hidden}
.tool .hd{padding:18px 22px 14px;border-bottom:1px solid var(--border);display:flex;align-items:flex-start;gap:14px;justify-content:space-between;flex-wrap:wrap}
.prose .tool .hd h3{margin:0;font:650 17px/1.35 var(--mono);letter-spacing:-.01em}
.tool .hd h3 a{color:var(--text)}
.tool .hd .title{color:var(--muted);font-size:14px;margin-top:2px}
.tool .bd{padding:16px 22px 6px}
.prose .tool .bd>p{font-size:14.5px;line-height:1.72}
.tool .quota{display:flex;gap:10px;align-items:flex-start;margin:4px 0 16px;padding:10px 12px;border-radius:10px;background:var(--bg-soft);border:1px solid var(--border);font-size:13.5px;color:var(--text-2)}
.tool .quota svg{margin-top:3px;color:var(--muted)}
.params{border-top:1px solid var(--border);margin:0 -22px;padding:6px 22px 8px;background:var(--bg-soft)}
.prose .params h4{margin:12px 0 4px}
.param{display:grid;grid-template-columns:minmax(170px,230px) minmax(0,1fr);gap:4px 22px;padding:12px 0;border-top:1px solid var(--border)}
.params h4+.param{border-top:0}
.param .nm{display:flex;flex-direction:column;gap:5px;align-items:flex-start}
.prose .param .nm code{font:600 13.5px var(--mono);color:var(--text);background:none;border:0;padding:0}
.param .ty{font:12px var(--mono);color:var(--muted)}
.param .req{font:650 10.5px var(--sans);letter-spacing:.06em;text-transform:uppercase;color:var(--warn)}
.param .ds{font-size:14px;color:var(--text-2);line-height:1.65}
.param .cons{display:flex;flex-wrap:wrap;gap:6px;margin-top:7px}
.param .cons span{font:11.5px var(--mono);color:var(--muted);background:var(--surface);border:1px solid var(--border);border-radius:5px;padding:1px 6px}
.param .cons span b{color:var(--text-2);font-weight:600}
.noparams{font-size:14px;color:var(--muted);padding:12px 0}
.group-h{display:flex;align-items:center;gap:12px;margin:44px 0 6px}
.prose .group-h h3{margin:0;font-size:13px;letter-spacing:.07em;text-transform:uppercase;color:var(--muted)}.group-h::after{content:"";flex:1;height:1px;background:var(--border)}

/* prompts */
.prompt{display:flex;flex-direction:column;gap:12px}
.prompt .nm{font:600 12.5px var(--mono);color:var(--muted)}
.prose .prompt h3{margin:2px 0 0;font-size:16.5px}
.prose .prompt p{font-size:14px;margin:0}
.prompt .args{display:flex;flex-direction:column;gap:6px;font-size:13.5px;color:var(--text-2)}
.prompt .args code{margin-right:6px}
.prompt .lab{font-size:11.5px;font-weight:650;letter-spacing:.06em;text-transform:uppercase;color:var(--muted);margin-bottom:6px}

/* resource card */
a.res{display:flex;gap:16px;align-items:center;color:inherit}
a.res:hover{text-decoration:none;border-color:var(--accent-line)}
a.res .ic{width:42px;height:42px;border-radius:10px;display:grid;place-items:center;background:var(--accent-soft);color:var(--accent);flex:none}
a.res .go{margin-left:auto;color:var(--muted)}a.res:hover .go{color:var(--accent)}

/* screenshots */
.shot{margin:4px 0 24px;border:1px solid var(--border);border-radius:12px;overflow:hidden;background:var(--bg-soft);box-shadow:var(--shadow)}
.shot img{display:block;width:100%;height:auto;background:#0b0e14}
.prose .shot figcaption{padding:9px 14px;border-top:1px solid var(--border);font-size:13px;color:var(--muted);line-height:1.55}
.admin-pages{margin:0 0 22px}

.back{display:inline-flex;align-items:center;gap:6px;font-size:14px;margin-bottom:18px}
.foot{max-width:820px;margin:96px auto 0;padding-top:22px;border-top:1px solid var(--border);display:flex;justify-content:space-between;flex-wrap:wrap;gap:10px;font-size:13px;color:var(--muted)}

/* responsive */
@media (max-width:1100px){.content{padding:40px 32px 80px}}
@media (max-width:960px){
  .shell{grid-template-columns:minmax(0,1fr)}
  .menu{display:inline-grid}
  .side{position:fixed;z-index:50;top:var(--top);left:0;bottom:0;height:auto;width:min(300px,86vw);background:var(--bg);transform:translateX(-102%);transition:transform .2s ease;box-shadow:var(--shadow-lg)}
  body.nav-open .side{transform:none}
  body.nav-open::after{content:"";position:fixed;inset:var(--top) 0 0 0;background:rgba(0,0,0,.35);z-index:45}
  .crumb{display:none}
}
@media (max-width:720px){
  body{font-size:15px}
  .topbar .in{padding:0 16px;gap:8px}.tlink span{display:none}.tlink{padding:0 9px}
  .content{padding:28px 16px 64px}
  .prose h1{font-size:31px}.prose h2{font-size:22px;margin-top:56px}.lead{font-size:16.5px}
  .stats,.stats.s3{grid-template-columns:repeat(2,minmax(0,1fr))}
  .g2{grid-template-columns:minmax(0,1fr)}
  .param{grid-template-columns:minmax(0,1fr)}
  .tool .hd,.tool .bd{padding-left:16px;padding-right:16px}.params{margin:0 -16px;padding:6px 16px 8px}
  .endpoint{flex-wrap:wrap;padding:12px}.prose .endpoint code{flex-basis:100%;order:3;white-space:normal;overflow-wrap:anywhere}
  .anchor .hash{display:none}
}
.stats.s3{grid-template-columns:repeat(3,minmax(0,1fr))}
@media print{.topbar,.side,.btn,.filter{display:none!important}.shell{display:block}.content{padding:0}.tool,.card,.bucket{break-inside:avoid;box-shadow:none}}
"#;

/// Sets the theme before the first paint, so a reader who chose one sees no flash.
pub(crate) const HEAD_JS: &str = r#"try{var t=localStorage.getItem("ops-doc-theme");if(t==="light"||t==="dark")document.documentElement.dataset.theme=t}catch(e){}"#;

/// The script of `/doc` and the guide pages: theme switch, copy buttons, sidebar filter and
/// highlighting, the mobile menu. Everything works without it.
pub(crate) const JS: &str = r#"
(function(){
  var root=document.documentElement;
  var dark=function(){var t=root.dataset.theme;return t?t==="dark":matchMedia("(prefers-color-scheme: dark)").matches};
  var tb=document.getElementById("theme");
  if(tb)tb.addEventListener("click",function(){var n=dark()?"light":"dark";root.dataset.theme=n;try{localStorage.setItem("ops-doc-theme",n)}catch(e){}});
  document.querySelectorAll("[data-copy]").forEach(function(b){
    b.addEventListener("click",function(){
      var sel=b.getAttribute("data-copy"),el=sel?document.querySelector(sel):b.closest(".code").querySelector("pre");
      if(!el||!navigator.clipboard)return;
      navigator.clipboard.writeText(el.innerText).then(function(){var l=b.querySelector("span");b.classList.add("done");l.textContent="Copied";
        setTimeout(function(){b.classList.remove("done");l.textContent="Copy"},1400)});
    });
  });
  var menu=document.getElementById("menu");
  if(menu)menu.addEventListener("click",function(e){e.stopPropagation();var o=document.body.classList.toggle("nav-open");menu.setAttribute("aria-expanded",o)});
  document.addEventListener("click",function(e){if(document.body.classList.contains("nav-open")&&(!e.target.closest(".side")||e.target.closest("a")))document.body.classList.remove("nav-open")});
  var f=document.getElementById("filter");
  if(f)f.addEventListener("input",function(){
    var q=f.value.trim().toLowerCase();
    document.querySelectorAll(".side [data-g]").forEach(function(g){
      var any=false;g.querySelectorAll("a").forEach(function(a){var m=!q||a.textContent.toLowerCase().indexOf(q)>=0;a.style.display=m?"":"none";if(m)any=true});
      g.style.display=any?"":"none";
    });
  });
  var links={};document.querySelectorAll(".side a[href^='#']").forEach(function(a){links[a.getAttribute("href").slice(1)]=a});
  var spied=[].slice.call(document.querySelectorAll("[data-spy]"));
  if(spied.length){
    var current=null,side=document.querySelector(".side");
    var mark=function(id){if(id===current)return;current=id;for(var k in links)links[k].classList.toggle("on",k===id);
      var a=links[id];if(a&&side){var r=a.getBoundingClientRect(),sr=side.getBoundingClientRect();if(r.top<sr.top+60||r.bottom>sr.bottom-20)side.scrollTop+=r.top-sr.top-sr.height/3}};
    var pick=function(){var best=spied[0];for(var i=0;i<spied.length;i++){if(spied[i].getBoundingClientRect().top<140)best=spied[i];else break}mark(best.id)};
    var queued=false;addEventListener("scroll",function(){if(!queued){queued=true;requestAnimationFrame(function(){queued=false;pick()})}},{passive:true});pick();
  }
})();
"#;

/// Outline icons for these pages (24×24, stroke = currentColor).
fn ic(name: &str) -> Markup {
    let p = match name {
        "sun" => {
            r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>"#
        }
        "moon" => r#"<path d="M20 14.5A8 8 0 0 1 9.5 4 8 8 0 1 0 20 14.5z"/>"#,
        "menu" => r#"<path d="M4 7h16M4 12h16M4 17h16"/>"#,
        "search" => r#"<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>"#,
        "copy" => {
            r#"<rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15V5a2 2 0 0 1 2-2h10"/>"#
        }
        "gauge" => r#"<path d="M12 14l4-4"/><path d="M3.3 19a10 10 0 1 1 17.4 0"/>"#,
        "clock" => r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>"#,
        "reply" => r#"<path d="M9 14 4 9l5-5"/><path d="M4 9h10a6 6 0 0 1 6 6v5"/>"#,
        "users" => {
            r#"<circle cx="9" cy="8" r="4"/><path d="M2 21v-1a7 7 0 0 1 14 0v1"/><path d="M16 4.5a4 4 0 0 1 0 7"/><path d="M19 21v-1a6 6 0 0 0-3-5.2"/>"#
        }
        "pause" => r#"<circle cx="12" cy="12" r="9"/><path d="M10 9v6M14 9v6"/>"#,
        "stop" => {
            r#"<path d="M7.9 2h8.2L22 7.9v8.2L16.1 22H7.9L2 16.1V7.9z"/><path d="M12 8v5M12 16h.01"/>"#
        }
        "split" => r#"<path d="M3 12h6l3-6h9M12 18h9M9 12l3 6"/>"#,
        "scissors" => {
            r#"<circle cx="6" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M20 4 8.1 15.9M14.5 14.5 20 20M8.1 8.1 12 12"/>"#
        }
        "layers" => r#"<path d="m12 3 9 5-9 5-9-5z"/><path d="m3 13 9 5 9-5"/>"#,
        "briefcase" => {
            r#"<rect x="3" y="7" width="18" height="13" rx="2"/><path d="M9 7V5a2 2 0 0 1 2-2h2a2 2 0 0 1 2 2v2M3 13h18"/>"#
        }
        "info" => r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8h.01"/>"#,
        "bulb" => {
            r#"<path d="M9 18h6M10 21h4"/><path d="M12 3a6 6 0 0 0-3.5 10.9c.6.4 1 1.1 1 1.8V16h5v-.3c0-.7.4-1.4 1-1.8A6 6 0 0 0 12 3z"/>"#
        }
        "book" => {
            r#"<path d="M4 4.5A2.5 2.5 0 0 1 6.5 2H20v17H6.5A2.5 2.5 0 0 0 4 21.5z"/><path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/>"#
        }
        "arrow" => r#"<path d="M5 12h14M13 6l6 6-6 6"/>"#,
        "back" => r#"<path d="M19 12H5M11 18l-6-6 6-6"/>"#,
        "lock" => {
            r#"<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#
        }
        _ => "",
    };
    html! { svg.i viewBox="0 0 24 24" aria-hidden="true" { (pre_escaped(p)) } }
}

// ----- text helpers ----------------------------------------------------------------

/// `s` escaped for HTML, for text built outside `html!`.
fn escape(s: &str) -> String {
    // The escaping maud applies to every other value on the pages.
    html! { (s) }.into_string()
}

/// Whether `c` can be part of an identifier.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A tool description as HTML: 'quoted' identifiers and examples as code, and the names of
/// tools as links to their entries. Apostrophes inside words ("OPS's", "don't") are left alone:
/// a quote opens only after a non-word character and closes only before one.
fn rich(text: &str, tool_names: &[&str]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 64);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let prev_word = i > 0 && is_word(chars[i - 1]);
        if c == '\''
            && !prev_word
            && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != '\'')
        {
            let close = (i + 2..chars.len().min(i + 90)).find(|&j| {
                chars[j] == '\''
                    && chars.get(j + 1).is_none_or(|n| !is_word(*n))
                    && !chars[j - 1].is_whitespace()
            });
            if let Some(j) = close {
                let inner: String = chars[i + 1..j].iter().collect();
                out.push_str("<code>");
                out.push_str(&escape(&inner));
                out.push_str("</code>");
                i = j + 1;
                continue;
            }
        }
        if is_word(c) && !prev_word {
            let end = (i..chars.len()).find(|&j| !is_word(chars[j])).unwrap_or(chars.len());
            let word: String = chars[i..end].iter().collect();
            if word.contains('_') && tool_names.contains(&word.as_str()) {
                out.push_str(&format!("<a href=\"#tool-{word}\"><code>{word}</code></a>"));
            } else {
                out.push_str(&escape(&word));
            }
            i = end;
            continue;
        }
        out.push_str(&escape(&c.to_string()));
        i += 1;
    }
    // A guide a description points to, as a link to its page here.
    guides::catalog().iter().fold(out, |out, g| {
        out.replace(
            &format!(" {}", g.uri),
            &format!(" <a href=\"/doc/{}\"><code>{}</code></a>", g.name, g.uri),
        )
    })
}

/// Inline Markdown: `code`, **bold**, *emphasis* and `[links](url)`, the rest escaped.
fn md_inline(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '`' {
            if let Some(end) = rest[1..].find('`') {
                out.push_str(&format!("<code>{}</code>", escape(&rest[1..1 + end])));
                rest = &rest[end + 2..];
                continue;
            }
        } else if rest.starts_with("**") {
            if let Some(end) = rest[2..].find("**") {
                out.push_str(&format!("<strong>{}</strong>", md_inline(&rest[2..2 + end])));
                rest = &rest[end + 4..];
                continue;
            }
        } else if c == '*' && rest[1..].starts_with(|n: char| !n.is_whitespace() && n != '*') {
            if let Some(end) = rest[1..].find('*') {
                out.push_str(&format!("<em>{}</em>", md_inline(&rest[1..1 + end])));
                rest = &rest[end + 2..];
                continue;
            }
        } else if c == '[' {
            if let Some(mid) = rest.find("](") {
                if let Some(end) = rest[mid..].find(')') {
                    let url = &rest[mid + 2..mid + end];
                    if url.starts_with("http") || url.starts_with('/') || url.starts_with('#') {
                        out.push_str(&format!(
                            "<a href=\"{}\">{}</a>",
                            escape(url),
                            md_inline(&rest[1..mid])
                        ));
                        rest = &rest[mid + end + 1..];
                        continue;
                    }
                }
            }
        }
        out.push_str(&escape(&c.to_string()));
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// An anchor id from a heading: lower-case ASCII letters and digits, other runs made one `-`.
fn slug(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            o.push(c.to_ascii_lowercase());
        } else if !o.ends_with('-') && !o.is_empty() {
            o.push('-');
        }
    }
    o.trim_end_matches('-').to_string()
}

/// The text of an ordered-list line ("1. text"), `None` when `l` is not one.
fn ordered_item(l: &str) -> Option<&str> {
    let digits = l.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    // ASCII digits are one byte each, so `digits` is a character boundary.
    l[digits..].strip_prefix(". ")
}

/// A guide's Markdown as HTML: headings (with ids), paragraphs, lists, tables, fenced code and
/// rules; enough for the guides this server ships, not a general renderer. Returns the body
/// without its first `#` heading, that heading, and the `##` headings for a contents list.
pub(super) fn markdown(md: &str) -> (String, String, Vec<(String, String)>) {
    fn flush(para: &mut Vec<String>, out: &mut String) {
        if !para.is_empty() {
            out.push_str(&format!("<p>{}</p>\n", md_inline(&para.join(" "))));
            para.clear();
        }
    }
    fn cells(l: &str) -> Vec<String> {
        l.trim().trim_matches('|').split('|').map(|c| c.trim().to_string()).collect()
    }
    let mut out = String::new();
    let mut title = String::new();
    let mut toc = vec![];
    let lines: Vec<&str> = md.lines().collect();
    let mut para: Vec<String> = vec![];
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        if t.is_empty() {
            flush(&mut para, &mut out);
            i += 1;
        } else if t.starts_with("```") {
            flush(&mut para, &mut out);
            let mut code = vec![];
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1;
            out.push_str(&format!(
                "<div class=\"code\"><pre><code>{}</code></pre></div>\n",
                escape(&code.join("\n"))
            ));
        } else if t.starts_with('#') {
            flush(&mut para, &mut out);
            let level = t.chars().take_while(|c| *c == '#').count().min(4);
            let text = t[level..].trim();
            if level == 1 && title.is_empty() {
                title = text.to_string();
            } else {
                let id = slug(text);
                if level == 2 {
                    toc.push((id.clone(), text.to_string()));
                }
                out.push_str(&format!(
                    "<h{level} id=\"{id}\" class=\"anchor\" data-spy><a class=\"hash\" href=\"#{id}\" aria-hidden=\"true\">#</a>{}</h{level}>\n",
                    md_inline(text)
                ));
            }
            i += 1;
        } else if t == "---" {
            flush(&mut para, &mut out);
            out.push_str("<hr>\n");
            i += 1;
        } else if t.starts_with('|') {
            flush(&mut para, &mut out);
            let head = cells(t);
            i += 1;
            if lines.get(i).is_some_and(|l| {
                l.trim_start().starts_with("|-") || l.trim_start().starts_with("| -")
            }) {
                i += 1;
            }
            out.push_str("<div class=\"table\"><table><thead><tr>");
            for h in &head {
                out.push_str(&format!("<th>{}</th>", md_inline(h)));
            }
            out.push_str("</tr></thead><tbody>");
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                out.push_str("<tr>");
                for c in cells(lines[i]) {
                    out.push_str(&format!("<td class=\"wrap\">{}</td>", md_inline(&c)));
                }
                out.push_str("</tr>");
                i += 1;
            }
            out.push_str("</tbody></table></div>\n");
        } else if t.starts_with("- ") || t.starts_with("* ") || ordered_item(t).is_some() {
            flush(&mut para, &mut out);
            let ordered = ordered_item(t).is_some();
            out.push_str(if ordered { "<ol>" } else { "<ul>" });
            while i < lines.len() {
                let l = lines[i].trim_start();
                let item = if ordered {
                    ordered_item(l)
                } else {
                    l.strip_prefix("- ").or_else(|| l.strip_prefix("* "))
                };
                let Some(first) = item else { break };
                let mut text = vec![first.to_string()];
                i += 1;
                // Continuation lines are indented.
                while i < lines.len() && lines[i].starts_with("  ") && !lines[i].trim().is_empty() {
                    text.push(lines[i].trim().to_string());
                    i += 1;
                }
                out.push_str(&format!("<li>{}</li>", md_inline(&text.join(" "))));
                // A blank line between items keeps the list going.
                if lines.get(i).is_some_and(|l| l.trim().is_empty())
                    && lines.get(i + 1).is_some_and(|n| {
                        let n = n.trim_start();
                        if ordered {
                            ordered_item(n).is_some()
                        } else {
                            n.starts_with("- ") || n.starts_with("* ")
                        }
                    })
                {
                    i += 1;
                }
            }
            out.push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
        } else {
            para.push(t.to_string());
            i += 1;
        }
    }
    flush(&mut para, &mut out);
    (out, title, toc)
}

// ----- catalogue helpers -----------------------------------------------------------

/// The OPS throttling bucket named `name`.
fn service_of(name: &str) -> Service {
    match name {
        "search" => Service::Search,
        "retrieval" => Service::Retrieval,
        "inpadoc" => Service::Inpadoc,
        "images" => Service::Images,
        _ => Service::Other,
    }
}

/// Tools whose calls draw on the OPS bucket `service`.
fn tools_in(service: Service) -> Vec<&'static ToolDef> {
    views::all_tools().filter(|t| t.service == service && tools::uses_ops(t.name)).collect()
}

/// The tools a prompt's built-in text uses when the user may call them, besides its required ones.
fn optional_tools(p: &PromptDef) -> Vec<&'static str> {
    views::all_tools()
        .map(|t| t.name)
        .filter(|n| !p.requires.contains(n) && p.template.contains(&format!("tool:{n}")))
        .collect()
}

/// A bucket's pill class and a word for how scarce it is.
fn scarcity(service: Service) -> (&'static str, &'static str) {
    match service {
        Service::Search => ("p-search", "scarce"),
        Service::Inpadoc => ("p-inpadoc", "limited"),
        _ => ("p-ok", "plentiful"),
    }
}

/// The pill on a tool card saying which quota the tool uses: OPS's bucket, the outside services
/// it calls, or none when it is answered on this server.
fn bucket_pill(t: &ToolDef) -> Markup {
    if tools::answered_locally(t.name) {
        return html! { span.pill.p-local title="Answered on this server" { "local · no quota" } };
    }
    if !tools::uses_ops(t.name) {
        let names: Vec<&str> = t.external_services().iter().map(|s| s.name).collect();
        let word = match t.name {
            "date_online_content" => "archives",
            "literature_search" => "literature",
            "web_search" => "Brave",
            _ => "other service",
        };
        return html! {
            span.pill.p-local title={ "Calls " (names.join(", ")) ", within their own limits" } { (word) " · own limits" }
        };
    }
    let s = t.service.as_str();
    let (cls, word) = scarcity(t.service);
    html! { span class={ "pill " (cls) } title={ "OPS throttle bucket '" (s) "'" } { "OPS " (s) " · " (word) } }
}

/// What a tool sends outside the server, as a pill: content queries stand out.
fn sends_pill(s: Sends) -> Markup {
    let cls = match s {
        Sends::Nothing => "p-local",
        Sends::Content => "p-search",
        Sends::Numbers | Sends::Classification | Sends::Address => "p-mute",
    };
    html! { span class={ "pill " (cls) } title=(s.explain()) { (s.label()) } }
}

/// The section on where requests go: each outside service, and what each tool sends to it.
fn data_flow(list: &[&ToolDef], marks: &crate::trust::Marks) -> Markup {
    html! {
        p.section-intro {
            "A patent team weighing whether to use this server for an unpublished invention needs to know where the "
            "words of a request go. Each tool is labelled by what it sends outside this server."
        }
        div.table { table {
            thead { tr { th { "Label" } th { "What leaves the server" } th { "Tools" } } }
            tbody { @for s in [Sends::Content, Sends::Address, Sends::Classification, Sends::Numbers, Sends::Nothing] {
                @let ts: Vec<&&ToolDef> = list.iter().filter(|t| t.sends == s).collect();
                @if !ts.is_empty() { tr {
                    td.n { (sends_pill(s)) }
                    td { (s.explain()) }
                    td.wrap { @for (i, t) in ts.iter().enumerate() { @if i > 0 { ", " } (tool_link(t.name)) } }
                } }
            } }
        } }
        h3 { "Outside services" }
        div.table { table {
            thead { tr { th { "Service" } th { "Called by" } th { "What its pages say about records" } th { "Trusted" } } }
            tbody { @for svc in tools::EXTERNAL_SERVICES {
                @let ts: Vec<&&ToolDef> = list.iter().filter(|t| t.external_services().iter().any(|x| x.name == svc.name)).collect();
                tr {
                    td { strong { (svc.name) } br; span.muted { (svc.operator) } }
                    td.wrap { @for (i, t) in ts.iter().enumerate() { @if i > 0 { ", " } (tool_link(t.name)) } }
                    td { (svc.retention) " " a href=(svc.terms) { "Terms of use" } " · " a href=(svc.privacy) { "Data protection notice" } }
                    td { @match marks.get(svc) {
                        Some(t) => { strong { "Trusted" } br; span.muted { "checked " (chrono::DateTime::from_timestamp(t.at, 0)
                            .map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()) } br; span style="white-space:pre-wrap" { (t.note) } }
                        None => { span.muted { "not marked" } }
                    } }
                }
            } }
        } }
        p {
            "Two things do not depend on the tool. The MCP client's model writes every query, so its provider sees the "
            "query whatever the label. And this server logs each call (tool, account, token, outcome, size) and, when the admin "
            "turns on the query log, each OPS request with its query (requests to the other services are not logged this way)."
        }
        p {
            "A service is marked " strong { "Trusted" } " when this server's admin has read its terms and data protection "
            "notice and found them safe for the requests it receives: not used to train models, not kept longer than the "
            "service needs, not passed on. The mark is the admin's statement, with the date it was made and what was "
            "checked; terms change, so a mark is as good as its date. " (marks.count()) " of "
            (tools::EXTERNAL_SERVICES.len()) " services are marked."
        }
        p {
            "The admin Services page lists the same services with what each needs (account credentials, a key, or "
            "nothing), which tools call it and how it last answered. A tool that can do nothing without a key the server "
            "does not have, such as " (tool_link("web_search")) " without a Brave key, is not listed to any key until the "
            "key is set."
        }
    }
}

/// A link to a tool's entry on the page.
fn tool_link(name: &str) -> Markup {
    html! { a href={ "#tool-" (name) } { code { (name) } } }
}

/// `n` with commas between thousands.
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ----- page parts ----------------------------------------------------------------------

/// A whole page: head, header, the sidebar and the content.
fn page(title: &str, crumb: &str, sidebar: Markup, content: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="light dark";
                meta name="description" content="Documentation of this Anteria server: an MCP server that gives AI assistants governed access to patent, scientific and web sources for prior-art research, its tools, where each sends its requests, and how it shares each source's quota.";
                title { (title) }
                link rel="icon" href=(super::brand::url("favicon.ico"));
                script { (pre_escaped(HEAD_JS)) }
                style { (pre_escaped(CSS)) }
            }
            body {
                a.skip href="#main" { "Skip to content" }
                header.topbar { div.in {
                    button.ibtn.menu #menu type="button" aria-label="Open the contents" aria-expanded="false" aria-controls="side" { (ic("menu")) }
                    a.logo href="/doc" {
                        @let (w, h) = super::brand::SIZE;
                        img.mark.light src=(super::brand::url("logo.png")) alt="" width=(w) height=(h);
                        img.mark.dark src=(super::brand::url("logo-dark.png")) alt="" width=(w) height=(h);
                        "Anteria"
                    }
                    span.crumb { (crumb) }
                    span.sp {}
                    a.tlink href="/doc" { (ic("book")) span { "Docs" } }
                    a.tlink href="/doc/cql" { (ic("search")) span { "CQL guide" } }
                    a.tlink href="/admin" { (ic("lock")) span { "Admin" } }
                    button.ibtn #theme type="button" aria-label="Switch between light and dark" title="Switch theme" {
                        span.sun { (ic("sun")) } span.moon { (ic("moon")) }
                    }
                }}
                div.shell {
                    nav.side #side aria-label="Contents" { (sidebar) }
                    main.content #main { (content) }
                }
                script { (pre_escaped(JS)) }
            }
        }
    }
}

/// A section heading with its anchor link.
fn h2(id: &str, text: &str) -> Markup {
    html! { h2.anchor id=(id) data-spy { a.hash href={ "#" (id) } aria-hidden="true" { "#" } (text) } }
}

/// A feature card of the overview.
fn feature(icon: &str, title: &str, body: Markup) -> Markup {
    html! { div.card.feature { span.ic { (ic(icon)) } div { div.tt { (title) } p { (body) } } } }
}

/// A code example with its copy button.
fn code_block(label: &str, body: Markup) -> Markup {
    html! {
        div.code {
            div.bar { span { (label) } button.btn type="button" data-copy="" aria-label={ "Copy the " (label) " example" } { (ic("copy")) span { "Copy" } } }
            pre { code { (body) } }
        }
    }
}

/// One parameter of a tool's input schema.
fn param_row(name: &str, p: &serde_json::Value, required: bool, tool_names: &[&str]) -> Markup {
    let (ty, notes) = param_type(p);
    let desc = p["description"].as_str().unwrap_or("");
    html! {
        div.param {
            div.nm {
                code { (name) }
                span.ty { (ty) }
                @if required { span.req { "Required" } }
            }
            div {
                div.ds { (pre_escaped(rich(desc, tool_names))) }
                @if p.get("default").is_some() || !notes.is_empty() {
                    div.cons {
                        @if let Some(d) = p.get("default") { span { "default " b { (d.to_string()) } } }
                        @for n in &notes { span { (n) } }
                    }
                }
            }
        }
    }
}

/// One tool's entry: description, quota, annotations and parameters, as `tools/list` gives them.
fn tool_card(t: &ToolDef, limits: &tools::ResponseLimits, tool_names: &[&str]) -> Markup {
    let mcp = t.to_mcp(&|_| true, limits);
    let ann = &mcp["annotations"];
    let full = mcp["description"].as_str().unwrap_or(t.description);
    let quota = t.quota();
    let body = full.strip_suffix(quota).unwrap_or(full).trim_end();
    let schema = &mcp["inputSchema"];
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut props: Vec<(&String, &serde_json::Value)> =
        schema["properties"].as_object().map(|m| m.iter().collect()).unwrap_or_default();
    props.sort_by_key(|(k, _)| {
        (!required.contains(&k.as_str()), k.as_str() == "max_chars", k.as_str())
    });
    html! {
        article.tool id={ "tool-" (t.name) } data-spy {
            div.hd {
                div {
                    h3 { a href={ "#tool-" (t.name) } { (t.name) } }
                    div.title { (t.title) }
                }
                div.chips {
                    (bucket_pill(t))
                    (sends_pill(t.sends))
                    @if ann["readOnlyHint"] == true { span.pill.p-mute.plain { "read-only" } }
                    @else if ann["destructiveHint"] == true { span.pill.p-search.plain title="Saves and deletes data kept on this server" { "saves state" } }
                    @else { span.pill.p-search.plain title="Changes nothing outside this server, but a call can use much of the shared quota: hosts ask before running it" { "asks first" } }
                    @if ann["idempotentHint"] != true { span.pill.p-mute.plain title="Results change between calls" { "not idempotent" } }
                }
            }
            div.bd {
                p { (pre_escaped(rich(body, tool_names))) }
                div.quota { (ic("gauge")) span { (quota) } }
                div.params {
                    h4 { "Parameters" }
                    @if props.is_empty() { div.noparams { "None: the tool takes no arguments." } }
                    @for (name, p) in &props { (param_row(name, p, required.contains(&name.as_str()), tool_names)) }
                }
            }
        }
    }
}

/// The architecture as a diagram: clients, the server's layers, the sources and the database.
fn diagram() -> Markup {
    let svg = r##"<svg viewBox="0 0 800 392" role="img" aria-labelledby="dg-t dg-d" xmlns="http://www.w3.org/2000/svg">
<title id="dg-t">Architecture of Anteria</title>
<desc id="dg-d">MCP clients call /mcp with a Bearer key. The server checks the key, permissions and limits, answers locally when it can, paces requests to each source's limits and calls the source: EPO OPS and the USPTO for patents, the literature services, Brave Search and the web archives. A scheduler reruns saved watches at night. It keeps users, the usage log and watches in SQLite. Admins use /admin; anyone can read /doc.</desc>
<defs><marker id="ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path class="ah" d="M0 0 10 5 0 10z"/></marker></defs>
<rect class="bx" x="8" y="74" width="150" height="62" rx="10"/><text class="t" x="24" y="100">MCP clients</text><text class="s" x="24" y="119">Claude, scripts, Inspector</text>
<rect class="bx" x="8" y="214" width="150" height="40" rx="10"/><text class="t" x="24" y="239">Admin browser</text>
<rect class="bx" x="8" y="270" width="150" height="40" rx="10"/><text class="t" x="24" y="295">Anyone</text>
<rect class="srv" x="212" y="14" width="350" height="366" rx="16"/><text class="lbl" x="230" y="38">ANTERIA SERVER</text>
<rect class="bx acc" x="228" y="52" width="318" height="146" rx="12"/><text class="m" x="244" y="76">POST /mcp</text>
<rect class="row" x="244" y="88" width="286" height="22" rx="6"/><text class="s" x="256" y="103">1 · key, permission, daily and per-minute limits</text>
<rect class="row" x="244" y="114" width="286" height="22" rx="6"/><text class="s" x="256" y="129">2 · local answers: caches, CPC title index</text>
<rect class="row" x="244" y="140" width="286" height="22" rx="6"/><text class="s" x="256" y="155">3 · pacer: each source's limits, fair line</text>
<rect class="row" x="244" y="166" width="286" height="22" rx="6"/><text class="s" x="256" y="181">4 · reduce, fit to max_chars, log usage</text>
<rect class="bx" x="228" y="214" width="318" height="40" rx="10"/><text class="m" x="244" y="239">/admin</text><text class="s" x="320" y="239">accounts, tokens, tools, services</text>
<rect class="bx" x="228" y="270" width="318" height="40" rx="10"/><text class="m" x="244" y="295">/doc</text><text class="s" x="320" y="295">this documentation</text>
<rect class="bx" x="228" y="326" width="318" height="40" rx="10"/><text class="m" x="244" y="351">scheduler</text><text class="s" x="330" y="351">reruns saved watches at night</text>
<rect class="bx" x="620" y="52" width="172" height="56" rx="10"/><text class="t" x="636" y="76">Patent offices</text><text class="s" x="636" y="95">EPO OPS, USPTO</text>
<rect class="bx" x="620" y="126" width="172" height="86" rx="10"/><text class="t" x="636" y="150">Literature and web</text><text class="s" x="636" y="169">OpenAlex, arXiv, Crossref,</text><text class="s" x="636" y="185">CORE, Brave Search,</text><text class="s" x="636" y="201">web archives</text>
<rect class="bx" x="620" y="250" width="172" height="62" rx="10"/><text class="t" x="636" y="276">SQLite</text><text class="s" x="636" y="295">accounts, tokens, usage</text>
<path class="ln" d="M158 105H226" marker-end="url(#ah)"/><text class="s" x="166" y="96">Bearer key</text>
<path class="ln" d="M546 80H618" marker-end="url(#ah)"/><text class="s" x="560" y="71">paced</text>
<path class="ln" d="M546 168H618" marker-end="url(#ah)"/><text class="s" x="560" y="159">paced</text>
<path class="ln" d="M158 234H226" marker-end="url(#ah)"/>
<path class="ln" d="M158 290H226" marker-end="url(#ah)"/>
<path class="ln d" d="M546 230Q590 236 618 270" marker-end="url(#ah)"/>
<path class="ln d" d="M546 346Q590 340 618 300" marker-end="url(#ah)"/>
</svg>"##;
    html! { figure.diagram style="margin-left:0;margin-right:0" { (pre_escaped(svg)) } }
}

// ----- handlers ----------------------------------------------------------------------------

/// `GET /doc`: the documentation page, built from the catalogues and this server's settings.
pub(super) async fn doc_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // Unreadable marks show as none: the page still documents the server.
    let marks = crate::trust::load(&state.db).await.unwrap_or_else(|e| {
        tracing::warn!("trusted-service marks not readable: {e:#}");
        Default::default()
    });
    Html(render(&state, &marks, &super::mcp_endpoint(&state, &headers)).into_string())
        .into_response()
}

/// Screenshots of the admin pages, taken on a test instance with made-up accounts, served from the
/// binary so the pages still load nothing from elsewhere.
const IMAGES: &[(&str, &[u8])] = &[
    ("admin-dashboard.webp", include_bytes!("../../assets/doc/admin-dashboard.webp")),
    ("admin-user.webp", include_bytes!("../../assets/doc/admin-user.webp")),
    ("admin-tokens.webp", include_bytes!("../../assets/doc/admin-tokens.webp")),
    ("admin-services.webp", include_bytes!("../../assets/doc/admin-services.webp")),
    ("admin-watches.webp", include_bytes!("../../assets/doc/admin-watches.webp")),
];

/// A short tag of each screenshot's content, added to its link (`?v=…`). Browsers keep the images
/// for a day; a retaken screenshot gets a new link, so they fetch it at once instead of showing the
/// old one. Computed once, on first use.
fn image_version(file: &str) -> &'static str {
    static VERSIONS: std::sync::LazyLock<Vec<(&'static str, String)>> =
        std::sync::LazyLock::new(|| {
            use sha2::Digest;
            IMAGES.iter().map(|(n, b)| (*n, hex::encode(&sha2::Sha256::digest(b)[..4]))).collect()
        });
    VERSIONS.iter().find(|(n, _)| *n == file).map_or("", |(_, v)| v.as_str())
}

/// `GET /doc/img/{file}`: one of the screenshots in [`IMAGES`] (any `?v=` tag is ignored).
pub(super) async fn image(Path(file): Path<String>) -> Response {
    match IMAGES.iter().find(|(n, _)| *n == file) {
        Some((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "image/webp"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            *bytes,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "No such image.").into_response(),
    }
}

/// A screenshot with its caption; `alt` describes what it shows for readers who cannot see it.
fn shot(file: &str, alt: &str, caption: Markup) -> Markup {
    debug_assert!(IMAGES.iter().any(|(n, _)| *n == file), "{file}");
    html! {
        figure.shot style="margin-left:0;margin-right:0" {
            img src={ "/doc/img/" (file) "?v=" (image_version(file)) } alt=(alt) loading="lazy" decoding="async";
            figcaption { (caption) }
        }
    }
}

/// `GET /doc/{name}`: a built-in guide as a page.
pub(super) async fn guide_page(Path(name): Path<String>) -> Response {
    match guides::catalog().iter().find(|g| g.name == name) {
        Some(g) => Html(render_guide(g).into_string()).into_response(),
        None => (StatusCode::NOT_FOUND, "No such guide. See /doc#resources.").into_response(),
    }
}

/// A guide's Markdown as a page, with its table of contents.
fn render_guide(g: &guides::Guide) -> Markup {
    let (body, title, toc) = markdown(g.text);
    let sidebar = html! {
        div.grp { "On this page" }
        div data-g { @for (id, text) in &toc { a href={ "#" (id) } { (text) } } }
        div.grp { "Guides" }
        div data-g { @for o in guides::catalog() { a href={ "/doc/" (o.name) } { (o.title) } } }
        div.grp { "Documentation" }
        div data-g {
            a href="/doc" { "Overview" }
            a href="/doc#tool-published_search" { "published_search" }
            a href="/doc#fair-use" { "Quotas and fair use" }
        }
    };
    let content = html! {
        div.prose {
            a.back href="/doc#resources" { (ic("back")) "Documentation" }
            div { div.eyebrow { span.dot {} "Guide · MCP resource " (g.uri) } }
            h1 { (title) }
            (pre_escaped(body))
        }
        footer.foot { span { "Anteria · the " code { (g.uri) } " resource, as MCP clients read it" } span { a href="/doc" { "Documentation" } } }
    };
    page(&format!("{title} · Anteria"), "Guide", sidebar, content)
}

/// The `/doc` page: overview, getting started, tools, prompts, resources and the admin guide.
fn render(state: &AppState, marks: &crate::trust::Marks, endpoint: &str) -> Markup {
    let c = &state.config;
    let limits =
        tools::ResponseLimits::new(c.max_response_chars, c.max_response_chars_ceiling, None);
    let list: Vec<&ToolDef> = views::all_tools().collect();
    let names: Vec<&str> = list.iter().map(|t| t.name).collect();
    let cache_on = state.results.enabled();
    let search_now = state.sources.ops.pacing("search").budget;
    let local: Vec<&ToolDef> =
        list.iter().copied().filter(|t| tools::answered_locally(t.name)).collect();
    let elsewhere: Vec<&ToolDef> = list
        .iter()
        .copied()
        .filter(|t| !tools::answered_locally(t.name) && !tools::uses_ops(t.name))
        .collect();
    let writers: Vec<&ToolDef> = list
        .iter()
        .copied()
        .filter(|t| t.to_mcp(&|_| true, &limits)["annotations"]["destructiveHint"] == true)
        .collect();
    let ask_first: Vec<&ToolDef> = list
        .iter()
        .copied()
        .filter(|t| {
            let a = &t.to_mcp(&|_| true, &limits)["annotations"];
            a["readOnlyHint"] != true && a["destructiveHint"] != true
        })
        .collect();
    let (watch_from, watch_to) = c.watch_hours;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string();

    let sections: [(&str, &str, &str); 10] = [
        ("Introduction", "overview", "Overview"),
        ("Introduction", "connect", "Connecting"),
        ("How it works", "pipeline", "A tool call, step by step"),
        ("How it works", "sources", "Talking to the sources"),
        ("How it works", "data", "Where requests go"),
        ("How it works", "fair-use", "Quotas and fair use"),
        ("How it works", "size", "Response size"),
        ("How it works", "errors", "Errors and outcomes"),
        ("How it works", "watches", "Watches"),
        ("Running the server", "admin", "Administration"),
    ];
    let sidebar = html! {
        div.filter { (ic("search")) input #filter type="search" placeholder="Filter…" aria-label="Filter the contents"; }
        @for (i, (grp, id, label)) in sections.iter().enumerate() {
            @if i == 0 || sections[i - 1].0 != *grp { div.grp { (grp) } }
            div data-g { a href={ "#" (id) } { (label) } }
        }
        div.grp { "Reference" }
        div data-g { a href="#tools" { "Tools" } }
        @for (i, t) in list.iter().enumerate() {
            @if i == 0 || list[i - 1].group != t.group {
                div data-g {
                    div.sub { (t.group) }
                    @for x in list.iter().filter(|x| x.group == t.group) { a.t href={ "#tool-" (x.name) } { (x.name) } }
                }
            }
        }
        div data-g {
            @if !prompts::catalog().is_empty() { a href="#prompts" { "Prompts" } }
            @if !skills::catalog().is_empty() { a href="#skills" { "Skills" } }
            a href="#resources" { "Resources" }
            a href="#config" { "Configuration" }
        }
        div.grp { "Guides" }
        div data-g { @for g in guides::catalog() { a href={ "/doc/" (g.name) } { (g.title) } } }
    };

    let content = html! {
        div.prose {
            // ----- hero
            section #overview data-spy {
                div.eyebrow { span.dot {} "Documentation · patent and prior-art research over MCP" }
                h1 { "Anteria" }
                p.lead {
                    "A self-hosted MCP server that gives AI assistants governed access to the sources of prior-art and "
                    "IP work: the European Patent Office's worldwide patent data (publications, full texts, INPADOC families "
                    "and legal status, the EP Register, CPC), US full text from the USPTO, scholarly literature, the web and "
                    "public web archives. Keys stay on the server; an administrator decides who may use which tools. This "
                    "page documents how the server works, every tool it offers, where each sends its requests and how it "
                    "shares each source's quota among its accounts."
                }
                div.stats {
                    div.stat { div.v { (list.len()) } div.l { "tools" } }
                    @if !prompts::catalog().is_empty() { div.stat { div.v { (prompts::catalog().len()) } div.l { "workflows, as prompts and skills" } } }
                    div.stat { div.v { (tools::EXTERNAL_SERVICES.len()) } div.l { "sources and outside services" } }
                    div.stat { div.v { (search_now) small { "/ min" } } div.l { "search budget now" } }
                }
                div.endpoint {
                    span.k { "Endpoint" }
                    code #endpoint-url { (endpoint) }
                    button.btn type="button" data-copy="#endpoint-url" aria-label="Copy the endpoint" { (ic("copy")) span { "Copy" } }
                }
            }

            h3 { "Architecture" }
            p {
                "The server stands between MCP clients and the sources they search. It holds one account or key per "
                "source for all its accounts (EPO OPS for patents, the USPTO for US full text, OpenAlex, CORE and Brave "
                "Search when keys are set, and the open services that need none), and an administrator decides who may "
                "use it, which tools and sources each account and token gets and how much of the shared quotas each may consume. "
                "Each source is kept within its own limits: OPS's announced fair-use limits per service, OpenAlex's daily "
                "budget, CORE's token allowance, arXiv's one request every 3 s, Brave's monthly quota, the archives' rate "
                "limits. Every tool says which sources it calls and what it sends them."
            }
            (diagram())
            div.grid.g2 {
                (feature("scissors", "Compact results that fit", html! {
                    "Each source's verbose answer is reduced to what a model needs, then cut to a size limit without breaking "
                    "the JSON. A note says what was left out, and the rest can be fetched without asking the source again."
                }))
                (feature("gauge", "Fair use handled for the client", html! {
                    "Requests are paced under each source's limits, so the shared keys are not suspended. Calls wait "
                    "for a slot instead of failing, and say when to retry when they cannot."
                }))
                (feature("briefcase", "Work done on the server", html! {
                    "Portfolio statistics over thousands of families, applicant name variants, batches of family summaries "
                    "and a local CPC title search, which no source offers."
                }))
                (feature("users", "Accounts and tokens", html! {
                    "People sign in to accounts, with optional two-factor sign-in, and make their own tokens, each with the "
                    "tools and outside services it needs, within the tools, services and limits an admin sets. A usage log "
                    "per token and an audit log."
                }))
                (feature("book", "Prior art beyond patents", html! {
                    (tool_link("literature_search")) " searches papers and preprints, " (tool_link("web_search"))
                    " the web, and " (tool_link("date_online_content")) " dates a page or repository from public "
                    "archives. " (tool_link("citations")) " resolves the non-patent citations of a patent."
                }))
                (feature("clock", "Watches", html! {
                    "A saved query or list of patents that the server reruns at night, weekly or daily, keeping what "
                    "changed: new publications, new legal events, a grant, a lapse. See " a href="#watches" { "Watches" } "."
                }))
            }

            // ----- connecting
            (h2("connect", "Connecting"))
            p.section-intro { "Create a token on the Tokens page (ask an administrator for an account first), then add the server to your client with its key." }
            (code_block("Claude Code", html! {
                "claude mcp add --transport http anteria " (endpoint) " \\\n  --header \"Authorization: Bearer anteria_…\""
            }))
            p { "Any HTTP client works too. Every request stands alone, with no session to open:" }
            (code_block("curl", html! {
                "curl -s " (endpoint) " \\\n"
                "  -H 'Authorization: Bearer anteria_…' \\\n"
                "  -H 'Content-Type: application/json' \\\n"
                "  -H 'Accept: application/json, text/event-stream' \\\n"
                "  -d '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\n"
                "       \"params\":{\"name\":\"published_search\",\n"
                "                 \"arguments\":{\"query\":\"ti=graphene and pd>=2024\",\"count_only\":true}}}'"
            }))
            div.table { table { tbody {
                tr { td.n { strong { "Transport" } } td {
                    "Streamable HTTP, " code { "POST /mcp" } ", without sessions. Clients must accept both "
                    code { "application/json" } " and " code { "text/event-stream" } " (406 otherwise). "
                    code { "GET /mcp" } " answers 405: there is no server-initiated stream." } }
                tr { td.n { strong { "Protocol" } } td {
                    code { "2026-07-28" } " (no " code { "initialize" } "; per-request metadata and the " code { "Mcp-Method" }
                    " header), " code { "2025-11-25" } ", " code { "2025-06-18" } ", " code { "2025-03-26" } ", " code { "2024-11-05" } "." } }
                tr { td.n { strong { "Authentication" } } td {
                    code { "Authorization: Bearer <key>" } ". Keys start with " code { "anteria_" } " and are stored only as "
                    "SHA-256 hashes, so a lost key cannot be shown again: make a new token. A request with an " code { "Origin" }
                    " header must come from an allowed origin." } }
                tr { td.n { strong { "What you see" } } td {
                    code { "tools/list" } " shows only the tools your key may call, with your own " code { "max_chars" }
                    " bounds. Prompts are listed when their required tools are allowed, and descriptions never point to a "
                    "tool you cannot call." } }
                tr { td.n { strong { "Long calls" } } td {
                    "A call still running after 0.5 s (usually waiting for a quota slot) is answered as an SSE stream. It "
                    "reports what it is waiting for every 10 s, then the result: as " code { "notifications/progress" }
                    " if you sent " code { "_meta.progressToken" } ", else " code { "notifications/message" } " at level "
                    code { "info" } ". A client that goes away gives up its call and its place in line." } }
            } } }

            // ----- pipeline
            (h2("pipeline", "A tool call, step by step"))
            p.section-intro { "What happens between a " code { "tools/call" } " and its result, in order." }
            ol.steps {
                li { div.h { b { "Authentication" } span.pill.p-mute.plain { "checks" } }
                    p { "The Bearer key is hashed and its token looked up. An unknown, revoked or expired key gets HTTP 401; a disabled account or token, or an account that must still set up two-factor sign-in, 403." } }
                li { div.h { b { "Permission" } span.pill.p-mute.plain { "checks" } }
                    p { "The tool must be on for the server, in the account's ceiling and in the token's, and its services in reach. Otherwise the call fails with a tool error, logged as " code { "denied" } "." } }
                li { div.h { b { "Daily limits" } span.pill.p-mute.plain { "checks" } }
                    p { "Calls since 00:00 UTC, and MB received from OPS (the only source whose volume is metered), against the account's daily limits (all its tokens together) and the token's own." } }
                li { div.h { b { "Per-minute limit" } span.pill.p-mute.plain { "checks" } }
                    p { "Over a sliding minute. A call over it waits in line for its turn, and is refused only when the wait would be too long." } }
                li { div.h { b { "Local answers" } span.pill.p-local { "no quota" } }
                    p { "A repeated search, a family already fetched, a continuation, a CPC title search or " code { "quota_status" } " is answered here." } }
                li { div.h { b { "Pacing" } span.pill.p-search { "fair use" } }
                    p { "Each request waits until its source allows it: an OPS request for a slot of its throttle bucket, shared by all "
                        "accounts in turns; an arXiv request 3 s after the last; an archive within its rate limit." } }
                li { div.h { b { "Outside request" } span.pill.p-ok { "source" } }
                    p { "To the source the tool calls, with this server's credentials for it: an OAuth2 token for OPS, an API key "
                        "for the USPTO, Brave and, when set, OpenAlex and CORE. The limits each answer reports are recorded." } }
                li { div.h { b { "Reduction" } span.pill.p-mute.plain { "result" } }
                    p { "The source's JSON or XML is compacted to the useful fields: biblio, family, legal status, full text, a paper's record, a web result." } }
                li { div.h { b { "Fitting" } span.pill.p-mute.plain { "result" } }
                    p { "The result is shrunk to the call's " code { "max_chars" } ", staying valid JSON, with a " code { "truncated" } " note." } }
                li { div.h { b { "Logging" } span.pill.p-mute.plain { "result" } }
                    p { "Outcome, bytes from OPS and duration go to the usage log, which feeds the limits and the admin pages." } }
            }
            div.callout { (ic("info")) p { "Only calls that end " code { "ok" } " or " code { "error" } " count toward the daily limits: one each, or as many as the requests they sent to OPS when a call sends several (a batch of numbers or symbols). Calls refused for a permission or a limit do not. Each search a portfolio job sends counts as a call, with its data, logged as " code { "job" } " while it runs; waiting for a job does not count." } }

            // ----- sources
            (h2("sources", "Talking to the sources"))
            p.section-intro {
                "Each source is called with this server's own credentials for it, never the client's, and its answer is "
                "brought into a stable shape before it reaches the model. "
                a href="#data" { "Where requests go" } " lists what each tool sends to which service."
            }
            h3 { "Patent offices" }
            h4 { "EPO OPS" }
            p { "Worldwide patent publications, INPADOC families and legal status, the EP Register and the CPC scheme." }
            div.grid.g2 {
                (feature("lock", "Authentication", html! {
                    "OAuth2 client credentials, entered on the admin Services page and stored encrypted (AES-256-GCM). The token "
                    "lasts about 20 minutes and is renewed a minute early; a rejected token is renewed and the request sent "
                    "again, once."
                }))
                (feature("arrow", "Requests", html! {
                    "Retrievals use OPS's POST form, so numbers such as " code { "US.(05/948,554).19781004" } " need no "
                    "escaping. One call is one request, except batches (" code { "numbers" } ", " code { "symbols" } ", "
                    code { "citations" } ") and " code { "portfolio_stats" } ", which make one per item or page."
                }))
                (feature("layers", "Formats", html! {
                    "JSON is compacted (" code { "{\"$\": \"x\"}" } " → " code { "\"x\"" } "). CPC scheme entries are read "
                    "as XML, and a back end that rejects the JSON media type is retried once as XML."
                }))
                (feature("reply", "Errors", html! {
                    "OPS's error code and message are passed on. A back-end failure relayed with a success status becomes an "
                    "error, not data for the model. A 404 means no results."
                }))
            }
            p {
                "Results come out of OPS's envelope in a stable shape: searches as " code { "{query, total, range, hits}" }
                ", retrievals as " code { "{records}" } " (one per publication stage), families as "
                code { "{number, family_id, total, granted_as, summary, priorities, members}" }
                ", with numbers in docdb form. Each tool's entry below gives the details."
            }
            h4 { "USPTO Open Data Portal" }
            div.table { table { tbody {
                tr { td.n { strong { "USPTO Open Data Portal" } } td {
                    "US full text for " (tool_link("published_fulltext")) ", which OPS lacks: a search for the application, then "
                    "its XML, so two requests per document. The key goes in a header to " code { "api.uspto.gov" } " only." } }
            } } }
            h3 { "Literature" }
            div.table { table { tbody {
                tr { td.n { strong { "OpenAlex, arXiv, Crossref, CORE" } } td {
                    (tool_link("literature_search")) " asks the chosen sources in turn and merges their answers, falling back "
                    "to Crossref when OpenAlex cannot answer. Each source's outcome, budget or error is reported under "
                    code { "sources" } ", so one source failing does not fail the call. Crossref also resolves the non-patent citations of " (tool_link("citations")) "." } }
            } } }
            h3 { "The web" }
            div.table { table { tbody {
                tr { td.n { strong { "Brave Search API" } } td {
                    (tool_link("web_search")) " sends the query under this server's key, not tied to the person asking. "
                    "Without a key the tool is hidden and sends nothing." } }
                tr { td.n { strong { "Web archives" } } td {
                    (tool_link("date_online_content")) " asks the Internet Archive, Common Crawl and Software Heritage when "
                    "an address was captured; the address itself is never fetched." } }
            } } }

            // ----- data flow
            (h2("data", "Where requests go"))
            (data_flow(&list, marks))

            // ----- fair use
            (h2("fair-use", "Quotas and fair use"))
            p.section-intro {
                "Every source limits the key or address it is called with, and all of this server's accounts share them. "
                "The server's job is to keep each in good standing while dividing what it allows fairly between accounts."
            }
            div.table { table {
                thead { tr { th { "Source" } th { "Its limit" } th { "What the server does" } } }
                tbody {
                    tr { td.n { strong { "EPO OPS" } } td { "Requests per minute per service, and data per hour and week, announced in each answer" }
                        td { "Paces each service under the lowest limit announced, in a fair line between accounts (below)" } }
                    tr { td.n { strong { "USPTO" } } td { "60 requests a minute per key" } td { "Two requests per document" } }
                    tr { td.n { strong { "OpenAlex" } } td { "A daily budget in dollars: $0.10 shared by the IP address, $1 with a key" }
                        td { "Reports what is left in " code { "sources.openalex.budget" } "; keeps an answer 1 hour" } }
                    tr { td.n { strong { "CORE" } } td { "Tokens per day and per minute" }
                        td { "Asked only when chosen; leaves it alone after a refusal until it allows again" } }
                    tr { td.n { strong { "arXiv" } } td { "One request every 3 s, as its terms ask" } td { "Spaces its requests 3 s apart" } }
                    tr { td.n { strong { "Brave Search" } } td { "A monthly quota, each request billed" }
                        td { "Reports what is left in " code { "quota" } "; keeps an answer 1 hour" } }
                    tr { td.n { strong { "Web archives" } } td { "Rate limits, and refusals of data-centre addresses" }
                        td { "Paces each archive, backs off after a refusal, keeps an answer 24 hours" } }
                }
            } }
            p {
                "OPS gets the most machinery below because its limits are the tightest and change minute by minute, "
                "and because its search service is what most work spends."
            }
            h3 { "What OPS enforces" }
            div.grid.g2 {
                div.card {
                    h4 { "Requests per minute, per bucket" }
                    p { "Every response carries the system state and, for each throttle bucket, a traffic light and the "
                        "requests allowed over 60 s. The numbers fall when OPS is busy. A bucket on "
                        strong { "black" } " is suspended for this key for the time given in " code { "Retry-After" } "." }
                }
                div.card {
                    h4 { "Data volume" }
                    p { "About 450 MB per rolling hour (" code { "X-IndividualQuotaPerHour-Used" } ") and a weekly free "
                        "threshold (" code { "X-RegisteredQuotaPerWeek-Used" } "). Past them, OPS rejects requests with an "
                        code { "X-Rejection-Reason" } "." }
                }
            }
            (code_block("Response header", html! {
                "X-Throttling-Control: idle (retrieval=green:200, search=green:30, inpadoc=green:60,\n"
                "                            images=green:200, other=green:1000)"
            }))

            h3 { "The OPS buckets on this server" }
            p {
                "Search is by far the scarcest bucket. That is why every tool description ends with the quota it draws on, "
                "in the same words for every tool of a bucket, so that a model can compare costs. Budgets are as of this page load."
            }
            div.buckets {
                @for s in ops::SERVICES {
                    @let p = state.sources.ops.pacing(s);
                    @let svc = service_of(s);
                    @let (cls, word) = scarcity(svc);
                    @let width = ((p.budget.max(1) as f64).log10() / 3.0 * 100.0).clamp(6.0, 100.0);
                    div.bucket {
                        div.top { span.name { (s) } span class={ "pill " (cls) } { (word) } }
                        div.v { (p.budget) small { "/ min" } }
                        div class={ "meter " (cls) } { span style={ "width:" (format!("{width:.0}")) "%" } {} }
                        div.meta {
                            "OPS default " (ops::default_limit(s)) " / min"
                            @if p.waiting > 0 { " · " (p.waiting) " waiting" }
                        }
                        div.chips { @for t in tools_in(svc) { a.chip href={ "#tool-" (t.name) } { (t.name) } } }
                    }
                }
                div.bucket {
                    div.top { span.name { "local" } span.pill.p-local { "free" } }
                    div.v { "No limit" }
                    div class="meter p-local" { span style="width:100%" {} }
                    div.meta { "Answered on this server, no outside request" }
                    div.chips { @for t in &local { a.chip href={ "#tool-" (t.name) } { (t.name) } } }
                }
                div.bucket {
                    div.top { span.name { "other sources" } span.pill.p-local { "own limits" } }
                    div.v { "Their own" small { "limits" } }
                    div class="meter p-local" { span style="width:100%" {} }
                    div.meta { "Each with its own allowance, in the table above" }
                    div.chips { @for t in &elsewhere { a.chip href={ "#tool-" (t.name) } { (t.name) } } }
                }
            }

            h3 { "How this server stays within OPS's limits" }
            div.grid.g2 {
                (feature("gauge", "Pacing to the most negative report", html! {
                    "OPS runs many instances that report independently and asks clients to follow the most negative report "
                    "of the last 60 s. Per bucket, the server allows itself "
                    strong { (format!("{:.0} %", ops::PACE_SHARE * 100.0)) } " of the lowest limit reported in the last "
                    "minute, or of OPS's \"busy\" value before any report. Every attempt counts, retries included."
                }))
                (feature("clock", "Waiting rather than failing", html! {
                    "When the budget is used up, a call waits for a slot: up to " (ops::MAX_HOLD.as_secs()) " s, or "
                    (ops::MAX_HOLD_STREAMING.as_secs()) " s (a whole window) when its client gets progress messages. "
                    "A call that waited says so: " code { "\"paced\": {\"waited_s\": 41, \"service\": \"search\"}" } "."
                }))
                (feature("reply", "Saying when to retry", html! {
                    "If the wait would be longer, the tool answers at once, without calling OPS, with "
                    code { "{\"error\", \"service\", \"retry_after\"}" } " (seconds), also as " code { "structuredContent" } "."
                }))
                (feature("users", "Taking turns", html! {
                    "Waiting calls line up per bucket and are served by account in turn (round robin), each account's calls "
                    "in order. Twenty requests sent at once by one account do not hold up another account's single one."
                }))
                (feature("pause", "Respecting suspensions", html! {
                    "When a bucket turns black, the server stops calling it for everyone until " code { "Retry-After" }
                    " expires (60 s if OPS gives none). Calls to it fail at once with the time to wait."
                }))
                (feature("stop", "Stopping on quota rejection", html! {
                    "An " code { "X-Rejection-Reason" } " (hourly or weekly volume used up) is returned as an error and "
                    "shown in the OPS view of the dashboard. Portfolio jobs stop on it rather than keep trying."
                }))
                (feature("split", "Dividing the volume between accounts", html! {
                    "Each account can have calls per minute, calls per day and MB per day (reset at 00:00 UTC) for all its "
                    "tokens together, and each token lower ones of its own. Over a per-minute limit, a call waits its turn "
                    "and is refused (" code { "service: \"key\"" } " or " code { "\"account\"" } ") only if the "
                    "wait would be too long."
                }))
                (feature("info", "Watching it", html! {
                    "The dashboard's OPS view (Services tab) shows OPS's latest traffic lights, the hourly and weekly volume "
                    "used, quota rejections and suspended buckets, with the requests by tool and account; "
                    (tool_link("quota_status")) " shows clients their share."
                }))
            }

            h3 { "Spending fewer requests" }
            div.table { table { tbody {
                tr { td.n { strong { "Search cache" } } td {
                    "Each " (tool_link("published_search")) " response is kept per account for " (c.result_cache_minutes)
                    " min. The same search, or a count of a query already seen, is answered without a new request, with "
                    code { "from_cache" } " giving its age." } }
                tr { td.n { strong { "Continuations" } } td {
                    "What did not fit a response is kept, and " (tool_link("continue_result")) " returns it with no new "
                    "request. A cut search page lists the records left out in " code { "not_returned" } ", for "
                    (tool_link("published_retrieve")) ", which draws on the plentiful retrieval bucket." } }
                tr { td.n { strong { "Families once" } } td {
                    (tool_link("family")) " with " code { "numbers" } " answers a member of a family already fetched (in "
                    "the same call or the account's earlier ones) with " code { "same_family_as" } ", without a request." } }
                tr { td.n { strong { "Batches" } } td {
                    "A batch waits for its slots up to 45 s in all (90 s when streamed). When it cannot, it returns what it "
                    "has and lists the rest in " code { "not_tried" } " with " code { "retry_after" } ". It also stops when a daily limit is reached: each request to OPS counts as a call." } }
                tr { td.n { strong { "Portfolio jobs" } } td {
                    (tool_link("portfolio_stats")) " estimates its search requests first and stops above "
                    code { "max_searches" } " (default 300, at most 1,000). One job per account, at most "
                    (portfolio::MAX_RUNNING) " on the server. Each search counts as a call toward the daily limits, and the job stops "
                    "when one is reached." } }
                tr { td.n { strong { "Local search" } } td {
                    (tool_link("cpc_title_search")) " searches every CPC entry by title in a local index." } }
                tr { td.n { strong { "Your budget" } } td {
                    (tool_link("quota_status")) " shows each bucket's budget, use in the last minute, next free slot, the "
                    "calls waiting and OPS's last light, and your own limits and usage today." } }
            } } }
            div.callout.tip { (ic("bulb")) p {
                strong { "For clients: " } "request only the constituents you need, count with " code { "count_only" }
                " before paging, prefer retrieving known numbers to new searches, batch family lookups with "
                code { "numbers" } ", and when a call returns " code { "retry_after" } ", wait that long." } }

            // ----- response size
            (h2("size", "Response size"))
            p {
                "Every result lands in the model's context, and a source's answer can range from a few hundred characters to megabytes. "
                "Many clients cut long tool results themselves, which breaks the JSON. So the server shrinks results itself, "
                "keeping them valid: it drops the last items of the largest list, or the end of the longest text, and adds a "
                code { "truncated" } " note saying what was left out (" code { "shown" } " and " code { "next_range" }
                " for search pages, " code { "not_returned" } " for records and family members)."
            }
            div.stats.s3 {
                div.stat { div.v { (thousands(limits.default)) } div.l { "default limit, in characters" } }
                div.stat { div.v { (thousands(limits.ceiling)) } div.l { "most a call may ask for" } }
                div.stat { div.v { (thousands(tools::MIN_RESPONSE_CHARS)) } div.l { "least a call may ask for" } }
            }
            p {
                "Set " code { "max_chars" } " per call, on every tool except "
                @for (i, t) in list.iter().filter(|t| !tools::takes_max_chars(t.name)).enumerate() { @if i > 0 { ", " } (tool_link(t.name)) }
                ". An account's or token's own ceiling may be lower than the server's, and a call above it is refused before any outside request."
            }
            @if cache_on {
                div.callout { (ic("scissors")) p {
                    "When the cut happened in one place, the rest is kept for " (c.result_cache_minutes) " min (within "
                    (c.result_cache_mb) " MB for the whole server) and the note gives a " code { "continuation" } " token: "
                    (tool_link("continue_result")) " returns the next part in the same format, with no new request. Only the "
                    "account whose call produced it can fetch it, and a restart forgets it." } }
            } @else {
                div.callout { (ic("info")) p { "The result cache is off on this server, so cut results cannot be continued: ask for less, or page with smaller ranges." } }
            }

            // ----- errors
            (h2("errors", "Errors and outcomes"))
            p { "Problems come back as tool results with " code { "isError: true" } ", so that the model can read them and adjust. Only authentication failures are HTTP errors." }
            div.table { table {
                thead { tr { th { "Situation" } th { "What the client gets" } th { "Logged as" } } }
                tbody {
                    tr { td { "Unknown or disabled key" } td { "HTTP 401 / 403" } td { span.pill.p-mute.plain { "not logged" } } }
                    tr { td { "Tool not granted" } td { "A tool error asking to request access" } td { span.pill.p-search { "denied" } } }
                    tr { td { "Daily calls or MB used up" } td { "A tool error; resets at 00:00 UTC" } td { span.pill.p-search { "limited" } } }
                    tr { td { "Per-minute limit, wait too long" } td { code { "{error, service: \"key\", retry_after}" } } td { span.pill.p-search { "limited" } } }
                    tr { td { "Server pacing, wait too long" } td { code { "{error, service, retry_after}" } } td { span.pill.p-bad { "error" } } }
                    tr { td { "A source suspended or refused the key" } td { code { "{error, service, retry_after}" } ", or a tool error with its reason" } td { span.pill.p-bad { "error" } } }
                    tr { td { "Invalid arguments, a source's error, no results" } td { "A tool error with the reason" } td { span.pill.p-bad { "error" } } }
                    tr { td { "The client goes away while the call runs" } td { "Nothing" } td { span.pill.p-bad { "error" } } }
                    tr { td { "One of several sources failed" } td { "The others' results, with that source's error under " code { "sources" } } td { span.pill.p-ok { "ok" } } }
                    tr { td { "Success" } td { "JSON text, or image content" } td { span.pill.p-ok { "ok" } } }
                }
            } }

            // ----- watches
            (h2("watches", "Watches"))
            p.section-intro {
                "With " (tool_link("watch")) ", an account saves a CQL query or a list of patents, and the server reruns it in "
                "the background and keeps what changed. The model reads the changes later with " code { "action: \"changes\"" }
                ", for instance at the start of a weekly review."
            }
            div.grid.g2 {
                div.card {
                    h4 { "Query watch" }
                    p { "New publications matching a query. Each run searches the publications of the last "
                        (watch::LAG_DAYS) " days before the previous run (" (watch::FIRST_LOOKBACK_DAYS) " days the first "
                        "time), because OPS loads publications days to weeks after they appear, and reports those not seen "
                        "in the last " (watch::KEEP_SEEN_DAYS) " days. A run reads at most " (watch::MAX_PAGES)
                        " pages of 100, one search request each." }
                }
                div.card {
                    h4 { "Numbers watch" }
                    p { "The legal status of up to " (watch::MAX_NUMBERS) " publications. Each run fetches their legal "
                        "events, one inpadoc request per number, and reports new events, new publications under a number "
                        "(the grant), a new office status, newly lapsed countries and a changed expiry estimate." }
                }
            }
            div.table { table { tbody {
                tr { td.n { strong { "When" } } td {
                    "Weekly by default, or daily, between " (watch_from) ":00 and " (watch_to) ":00 server time ("
                    code { "ANTERIA_WATCH_HOURS" } "), so that runs do not compete with daytime use." } }
                tr { td.n { strong { "Quota" } } td {
                    "Due watches run one at a time, each in its owner's turn of the fair line and paced like any call. "
                    "Each watch counts the OPS requests of its runs, shown on the admin Watches page; they are not "
                    "counted in the owner's daily limits." } }
                tr { td.n { strong { "First run" } } td { "Takes a baseline and reports nothing." } }
                tr { td.n { strong { "Limits" } } td {
                    "At most " (watch::MAX_WATCHES) " watches per account. Changes are kept " (watch::KEEP_CHANGES_DAYS)
                    " days." } }
                tr { td.n { strong { "Permissions" } } td {
                    "A watch is skipped, with an error the owner sees, when its owner is disabled or may no longer call "
                    code { "watch" } " or the tool it relies on (" (tool_link("published_search")) " or " (tool_link("legal"))
                    ")." } }
            } } }
            (shot("admin-watches.webp", "The admin Watches page: three watches, each with its owner, its query or numbers, frequency, next run and request counts, and Run now and Delete buttons.", html! {
                "The admin Watches page lists every account's watches. " strong { "Run now" } " runs one at once, at any hour, "
                "and spends quota now."
            }))

            // ----- administration
            (h2("admin", "Administration"))
            p.section-intro {
                "The admin pages, under " a href="/admin" { code { "/admin" } } ", are where the operator of this server "
                "manages accounts, enters the credentials and keys of the outside services, tailors the "
                "workflows and follows usage. The admin account is created by the install wizard on first start, "
                "with optional two-factor sign-in, and managed under Account."
            }
            (shot("admin-dashboard.webp", "The admin dashboard: filters by account, token and period, the Overview, Services and Tools tabs, tool calls and service requests, calls per day, the busiest services and tools, and recent calls.", html! {
                "The dashboard: tool calls and requests to the outside services, filtered by account, token and period, "
                "in three tabs (Overview, Services, Tools). Each service and each tool has its own view; a service's "
                "shows its quota (OPS's fair use, OpenAlex's budget, CORE's rate limit, Brave's monthly quota). "
                "Every account sees the same pages, limited to its own calls."
            }))
            div.table.admin-pages { table {
                thead { tr { th { "Page" } th { "What it is for" } } }
                tbody {
                    tr { td.n { strong { "Dashboard" } } td { "Tool calls and requests to each outside service, by account, token and period; each service's quota (OPS's fair use among them) in its own view. Every account sees its own." } }
                    tr { td.n { strong { "Activity" } } td { "Every tool call with its account, outcome, size and duration, and what admins and accounts changed (audit log)." } }
                    tr { td.n { strong { "Accounts" } } td { "Who signs in: role, required two-factor sign-in, setup link, and the ceiling of their tokens (tools, outside services, per-minute and daily limits, " code { "max_chars" } "), with their tokens." } }
                    tr { td.n { strong { "Tokens" } } td { "Each account's own MCP keys, narrowed to some tools and services, with their own limits and expiry." } }
                    tr { td.n { strong { "Tools" } } td { "Each tool as the model reads it, who may call it, the prompts that rely on it, and its use." } }
                    tr { td.n { strong { "Resources" } } td { "Markdown guides added by the admin, served to every key under " code { "anteria://guides/" } "." } }
                    tr { td.n { strong { "Watches" } } td { "Every account's watches, their next run and requests, with Run now and Delete." } }
                    tr { td.n { strong { "Services" } } td { "Each outside service: what it needs, which tools call it and what they send, how it last answered, and its key or credentials (stored encrypted, tested on save)." } }
                    tr { td.n { strong { "Settings" } } td { "The CPC title index, the OPS query log switch, and how stored secrets are encrypted." } }
                }
            } }
            h3 { "Accounts, tokens and permissions" }
            p {
                "People sign in to accounts; MCP clients send a token's key. An admin creates an account, sets its "
                "ceiling (the tools and outside services its tokens may use, and limits for all of them together) and "
                "passes on a one-time setup link, with which the person chooses their password; two-factor sign-in is "
                "optional, and an admin can require it. Each account then creates its own tokens on its Tokens page, "
                "each narrowed to some tools and services, with lower limits and an expiry date if wanted. Each tool "
                "shows what it sends outside the server, so that work on unpublished inventions can be kept to tools "
                "that send no " span.pill.p-search { "content query" } ". A key is shown once: only its hash is stored."
            }
            (shot("admin-user.webp", "An account's page: calls and data today against the limits, calls per day over 30 days, the tools it used and its tokens, with their tools, services, calls today and expiry.", html! {
                "An account's page: usage against its limits, the tools it used and its tokens."
            }))
            (shot("admin-tokens.webp", "An account's Tokens page: two tokens with their key prefix, status, tools and services (a number, or as the account), calls today against the token's own limit, expiry and last use.", html! {
                "The Tokens page of an account: each client gets its own key, narrowed to the tools and services it needs."
            }))
            div.callout { (ic("info")) p {
                "Clients read the list of tools when they connect, so a token shows a newly allowed tool after its client reconnects."
            } }
            h3 { "Outside services" }
            p {
                "Each service's card on the Services page says what it needs. EPO OPS needs a consumer key and secret for "
                "the patent tools; the USPTO a key for US full text; Brave Search a key for " (tool_link("web_search"))
                ", which is hidden from every key until it is set. OpenAlex and CORE work without one, with a small "
                "allowance shared by everyone on the server's IP address, and a free key raises it; the others need "
                "nothing. Credentials and keys are entered on the service's card, tested before they are saved, and stored "
                "encrypted. The page keeps each service's last success and failure across restarts, says "
                "what to do when a service refuses a key, and warns 15 days before the USPTO deletes a key left unused "
                "for 90 days. Crossref can be sent a contact address with each request, and OpenAlex asked to email a "
                "free key; that address is set on the admin's Account page and never shown here."
            }
            (shot("admin-services.webp", "The admin Services page: a row of services with their status, then a card per outside service with its operator, what it needs, the tools that use it and what they send, its last answer and what its terms say about request logs.", html! {
                "The Services page: one card per outside service, with the same facts as " a href="#data" { "Where requests go" } "."
            }))
            // ----- tools
            (h2("tools", "Tools"))
            p.section-intro {
                "Each tool is a permission, in an account's ceiling and narrowed per token, except " (tool_link("continue_result")) ", which comes with any "
                "tool whose results can be cut, and " (tool_link("read_guide")) ", which comes with any tool. All are read-only, except "
                @for (i, t) in writers.iter().enumerate() { @if i > 0 { ", " } (tool_link(t.name)) }
                ", which saves data on this server (never anywhere else), and "
                @for (i, t) in ask_first.iter().enumerate() { @if i > 0 { ", " } (tool_link(t.name)) }
                ", which changes nothing but is marked so that clients ask before running it: one call can use much of "
                "the search quota every user shares. Descriptions are those a key with every tool "
                "receives; a key without some tools gets them without the passages that point to those tools."
            }
            @for (i, t) in list.iter().enumerate() {
                @if i == 0 || list[i - 1].group != t.group { div.group-h { h3 { (t.group) } } }
                (tool_card(t, &limits, &names))
            }

            // ----- prompts
            @if !prompts::catalog().is_empty() {
                (h2("prompts", "Prompts"))
                p {
                    "Ready-made workflows a user picks in their client (in Claude Code: " code { "/mcp__<server>__<prompt>" }
                    "). A prompt is listed only to keys that may call its required tools, and steps that use an optional tool "
                    "are left out for keys that may not. The administrator may have tailored their text on this server."
                }
                div.grid.g2 {
                    @for p in prompts::catalog() {
                        @let opt = optional_tools(p);
                        div.card.prompt {
                            div { code.nm { (p.name) } h3 { (p.title) } }
                            p { (p.description) }
                            div {
                                div.lab { "Arguments" }
                                div.args { @for a in p.args {
                                    div { code { (a.name) } @if a.required { span.pill.p-search.plain { "required" } " " } (a.description) }
                                } }
                            }
                            div {
                                div.lab { "Requires" }
                                div.chips { @for n in p.requires { a.chip href={ "#tool-" (n) } { (n) } } }
                            }
                            @if !opt.is_empty() {
                                div {
                                    div.lab { "Uses when allowed" }
                                    div.chips { @for n in &opt { a.chip href={ "#tool-" (n) } { (n) } } }
                                }
                            }
                        }
                    }
                }
            }

            // ----- skills
            @if !skills::catalog().is_empty() {
                (h2("skills", "Skills"))
                p {
                    "The same workflows as skills (MCP Skills extension, SEP-2640), which the model loads by itself when a task "
                    "matches their description; in Claude Code, also " code { "/<server>:<skill>" } ". A skill has no arguments: "
                    "its text says in words what the prompt decides from them, and it is listed to the keys that may run its "
                    "prompt, with the steps for the tools they may call. Each skill carries the CQL guide and the glossary under "
                    code { "references/" } ". The administrator may have tailored their text on this server. "
                    "Clients without skill support keep the prompts."
                }
                div.grid.g2 {
                    @for s in skills::catalog() {
                        div.card.prompt {
                            div { code.nm { (s.uri()) } h3 { (s.name) } }
                            p { (s.description) }
                            div {
                                div.lab { "Same workflow as the prompt" }
                                div.chips { a.chip href="#prompts" { (s.prompt) } }
                            }
                        }
                    }
                }
            }

            // ----- resources
            (h2("resources", "Resources"))
            p { "The same for every key, read with " code { "resources/read" } ". Many clients show resources to the model only when the user attaches them, so the same guides are also a tool, " (tool_link("read_guide")) ", which every key may call and the tool descriptions point to. The admin may add more guides, under the same " code { "anteria://guides/" } " prefix; " code { "resources/list" } " shows them all." }
            @for g in guides::catalog() {
                a.card.res href={ "/doc/" (g.name) } {
                    span.ic { (ic("book")) }
                    div {
                        div { strong { (g.title) } " " code { (g.uri) } }
                        div style="font-size:14px;color:var(--text-2);margin-top:4px" { (g.description) }
                    }
                    span.go { (ic("arrow")) }
                }
            }

            // ----- configuration
            (h2("config", "Configuration"))
            p { "Environment variables read at startup. OPS credentials, the keys of other services, accounts and limits are set in the admin pages instead. The values shown are this server's." }
            div.table { table {
                thead { tr { th { "Variable" } th { "Meaning" } th { "Here" } } }
                tbody {
                    tr { td { code { "ANTERIA_BIND" } } td { "Address and port to listen on" } td.n { "—" } }
                    tr { td { code { "ANTERIA_ADMIN_USER" } } td { "With " code { "ANTERIA_ADMIN_PASSWORD" } ": replaces the admin password at each start and turns two-factor sign-in off, to recover from a lockout" } td.n { "—" } }
                    tr { td { code { "ANTERIA_MAX_RESPONSE_CHARS" } } td { "Default response limit" } td.n { (thousands(c.max_response_chars)) } }
                    tr { td { code { "ANTERIA_MAX_RESPONSE_CHARS_CEILING" } } td { "Most a call may ask for" } td.n { (thousands(c.max_response_chars_ceiling)) } }
                    tr { td { code { "ANTERIA_RESULT_CACHE_MB" } } td { "Room for result rests, a quarter of it for search pages; 0 turns it off" } td.n { (c.result_cache_mb) " MB" } }
                    tr { td { code { "ANTERIA_RESULT_CACHE_MINUTES" } } td { "How long rests and cached searches are kept" } td.n { (c.result_cache_minutes) " min" } }
                    tr { td { code { "ANTERIA_ALLOWED_ORIGINS" } } td { "Browser origins allowed to call " code { "/mcp" } } td.n { "—" } }
                    tr { td { code { "ANTERIA_DATABASE" } } td { "SQLite database; " code { "ANTERIA_CPC_TITLES" } " for the CPC title index" } td.n { "—" } }
                    tr { td { code { "ANTERIA_MASTER_KEY" } } td { "Key sealing the stored credentials, else " code { "ANTERIA_KEY_FILE" } ", else kept in the database under a passphrase" } td.n { "—" } }
                    tr { td { code { "ANTERIA_COOKIE_SECURE" } } td { "Secure admin cookie, behind HTTPS" } td.n { "—" } }
                    tr { td { code { "ANTERIA_TRUST_PROXY" } } td { "Behind a reverse proxy that sets " code { "X-Forwarded-For" } ": failed sign-ins are also counted per client address" } td.n { "—" } }
                    tr { td { code { "ANTERIA_USAGE_RETENTION_DAYS" } } td { "Days of usage log kept (0 keeps all)" } td.n { (c.usage_retention_days) } }
                    tr { td { code { "ANTERIA_WATCH_HOURS" } } td { "Night window of watch runs, server local time, as " code { "1-6" } } td.n { (watch_from) ":00–" (watch_to) ":00" } }
                    tr { td { code { "ANTERIA_OPS_BASE_URL" } } td { "OPS address, for a test double" } td.n { "—" } }
                }
            } }
        }
        footer.foot {
            span { "Anteria · generated by this server, figures as of " (now) }
            span { a href="#overview" { "Back to top" } }
        }
    };
    page("Documentation · Anteria", "Documentation", sidebar, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rich_marks_quoted_identifiers_and_links_tools() {
        let names = ["published_retrieve", "family"];
        let h = rich(
            "Pass the 'continuation'; OPS's limit, use published_retrieve or 'a b'. Don't.",
            &names,
        );
        assert!(h.contains("<code>continuation</code>"), "{h}");
        assert!(h.contains("OPS's limit"), "{h}");
        assert!(h.contains("href=\"#tool-published_retrieve\""), "{h}");
        assert!(h.contains("<code>a b</code>") && h.contains("Don't."), "{h}");
        // A tool name without an underscore is also a plain word, so it stays text.
        assert!(!rich("the family members", &names).contains("<a"));
        assert_eq!(rich("<b>&", &names), "&lt;b&gt;&amp;");
    }

    #[test]
    fn markdown_renders_the_guide() {
        let (body, title, toc) = markdown(guides::find(guides::CQL_URI).unwrap().text);
        assert_eq!(title, "CQL for published_search");
        assert!(toc.iter().any(|(id, _)| id == "indices"), "{toc:?}");
        assert!(
            body.contains("<table>")
                && body.contains("<li>")
                && body.contains("<code>pa=siemens</code>")
        );
        assert!(!body.contains("|---"), "separator rows dropped");
        assert!(!body.contains("**"), "bold rendered");
        assert_eq!(
            md_inline("a *b* `<c>` [d](https://x.org)"),
            "a <em>b</em> <code>&lt;c&gt;</code> <a href=\"https://x.org\">d</a>"
        );
    }
}
