//! Server-rendered admin pages (maud escapes all interpolated text).

use super::{Session, UserForm};
use crate::db::{
    AuditRow, CustomResource, DayPoint, PromptOverride, SkillOverride, ToolBreakdown, ToolUserRow,
    UnknownCpcRow, UsageRow, UsageSummary, User,
};
use crate::ops::OpsStatus;
use crate::prompts::{self, PromptDef, Texts};
use crate::secrets::KeySource;
use crate::skills::{self, SkillDef, SkillTexts};
use crate::tools::{self, ToolDef};
use maud::{html, Html as Markup, DOCTYPE};

/// `s` put on the page as it is: only for text that is already HTML (or CSS, or a script).
pub(super) fn pre_escaped(s: impl Into<String>) -> Markup {
    Markup::from_already_escaped(s.into())
}

mod stats;
pub use stats::*;

/// The admin pages' style sheet (one dark theme).
const CSS: &str = r#"
:root{color-scheme:dark;--bg:#0E1116;--bar:#12161C;--panel:#151A21;--well:#0E1116;--raise:#1C232D;--line:#232A33;--line-2:#2B3440;
--row:#1E252E;--text:#E6EAF0;--muted:#9AA4B2;--accent:#7DD3FC;--accent-ink:#0B1220;--ok:#34D399;--warn:#FCD34D;--bad:#FCA5A5;
--sans:"IBM Plex Sans",ui-sans-serif,system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;
--mono:"JetBrains Mono",ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;--side:232px}
*{box-sizing:border-box}html{background:var(--bg)}
body{margin:0;background:var(--bg);color:var(--text);font:14px/1.55 var(--sans);-webkit-font-smoothing:antialiased}
a{color:var(--accent);text-decoration:none}a:hover{color:#BAE6FD}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px;border-radius:4px}
svg.i{width:16px;height:16px;flex:none;vertical-align:-3px}
.side{position:fixed;top:0;left:0;bottom:0;z-index:40;width:var(--side);display:flex;flex-direction:column;background:var(--bar);border-right:1px solid var(--line)}
.side .top{display:flex;align-items:center;min-height:60px;padding:0 20px;border-bottom:1px solid var(--line);flex:none}
.brand{display:flex;align-items:center;gap:10px;color:var(--text);font:600 15px var(--mono)}.brand img{display:block}
.brand:hover{color:var(--text)}
nav{flex:1;overflow-y:auto;padding:12px;scrollbar-width:thin}
nav .grp{margin:14px 10px 6px;font-size:11px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);opacity:.8}nav .grp:first-child{margin-top:4px}
nav a{display:flex;align-items:center;gap:10px;min-height:38px;padding:0 10px;border-radius:8px;color:var(--muted)}
nav a:hover{color:var(--text);background:var(--raise)}nav a.on{background:var(--raise);color:var(--text);font-weight:500;box-shadow:inset 2px 0 0 var(--accent)}
nav a.on svg.i{color:var(--accent)}
form.who{display:flex;align-items:center;gap:10px;padding:12px 12px 12px 20px;border-top:1px solid var(--line);color:var(--muted);font-size:13px;flex:none}
.who span{display:inline-flex;align-items:center;gap:6px;flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.mbar,#nav-t{display:none}
.side~main{margin-left:var(--side)}
@media (max-width:860px){
  .mbar{display:flex;position:sticky;top:0;z-index:30;align-items:center;gap:12px;min-height:56px;padding:0 16px;background:var(--bar);border-bottom:1px solid var(--line)}
  .mbar label{margin:0;cursor:pointer}
  .side{transform:translateX(-102%);transition:transform .2s ease;box-shadow:0 0 40px rgba(0,0,0,.5)}
  #nav-t:checked~.side{transform:none}
  #nav-t:checked~.scrim{display:block;position:fixed;inset:0;z-index:35;background:rgba(0,0,0,.45);margin:0}
  #nav-t:focus-visible~.mbar label{outline:2px solid var(--accent);outline-offset:2px}
  .side~main{margin-left:0}
}
.scrim{display:none}
main{max-width:1240px;margin:0 auto;padding:28px clamp(16px,3vw,32px) 64px}
.side~main{max-width:none}.side~main>.wrap{max-width:1240px;margin:0 auto}
h1{font-size:22px;font-weight:600;margin:0 0 4px;display:flex;align-items:center;gap:10px;flex-wrap:wrap}
h2{font-size:14px;font-weight:600;margin:0 0 14px;display:flex;align-items:center;gap:8px}h2 svg.i{color:var(--accent)}
h3.sec{font-size:14px;font-weight:600;margin:0 0 10px;display:flex;align-items:center;gap:8px}h3.sec svg.i{color:var(--accent)}
h2 .aside{margin-left:auto;font-size:12px;font-weight:400;color:var(--muted)}
.sub{color:var(--muted);margin:0 0 20px}
.grid{display:grid;gap:20px}.g4{grid-template-columns:repeat(auto-fit,minmax(190px,1fr))}.g2{grid-template-columns:repeat(auto-fit,minmax(340px,1fr))}
.card{background:var(--panel);border:1px solid var(--line);border-radius:12px;padding:20px;min-width:0}
.strip{display:grid;grid-template-columns:repeat(auto-fit,minmax(190px,1fr));background:var(--panel);border:1px solid var(--line);border-radius:12px;overflow:hidden}
.strip .stat{padding:18px 20px;border-right:1px solid var(--line);border-bottom:1px solid var(--line);margin:0 -1px -1px 0}
.stat .l{font-size:12px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);display:flex;align-items:center;gap:8px}
.stat .v{font:600 28px/1.25 var(--mono);margin:6px 0 2px;font-variant-numeric:tabular-nums}.stat .h{color:var(--muted);font-size:13px}
.stat .v.warn{color:var(--warn)}.warn{color:var(--warn)}
.svc-index{display:flex;flex-wrap:wrap;gap:6px;margin:16px 0 4px}
.svc-index a{display:inline-flex;align-items:center;gap:6px;padding:3px 10px;border:1px solid var(--line);border-radius:999px;font-size:13px;color:var(--muted)}
.svc-index a:hover{color:var(--text);border-color:var(--muted)}
@media (max-width:560px){table.kv tbody th,table.kv tbody td{display:block;width:auto}table.kv tbody th{padding-bottom:0}table.kv tbody td{border-top:0;padding-top:2px}}
table{width:100%;border-collapse:collapse;font-variant-numeric:tabular-nums}
th,td{text-align:left;padding:8px 10px;border-top:1px solid var(--row);vertical-align:top}
thead th{border-top:0;font-size:12px;color:var(--muted);font-weight:500;text-transform:lowercase;letter-spacing:.02em}
tbody tr:hover td{background:#18202A}
tbody th{color:var(--muted);font-weight:500;width:170px}
.scroll{overflow-x:auto}.r{text-align:right}.muted{color:var(--muted)}.mono{font-family:var(--mono);font-size:13px}
.badge{white-space:nowrap;display:inline-flex;align-items:center;gap:6px;padding:1px 9px;border-radius:999px;font:600 12px var(--mono);background:var(--raise);border:1px solid var(--line-2)}
.badge::before{content:"";width:7px;height:7px;border-radius:50%;background:currentColor}
.b-ok{color:var(--ok)}.b-trust{color:var(--accent)}.b-error,.b-bad{color:var(--bad)}.b-limited,.b-denied,.b-warn{color:var(--warn)}.b-job{color:var(--muted)}
.svc{display:grid;grid-template-columns:minmax(110px,1fr) auto auto;align-items:center;gap:6px 14px;font:13px var(--mono)}
.svc .n{display:flex;align-items:center;gap:8px}.svc .c{color:var(--muted)}.svc .lim{text-align:right}
.dot{width:8px;height:8px;border-radius:50%;display:inline-block;flex:none}
.green{background:var(--ok)}.yellow{background:var(--warn)}.red{background:#F87171}.black{background:#000;outline:2px solid #F87171}
.meter{height:6px;background:var(--line);border-radius:3px;overflow:hidden;margin-top:6px}.meter>span{display:block;height:100%;background:var(--accent)}
.meter.hot>span{background:#F87171}
.facts{display:flex;flex-wrap:wrap;gap:6px 24px;color:var(--muted);font-size:13px;border-top:1px solid var(--line);padding-top:12px;margin-top:14px}
.facts strong{color:var(--text);font-weight:600}
.log{font:12.5px/1.65 var(--mono);background:var(--well);border:1px solid var(--row);border-radius:8px;padding:10px 12px;overflow-x:auto}
.log div{white-space:nowrap}.log .t{color:var(--muted)}.log .ok{color:var(--ok);font-weight:600}.log .error{color:var(--bad);font-weight:600}
.log .denied,.log .limited{color:var(--warn);font-weight:600}
form.inline{display:inline}label{display:block;font-weight:500;margin:14px 0 6px}.hint{color:var(--muted);font-weight:400;font-size:12px}
input[type=text],input[type=email],input[type=password],input[type=number],input[type=date],textarea{width:100%;padding:9px 12px;border:1px solid var(--line-2);border-radius:8px;background:var(--well);color:var(--text);font:inherit}
input[type=file]{color:var(--muted);font:inherit;max-width:100%}
input[type=file]::file-selector-button{margin-right:12px;min-height:40px;padding:0 14px;border-radius:8px;border:1px solid var(--line-2);background:var(--raise);color:var(--text);font:inherit;font-weight:500;cursor:pointer}
input:focus,textarea:focus{outline:none;border-color:var(--accent);box-shadow:0 0 0 3px rgba(125,211,252,.18)}
input[type=checkbox]{accent-color:var(--accent);width:16px;height:16px;margin-top:3px}
textarea{min-height:72px}
.btn{display:inline-flex;align-items:center;gap:8px;min-height:40px;padding:0 14px;border-radius:8px;border:1px solid var(--line-2);background:var(--raise);color:var(--text);font:inherit;font-weight:500;cursor:pointer;white-space:nowrap}
.btn:hover{border-color:var(--muted);color:var(--text)}.btn.primary{background:var(--accent);border-color:var(--accent);color:var(--accent-ink);font-weight:600}
.btn.primary:hover{background:#BAE6FD;border-color:#BAE6FD;color:var(--accent-ink)}.btn.danger{color:var(--bad)}.btn.danger:hover{border-color:var(--bad)}
.btn.icon{width:40px;padding:0;justify-content:center;color:var(--muted)}
.actions{display:flex;gap:8px;flex-wrap:wrap;align-items:center}
.row{display:flex;gap:16px;flex-wrap:wrap}.row>div{flex:1;min-width:180px}
.tools{display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:2px 16px}
.tools label{font-weight:400;margin:0;display:flex;gap:10px;align-items:flex-start;padding:6px 8px;border-radius:8px}.tools label:hover{background:var(--raise)}
.gf{margin:4px 0 8px;padding:10px 12px;border:1px solid var(--line);border-radius:10px}
.gf-row{display:flex;flex-wrap:wrap;gap:6px 8px;align-items:center;margin:3px 0}.gf-l{width:72px;font-size:13px;color:var(--muted)}
label.gf-chip{margin:0;font-weight:400;font-size:13px;display:inline-flex;gap:6px;align-items:center;padding:3px 10px;border:1px solid var(--line);border-radius:999px;cursor:pointer}
label.gf-chip:has(input:checked){background:var(--raise);border-color:var(--muted)}
.tools label.gf-dim{opacity:.45}
.tools label.srv-off{opacity:.55}.tools label.srv-off input{cursor:not-allowed}
.tools label.gr-out{opacity:.5}.tools label.gr-out input{cursor:not-allowed}
.gr-note{font-size:12px;color:var(--muted)}.tools label.gr-limited .gr-note{color:var(--warn)}
.btn.sm{min-height:28px;padding:0 10px;font-size:13px}
tr.srv-off td:not(.srv){opacity:.55}
.tools .g{grid-column:1/-1;font:600 12px var(--mono);margin-top:14px;color:var(--muted);text-transform:uppercase;letter-spacing:.08em}
.check{display:flex;gap:8px;align-items:center;font-weight:500;margin-top:14px}
.flash{display:flex;gap:10px;align-items:flex-start;padding:10px 14px;border-radius:8px;margin-bottom:16px;background:rgba(52,211,153,.08);border:1px solid rgba(52,211,153,.35)}
.flash svg.i{margin-top:2px;color:var(--ok)}
.flash.err{color:var(--bad);background:rgba(248,113,113,.08);border-color:rgba(248,113,113,.4)}.flash.err svg.i{color:var(--bad)}
.key{font:15px var(--mono);padding:14px;background:var(--well);border:1px dashed var(--accent);border-radius:8px;word-break:break-all;user-select:all}
.tabs{display:flex;flex-wrap:wrap;gap:4px;border-bottom:1px solid var(--line);margin:0 0 20px}
.tabs a{display:inline-flex;align-items:center;gap:8px;padding:9px 14px;color:var(--muted);border-bottom:2px solid transparent;margin-bottom:-1px}
.tabs a:hover{color:var(--text)}.tabs a.on{color:var(--text);border-bottom-color:var(--accent)}.tabs a.on svg.i{color:var(--accent)}
table.num td.r,table.num td.muted{white-space:nowrap}
.filters{display:flex;flex-wrap:wrap;gap:10px 14px;align-items:flex-end;margin:0 0 16px}
.filters label{margin:0 0 4px;font-size:12px;font-weight:500;color:var(--muted)}.filters div{min-width:0}
select{min-height:40px;max-width:100%;padding:0 32px 0 12px;border:1px solid var(--line-2);border-radius:8px;background:var(--well);color:var(--text);font:inherit}
select:focus{outline:none;border-color:var(--accent);box-shadow:0 0 0 3px rgba(125,211,252,.18)}
.chart svg{width:100%;height:150px;display:block}.chart rect.b{fill:var(--accent)}.chart line{stroke:var(--line)}.chart text{fill:var(--muted);font:10px var(--mono)}
.head{display:flex;justify-content:space-between;align-items:flex-start;gap:16px;flex-wrap:wrap;margin-bottom:20px}
.head .sub{margin:0}
.back{display:inline-flex;align-items:center;gap:6px;margin:0 0 12px;color:var(--muted)}.back:hover{color:var(--text)}
.qr{display:inline-block;background:#fff;padding:12px;border-radius:8px;line-height:0}.qr svg{width:200px;height:200px}
input[type=radio]{accent-color:var(--accent);width:16px;height:16px;margin-top:3px}
.login{max-width:380px;margin:12vh auto}.login .brand{margin-bottom:18px}
pre.cfg{background:var(--well);border:1px solid var(--line);border-radius:8px;padding:12px;overflow-x:auto;font:12px/1.6 var(--mono)}
code.mono{background:var(--well);border:1px solid var(--row);border-radius:6px;padding:1px 6px}
textarea.code{font:12.5px/1.6 var(--mono);min-height:460px;resize:vertical;tab-size:4}
pre.preview{white-space:pre-wrap;word-break:break-word;background:var(--well);border:1px solid var(--line);border-radius:8px;padding:12px;font:12.5px/1.6 var(--mono);max-height:560px;overflow:auto;margin:0}
.flash.warn{color:var(--warn);background:rgba(252,211,77,.07);border-color:rgba(252,211,77,.35)}.flash.warn svg.i{color:var(--warn)}
details>summary{cursor:pointer;color:var(--accent);margin:4px 0}details[open]>summary{margin-bottom:10px}
.syntax td,.syntax th{font-size:13px}.syntax code{font:12.5px var(--mono);white-space:nowrap}
.params td{font-size:13px}.params code{font:12.5px var(--mono)}.params .k{white-space:nowrap}
.chips{display:flex;flex-wrap:wrap;gap:6px}.chip{font:12px var(--mono);padding:2px 8px;border-radius:6px;background:var(--well);border:1px solid var(--row);color:var(--muted)}
.chip.on{color:var(--text);border-color:var(--line-2)}.chip.off{text-decoration:line-through;opacity:.7}
tr.grp td{font:600 12px var(--mono);color:var(--muted);text-transform:uppercase;letter-spacing:.08em;padding-top:18px;background:none!important}
.desc{white-space:pre-wrap;word-break:break-word;margin:0}
.md{background:var(--well);border:1px solid var(--line);border-radius:8px;padding:4px 18px 12px;max-height:640px;overflow:auto;word-break:break-word}
.md h1,.md h2,.md h3{margin:18px 0 8px}.md h1{font-size:20px}.md h2{font-size:16px}.md h3{font-size:14px}
.md code{font:12.5px var(--mono);background:var(--raise);border-radius:4px;padding:1px 5px}
.md pre{background:var(--bg);border:1px solid var(--row);border-radius:8px;padding:10px 12px;overflow-x:auto}.md pre code{background:none;padding:0}
.md table{margin:8px 0}.md blockquote{margin:8px 0;padding-left:12px;border-left:3px solid var(--line-2);color:var(--muted)}
.md hr{border:0;border-top:1px solid var(--line)}
"#;

/// Inline outline icons (24×24, stroke = currentColor), so the admin pages load nothing external.
pub(super) fn icon(name: &str) -> Markup {
    let paths = match name {
        "menu" => r#"<path d="M4 6h16"/><path d="M4 12h16"/><path d="M4 18h16"/>"#,
        "dashboard" => r#"<path d="M3 12h4l3-8 4 16 3-8h4"/>"#,
        "users" => {
            r#"<circle cx="8" cy="8" r="4"/><path d="M2 21v-1a6 6 0 0 1 12 0v1"/><path d="M15 4.5a4 4 0 0 1 0 7"/><path d="M18 21v-1a6 6 0 0 0-3-5.2"/>"#
        }
        "user" | "account" => {
            r#"<circle cx="12" cy="8" r="4"/><path d="M4 21v-1a7 7 0 0 1 14 0v1"/>"#
        }
        "activity" => r#"<path d="M4 6h16M4 12h16M4 18h10"/>"#,
        "settings" => {
            r#"<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>"#
        }
        "refresh" => r#"<path d="M21 12a9 9 0 1 1-2.64-6.36L21 8"/><path d="M21 3v5h-5"/>"#,
        "logout" | "power" => r#"<path d="M12 2v10"/><path d="M18.4 6.6a9 9 0 1 1-12.8 0"/>"#,
        "calls" => r#"<path d="M13 2 3 14h9l-1 8 10-12h-9l1-8z"/>"#,
        "data" => {
            r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m7 10 5 5 5-5"/><path d="M12 15V3"/>"#
        }
        "refused" => r#"<circle cx="12" cy="12" r="9"/><path d="m5.6 5.6 12.8 12.8"/>"#,
        "active" => {
            r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="m16 11 2 2 4-4"/>"#
        }
        "server" => {
            r#"<rect x="2" y="4" width="20" height="6" rx="1.5"/><rect x="2" y="14" width="20" height="6" rx="1.5"/><path d="M6 7h.01M6 17h.01"/>"#
        }
        "chart" => r#"<path d="M3 3v18h18"/><path d="m7 15 4-4 3 3 5-6"/>"#,
        "tool" | "tools" => {
            r#"<path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.8-3.8a6 6 0 0 1-7.9 7.9l-6.9 6.9a2.1 2.1 0 0 1-3-3l6.9-6.9a6 6 0 0 1 7.9-7.9z"/>"#
        }
        "terminal" => {
            r#"<rect x="2" y="4" width="20" height="16" rx="2"/><path d="m6 9 3 3-3 3"/><path d="M12 15h5"/>"#
        }
        "audit" => r#"<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>"#,
        "plus" => r#"<path d="M12 5v14M5 12h14"/>"#,
        "key" | "tokens" => {
            r#"<circle cx="7.5" cy="15.5" r="4.5"/><path d="m10.7 12.3 9.8-9.8"/><path d="m16 7 3 3"/><path d="m19 4 2 2"/>"#
        }
        "trash" => {
            r#"<path d="M3 6h18"/><path d="M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/>"#
        }
        "back" => r#"<path d="M19 12H5M12 19l-7-7 7-7"/>"#,
        "arrow" => r#"<path d="M5 12h14M13 5l7 7-7 7"/>"#,
        "check" => r#"<circle cx="12" cy="12" r="9"/><path d="m8 12 3 3 5-6"/>"#,
        "alert" => r#"<path d="M12 3 2 20h20z"/><path d="M12 10v4M12 17h.01"/>"#,
        "lock" => {
            r#"<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#
        }
        "save" => {
            r#"<path d="M5 3h11l5 5v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/><path d="M7 3v5h8"/><path d="M7 21v-7h10v7"/>"#
        }
        "test" => r#"<path d="M22 12h-4l-3 9L9 3l-3 9H2"/>"#,
        "mail" => r#"<rect x="3" y="5" width="18" height="14" rx="2"/><path d="m3 7 9 6 9-6"/>"#,
        "services" => {
            r#"<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/>"#
        }
        "watches" => {
            r#"<path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>"#
        }
        "book" | "resources" => {
            r#"<path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20V3H6.5A2.5 2.5 0 0 0 4 5.5z"/><path d="M4 19.5A2.5 2.5 0 0 0 6.5 22H20v-5"/>"#
        }
        "upload" => {
            r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m17 8-5-5-5 5"/><path d="M12 3v12"/>"#
        }
        "prompts" => {
            r#"<path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/><path d="M8 9h8M8 13h5"/>"#
        }
        "skills" => {
            r#"<path d="M12 3l1.9 5.8L20 10.7l-5 3.6 1.9 5.9L12 16.6l-4.9 3.6L9 14.3l-5-3.6 6.1-1.9z"/>"#
        }
        "copy" => {
            r#"<rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"/>"#
        }
        _ => "",
    };
    html! {
        svg.i viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" {
            (pre_escaped(paths))
        }
    }
}

/// Bytes in B, KB, MB or GB.
pub fn fmt_bytes(b: i64) -> String {
    let b = b as f64;
    if b < 1024.0 {
        format!("{b:.0} B")
    } else if b < 1_048_576.0 {
        format!("{:.1} KB", b / 1024.0)
    } else if b < 1_073_741_824.0 {
        format!("{:.1} MB", b / 1_048_576.0)
    } else {
        format!("{:.2} GB", b / 1_073_741_824.0)
    }
}

/// Unix seconds as "YYYY-MM-DD HH:MM UTC".
pub fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

/// How long ago `ts` was, in words ("3 min ago").
fn ago(ts: i64) -> String {
    let d = crate::db::now() - ts;
    match d {
        i64::MIN..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86_400),
    }
}

/// A limit as text; ∞ for none.
fn limit_text(v: Option<i64>) -> String {
    v.map(|v| v.to_string()).unwrap_or_else(|| "∞".into())
}

/// A whole page with the admin style sheet, plus `extra_css`.
pub(super) fn document(full_title: &str, extra_css: &str, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="robots" content="noindex";
                title { (full_title) }
                link rel="icon" href=(super::brand::url("favicon.ico"));
                style { (pre_escaped(CSS)) (pre_escaped(extra_css)) }
            }
            body { (body) script { (pre_escaped(ADMIN_JS)) } }
        }
    }
}

/// The sidebar menu: groups of (key, href, label); `key` names the icon and the `active` page.
type MenuItem = (&'static str, &'static str, &'static str);
/// The sidebar menu (see [`MenuItem`]).
const MENU: &[(&str, &[MenuItem])] = &[
    (
        "Overview",
        &[("dashboard", "/admin", "Dashboard"), ("activity", "/admin/activity", "Activity")],
    ),
    (
        "Configuration",
        &[
            ("users", "/admin/users", "Accounts"),
            ("tools", "/admin/tools", "Tools"),
            ("prompts", "/admin/prompts", "Prompts"),
            ("skills", "/admin/skills", "Skills"),
            ("resources", "/admin/resources", "Resources"),
            ("watches", "/admin/watches", "Watches"),
        ],
    ),
    (
        "Server",
        &[("services", "/admin/services", "Services"), ("settings", "/admin/settings", "Settings")],
    ),
    ("You", &[("tokens", "/admin/tokens", "Tokens"), ("account", "/admin/account", "Account")]),
];
/// The menu of an account that is not an admin.
const MEMBER_MENU: &[(&str, &[MenuItem])] = &[
    ("Overview", &[("dashboard", "/admin", "Dashboard")]),
    ("You", &[("tokens", "/admin/tokens", "Tokens"), ("account", "/admin/account", "Account")]),
];

/// A page: the sidebar and header for a signed-in session, or the bare content (sign-in, setup).
/// `active` names the menu entry to highlight.
pub fn layout(title: &str, session: Option<&Session>, active: &str, content: Markup) -> Markup {
    let Some(s) = session else {
        return document(&format!("{title} · Anteria"), "", html! { main { (content) } });
    };
    document(
        &format!("{title} · Anteria"),
        "",
        html! {
            // Narrow screens: the sidebar becomes a drawer, opened by this checkbox (no script).
            input #nav-t type="checkbox" aria-label="Menu";
            div.mbar {
                label for="nav-t" title="Menu" { (icon("menu")) }
                a.brand href="/admin" { (super::brand::admin_logo()) "Anteria" }
            }
            label.scrim for="nav-t" aria-hidden="true" {}
            aside.side {
                div.top { a.brand href="/admin" { (super::brand::admin_logo()) "Anteria" } }
                nav aria-label="Main" {
                    @let menu = if s.is_admin { MENU } else { MEMBER_MENU };
                    @for (group, items) in menu {
                        div.grp { (group) }
                        @for (key, href, label) in *items {
                            a.on[active == *key] href=(href) aria-current=[(active == *key).then_some("page")] { (icon(key)) (label) }
                        }
                    }
                    div.grp { "Help" }
                    a href="/doc" { (icon("book")) "Documentation" }
                }
                form.who method="post" action="/admin/logout" {
                    input type="hidden" name="csrf" value=(s.csrf);
                    span title=(s.username) { (icon("user")) " " (s.username) }
                    button.btn.icon type="submit" aria-label="Sign out" title="Sign out" { (icon("logout")) }
                }
            }
            main { div.wrap {
                @if s.password_in_config {
                    div.flash.warn role="alert" { (icon("alert")) div {
                        strong { "Your password is set in the server configuration." }
                        " " code.mono { "ANTERIA_ADMIN_PASSWORD" } " replaces the stored password at each start and turns two-factor sign-in off. "
                        "It is meant to get back in after a lockout: remove it from the configuration, restart, then set the password and two-factor sign-in under "
                        a href="/admin/account" { "Account" } "."
                    } }
                }
                (content)
            } }
        },
    )
}

/// A confirmation (`ok`) or error box.
pub(super) fn flash_box(ok: bool, content: Markup) -> Markup {
    html! { div.flash.err[!ok] role=(if ok { "status" } else { "alert" }) { (icon(if ok { "check" } else { "alert" })) div { (content) } } }
}

/// The hidden CSRF field every form posts (see `check_csrf`).
pub(super) fn csrf_field(s: &Session) -> Markup {
    csrf(s)
}

/// See [`csrf_field`].
fn csrf(s: &Session) -> Markup {
    html! { input type="hidden" name="csrf" value=(s.csrf); }
}

/// A call outcome as a coloured badge.
fn outcome_badge(o: &str) -> Markup {
    html! { span class={ "badge b-" (o) } { (o) } }
}

/// A chart of calls per day.
fn bar_chart(points: &[DayPoint]) -> Markup {
    bar_chart_of(points, "calls")
}

/// Bars per day; `unit` names what is counted ("calls", "requests").
fn bar_chart_of(points: &[DayPoint], unit: &str) -> Markup {
    let max = points.iter().map(|p| p.requests).max().unwrap_or(0).max(1) as f64;
    let n = points.len().max(1) as f64;
    let w = 600.0 / n;
    html! {
        div.chart {
            svg viewBox="0 0 600 140" preserveAspectRatio="none" role="img" aria-label={ (unit) " per day" } {
                line x1="0" x2="600" y1="5" y2="5" {} line x1="0" x2="600" y1="60" y2="60" {} line x1="0" x2="600" y1="115" y2="115" {}
                @for (i, p) in points.iter().enumerate() {
                    @let h = (p.requests as f64 / max) * 110.0;
                    @let x = i as f64 * w;
                    rect.b x=(format!("{:.1}", x + 1.0)) y=(format!("{:.1}", 115.0 - h)) width=(format!("{:.1}", (w - 2.0).max(1.0))) height=(format!("{:.1}", h.max(if p.requests > 0 { 1.0 } else { 0.0 }))) rx="2" {
                        title { (p.day) ": " (p.requests) " " (unit) ", " (fmt_bytes(p.bytes)) }
                    }
                    @if i % 5 == 0 || i + 1 == points.len() {
                        @let last = i + 1 == points.len();
                        text x=(format!("{:.1}", if last { 600.0 } else if i == 0 { 0.0 } else { x + w / 2.0 })) y="132" text-anchor=(if last { "end" } else if i == 0 { "start" } else { "middle" }) { (p.day) }
                    }
                }
            }
        }
        p.muted style="margin:4px 0 0;font-size:12px" { "peak " (max as i64) " " (unit) "/day · hover a bar for details" }
    }
}

/// A table of calls; `show_user` adds the account column.
fn usage_table(rows: &[UsageRow], show_user: bool) -> Markup {
    html! {
        @if rows.is_empty() {
            p.muted { "No calls yet." }
        } @else {
            div.scroll { table {
                thead { tr {
                    th { "Time" }
                    @if show_user { th { "Account" } }
                    th { "Tool" } th { "Outcome" } th.r { "Data" } th.r { "Duration" } th { "Detail" }
                }}
                tbody { @for r in rows { tr {
                    td.muted title=(fmt_ts(r.ts)) { (ago(r.ts)) }
                    @if show_user { td { a href={ "/admin/users/" (r.user_id) } { (r.user_name) } } }
                    td.mono { (tool_link(&r.tool)) }
                    td { (outcome_badge(&r.outcome)) }
                    td.r { (fmt_bytes(r.bytes)) }
                    td.r { (r.duration_ms) " ms" }
                    td.muted style="max-width:420px" { (r.detail.as_deref().unwrap_or("")) }
                }}}
            }}
        }
    }
}

/// A table of calls per tool.
fn breakdown_table(rows: &[ToolBreakdown]) -> Markup {
    html! {
        @if rows.is_empty() { p.muted { "No calls in this period." } } @else {
            div.scroll { table {
                thead { tr { th { "Tool" } th.r { "Calls" } th.r { "Errors" } th.r { "Refused" } th.r { "Data" } } }
                tbody { @for r in rows { tr {
                    td.mono { (tool_link(&r.tool)) } td.r { (r.requests) } td.r { (r.errors) } td.r { (r.refused) } td.r { (fmt_bytes(r.bytes)) }
                }}}
            }}
        }
    }
}

/// A bar showing `used` of `limit`; nothing without a limit.
fn meter(used: i64, limit: Option<i64>) -> Markup {
    html! {
        @if let Some(l) = limit.filter(|l| *l > 0) {
            @let pct = ((used as f64 / l as f64) * 100.0).min(100.0);
            div.meter.hot[pct >= 90.0] { span style={ "width:" (format!("{pct:.0}")) "%" } {} }
        }
    }
}

// ----- pages -----------------------------------------------------------------

/// The sign-in page, with the error of a failed attempt.
pub fn login(error: Option<&str>) -> Markup {
    layout(
        "Sign in",
        None,
        "",
        html! {
            div.login.card {
                div.brand { (super::brand::admin_logo()) "Anteria" }
                h1 { (icon("lock")) "Admin sign in" }
                p.sub { "Sign in to your account." }
                @if let Some(e) = error { (flash_box(false, html! { (e) })) }
                form method="post" action="/admin/login" {
                    label for="u" { "Username" }
                    input #u type="text" name="username" autocomplete="username" required autofocus;
                    label for="p" { "Password" }
                    input #p type="password" name="password" autocomplete="current-password" required;
                    p style="margin-top:20px" { button.btn.primary type="submit" { (icon("arrow")) "Sign in" } }
                }
            }
        },
    )
}

/// Keeps the dashboard current: every 5 seconds while the tab is visible (at once
/// when it comes back, and on Refresh) it fetches `/admin/dashboard/live` with the page's filters
/// and swaps it in. A 401 (signed out, or the server restarted) stops it; a failed fetch is said
/// and retried. Without the script, Refresh reloads the page. It also applies the filter bar as
/// soon as a choice changes (a new account drops the token chosen), so Apply is hidden.
pub(crate) const DASHBOARD_JS: &str = r#"(function(){
var live=document.getElementById('dash-live'),stamp=document.getElementById('dash-updated');if(!live||!stamp)return;
var last=null,timer=null,busy=false,stopped=false,said=stamp.textContent;
function utc(){return 'updated '+new Date().toISOString().slice(11,19)+' UTC'}
function schedule(){clearTimeout(timer);if(!stopped&&!document.hidden)timer=setTimeout(load,5000)}
function load(){if(busy||stopped)return;busy=true;clearTimeout(timer);
fetch('/admin/dashboard/live'+location.search,{credentials:'same-origin',cache:'no-store'}).then(function(r){
if(r.status===401){stopped=true;stamp.textContent='signed out: reload the page to sign in again';return null}
if(!r.ok)throw new Error(r.status);return r.text()}).then(function(t){if(t===null)return;
if(t!==last){last=t;live.innerHTML=t}said=utc();stamp.textContent=said}).catch(function(){
stamp.textContent=said+' · server not answering, retrying'}).then(function(){busy=false;schedule()})}
document.addEventListener('visibilitychange',function(){if(document.hidden)clearTimeout(timer);else load()});
document.addEventListener('click',function(e){var a=e.target.closest&&e.target.closest('[data-dash-refresh]');
if(!a||stopped)return;e.preventDefault();load()});
var f=document.querySelector('form[data-autosubmit]');if(f){
var ap=f.querySelector('[data-filter-apply]');if(ap)ap.parentNode.hidden=true;
f.addEventListener('change',function(e){if(e.target.name==='user'&&f.elements.token)f.elements.token.value='';f.submit()})}
schedule();})();"#;

/// CPC symbols that users asked for and OPS no longer knows: a sign that the classification
/// data they work from (or the local title index) is behind the current CPC scheme.
fn unknown_cpc_table(s: &Session, rows: &[UnknownCpcRow]) -> Markup {
    html! {
        @if rows.is_empty() {
            p.muted { "No retired or unknown CPC symbols requested in the last 30 days." }
        } @else {
            p.muted style="margin:-4px 0 12px;font-size:13px" {
                "Symbols cpc_retrieve was asked for that are not in the current CPC scheme: retired or moved in a scheme \
                 revision, or mistyped. They point to classification data that is out of sync with CPC."
            }
            div.scroll { table {
                thead { tr {
                    th { "Symbol" } th.r { "Requests" } th { "Last seen" } th { "First seen" } th { "Last account" }
                    th { "Browse instead" } th { "Title index" } th {}
                }}
                tbody { @for r in rows { tr {
                    td.mono { (r.symbol) }
                    td.r { (r.hits) }
                    td.muted title=(fmt_ts(r.last_seen)) { (ago(r.last_seen)) }
                    td.muted title=(fmt_ts(r.first_seen)) { (ago(r.first_seen)) }
                    td { @match (&r.last_user_id, &r.last_user_name) {
                        (Some(id), Some(name)) => a href={ "/admin/users/" (id) } { (name) },
                        _ => span.muted { "deleted account" },
                    }}
                    td.mono { (r.nearest.as_deref().unwrap_or("—")) }
                    td { @match r.in_title_index {
                        Some(true) => span.badge.b-warn title="The local title index still lists this symbol: load a newer one in Settings" { "stale" },
                        Some(false) => span.muted { "absent" },
                        None => span.muted { "not loaded" },
                    }}
                    td.r { form.inline method="post" action="/admin/unknown-cpc/dismiss" {
                        (csrf(s))
                        input type="hidden" name="symbol" value=(r.symbol);
                        button.btn.icon type="submit" title="Dismiss (once the data it came from is fixed)" aria-label={ "Dismiss " (r.symbol) } { (icon("trash")) }
                    }}
                }}}
            }}
        }
    }
}

/// `users` hold what each may call: their grants less the tools turned off for the server.
pub fn users_list(
    s: &Session,
    users: &[(User, UsageSummary)],
    off: &crate::server_tools::Off,
    flash: Option<&str>,
) -> Markup {
    let total_tools = tools::catalog().len() - off.count();
    layout(
        "Accounts",
        Some(s),
        "users",
        html! {
            div.head {
                div { h1 { "Accounts" } p.sub style="margin:0" {
                    "Each account signs in with a password (and two-factor code when it is on) and creates its own API "
                    "tokens. Here you set its ceiling: the tools and outside services its tokens may use, and limits for "
                    "all its tokens together. Usage is for today (UTC). Tools counts what the account may use among the "
                    "tools on for the server"
                    @if off.count() > 0 { " (" a href="/admin/tools" { (off.count()) " turned off" } ")" } "."
                } }
                a.btn.primary href="/admin/users/new" { (icon("plus")) "New account" }
            }
            @if let Some(f) = flash { (flash_box(true, html! { (f) })) }
            div.card { @if users.is_empty() {
                p.muted { "No accounts yet. " a href="/admin/users/new" { "Create the first one." } }
            } @else { div.scroll { table {
                thead { tr { th { "Name" } th { "Status" } th { "Sign-in" } th { "Tools" } th.r { "Calls today" } th.r { "Data today" } th.r { "Rate" } th { "Last used" } } }
                tbody { @for (u, t) in users { tr {
                    td { a href={ "/admin/users/" (u.id) } style="display:inline-flex;align-items:center;gap:8px" { (icon("user")) strong { (u.name) } }
                        @if u.is_admin { " " span.badge.b-trust { "admin" } }
                        @if let Some(e) = &u.email { br; span.muted { (e) } } }
                    td { @if u.enabled { span.badge.b-ok { "enabled" } } @else { span.badge.b-bad { "disabled" } } }
                    td { (sign_in_badge(u)) }
                    td { (u.allowed_tools.len()) " / " (total_tools)
                        @if let Some(sv) = &u.allowed_services { br; span.muted { (sv.len()) " of " (tools::EXTERNAL_SERVICES.len()) " services" } }
                        @if u.trusted_only { br; span.badge.b-trust { "trusted only" } } }
                    td.r { (t.requests) " / " (limit_text(u.daily_requests)) (meter(t.requests, u.daily_requests)) }
                    td.r { (fmt_bytes(t.bytes)) " / " (u.daily_bytes.map(fmt_bytes).unwrap_or_else(|| "∞".into())) (meter(t.bytes, u.daily_bytes)) }
                    td.r { (limit_text(u.rate_per_minute)) "/min" }
                    td.muted { (u.last_used_at.map(ago).unwrap_or_else(|| "never".into())) }
                }}}
            }}}}
        },
    )
}

/// How an account signs in: waiting for its setup link, password, password and code.
fn sign_in_badge(u: &User) -> Markup {
    html! {
        @if !u.has_password { span.badge.b-warn { "setup link" } }
        @else if u.mfa_on { span.badge.b-ok { "two-factor" } }
        @else if u.mfa_required { span.badge.b-warn { "two-factor due" } }
        @else { span.badge { "password" } }
    }
}

/// What a tool needs from the services, for the grants script (`ADMIN_JS`): every one of
/// `needs`, at least one of `any`, and `extra` used when in reach (see `tools::can_run`).
fn tool_needs(t: &ToolDef) -> (String, String, String) {
    let svcs = t.external_services();
    let ids = |f: &dyn Fn(&&&crate::tools::ExternalService) -> bool| {
        svcs.iter().filter(f).map(|s| s.id).collect::<Vec<_>>().join(" ")
    };
    if svcs.iter().any(|s| s.id == crate::tools::EPO_OPS.id) {
        (
            crate::tools::EPO_OPS.id.to_string(),
            String::new(),
            ids(&|s| s.id != crate::tools::EPO_OPS.id),
        )
    } else {
        (String::new(), ids(&|_| true), String::new())
    }
}

/// The outside services part of a grant (an account's ceiling or a token): the "all" box, the
/// "trusted only" box and one box per service, marked trusted or not. It comes before the tools,
/// which the grants script adapts to it (see `ADMIN_JS`).
struct ServicesGrant<'a> {
    /// The name of the "all" box: `services_all` (account) or `same_services` (token).
    all_name: &'a str,
    /// The "all" box's label.
    all_label: &'a str,
    /// The hint under it.
    all_hint: &'a str,
    /// Whether the "all" box is ticked.
    all: bool,
    /// The services ticked, by id.
    chosen: &'a [String],
    /// Whether "trusted only" is ticked.
    trusted_only: bool,
    /// The services that may be chosen.
    offered: &'a [&'static crate::tools::ExternalService],
    /// The trusted marks, shown beside each service.
    marks: &'a crate::trust::Marks,
}

/// The outside services part of a grant form.
fn services_grant(g: &ServicesGrant) -> Markup {
    html! {
        label.check { input type="checkbox" name=(g.all_name) data-svc-all checked[g.all];
            (g.all_label) span.hint { (g.all_hint) } }
        label.check { input type="checkbox" name="trusted_only" data-trusted-only checked[g.trusted_only];
            "Trusted services only"
            span.hint { "those an admin marked as trusted on the Services page, checked at each call: a service whose mark is removed is no longer used" } }
        div.tools.gsvcs {
            @for svc in g.offered {
                @let trusted = g.marks.is_trusted(svc);
                @let out = g.trusted_only && !trusted;
                label.gr-out[out] {
                    input type="checkbox" name={ "svc." (svc.id) } data-svc=(svc.id) data-name=(svc.name)
                        data-trusted=(if trusted { "1" } else { "0" }) disabled[out]
                        checked[!out && (g.all || g.chosen.iter().any(|x| x == svc.id))];
                    span { (svc.name) br; span.mono.muted { (svc.id) }
                        " " @if trusted { span.badge.b-trust { "trusted" } } @else { span.badge { "not trusted" } }
                        " " span.gr-note {} }
                }
            }
        }
    }
}

/// The fields of the account form: identity, permissions (services, then tools) and limits.
fn user_form_fields(f: &UserForm) -> Markup {
    let catalog = tools::catalog();
    html! {
        div.row {
            div { label for="name" { "Name" } input #name type="text" name="name" value=(f.name) required maxlength="64"; }
            div { label for="email" { "Email " span.hint { "optional" } } input #email type="email" name="email" value=(f.email) maxlength="254"; }
        }
        label for="notes" { "Notes " span.hint { "optional, visible to admins only" } }
        textarea #notes name="notes" maxlength="1000" { (f.notes) }
        label.check { input type="checkbox" name="enabled" checked[f.enabled]; "Enabled" span.hint { "a disabled account cannot sign in, and its keys are refused" } }
        label.check { input type="checkbox" name="is_admin" checked[f.is_admin]; "Admin" span.hint { "may use every admin page, and manage accounts" } }
        div style="margin-left:24px;max-width:480px" {
            label for="adm-cur" { "Your current password " span.hint { "only to make an account an admin" } }
            input #adm-cur type="password" name="current" autocomplete="current-password";
        }
        label.check { input type="checkbox" name="mfa_required" checked[f.mfa_required]; "Require two-factor sign-in"
            span.hint { "until it is set up, the account reaches only its Account page and its keys are refused" } }

        div data-grants {
        h2 style="margin-top:28px" { (icon("services")) "Outside services its tokens may reach" }
        p.muted style="margin-top:-6px" {
            "Chosen first: the tools below follow. A tool sends nothing to a service left out: one that needs it can no longer be "
            "ticked (every OPS tool needs OPS; web_search needs Brave Search), and one with other sources uses those "
            "(literature_search without CORE, published_fulltext without the USPTO), marked as limited. See "
            a href="/admin/services" { "Services" } "."
        }
        (services_grant(&ServicesGrant {
            all_name: "services_all",
            all_label: "Every outside service",
            all_hint: "also those added in later versions",
            all: f.all_services,
            chosen: &f.services,
            trusted_only: f.trusted_only,
            offered: tools::EXTERNAL_SERVICES,
            marks: &f.marks,
        }))

        h2 style="margin-top:28px" { (icon("tool")) "Tools its tokens may use" }
        p.muted style="margin-top:-6px" {
            "Each token of the account can use the tools ticked here that are on for the server, or fewer if its owner narrows it. "
            @if f.off.count() > 0 {
                "Greyed-out tools are " a href="/admin/tools" { "turned off for the server" } " and reach no account; "
                "a tick kept on one takes effect if it is turned back on. "
            } @else {
                "A tool " a href="/admin/tools" { "turned off for the server" } " reaches no account, whatever is ticked here. "
            }
            "Each tool says what it sends outside this server: "
            "leave the " strong { "content query" } " tools out for an account that works on unpublished inventions "
            "(" a href="/doc#data" { "where requests go" } "). "
            a href="#" data-check-all=".atools" { "Select all" } " · "
            a href="#" data-check-none=".atools" { "None" }
        }
        (grant_filters())
        div.tools.atools {
            @for (i, t) in catalog.iter().enumerate() {
                @if i == 0 || catalog[i - 1].group != t.group {
                    div.g { (t.group) }
                }
                @let ticked = f.tools.iter().any(|x| x == t.name);
                @let off = f.off.is_off(t.name);
                @let (needs, any, extra) = tool_needs(t);
                label.srv-off[off] data-tool=(t.name) data-needs=(needs) data-any=(any) data-extra=(extra)
                    data-kind=(t.kind().slug())
                    data-trust=(if t.all_trusted(&f.marks) { "trusted" } else { "untrusted" })
                    data-sends=(if t.sends == tools::Sends::Content { "content" } else { "no-content" })
                    title=[off.then_some("Turned off for the server (Tools page): no account can use it")] {
                    @if off {
                        // A disabled box is not posted: the hidden field keeps the stored tick.
                        input type="checkbox" checked[ticked] disabled;
                        @if ticked { input type="hidden" name={ "tool." (t.name) } value="on"; }
                    } @else {
                        input type="checkbox" name={ "tool." (t.name) } checked[ticked];
                    }
                    span { (t.title) br; span.mono.muted { (t.name) } " " (sends_badge(t))
                        @if off { " " span.badge.b-bad { "off on server" } } " " span.gr-note {} }
                }
            }
        }

        }

        h2 style="margin-top:28px" { (icon("settings")) "Limits" }
        p.muted style="margin-top:-6px" { "For all the account's tokens together; each token can have lower ones. Leave empty for no limit. Daily limits reset at 00:00 UTC; a call that sends several requests to OPS (a batch, a portfolio job) counts as that many. All accounts share the server's keys and their quotas (OPS's fair use, OpenAlex's and CORE's allowances, Brave's billing), so these limits are how you divide them. Data per day counts what OPS sends, the only source whose volume is metered." }
        div.row {
            div { label for="rate" { "Calls per minute" } input #rate type="number" min="1" name="rate_per_minute" value=(f.rate_per_minute); }
            div { label for="dr" { "Calls per day" } input #dr type="number" min="1" name="daily_requests" value=(f.daily_requests); }
            div { label for="dm" { "Data per day (MB)" } input #dm type="number" min="0" step="any" name="daily_mb" value=(f.daily_mb); }
        }
        div.row {
            div {
                label for="mc" { "Largest response (characters) " span.hint { "optional" } }
                input #mc type="number" min=(tools::MIN_RESPONSE_CHARS) max=(f.server_limits.1) step="1" name="max_chars" value=(f.max_chars)
                    placeholder=(format!("server ceiling: {}", f.server_limits.1));
            }
        }
        p.muted {
            "Results longer than " (f.server_limits.0) " characters are shrunk, with a note saying what was left out. "
            "A call can ask for a different size with " span.mono { "max_chars" } ", up to this value. "
            "Raise it for scripts and clients that accept long results; "
            "many chat clients cut tool results above about 100,000 characters themselves."
        }
    }
}

/// The errors of a form, if any.
fn errors_box(errors: &[String]) -> Markup {
    html! { @if !errors.is_empty() { (flash_box(false, html! { @for e in errors { div { (e) } } })) } }
}

/// The new account page.
pub fn user_new(s: &Session, f: &UserForm, errors: &[String]) -> Markup {
    layout(
        "New account",
        Some(s),
        "users",
        html! {
            a.back href="/admin/users" { (icon("back")) "Accounts" }
            h1 { (icon("user")) "New account" }
            p.sub { "Saving gives a one-time setup link, valid for 7 days, to pass on: the person opens it and chooses "
                "their password, then creates their tokens. You never know the password." }
            (errors_box(errors))
            div.card { form method="post" action="/admin/users" {
                (csrf(s))
                (user_form_fields(f))
                div.actions style="margin-top:24px" { button.btn.primary type="submit" { (icon("plus")) "Create account" } a.btn href="/admin/users" { "Cancel" } }
            }}
        },
    )
}

/// A new token's key, shown once, with client configurations.
pub fn key_reveal(s: &Session, token_name: &str, key: &str, endpoint: &str, back: &str) -> Markup {
    let cfg = format!(
        "{{\n  \"mcpServers\": {{\n    \"anteria\": {{\n      \"type\": \"http\",\n      \"url\": \"{endpoint}\",\n      \"headers\": {{ \"Authorization\": \"Bearer {key}\" }}\n    }}\n  }}\n}}"
    );
    layout(
        "API key",
        Some(s),
        "tokens",
        html! {
            h1 { (icon("key")) "Token created" }
            p.sub { "Copy the key of " strong { (token_name) } " now. It cannot be shown again; only a hash is stored." }
            div.card {
                div.key { (key) }
                h2 style="margin-top:24px" { (icon("terminal")) "Client configuration" }
                p.muted { "Claude Code: " code.mono { "claude mcp add --transport http anteria " (endpoint) " --header \"Authorization: Bearer " (key) "\"" } }
                p.muted { "Or in an MCP client's JSON configuration:" }
                pre.cfg { (cfg) }
                p { a.btn.primary href=(back) { (icon("check")) "Done" } }
            }
        },
    )
}

/// An account's one-time setup link, shown to the admin to pass on.
pub fn setup_link_reveal(
    s: &Session,
    user: &User,
    link: &str,
    expires: i64,
    created: bool,
) -> Markup {
    layout(
        "Setup link",
        Some(s),
        "users",
        html! {
            h1 { (icon("key")) @if created { "Account created" } @else { "New setup link" } }
            p.sub { "Pass this link to " strong { (user.name) } " over a channel you trust. It works once, until "
                (fmt_ts(expires)) "; with it they choose their password and sign in." }
            div.card {
                div.key { (link) }
                @if !created { p.muted { "An earlier link no longer works. A password already set stays until the link is used." } }
                p.muted { "Only a hash of the link is stored: it cannot be shown again. Make a new one from the account's page if it is lost." }
                p { a.btn.primary href={ "/admin/users/" (user.id) } { (icon("check")) "Done" } }
            }
        },
    )
}

/// What the account page shows.
pub struct UserPage<'a> {
    /// The account.
    pub user: &'a User,
    /// Its tokens, with their use today.
    pub tokens: &'a [(crate::db::Token, UsageSummary)],
    /// When the account's setup link stops working, if it has a working one.
    pub setup_expires: Option<i64>,
    /// The prompts as they apply to it.
    pub prompts: &'a [UserPromptRow],
    /// The skills as they apply to it.
    pub skills: &'a [UserSkillRow],
    /// The settings form.
    pub form: &'a UserForm,
    /// What is wrong with a posted form.
    pub errors: &'a [String],
    /// A confirmation or error to show: (ok, text).
    pub flash: Option<(bool, &'a str)>,
    /// Its calls today.
    pub today: UsageSummary,
    /// Its calls over 30 days.
    pub month: UsageSummary,
    /// Its calls per day.
    pub series: &'a [DayPoint],
    /// Its calls per tool over 30 days.
    pub tools_month: &'a [ToolBreakdown],
    /// Its latest calls.
    pub recent: &'a [UsageRow],
}

/// The account page: settings, tokens, prompts and skills, use.
pub fn user_detail(s: &Session, p: &UserPage) -> Markup {
    let u = p.user;
    layout(
        &u.name,
        Some(s),
        "users",
        html! {
            a.back href="/admin/users" { (icon("back")) "Accounts" }
            div.head {
                div {
                    h1 { (icon("user")) (u.name) " " @if u.enabled { span.badge.b-ok { "enabled" } } @else { span.badge.b-bad { "disabled" } }
                        @if u.is_admin { " " span.badge.b-trust { "admin" } } " " (sign_in_badge(u)) }
                    p.sub style="margin:0" {
                        "Created " (fmt_ts(u.created_at))
                        " · last used " (u.last_used_at.map(ago).unwrap_or_else(|| "never".into()))
                        @if let Some(e) = p.setup_expires { " · setup link works until " (fmt_ts(e)) }
                    }
                }
                div.actions {
                    form.inline method="post" action={ "/admin/users/" (u.id) "/toggle" } {
                        (csrf(s)) button.btn type="submit" { (icon("power")) @if u.enabled { "Disable" } @else { "Enable" } }
                    }
                    form.inline method="post" action={ "/admin/users/" (u.id) "/delete" } data-confirm="Delete this account, its tokens, watches and usage history?" {
                        (csrf(s)) button.btn.danger type="submit" { (icon("trash")) "Delete" }
                    }
                }
            }
            @if let Some((ok, f)) = p.flash { (flash_box(ok, html! { (f) })) }
            div.strip {
                div.stat { div.l { (icon("calls")) "Calls today" } div.v { (p.today.requests) } div.h { "limit " (limit_text(u.daily_requests)) } (meter(p.today.requests, u.daily_requests)) }
                div.stat { div.l { (icon("data")) "Data today" } div.v { (fmt_bytes(p.today.bytes)) } div.h { "limit " (u.daily_bytes.map(fmt_bytes).unwrap_or_else(|| "∞".into())) } (meter(p.today.bytes, u.daily_bytes)) }
                div.stat { div.l { (icon("refused")) "Refused today" } div.v.warn[p.today.refused > 0] { (p.today.refused) } div.h { "rate " (limit_text(u.rate_per_minute)) "/min" } }
                div.stat { div.l { (icon("chart")) "Last 30 days" } div.v { (p.month.requests) } div.h { (fmt_bytes(p.month.bytes)) " · " (p.month.errors) @if p.month.errors == 1 { " error" } @else { " errors" } } }
            }
            div.grid.g2 style="margin-top:20px" {
                div.card { h2 { (icon("chart")) "Calls per day" span.aside { "last 30 days" } } (bar_chart(p.series)) }
                div.card { h2 { (icon("tool")) "Tools" span.aside { "last 30 days" } } (breakdown_table(p.tools_month)) }
            }
            div.card style="margin-top:20px" {
                h2 { (icon("tokens")) "Tokens" span.aside { (p.tokens.len()) " · created by the account on its Tokens page" } }
                (tokens_table(p.tokens, Some((s, u.id))))
            }
            div.card style="margin-top:20px" {
                h2 { (icon("settings")) "Ceiling & sign-in" }
                (errors_box(p.errors))
                form method="post" action={ "/admin/users/" (u.id) } {
                    (csrf(s))
                    (user_form_fields(p.form))
                    p style="margin-top:24px" { button.btn.primary type="submit" { (icon("save")) "Save changes" } }
                }
            }
            div.card style="margin-top:20px" #recovery {
                h2 { (icon("key")) "Lost password or authenticator" }
                p.muted style="margin-top:-6px" { "Both let someone into the account, so they ask for your own password." }
                div.row {
                    div { form method="post" action={ "/admin/users/" (u.id) "/setup-link" }
                        data-confirm="Make a new setup link? An earlier link stops working; a password already set stays until the new link is used." {
                        (csrf(s))
                        label for="sl-cur" { "Your current password" }
                        input #sl-cur type="password" name="current" required autocomplete="current-password";
                        p style="margin-top:12px" { button.btn type="submit" { (icon("key")) "New setup link" } }
                    } }
                    @if u.mfa_on {
                        div { form method="post" action={ "/admin/users/" (u.id) "/mfa-off" }
                            data-confirm="Turn two-factor sign-in off for this account (a lost authenticator)? It is signed out." {
                            (csrf(s))
                            label for="mo-cur" { "Your current password" }
                            input #mo-cur type="password" name="current" required autocomplete="current-password";
                            p style="margin-top:12px" { button.btn type="submit" { (icon("lock")) "Turn two-factor off" } }
                        } }
                    }
                }
            }
            div.card style="margin-top:20px" {
                h2 { (icon("prompts")) "Prompts" span.aside { a href="/admin/prompts" { "Server-wide versions" } } }
                p.muted style="margin-top:-6px" { "What this account gets for each MCP prompt. Give it its own version to tailor it to its work; it replaces the server-wide one for this account only." }
                (user_prompts_table(u, p.prompts))
            }
            div.card style="margin-top:20px" {
                h2 { (icon("skills")) "Skills" span.aside { a href="/admin/skills" { "Server-wide versions" } } }
                p.muted style="margin-top:-6px" { "What this account gets for each MCP skill. Give it its own version to tailor it to its work; it replaces the server-wide one for this account only." }
                (user_skills_table(u, p.skills))
            }
            div.card style="margin-top:20px" { h2 { (icon("terminal")) "Recent calls" } (usage_table(p.recent, false)) }
        },
    )
}

/// An account's tokens with today's usage. With `admin` (the session and the account's id), each
/// row has a button to revoke it; else the name links to the token's page.
pub fn tokens_table(
    tokens: &[(crate::db::Token, UsageSummary)],
    admin: Option<(&Session, i64)>,
) -> Markup {
    let now = crate::db::now();
    html! {
        @if tokens.is_empty() { p.muted { "No tokens yet." } } @else { div.scroll { table {
            thead { tr { th { "Name" } th { "Key" } th { "Status" } th { "Tools" } th { "Services" } th.r { "Calls today" } th { "Expires" } th { "Last used" } @if admin.is_some() { th {} } } }
            tbody { @for (t, u) in tokens { tr {
                td { @if admin.is_some() { strong { (t.name) } } @else { a href={ "/admin/tokens/" (t.id) } { strong { (t.name) } } } }
                td.mono.muted { (t.key_prefix) "…" }
                td { @if !t.enabled { span.badge.b-bad { "off" } } @else if t.expired(now) { span.badge.b-bad { "expired" } } @else { span.badge.b-ok { "active" } } }
                td { @match &t.allowed_tools { None => { span.muted { "as the account" } } Some(l) => { (l.len()) } } }
                td { @match &t.allowed_services { None => { span.muted { "as the account" } } Some(l) => { (l.len()) } }
                    @if t.trusted_only { " " span.badge.b-trust { "trusted only" } } }
                td.r { (u.requests) @if let Some(d) = t.daily_requests { " / " (d) } }
                td { @match t.expires_at { None => { span.muted { "never" } } Some(e) => { (fmt_ts(e)) } } }
                td.muted { (t.last_used_at.map(ago).unwrap_or_else(|| "never".into())) }
                @if let Some((s, uid)) = admin {
                    td { form.inline method="post" action={ "/admin/users/" (uid) "/tokens/" (t.id) "/delete" }
                        data-confirm="Revoke this token? Its key is refused from now on." {
                        (csrf(s)) button.btn.sm.danger type="submit" { "Revoke" } } }
                }
            }}}
        }}}
    }
}

/// The Tokens page of the signed-in account.
pub fn tokens_list(
    s: &Session,
    account: &User,
    tokens: &[(crate::db::Token, UsageSummary)],
    flash: Option<&str>,
) -> Markup {
    layout(
        "Tokens",
        Some(s),
        "tokens",
        html! {
            div.head {
                div { h1 { "Tokens" } p.sub style="margin:0" {
                    "An MCP client signs in with a token's key. Give each client or script its own token, with only the tools "
                    "and outside services it needs; revoke it when it is no longer used. Your account may use "
                    (account.allowed_tools.len()) " tools"
                    @match &account.allowed_services { None => { " and every outside service" } Some(l) => { " and " (l.len()) " outside services" } }
                    @if account.trusted_only { ", trusted ones only" }
                    (limits_sentence(account)) "."
                } }
                a.btn.primary href="/admin/tokens/new" { (icon("plus")) "New token" }
            }
            @if let Some(f) = flash { (flash_box(true, html! { (f) })) }
            div.card { (tokens_table(tokens, None)) }
        },
    )
}

/// ", with at most 30 calls a minute, …" for an account's limits; empty without any.
fn limits_sentence(u: &User) -> String {
    let mut parts = vec![];
    if let Some(r) = u.rate_per_minute {
        parts.push(format!("{r} calls a minute"));
    }
    if let Some(d) = u.daily_requests {
        parts.push(format!("{d} calls a day"));
    }
    if let Some(b) = u.daily_bytes {
        parts.push(format!("{} a day", fmt_bytes(b)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(", with at most {} for all its tokens together", parts.join(", "))
    }
}

/// The token form as shown, and as posted back.
#[derive(Default)]
pub struct TokenForm {
    /// See [`crate::db::Token::name`].
    pub name: String,
    /// See [`crate::db::Token::enabled`].
    pub enabled: bool,
    /// The date (YYYY-MM-DD, UTC) after which the key is refused; empty: never.
    pub expires: String,
    /// All the account's tools (no own list).
    pub same_tools: bool,
    /// The tools ticked, when not `same_tools`.
    pub tools: Vec<String>,
    /// All the account's services (no own list).
    pub same_services: bool,
    /// The services ticked, when not `same_services`.
    pub services: Vec<String>,
    /// Only the services marked as trusted, at each call.
    pub trusted_only: bool,
    /// Calls per minute, as typed; empty for none of its own.
    pub rate_per_minute: String,
    /// Calls per day, as typed; empty for none of its own.
    pub daily_requests: String,
    /// MB per day, as typed; empty for none of its own.
    pub daily_mb: String,
    /// Largest response in characters, as typed; empty for the account's.
    pub max_chars: String,
}

/// What a token of `account` may be given: the tools the account may use (as the server lets it)
/// and the services it may reach.
pub struct TokenChoices {
    /// The tools the account may give the token.
    pub tools: Vec<&'static ToolDef>,
    /// The services the account may give the token.
    pub services: Vec<&'static crate::tools::ExternalService>,
    /// The trusted marks, for "trusted only".
    pub marks: crate::trust::Marks,
}

/// The fields of the token form; each limit says the account's.
fn token_form_fields(f: &TokenForm, c: &TokenChoices, account: &User) -> Markup {
    let lim =
        |v: Option<i64>| v.map(|v| format!("account: {v}")).unwrap_or_else(|| "no limit".into());
    html! {
        div.row {
            div { label for="tn" { "Name" } input #tn type="text" name="name" value=(f.name) required maxlength="64" placeholder="e.g. laptop, CI script"; }
            div { label for="te" { "Expires " span.hint { "optional; the key is refused from 00:00 UTC that day" } }
                input #te type="date" name="expires" value=(f.expires); }
        }
        label.check { input type="checkbox" name="enabled" checked[f.enabled]; "On" span.hint { "a token turned off is refused until turned on again" } }

        div data-grants {
        h2 style="margin-top:28px" { (icon("services")) "Outside services" }
        p.muted style="margin-top:-6px" { "Chosen first: the tools below follow. A tool sends nothing to a service left out: one that needs it "
            "is not listed to this token, one with other sources uses those. See " a href="/doc#data" { "where requests go" } "." }
        (services_grant(&ServicesGrant {
            all_name: "same_services",
            all_label: "All the services the account may reach",
            all_hint: "also those an admin allows later",
            all: f.same_services,
            chosen: &f.services,
            trusted_only: f.trusted_only,
            offered: &c.services,
            marks: &c.marks,
        }))

        h2 style="margin-top:28px" { (icon("tool")) "Tools" }
        p.muted style="margin-top:-6px" { "Those the services above leave nothing to do are unticked and greyed out; "
            "those that will use fewer sources are marked. Untick any other you do not want this token to use." }
        label.check { input type="checkbox" name="same_tools" checked[f.same_tools] data-tool-all;
            "All the tools the account may use" span.hint { "also those an admin adds later" } }
        div.tools.ttools {
            @for t in &c.tools {
                @let (needs, any, extra) = tool_needs(t);
                label data-tool=(t.name) data-needs=(needs) data-any=(any) data-extra=(extra) {
                    input type="checkbox" name={ "tool." (t.name) }
                        checked[f.same_tools || f.tools.iter().any(|x| x == t.name)];
                    span { (t.title) br; span.mono.muted { (t.name) } " " (sends_badge(t)) " " span.gr-note {} } }
            }
        }
        }

        h2 style="margin-top:28px" { (icon("settings")) "Limits of this token" }
        p.muted style="margin-top:-6px" { "Leave empty to have only the account's limits, which count all its tokens together. Daily limits reset at 00:00 UTC." }
        div.row {
            div { label for="rate" { "Calls per minute" } input #rate type="number" min="1" max=[account.rate_per_minute] name="rate_per_minute" value=(f.rate_per_minute) placeholder=(lim(account.rate_per_minute)); }
            div { label for="dr" { "Calls per day" } input #dr type="number" min="1" max=[account.daily_requests] name="daily_requests" value=(f.daily_requests) placeholder=(lim(account.daily_requests)); }
            div { label for="dm" { "Data per day (MB)" } input #dm type="number" min="0" step="any" name="daily_mb" value=(f.daily_mb)
                placeholder=(account.daily_bytes.map(|b| format!("account: {}", fmt_bytes(b))).unwrap_or_else(|| "no limit".into())); }
            div { label for="mc" { "Largest response (characters)" } input #mc type="number" min=(tools::MIN_RESPONSE_CHARS) step="1" name="max_chars" value=(f.max_chars)
                placeholder=(lim(account.max_response_chars)); }
        }
    }
}

/// The new token page.
pub fn token_new(
    s: &Session,
    f: &TokenForm,
    c: &TokenChoices,
    account: &User,
    errors: &[String],
) -> Markup {
    layout(
        "New token",
        Some(s),
        "tokens",
        html! {
            a.back href="/admin/tokens" { (icon("back")) "Tokens" }
            h1 { (icon("key")) "New token" }
            p.sub { "Its key is shown once, when you save." }
            (errors_box(errors))
            div.card { form method="post" action="/admin/tokens" {
                (csrf(s))
                (token_form_fields(f, c, account))
                div.actions style="margin-top:24px" { button.btn.primary type="submit" { (icon("plus")) "Create token" } a.btn href="/admin/tokens" { "Cancel" } }
            }}
        },
    )
}

/// What the token page shows.
pub struct TokenPage<'a> {
    /// The token.
    pub token: &'a crate::db::Token,
    /// Its account.
    pub account: &'a User,
    /// The settings form.
    pub form: &'a TokenForm,
    /// What the token may be given.
    pub choices: &'a TokenChoices,
    /// What is wrong with a posted form.
    pub errors: &'a [String],
    /// A confirmation to show.
    pub flash: Option<&'a str>,
    /// Its calls today, as its daily limits count them.
    pub today: UsageSummary,
    /// Its latest calls.
    pub recent: &'a [UsageRow],
}

/// The token page: settings and use.
pub fn token_detail(s: &Session, p: &TokenPage) -> Markup {
    let t = p.token;
    layout(
        &t.name,
        Some(s),
        "tokens",
        html! {
            a.back href="/admin/tokens" { (icon("back")) "Tokens" }
            div.head {
                div {
                    h1 { (icon("key")) (t.name) }
                    p.sub style="margin:0" { "Key " span.mono { (t.key_prefix) "…" } " · created " (fmt_ts(t.created_at))
                        " · last used " (t.last_used_at.map(ago).unwrap_or_else(|| "never".into()))
                        " · " (p.today.requests) " calls today" }
                }
                div.actions {
                    form.inline method="post" action={ "/admin/tokens/" (t.id) "/delete" } data-confirm="Revoke this token? Its key is refused from now on." {
                        (csrf(s)) button.btn.danger type="submit" { (icon("trash")) "Revoke" }
                    }
                }
            }
            @if let Some(f) = p.flash { (flash_box(true, html! { (f) })) }
            (errors_box(p.errors))
            div.card { form method="post" action={ "/admin/tokens/" (t.id) } {
                (csrf(s))
                (token_form_fields(p.form, p.choices, p.account))
                p style="margin-top:24px" { button.btn.primary type="submit" { (icon("save")) "Save changes" } }
            }}
            div.card style="margin-top:20px" { h2 { (icon("terminal")) "Recent calls" } (usage_table(p.recent, false)) }
        },
    )
}

/// One prompt as it applies to one user.
pub struct UserPromptRow {
    /// The prompt.
    pub def: &'static PromptDef,
    /// Its required tools the user may not call (the prompt is not listed to them while any is).
    pub missing: Vec<&'static str>,
    /// Which version applies: "own version", "server-wide version" or "built-in".
    pub source: &'static str,
}

/// Every prompt as it applies to `user`.
pub fn user_prompt_rows(user: &User, overrides: &[PromptOverride]) -> Vec<UserPromptRow> {
    prompts::catalog()
        .iter()
        .map(|def| {
            let mine = |o: &&PromptOverride| o.prompt == def.name;
            let source = if overrides.iter().filter(mine).any(|o| o.user_id == Some(user.id)) {
                "own version"
            } else if overrides.iter().filter(mine).any(|o| o.user_id.is_none()) {
                "server-wide version"
            } else {
                "built-in"
            };
            UserPromptRow {
                def,
                missing: def.requires.iter().copied().filter(|t| !user.may_use(t)).collect(),
                source,
            }
        })
        .collect()
}

/// The prompts table of the account page.
fn user_prompts_table(u: &User, rows: &[UserPromptRow]) -> Markup {
    html! { div.scroll { table {
        thead { tr { th { "Prompt" } th { "Listed" } th { "Version" } th {} } }
        tbody { @for r in rows { tr {
            td { strong { (r.def.title) } br; span.mono.muted { (r.def.name) } }
            td { @if r.missing.is_empty() { span.badge.b-ok { "yes" } } @else {
                span.badge.b-warn { "hidden" } br; span.muted { "needs " (r.missing.join(", ")) }
            } }
            td { @if r.source == "own version" { span.badge.b-ok { (r.source) } } @else { span.muted { (r.source) } } }
            td.r { a.btn href={ "/admin/users/" (u.id) "/prompts/" (r.def.name) } { @if r.source == "own version" { "Edit" } @else { "Customise" } } }
        }}}
    }}}
}

/// The Prompts page: every prompt, its version and the accounts with their own.
pub fn prompts_list(s: &Session, overrides: &[PromptOverride], users: &[User]) -> Markup {
    layout(
        "Prompts",
        Some(s),
        "prompts",
        html! {
            h1 { (icon("prompts")) "Prompts" }
            p.sub {
                @if prompts::catalog().is_empty() { "This version ships no prompts. " }
                "Ready-made workflows MCP clients offer to users (in Claude Code as " code.mono { "/mcp__<server>__<prompt>" } "). "
                "A prompt is listed to keys that may call its required tools. Edit the server-wide version here, "
                "or give one account its own version from its page. Reset brings back the version below."
            }
            div.card { div.scroll { table {
                thead { tr { th { "Prompt" } th { "Required tools" } th { "Server-wide" } th { "Accounts with their own version" } th {} } }
                tbody { @for def in prompts::catalog() {
                    @let server = overrides.iter().find(|o| o.prompt == def.name && o.user_id.is_none());
                    @let own: Vec<&User> = overrides.iter().filter(|o| o.prompt == def.name).filter_map(|o| o.user_id)
                        .filter_map(|id| users.iter().find(|u| u.id == id)).collect();
                    tr {
                        td { a href={ "/admin/prompts/" (def.name) } { strong { (server.and_then(|o| o.title.as_deref()).unwrap_or(def.title)) } } br; span.mono.muted { (def.name) } }
                        td.mono.muted { (def.requires.join(", ")) }
                        td { @match server {
                            Some(o) => { span.badge.b-ok { "customised" } br; span.muted title=(fmt_ts(o.updated_at)) { "by " (o.updated_by) ", " (ago(o.updated_at)) } }
                            None => { span.muted { "built-in" } }
                        } }
                        td { @if own.is_empty() { span.muted { "none" } } @else {
                            @for (i, u) in own.iter().enumerate() { @if i > 0 { ", " } a href={ "/admin/users/" (u.id) "/prompts/" (def.name) } { (u.name) } }
                        } }
                        td.r { a.btn href={ "/admin/prompts/" (def.name) } { "Edit" } }
                    }
                }}
            }}}
        },
    )
}

/// One skill as it applies to one user.
pub struct UserSkillRow {
    /// The skill.
    pub def: &'static SkillDef,
    /// Its required tools the user may not call.
    pub missing: Vec<&'static str>,
    /// Which version applies: "own version", "server-wide version" or "built-in".
    pub source: &'static str,
}

/// Every skill as it applies to `user`.
pub fn user_skill_rows(user: &User, overrides: &[SkillOverride]) -> Vec<UserSkillRow> {
    skills::catalog()
        .iter()
        .map(|def| {
            let mine = |o: &&SkillOverride| o.skill == def.name;
            let source = if overrides.iter().filter(mine).any(|o| o.user_id == Some(user.id)) {
                "own version"
            } else if overrides.iter().filter(mine).any(|o| o.user_id.is_none()) {
                "server-wide version"
            } else {
                "built-in"
            };
            let requires = def.prompt_def().requires;
            UserSkillRow {
                def,
                missing: requires.iter().copied().filter(|t| !user.may_use(t)).collect(),
                source,
            }
        })
        .collect()
}

/// The skills table of the account page.
fn user_skills_table(u: &User, rows: &[UserSkillRow]) -> Markup {
    html! { div.scroll { table {
        thead { tr { th { "Skill" } th { "Listed" } th { "Version" } th {} } }
        tbody { @for r in rows { tr {
            td { span.mono { strong { (r.def.name) } } }
            td { @if r.missing.is_empty() { span.badge.b-ok { "yes" } } @else {
                span.badge.b-warn { "hidden" } br; span.muted { "needs " (r.missing.join(", ")) }
            } }
            td { @if r.source == "own version" { span.badge.b-ok { (r.source) } } @else { span.muted { (r.source) } } }
            td.r { a.btn href={ "/admin/users/" (u.id) "/skills/" (r.def.name) } { @if r.source == "own version" { "Edit" } @else { "Customise" } } }
        }}}
    }}}
}

/// The Skills page: every skill, its version and the accounts with their own.
pub fn skills_list(s: &Session, overrides: &[SkillOverride], users: &[User]) -> Markup {
    layout(
        "Skills",
        Some(s),
        "skills",
        html! {
            h1 { (icon("skills")) "Skills" }
            p.sub {
                @if skills::catalog().is_empty() { "This version ships no skills. " }
                "The prompt workflows as MCP skills, which the model loads by itself when a task matches their description "
                "(in Claude Code, also " code.mono { "/<server>:<skill>" } "). A skill is listed to keys that may call its "
                "prompt's required tools. Edit the server-wide version here, or give one account its own version from its "
                "page. Reset brings back the version below. A prompt's versions do not change its skill."
            }
            div.card { div.scroll { table {
                thead { tr { th { "Skill" } th { "Required tools" } th { "Server-wide" } th { "Accounts with their own version" } th {} } }
                tbody { @for def in skills::catalog() {
                    @let server = overrides.iter().find(|o| o.skill == def.name && o.user_id.is_none());
                    @let own: Vec<&User> = overrides.iter().filter(|o| o.skill == def.name).filter_map(|o| o.user_id)
                        .filter_map(|id| users.iter().find(|u| u.id == id)).collect();
                    tr {
                        td { a href={ "/admin/skills/" (def.name) } { strong.mono { (def.name) } } br; span.muted { "prompt " span.mono { (def.prompt) } } }
                        td.mono.muted { (def.prompt_def().requires.join(", ")) }
                        td { @match server {
                            Some(o) => { span.badge.b-ok { "customised" } br; span.muted title=(fmt_ts(o.updated_at)) { "by " (o.updated_by) ", " (ago(o.updated_at)) } }
                            None => { span.muted { "built-in" } }
                        } }
                        td { @if own.is_empty() { span.muted { "none" } } @else {
                            @for (i, u) in own.iter().enumerate() { @if i > 0 { ", " } a href={ "/admin/users/" (u.id) "/skills/" (def.name) } { (u.name) } }
                        } }
                        td.r { a.btn href={ "/admin/skills/" (def.name) } { "Edit" } }
                    }
                }}
            }}}
        },
    )
}

/// What the skill editor shows.
pub struct SkillEditor<'a> {
    /// The skill.
    pub def: &'static SkillDef,
    /// `None`: the server-wide version.
    pub user: Option<&'a User>,
    /// Where the form posts to.
    pub url: String,
    /// The texts in the form.
    pub form: &'a SkillTexts,
    /// What applies at this level without its own override.
    pub inherited: &'a SkillTexts,
    /// This level's stored override, if any.
    pub own: Option<&'a SkillOverride>,
    /// What is wrong with the posted texts.
    pub errors: &'a [String],
    /// Advice that does not block saving.
    pub warnings: &'a [String],
    /// The `SKILL.md` the user gets.
    pub preview: Option<&'a str>,
    /// A confirmation to show.
    pub flash: Option<&'a str>,
    /// Server-wide page: the users who have their own version.
    pub user_overrides: &'a [User],
}

/// The syntax help beside the skill editor.
fn skill_syntax_help(def: &SkillDef) -> Markup {
    let requires = def.prompt_def().requires;
    let optional: Vec<&str> =
        tools::catalog().iter().map(|t| t.name).filter(|t| !requires.contains(t)).collect();
    html! {
        p.muted style="margin-top:0" {
            "A skill has no arguments: say in words what the model should do with what the user gives (e.g. "
            em { "\"if the user gives a cut-off date, add pd< to every query\"" } "). The text is Markdown and becomes the "
            "body of " code.mono { "SKILL.md" } ", after a frontmatter with the name and the description. Link the references as "
            code.mono { "references/cql.md" } " and " code.mono { "references/glossary.md" } "."
        }
        table.syntax { tbody {
            tr { th { code { "{{#if tool:<name>}}…{{else}}…{{/if}}" } } td { "Kept when the key may call that tool; " code { "!" } " negates, several conditions must all hold. " code { "{{else}}" } " is optional." } }
            tr { th { code { "{{#step}}…{{/step}}" } } td { "A numbered step. Steps left out do not use up a number. Takes conditions like " code { "#if" } ", e.g. " code { "{{#step tool:published_fulltext}}" } "." } }
            tr { th { code { "service:<slug>" } } td { "A condition that holds when this server has that service's key (" (service_slugs()) "), e.g. " code { "{{#if service:uspto}}…{{/if}}" } " for text true only with US full text." } }
            tr { th { "Blank lines" } td { "A line holding only tags, or only parts left out, disappears with its line break." } }
        }}
        h2 style="margin-top:18px" { "Tools" }
        p.muted { "Required, so always available: " span.mono { (requires.join(", ")) } "." }
        p.muted { "Any other tool may be missing for some keys: mention it only inside " code.mono { "{{#if tool:<name>}}" } " or " code.mono { "{{#step tool:<name>}}" } ". Optional tools: " span.mono { (optional.join(", ")) } "." }
    }
}

/// The skill editor page.
pub fn skill_editor(s: &Session, p: &SkillEditor) -> Markup {
    let def = p.def;
    let inherited_label = match p.user {
        None => "built-in default",
        Some(_) if p.inherited == &def.defaults() => "built-in default",
        Some(_) => "server-wide version",
    };
    let (back_href, back_label) = match p.user {
        None => ("/admin/skills".to_string(), "Skills".to_string()),
        Some(u) => (format!("/admin/users/{}", u.id), u.name.clone()),
    };
    let missing: Vec<&str> = match p.user {
        Some(u) => def.prompt_def().requires.iter().copied().filter(|t| !u.may_use(t)).collect(),
        None => vec![],
    };
    let title =
        format!("{} · {}", def.name, p.user.map(|u| u.name.as_str()).unwrap_or("server-wide"));
    layout(
        &title,
        Some(s),
        if p.user.is_some() { "users" } else { "skills" },
        html! {
            a.back href=(back_href) { (icon("back")) (back_label) }
            div.head {
                div {
                    h1 { (icon("skills")) span.mono { (def.name) } " " span.mono.muted style="font-size:14px;font-weight:400" { (def.uri()) } }
                    p.sub style="margin:0" { @match p.user {
                        None => { "Server-wide version: applies to every account that has no version of its own." }
                        Some(u) => { "Version for " strong { (u.name) } " only: replaces the server-wide version for this account." }
                    } }
                }
                @if p.own.is_some() {
                    form.inline method="post" action={ (p.url) "/reset" } data-confirm={ "Delete this version? The " (inherited_label) " applies again." } {
                        (csrf(s)) button.btn.danger type="submit" { (icon("refresh")) "Reset to " (inherited_label) }
                    }
                }
            }
            @if let Some(f) = p.flash { (flash_box(true, html! { (f) })) }
            @if !missing.is_empty() {
                div.flash.warn role="status" { (icon("alert")) div { "This account does not see this skill: it needs " span.mono { (missing.join(", ")) } ", which they may not call." } }
            }
            (errors_box(p.errors))
            @if !p.warnings.is_empty() {
                div.flash.warn role="status" { (icon("alert")) div { @for w in p.warnings { div { (w) } } } }
            }
            div.card {
                p.muted style="margin-top:0" { @match p.own {
                    Some(o) => {
                        "This level overrides the "
                        ([("description", &o.description), ("skill text", &o.template)].iter()
                            .filter(|(_, v)| v.is_some()).map(|(k, _)| *k).collect::<Vec<_>>().join(", "))
                        "; the rest follows the " (inherited_label) ". Saved by " (o.updated_by) ", " (ago(o.updated_at)) "."
                    }
                    None => { "Showing the " (inherited_label) ". Saving changes creates a version for this level; fields left identical keep following the " (inherited_label) "." }
                } }
                form method="post" action=(p.url) {
                    (csrf(s))
                    label for="description" { "Description " span.hint { "the model reads it to decide when to load the skill: say what it does and when to use it" } }
                    textarea #description name="description" required maxlength=(skills::MAX_DESCRIPTION) { (p.form.description) }
                    label for="template" { "Skill text " span.hint { "the body of SKILL.md; see the syntax below" } }
                    textarea.code #template name="template" required spellcheck="false" { (p.form.template) }
                    div.actions style="margin-top:16px" {
                        button.btn.primary type="submit" name="action" value="save" { (icon("save")) "Save" }
                        button.btn type="submit" name="action" value="preview" { (icon("test")) "Preview" }
                        a.btn href=(p.url) { "Discard changes" }
                    }
                }
            }
            @if let Some(md) = p.preview {
                div.card style="margin-top:20px" {
                    h2 { (icon("test")) "Preview" span.aside { @match p.user {
                        None => { "SKILL.md for a key allowed every tool" }
                        Some(u) => { "SKILL.md with " (u.name) "'s tools" }
                    } } }
                    pre.preview { (md) }
                }
            }
            div.grid.g2 style="margin-top:20px" {
                div.card { h2 { (icon("book")) "Syntax" } (skill_syntax_help(def)) }
                div.card {
                    h2 { (icon("copy")) "The " (inherited_label) }
                    p.muted style="margin-top:0" { "Read-only. It applies whenever this level has no version, or after a reset." }
                    p { span.muted { (p.inherited.description) } }
                    details { summary { "Skill text" } pre.preview { (p.inherited.template) } }
                    @if !p.user_overrides.is_empty() {
                        h2 style="margin-top:20px" { (icon("users")) "Accounts with their own version" }
                        p.muted { "Their own version replaces some or all fields of this one: " @for (i, u) in p.user_overrides.iter().enumerate() {
                            @if i > 0 { ", " } a href={ "/admin/users/" (u.id) "/skills/" (def.name) } { (u.name) }
                        } "." }
                    }
                }
            }
        },
    )
}

/// What the prompt editor shows.
pub struct PromptEditor<'a> {
    /// The prompt.
    pub def: &'static PromptDef,
    /// `None`: the server-wide version.
    pub user: Option<&'a User>,
    /// Where the form posts to.
    pub url: String,
    /// The texts in the form.
    pub form: &'a Texts,
    /// What applies at this level without its own override.
    pub inherited: &'a Texts,
    /// This level's stored override, if any.
    pub own: Option<&'a PromptOverride>,
    /// What is wrong with the posted texts.
    pub errors: &'a [String],
    /// Advice that does not block saving.
    pub warnings: &'a [String],
    /// Rendered with the required sample arguments, and with all of them.
    pub preview: Option<&'a (String, String)>,
    /// A confirmation to show.
    pub flash: Option<&'a str>,
    /// Server-wide page: the users who have their own version.
    pub user_overrides: &'a [User],
}

/// The template syntax help beside the prompt editor.
fn syntax_help(def: &PromptDef) -> Markup {
    let optional: Vec<&str> =
        tools::catalog().iter().map(|t| t.name).filter(|t| !def.requires.contains(t)).collect();
    html! {
        table.syntax { tbody {
            tr { th { code { "{{name}}" } } td { "The value of a variable (below), or nothing when it has none." } }
            tr { th { code { "{{#if cond}}…{{else}}…{{/if}}" } } td { "Kept when every condition holds. " code { "{{else}}" } " is optional." } }
            tr { th { code { "{{#step}}…{{/step}}" } } td { "A numbered step. Steps left out do not use up a number. Takes conditions like " code { "#if" } ", e.g. " code { "{{#step tool:published_fulltext}}" } "." } }
            tr { th { "Conditions" } td { code { "tool:<name>" } ": the key may call that tool. " code { "service:<slug>" } ": this server has that service's key (" (service_slugs()) "). A variable name: it has a value. Prefix with " code { "!" } " to negate; several conditions must all hold." } }
            tr { th { "Blank lines" } td { "A line holding only tags, or only parts left out, disappears with its line break." } }
        }}
        h2 style="margin-top:18px" { "Variables" }
        table.syntax { tbody { @for (name, help) in prompts::variable_help(def) {
            tr { th { code { "{{" (name) "}}" } } td { (help) } }
        }}}
        h2 style="margin-top:18px" { "Tools" }
        p.muted { "Required, so always available: " span.mono { (def.requires.join(", ")) } "." }
        p.muted { "Any other tool may be missing for some keys: mention it only inside " code.mono { "{{#if tool:<name>}}" } " or " code.mono { "{{#step tool:<name>}}" } ". Optional tools: " span.mono { (optional.join(", ")) } "." }
    }
}

/// The prompt editor page.
pub fn prompt_editor(s: &Session, p: &PromptEditor) -> Markup {
    let def = p.def;
    let inherited_label = match p.user {
        None => "built-in default",
        Some(_) if p.inherited == &def.defaults() => "built-in default",
        Some(_) => "server-wide version",
    };
    let (back_href, back_label) = match p.user {
        None => ("/admin/prompts".to_string(), "Prompts".to_string()),
        Some(u) => (format!("/admin/users/{}", u.id), u.name.clone()),
    };
    let missing: Vec<&str> = match p.user {
        Some(u) => def.requires.iter().copied().filter(|t| !u.may_use(t)).collect(),
        None => vec![],
    };
    let title =
        format!("{} · {}", def.name, p.user.map(|u| u.name.as_str()).unwrap_or("server-wide"));
    layout(
        &title,
        Some(s),
        if p.user.is_some() { "users" } else { "prompts" },
        html! {
            a.back href=(back_href) { (icon("back")) (back_label) }
            div.head {
                div {
                    h1 { (icon("prompts")) (def.title) " " span.mono.muted style="font-size:14px;font-weight:400" { (def.name) } }
                    p.sub style="margin:0" { @match p.user {
                        None => { "Server-wide version: applies to every account that has no version of its own." }
                        Some(u) => { "Version for " strong { (u.name) } " only: replaces the server-wide version for this account." }
                    } }
                }
                @if p.own.is_some() {
                    form.inline method="post" action={ (p.url) "/reset" } data-confirm={ "Delete this version? The " (inherited_label) " applies again." } {
                        (csrf(s)) button.btn.danger type="submit" { (icon("refresh")) "Reset to " (inherited_label) }
                    }
                }
            }
            @if let Some(f) = p.flash { (flash_box(true, html! { (f) })) }
            @if !missing.is_empty() {
                div.flash.warn role="status" { (icon("alert")) div { "This account does not see this prompt: it needs " span.mono { (missing.join(", ")) } ", which they may not call." } }
            }
            (errors_box(p.errors))
            @if !p.warnings.is_empty() {
                div.flash.warn role="status" { (icon("alert")) div { @for w in p.warnings { div { (w) } } } }
            }
            div.card {
                p.muted style="margin-top:0" { @match p.own {
                    Some(o) => {
                        "This level overrides the "
                        ([("title", &o.title), ("description", &o.description), ("prompt text", &o.template)].iter()
                            .filter(|(_, v)| v.is_some()).map(|(k, _)| *k).collect::<Vec<_>>().join(", "))
                        "; the rest follows the " (inherited_label) ". Saved by " (o.updated_by) ", " (ago(o.updated_at)) "."
                    }
                    None => { "Showing the " (inherited_label) ". Saving changes creates a version for this level; fields left identical keep following the " (inherited_label) "." }
                } }
                form method="post" action=(p.url) {
                    (csrf(s))
                    label for="title" { "Title " span.hint { "shown in the client's prompt menu" } }
                    input #title type="text" name="title" value=(p.form.title) required maxlength=(prompts::MAX_TITLE);
                    label for="description" { "Description " span.hint { "shown to the user next to the title" } }
                    textarea #description name="description" required maxlength=(prompts::MAX_DESCRIPTION) { (p.form.description) }
                    label for="template" { "Prompt text " span.hint { "sent to the model as the user's message; see the syntax below" } }
                    textarea.code #template name="template" required spellcheck="false" { (p.form.template) }
                    div.actions style="margin-top:16px" {
                        button.btn.primary type="submit" name="action" value="save" { (icon("save")) "Save" }
                        button.btn type="submit" name="action" value="preview" { (icon("test")) "Preview" }
                        a.btn href=(p.url) { "Discard changes" }
                    }
                }
            }
            @if let Some((required, all)) = p.preview {
                div.card style="margin-top:20px" {
                    h2 { (icon("test")) "Preview" span.aside { @match p.user {
                        None => { "for a key allowed every tool, with sample arguments" }
                        Some(u) => { "with " (u.name) "'s tools and sample arguments" }
                    } } }
                    div.grid.g2 {
                        div { p.muted style="margin-top:0" { "Required arguments only" } pre.preview { (required) } }
                        div { p.muted style="margin-top:0" { "All arguments" } pre.preview { (all) } }
                    }
                }
            }
            div.grid.g2 style="margin-top:20px" {
                div.card { h2 { (icon("book")) "Syntax" } (syntax_help(def)) }
                div.card {
                    h2 { (icon("copy")) "The " (inherited_label) }
                    p.muted style="margin-top:0" { "Read-only. It applies whenever this level has no version, or after a reset." }
                    p { strong { (p.inherited.title) } br; span.muted { (p.inherited.description) } }
                    details { summary { "Prompt text" } pre.preview { (p.inherited.template) } }
                    @if !p.user_overrides.is_empty() {
                        h2 style="margin-top:20px" { (icon("users")) "Accounts with their own version" }
                        p.muted { "Their own version replaces some or all fields of this one: " @for (i, u) in p.user_overrides.iter().enumerate() {
                            @if i > 0 { ", " } a href={ "/admin/users/" (u.id) "/prompts/" (def.name) } { (u.name) }
                        } "." }
                    }
                }
            }
        },
    )
}

// ----- resources --------------------------------------------------------------

/// The Resources page.
pub fn resources_list(s: &Session, list: &[CustomResource], flash: Option<&str>) -> Markup {
    layout(
        "Resources",
        Some(s),
        "resources",
        html! {
            div.head {
                div {
                    h1 { (icon("resources")) "Resources" }
                    p.sub { "Markdown documents MCP clients can read with " code.mono { "resources/read" } ", the same for every key: "
                        "house rules, a glossary, notes on a technology field, how your team reads search results. "
                        "Clients show the title and description to decide when to read one; many offer them as " code.mono { "@" } " mentions. "
                        "Your resources are listed to MCP clients only, not on the public " a href="/doc" { "/doc" } " page." }
                }
                a.btn.primary href="/admin/resources/new" { (icon("plus")) "New resource" }
            }
            @if let Some(f) = flash { (flash_box(true, html! { (f) })) }
            div.card { div.scroll { table {
                thead { tr { th { "Resource" } th { "Description" } th.r { "Size" } th { "Updated" } th {} } }
                tbody {
                    tr.grp { td colspan="5" { "Built-in" } }
                    @for g in crate::guides::catalog() {
                        tr {
                            td { a href={ "/doc/" (g.name) } { strong { (g.title) } } br; span.mono.muted { (g.uri) } }
                            td.muted { (g.description) }
                            td.r { (fmt_bytes(g.text.len() as i64)) }
                            td { span.muted { "built-in" } }
                            td.r { a.btn href={ "/doc/" (g.name) } { "View" } }
                        }
                    }
                    tr.grp { td colspan="5" { "Added by admins" } }
                    @if list.is_empty() {
                        tr { td colspan="5" { span.muted { "None yet. " a href="/admin/resources/new" { "Add one" } "." } } }
                    }
                    @for r in list {
                        tr {
                            td { a href={ "/admin/resources/" (r.name) } { strong { (r.title) } } br; span.mono.muted { (r.uri()) } }
                            td.muted { (r.description) }
                            td.r { (fmt_bytes(r.text.len() as i64)) }
                            td { span.muted title=(fmt_ts(r.updated_at)) { "by " (r.updated_by) ", " (ago(r.updated_at)) } }
                            td.r { a.btn href={ "/admin/resources/" (r.name) } { "Edit" } }
                        }
                    }
                }
            }}}
        },
    )
}

/// What the resource editor shows.
pub struct ResourceEditor<'a> {
    /// The resource in the form.
    pub form: &'a CustomResource,
    /// `None`: a new resource.
    pub stored: Option<&'a CustomResource>,
    /// What is wrong with the posted resource.
    pub errors: &'a [String],
    /// Show the rendered Markdown.
    pub preview: bool,
    /// A confirmation to show.
    pub flash: Option<&'a str>,
}

/// The resource editor page.
pub fn resource_editor(s: &Session, e: &ResourceEditor) -> Markup {
    let f = e.form;
    let (url, heading) = match e.stored {
        Some(r) => (format!("/admin/resources/{}", r.name), r.title.clone()),
        None => ("/admin/resources".to_string(), "New resource".to_string()),
    };
    layout(
        &heading,
        Some(s),
        "resources",
        html! {
            a.back href="/admin/resources" { (icon("back")) "Resources" }
            div.head {
                div {
                    h1 { (icon("resources")) (heading) @if let Some(r) = e.stored { " " span.mono.muted style="font-size:14px;font-weight:400" { (r.uri()) } } }
                    p.sub style="margin:0" { @match e.stored {
                        Some(r) => { "Saved by " (r.updated_by) ", " span title=(fmt_ts(r.updated_at)) { (ago(r.updated_at)) } ". Every MCP key can read it." }
                        None => { "A Markdown document every MCP key can read. Its URI is fixed once created." }
                    } }
                }
                @if let Some(r) = e.stored {
                    form.inline method="post" action={ "/admin/resources/" (r.name) "/delete" } data-confirm="Delete this resource? MCP clients will no longer find it." {
                        (csrf(s)) button.btn.danger type="submit" { (icon("trash")) "Delete" }
                    }
                }
            }
            @if let Some(m) = e.flash { (flash_box(true, html! { (m) })) }
            (errors_box(e.errors))
            div.card {
                form method="post" action=(url) {
                    (csrf(s))
                    @if e.stored.is_none() {
                        label for="name" { "Name " span.hint { "the URI is " code.mono { (crate::guides::PREFIX) "<name>" } "; lower-case letters, digits, - and _" } }
                        input #name type="text" name="name" value=(f.name) required maxlength=(crate::guides::MAX_NAME)
                            pattern="[a-z0-9][a-z0-9_-]*" spellcheck="false" autocomplete="off" placeholder="house-style";
                    }
                    label for="title" { "Title " span.hint { "shown in the client's resource list" } }
                    input #title type="text" name="title" value=(f.title) required maxlength=(crate::guides::MAX_TITLE);
                    label for="description" { "Description " span.hint { "tells the model what it holds and when to read it" } }
                    textarea #description name="description" required maxlength=(crate::guides::MAX_DESCRIPTION) { (f.description) }
                    label for="text" { "Markdown " span.hint { "sent as is (text/markdown); start with a " code.mono { "# Title" } " heading" } }
                    textarea.code #text name="text" required spellcheck="false" maxlength=(crate::guides::MAX_TEXT) { (f.text) }
                    div.actions style="margin-top:16px" {
                        button.btn.primary type="submit" name="action" value="save" { (icon("save")) @if e.stored.is_some() { "Save" } @else { "Create" } }
                        button.btn type="submit" name="action" value="preview" { (icon("test")) "Preview" }
                        a.btn href=(if e.stored.is_some() { url.as_str() } else { "/admin/resources" }) { @if e.stored.is_some() { "Discard changes" } @else { "Cancel" } }
                    }
                }
            }
            @if e.preview && !f.text.trim().is_empty() {
                @let (body, title, _) = super::doc::markdown(&f.text);
                div.card style="margin-top:20px" {
                    h2 { (icon("test")) "Preview" span.aside { "rendered roughly; clients receive the Markdown itself" } }
                    div.md { @if !title.is_empty() { h1 { (title) } } (pre_escaped(body)) }
                }
            }
        },
    )
}

// ----- tools ------------------------------------------------------------------

/// A tool name, linked to its page when it is one this server offers.
fn tool_link(name: &str) -> Markup {
    html! { @if tools::find_any(name).is_some() { a href={ "/admin/tools/" (name) } { (name) } } @else { (name) } }
}

/// Every tool the admin pages describe: the catalogue, then `continue_result`.
pub fn all_tools() -> impl Iterator<Item = &'static ToolDef> {
    tools::catalog().iter().chain(tools::companions())
}

/// The OPS quota bucket a call of `t` draws on, as a short label.
/// What a tool sends outside the server, as a badge: content queries in warning colour, since
/// they are the ones to leave out for a user on confidential work.
/// Chips that pick tools by kind, trusted services and what they send, above the tool checkboxes.
/// Ticking chips in one row picks tools matching any of them; rows combine (a tool must match
/// every row with a chip ticked). The chips only tick the boxes below: what is saved is the list
/// of tools, so a later trusted mark or a new tool never changes a user's access by itself.
fn grant_filters() -> Markup {
    let row = |label: &str, dim: &str, opts: &[(&str, &str)]| {
        html! {
            div.gf-row {
                span.gf-l { (label) }
                @for (v, l) in opts { label.gf-chip { input type="checkbox" data-dim=(dim) value=(v); span { (l) } } }
            }
        }
    };
    let kinds: Vec<(&str, &str)> = tools::Kind::ALL.iter().map(|k| (k.slug(), k.label())).collect();
    html! {
        div.gf #grant-filters {
            (row("Kind", "kind", &kinds))
            (row("Services", "trust", &[("trusted", "All trusted"), ("untrusted", "Some not trusted")]))
            (row("Sends", "sends", &[("no-content", "No content queries"), ("content", "Content queries")]))
            div.gf-row {
                span.gf-l {}
                span.muted #gf-count {}
                a href="#" data-gf="only" { "Select only these" } " · "
                a href="#" data-gf="add" { "Add these" } " · "
                a href="#" data-gf="remove" { "Remove these" }
            }
            p.hint style="margin:4px 0 0" {
                "A local tool counts as trusted: nothing leaves this server. "
                "These pick boxes once; what is saved is the ticked tools, so marking a service as trusted later "
                "does not change what this account may use."
            }
        }
        script { (pre_escaped(GRANT_FILTER_JS)) }
    }
}

/// The admin pages' only behaviour, from `data-` attributes (the Content-Security-Policy allows no
/// inline event handlers): `data-confirm` asks before a form is sent, and `data-check-all` /
/// `data-check-none` tick or clear the enabled checkboxes under a selector.
///
/// In a `[data-grants]` block (an account's or a token's services, then tools), the tools follow
/// the services: with "trusted only" the untrusted services are unticked and greyed out; a tool
/// that can do nothing with the services ticked (`data-needs`: all of them, `data-any`: one of
/// them) is unticked and greyed out, and ticked again if a service brings it back, unless the user
/// changed it meanwhile; one that will use fewer sources (`data-extra`, `data-any`) is marked as
/// limited. Unticking one service or tool turns its "all" box off. The server applies the same
/// rules on save (`tools::runnable_tools`), for a browser without the script.
pub(crate) const ADMIN_JS: &str = r#"(function(){
document.addEventListener('submit',function(e){var m=e.target.getAttribute('data-confirm');if(m&&!confirm(m))e.preventDefault()});
document.addEventListener('click',function(e){var a=e.target.closest&&e.target.closest('[data-check-all],[data-check-none]');if(!a)return;e.preventDefault();
var on=a.hasAttribute('data-check-all'),sel=a.getAttribute(on?'data-check-all':'data-check-none');
document.querySelectorAll(sel+' input[type=checkbox]:not(:disabled)').forEach(function(i){i.checked=on})});
var g=document.querySelector('[data-grants]');if(!g)return;
function all(s){return [].slice.call(g.querySelectorAll(s))}
function ids(v){return (v||'').split(' ').filter(Boolean)}
var svcAll=g.querySelector('[data-svc-all]'),tOnly=g.querySelector('[data-trusted-only]'),toolAll=g.querySelector('[data-tool-all]'),names={};
all('[data-svc]').forEach(function(i){names[i.dataset.svc]=i.dataset.name});
function nm(l){return l.map(function(s){return names[s]||s}).join(', ')}
function note(l,t){var n=l.querySelector('.gr-note');if(n)n.textContent=t}
function off(i){if(i.checked){i.checked=false;i.dataset.auto='1'}i.disabled=true}
function on(i,all){if(i.disabled){i.disabled=false;if(i.dataset.auto){i.checked=true;delete i.dataset.auto}}if(all)i.checked=true}
function update(){var reach={};
all('[data-svc]').forEach(function(i){var l=i.closest('label'),out=tOnly&&tOnly.checked&&i.dataset.trusted!=='1';
if(out)off(i);else on(i,svcAll&&svcAll.checked);l.classList.toggle('gr-out',out);note(l,out?'not used: not trusted':'');if(i.checked)reach[i.dataset.svc]=1});
all('[data-tool]').forEach(function(l){var i=l.querySelector('input[type=checkbox]');if(!i||l.classList.contains('srv-off'))return;
var needs=ids(l.dataset.needs),any=ids(l.dataset.any),extra=ids(l.dataset.extra),r=function(s){return reach[s]};
var lack=needs.filter(function(s){return !r(s)}),ok=!lack.length&&(!any.length||any.some(r));
var fewer=extra.concat(any).filter(function(s){return !r(s)});
if(ok)on(i,toolAll&&toolAll.checked);else off(i);
l.classList.toggle('gr-out',!ok);l.classList.toggle('gr-limited',ok&&fewer.length>0);
note(l,!ok?(lack.length?'needs '+nm(lack):'needs one of '+nm(any)):fewer.length?'limited: without '+nm(fewer):'')})}
g.addEventListener('change',function(e){var t=e.target;
if(t.matches('[data-svc]')){delete t.dataset.auto;if(!t.checked&&svcAll)svcAll.checked=false}
if(t.matches('[data-tool] input')){delete t.dataset.auto;if(!t.checked&&toolAll)toolAll.checked=false}
update()});
g.addEventListener('click',function(e){if(e.target.closest&&e.target.closest('[data-check-none]'))all('[data-tool] input').forEach(function(i){delete i.dataset.auto});setTimeout(update,0)});
update();})();"#;

/// The script of the grant forms' kind filters (patent, literature, web, local tools).
pub(crate) const GRANT_FILTER_JS: &str = r#"(function(){
var box=document.getElementById('grant-filters');if(!box)return;
function tools(){return [].slice.call(document.querySelectorAll('.tools label[data-kind]'))}
function picked(){var by={};box.querySelectorAll('input[data-dim]:checked').forEach(function(i){(by[i.dataset.dim]=by[i.dataset.dim]||[]).push(i.value)});return by}
function matches(l,by){for(var d in by){if(by[d].indexOf(l.dataset[d])<0)return false}return true}
function any(by){return Object.keys(by).length>0}
function show(){var by=picked(),n=0;tools().forEach(function(l){var m=matches(l,by);if(m)n++;l.classList.toggle('gf-dim',any(by)&&!m)});
document.getElementById('gf-count').textContent=any(by)?n+' tool'+(n==1?'':'s')+' match: ':'Tick chips to pick tools: ';}
box.addEventListener('change',show);
box.querySelectorAll('a[data-gf]').forEach(function(a){a.addEventListener('click',function(e){e.preventDefault();var by=picked();if(!any(by))return;var op=a.dataset.gf;
tools().forEach(function(l){var c=l.querySelector('input'),m=matches(l,by);if(c.disabled)return;if(op=='only')c.checked=m;else if(m)c.checked=(op=='add')})})});
if(document.readyState=='loading')document.addEventListener('DOMContentLoaded',show);else show();})();"#;

/// A badge saying what a tool sends outside (content, identifiers, nothing).
fn sends_badge(t: &ToolDef) -> Markup {
    let cls = match t.sends {
        tools::Sends::Content => "badge b-warn",
        tools::Sends::Nothing => "badge b-ok",
        _ => "badge",
    };
    html! { span class=(cls) title=(t.sends.explain()) { (t.sends.label()) } }
}

/// The outside services a tool calls, by name with their trusted marks, or "none".
fn services_line(t: &ToolDef, marks: &crate::trust::Marks) -> Markup {
    let svcs = t.external_services();
    html! {
        @if svcs.is_empty() { "none" }
        @for (i, svc) in svcs.iter().enumerate() {
            @if i > 0 { ", " }
            (svc.name)
            @if marks.is_trusted(svc) { " " span.badge.b-trust title="Marked as trusted on the Services page" { "trusted" } }
        }
    }
}

/// The quota a call draws on, in a few words: an OPS throttle bucket, or the services it calls,
/// each with allowances of its own.
pub(super) fn quota_label(t: &ToolDef) -> String {
    if tools::answered_locally(t.name) {
        "none (local)".into()
    } else if tools::uses_ops(t.name) {
        format!("OPS {}", t.service.as_str())
    } else {
        service_names(t)
    }
}

/// The short names of the services a tool calls, such as "OpenAlex, arXiv, Crossref, CORE".
fn service_names(t: &ToolDef) -> String {
    let short = |s: &crate::tools::ExternalService| {
        let n = short_name(s);
        [" REST API", " API", " index", " archive"]
            .iter()
            .fold(n, |n, suffix| n.strip_suffix(suffix).unwrap_or(n))
    };
    let names: Vec<&str> = t.external_services().iter().map(|s| short(s)).collect();
    names.join(", ")
}

/// Prompts that need `tool`, and prompts whose built-in text uses it when the user may call it.
fn prompts_using(tool: &str) -> (Vec<&'static PromptDef>, Vec<&'static PromptDef>) {
    let cond = format!("tool:{tool}");
    let (required, rest): (Vec<_>, Vec<_>) =
        prompts::catalog().iter().partition(|p| p.requires.contains(&tool));
    let optional = rest.into_iter().filter(|p| p.template.contains(&cond)).collect();
    (required, optional)
}

/// Links to the editors of these prompts.
fn prompt_links(defs: &[&PromptDef]) -> Markup {
    html! { @for (i, p) in defs.iter().enumerate() { @if i > 0 { ", " } a href={ "/admin/prompts/" (p.name) } { (p.name) } } }
}

/// What the Tools page shows.
pub struct ToolsPage<'a> {
    /// For each of `all_tools()`, how many enabled users may call it.
    pub allowed: &'a [usize],
    /// The tools switched off for the server.
    pub off: &'a crate::server_tools::Off,
    /// How many accounts are enabled.
    pub enabled_users: usize,
    /// Calls per tool over [`ToolsPage::days`].
    pub usage: &'a [ToolBreakdown],
    /// Whether the result cache is on (`continue_result` works).
    pub results_cache: bool,
    /// The period of `usage`, in days.
    pub days: i64,
}

/// The Tools page: every tool, its server switch, who may call it and its use.
pub fn tools_list(s: &Session, d: &ToolsPage) -> Markup {
    let list: Vec<&ToolDef> = all_tools().collect();
    layout(
        "Tools",
        Some(s),
        "tools",
        html! {
            h1 { (icon("tools")) "Tools" }
            p.sub {
                "What this server offers MCP clients. A tool reaches a token when it is " strong { "on for the server" }
                " (the switch here) " strong { "and" } " in its account's ceiling (Accounts) and in the token's: each layer can narrow "
                "the server's set, never widen it, and a key only sees the tools it may call. Turning a tool off "
                "keeps the accounts' ceilings, so turning it back on gives it back to them. Open a tool for its description "
                "as the model reads it, its parameters, who may call it, the prompts that rely on it and how it has been used."
            }
            @if d.off.count() > 0 {
                p.muted { (d.off.count()) " of " (tools::catalog().len()) " tools are turned off for the server." }
            }
            div.card { div.scroll { table {
                thead { tr {
                    th { "Server" } th { "Tool" } th { "Quota" } th { "Sends" } th.r { "Enabled accounts allowed" } th { "Prompts" }
                    th.r { "Calls · " (d.days) " d" } th.r { "Errors" } th.r { "Refused" } th.r title="Received from OPS, the only source whose volume is metered" { "Data" }
                } }
                tbody { @for (i, t) in list.iter().enumerate() {
                    @if i == 0 || list[i - 1].group != t.group {
                        tr.grp { td colspan="10" { (t.group) } }
                    }
                    @let (required, optional) = prompts_using(t.name);
                    @let u = d.usage.iter().find(|r| r.tool == t.name);
                    @let switchable = tools::catalog().iter().any(|c| c.name == t.name);
                    @let off = d.off.is_off(t.name);
                    tr.srv-off[off] id=(t.name) {
                        td.srv { @if switchable { (server_switch(s, t.name, !off, "list")) } @else { span.muted { "—" } } }
                        td { a href={ "/admin/tools/" (t.name) } { strong { (t.title) } } br; span.mono.muted { (t.name) } }
                        td.mono.muted { (quota_label(t)) }
                        td { (sends_badge(t)) }
                        td.r { (d.allowed.get(i).copied().unwrap_or(0)) span.muted { " / " (d.enabled_users) } }
                        td.mono.muted {
                            @if required.is_empty() && optional.is_empty() { "—" }
                            @if !required.is_empty() { "needed by " (required.len()) }
                            @if !required.is_empty() && !optional.is_empty() { br; }
                            @if !optional.is_empty() { "used by " (optional.len()) }
                        }
                        @match u {
                            Some(u) => {
                                td.r { (u.requests) } td.r { (u.errors) } td.r { (u.refused) }
                                @if tools::uses_ops(t.name) { td.r { (fmt_bytes(u.bytes)) } }
                                @else { td.r.muted title="Only OPS data is metered" { "—" } }
                            }
                            None => { td.r.muted { "0" } td.r.muted { "0" } td.r.muted { "0" } td.r.muted { "—" } }
                        }
                    }
                }}
            }}}
            p.muted style="font-size:13px" {
                code.mono { (tools::CONTINUE.name) } " is not a permission: a key may call it when it may call a tool whose results can be cut"
                @if !d.results_cache { " (it is unavailable now: the result cache is turned off)" } ". "
                code.mono { (tools::GUIDE.name) } " neither: it comes with any tool."
            }
        },
    )
}

/// The form that turns `tool` on or off for the server, showing its state.
fn server_switch(s: &Session, tool: &str, on: bool, back: &str) -> Markup {
    html! {
        form.inline method="post" action={ "/admin/tools/" (tool) "/server" }
            data-confirm=[on.then_some("Turn this tool off for every account? Their ceilings are kept for when it is turned back on.")] {
            (csrf(s))
            input type="hidden" name="on" value=(if on { "0" } else { "1" });
            input type="hidden" name="back" value=(back);
            @if on {
                button.btn.sm type="submit" title="On for the server: accounts allowed it may use it. Click to turn off." { span.badge.b-ok { "on" } }
            } @else {
                button.btn.sm type="submit" title="Off for the server: no account may use it. Click to turn on." { span.badge.b-bad { "off" } }
            }
        }
    }
}

/// What a tool page shows.
pub struct ToolPage<'a> {
    /// The tool.
    pub def: &'static ToolDef,
    /// Whether the tool is on for the server (always true for a tool that is not a permission).
    pub server_on: bool,
    /// For each of `users`, whether they are granted the tool but cannot call it because it is off.
    pub held: &'a [bool],
    /// The tool as listed to a user who may call every tool, with the server's response limits.
    pub mcp: serde_json::Value,
    /// Every account.
    pub users: &'a [User],
    /// Whether each of `users` may call the tool.
    pub allowed: &'a [bool],
    /// Whether the result cache is on.
    pub results_cache: bool,
    /// Its calls per account.
    pub by_user: &'a [ToolUserRow],
    /// Its calls per day.
    pub series: &'a [DayPoint],
    /// Its latest calls.
    pub recent: &'a [UsageRow],
    /// The period of the figures, in days.
    pub days: i64,
    /// The trusted marks of the services it calls.
    pub marks: &'a crate::trust::Marks,
}

/// One input parameter: its type and constraints, as short phrases.
pub(super) fn param_type(p: &serde_json::Value) -> (String, Vec<String>) {
    let ty = |v: &serde_json::Value| v["type"].as_str().unwrap_or("any").to_string();
    let mut notes = vec![];
    let push_enum = |v: &serde_json::Value, notes: &mut Vec<String>| {
        if let Some(e) = v["enum"].as_array() {
            notes.push(format!(
                "one of {}",
                e.iter()
                    .map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let t = if p["type"] == "array" {
        push_enum(&p["items"], &mut notes);
        match (p["minItems"].as_u64(), p["maxItems"].as_u64()) {
            (Some(a), Some(b)) => notes.push(format!("{a} to {b} items")),
            (Some(a), None) => notes.push(format!("at least {a} items")),
            (None, Some(b)) => notes.push(format!("at most {b} items")),
            (None, None) => {}
        }
        if p["uniqueItems"] == true {
            notes.push("no duplicates".into());
        }
        format!("array of {}", ty(&p["items"]))
    } else {
        push_enum(p, &mut notes);
        match (p["minimum"].as_i64(), p["maximum"].as_i64()) {
            (Some(a), Some(b)) => notes.push(format!("{a} to {b}")),
            (Some(a), None) => notes.push(format!("at least {a}")),
            (None, Some(b)) => notes.push(format!("at most {b}")),
            (None, None) => {}
        }
        ty(p)
    };
    if let Some(pat) = p["pattern"].as_str() {
        notes.push(format!("matches {pat}"));
    }
    (t, notes)
}

/// A tool's parameters, from its input schema.
pub(super) fn params_table(schema: &serde_json::Value) -> Markup {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut props: Vec<(&String, &serde_json::Value)> =
        schema["properties"].as_object().map(|m| m.iter().collect()).unwrap_or_default();
    // Required first, then by name, with the server-wide `max_chars` last.
    props.sort_by_key(|(k, _)| {
        (!required.contains(&k.as_str()), k.as_str() == "max_chars", k.as_str())
    });
    html! {
        @if props.is_empty() { p.muted { "None: the tool takes no arguments." } } @else {
            div.scroll { table.params {
                thead { tr { th { "Parameter" } th { "Type" } th { "Default" } th { "Description" } } }
                tbody { @for (name, p) in &props {
                    @let (ty, notes) = param_type(p);
                    tr {
                        td.k { code { (name) } @if required.contains(&name.as_str()) { br; span.badge.b-warn { "required" } } }
                        td { span.mono { (ty) } @for n in &notes { br; span.muted { (n) } } }
                        td.mono { @match p.get("default") { Some(v) => { (v.to_string()) } None => { span.muted { "—" } } } }
                        td { (p["description"].as_str().unwrap_or("")) }
                    }
                }}
            }}
        }
    }
}

/// The page of one tool.
pub fn tool_detail(s: &Session, d: &ToolPage) -> Markup {
    let t = d.def;
    // continue_result and read_guide come with other tools: no switch, no grant of their own.
    let is_companion = tools::companions().iter().any(|c| c.name == t.name);
    let ann = &d.mcp["annotations"];
    let (required_by, optional_in) = prompts_using(t.name);
    // Passages of this description that point to another tool, and of other descriptions that point here.
    let outgoing: Vec<_> =
        tools::CROSS_REFS.iter().filter(|(tool, _, _)| *tool == t.name).collect();
    let incoming: Vec<_> = tools::CROSS_REFS.iter().filter(|(_, r, _)| *r == t.name).collect();
    let allowed: Vec<&User> =
        d.users.iter().zip(d.allowed).filter(|(_, a)| **a).map(|(u, _)| u).collect();
    let denied: Vec<&User> =
        d.users.iter().zip(d.allowed).filter(|(_, a)| !**a).map(|(u, _)| u).collect();
    let total = d.by_user.iter().fold(UsageSummary::default(), |mut a, r| {
        a.requests += r.summary.requests;
        a.errors += r.summary.errors;
        a.refused += r.summary.refused;
        a.bytes += r.summary.bytes;
        a
    });
    let reached: i64 = d.by_user.iter().map(|r| r.summary.requests).sum();
    let avg_ms = if reached > 0 {
        d.by_user.iter().map(|r| r.avg_ms * r.summary.requests).sum::<i64>() / reached
    } else {
        0
    };
    let yes_no = |v: &serde_json::Value| if v == true { "yes" } else { "no" };
    layout(
        t.name,
        Some(s),
        "tools",
        html! {
            a.back href="/admin/tools" { (icon("back")) "Tools" }
            div.head { div {
                h1 { (icon("tools")) (t.title) " " span.mono.muted style="font-size:14px;font-weight:400" { (t.name) } }
                p.sub style="margin:0" { (t.group) " · quota: " span.mono { (quota_label(t)) } }
            }
            @if !is_companion {
                div.actions {
                    span.muted { "Server:" }
                    (server_switch(s, t.name, d.server_on, "detail"))
                }
            } }
            @if !d.server_on {
                (flash_box(false, html! { div {
                    "This tool is turned off for the server: no key sees it or may call it, whatever the accounts allow. "
                    @let n = d.held.iter().filter(|h| **h).count();
                    @if n > 0 { (n) " account" @if n != 1 { "s have" } @else { " has" } " it in its ceiling and will get it back when it is turned on." }
                } }))
            }
            div.strip {
                div.stat { div.l { (icon("calls")) "Calls · " (d.days) " days" } div.v { (total.requests) } div.h { (total.errors) @if total.errors == 1 { " error" } @else { " errors" } } }
                // Only OPS data is metered: a tool that never calls OPS would always show 0 B.
                @if tools::uses_ops(t.name) {
                    div.stat { div.l { (icon("data")) "Data" } div.v { (fmt_bytes(total.bytes)) } div.h { "received from OPS" } }
                }
                div.stat { div.l { (icon("refused")) "Refused" } div.v.warn[total.refused > 0] { (total.refused) } div.h { "permission or limit" } }
                div.stat { div.l { (icon("test")) "Mean duration" } div.v { @if reached > 0 { (avg_ms) " ms" } @else { "—" } } div.h { "of calls not refused" } }
            }
            div.grid.g2 style="margin-top:20px" {
                div.card {
                    h2 { (icon("book")) "Description" span.aside { "as the model reads it" } }
                    p.desc { (d.mcp["description"].as_str().unwrap_or(t.description)) }
                    @if !outgoing.is_empty() {
                        p.muted style="margin:14px 0 6px;font-size:13px" { "Left out for a key that may not call the tool it points to:" }
                        table.syntax { tbody { @for (_, r, passage) in &outgoing {
                            tr { th { a.mono href={ "/admin/tools/" (r) } { (r) } } td.muted { "“" (passage.trim()) "”" } }
                        }}}
                    }
                }
                div.card {
                    h2 { (icon("settings")) "Behaviour" }
                    table { tbody {
                        tr { th { "Group" } td { (t.group) } }
                        tr { th { "Quota" } td { (t.quota().trim_start_matches("Quota: ")) } }
                        tr { th { "Read-only" } td { (yes_no(&ann["readOnlyHint"])) } }
                        tr { th { "Idempotent" } td { (yes_no(&ann["idempotentHint"])) span.muted { @if ann["idempotentHint"] != true { " · a repeated call may answer differently" } } } }
                        tr { th { "Sends" } td { (sends_badge(t)) span.muted { " · " (t.sends.explain()) } } }
                        tr { th { "Outside services" } td { (services_line(t, d.marks)) span.muted { " · " a href="/doc#data" { "where requests go" } } } }
                        tr { th { "Reaches out" } td { (yes_no(&ann["openWorldHint"])) span.muted { @if ann["openWorldHint"] == true { " · calls " (service_names(t)) } @else { " · answered on this server" } } } }
                        tr { th { "Response limit" } td { @if tools::takes_max_chars(t.name) {
                            "takes " code.mono { "max_chars" } span.muted { " · longer results are shrunk"
                                @if tools::catalog().iter().any(|c| c.name == t.name) { ", the rest kept for " code.mono { "continue_result" } } }
                        } @else { span.muted { "none: results are always short or binary" } } } }
                        tr { th { "Permission" } td { @if t.name == tools::CONTINUE.name {
                            "not granted directly: a key may call it when it may call a tool whose results can be cut"
                            @if !d.results_cache { span.badge.b-warn { "result cache off" } }
                        } @else if is_companion {
                            "not granted directly: a key may call it when it may call any tool (it reads the guides, which are the same for everyone)"
                        } @else {
                            "on for the server (switch above), in an account's ceiling on its page, and in the token's; "
                            "each layer can only narrow what the server offers"
                        } } }
                    }}
                    @if !incoming.is_empty() {
                        p.muted style="margin:14px 0 6px;font-size:13px" { "Recommended in the description of:" }
                        div.chips { @for (from, _, _) in &incoming { a.chip.on href={ "/admin/tools/" (from) } { (from) } } }
                    }
                }
            }
            div.card style="margin-top:20px" {
                h2 { (icon("terminal")) "Parameters" span.aside { "as listed to a key with the server's response limits" } }
                (params_table(&d.mcp["inputSchema"]))
            }
            div.grid.g2 style="margin-top:20px" {
                div.card {
                    h2 { (icon("users")) "Accounts that may use it" span.aside { (allowed.len()) " of " (d.users.len()) " accounts" } }
                    @if d.users.is_empty() { p.muted { "No accounts yet." } } @else {
                        div.chips {
                            @for u in &allowed { a.chip.on[u.enabled] href={ "/admin/users/" (u.id) } title=[(!u.enabled).then_some("disabled")] { (u.name) @if !u.enabled { " (disabled)" } } }
                        }
                        @if d.held.iter().any(|h| *h) {
                            p.muted style="margin:14px 0 6px;font-size:13px" { "Granted, but held back while the tool is off for the server:" }
                            div.chips { @for (u, _) in d.users.iter().zip(d.held).filter(|(_, h)| **h) { a.chip href={ "/admin/users/" (u.id) } { (u.name) } } }
                        }
                        @if !denied.is_empty() {
                            p.muted style="margin:14px 0 6px;font-size:13px" { "Not allowed:" }
                            div.chips { @for u in &denied { a.chip.off href={ "/admin/users/" (u.id) } { (u.name) } } }
                        }
                    }
                }
                div.card {
                    h2 { (icon("prompts")) "Prompts" }
                    @if required_by.is_empty() && optional_in.is_empty() { p.muted { "No prompt uses this tool." } }
                    @if !required_by.is_empty() {
                        p style="margin-top:0" { "Needed by " (prompt_links(&required_by)) "." }
                        p.muted style="font-size:13px" { "These prompts are hidden from keys that may not call this tool." }
                    }
                    @if !optional_in.is_empty() {
                        p { "Used when available by " (prompt_links(&optional_in)) "." }
                        p.muted style="font-size:13px" { "Their built-in text includes the steps for this tool only for keys that may call it." }
                    }
                }
            }
            div.grid.g2 style="margin-top:20px" {
                div.card {
                    h2 { (icon("chart")) "Calls per day" span.aside { "last " (d.days) " days" } }
                    (bar_chart(d.series))
                }
                div.card {
                    h2 { (icon("users")) "By account" span.aside { "last " (d.days) " days" } }
                    @if d.by_user.is_empty() { p.muted { "No calls in this period." } } @else {
                        div.scroll { table {
                            thead { tr { th { "Account" } th.r { "Calls" } th.r { "Errors" } th.r { "Refused" } th.r { "Data" } th.r { "Mean" } th { "Last" } } }
                            tbody { @for r in d.by_user { tr {
                                td { a href={ "/admin/users/" (r.user_id) } { (r.user_name) } }
                                td.r { (r.summary.requests) } td.r { (r.summary.errors) } td.r { (r.summary.refused) }
                                td.r { (fmt_bytes(r.summary.bytes)) }
                                td.r { @if r.summary.requests > 0 { (r.avg_ms) " ms" } @else { "—" } }
                                td.muted title=(fmt_ts(r.last_ts)) { (ago(r.last_ts)) }
                            }}}
                        }}
                    }
                }
            }
            div.card style="margin-top:20px" {
                h2 { (icon("activity")) "Recent calls" span.aside { "latest " (d.recent.len()) } }
                (usage_table(d.recent, true))
            }
            div.card style="margin-top:20px" {
                details {
                    summary { "MCP definition (JSON sent in tools/list)" }
                    pre.cfg { (serde_json::to_string_pretty(&d.mcp).unwrap_or_default()) }
                }
            }
        },
    )
}

/// The Activity page: the latest calls and the audit log.
pub fn activity(
    s: &Session,
    usage: &[UsageRow],
    audit: &[AuditRow],
    flash: Option<&str>,
) -> Markup {
    layout(
        "Activity",
        Some(s),
        "activity",
        html! {
            div.head {
                div {
                    h1 { (icon("activity")) "Activity" }
                    p.sub style="margin:0" { "Latest MCP tool calls from all accounts, and changes made by admins and accounts." }
                }
                div.actions {
                    form.inline method="post" action="/admin/activity/clear" data-confirm="Clear the tool-call log and the usage statistics? Daily limits still count the calls made today, and the audit log is kept." {
                        (csrf(s))
                        button.btn.danger type="submit" title="Delete the tool-call log, the call statistics and the unknown CPC symbols" { (icon("trash")) "Clear log & statistics" }
                    }
                }
            }
            @if let Some(f) = flash { (flash_box(true, html! { (f) })) }
            div.card { h2 { (icon("terminal")) "Tool calls" } (usage_table(usage, true)) }
            div.card style="margin-top:20px" {
                h2 { (icon("audit")) "Admin audit log" }
                @if audit.is_empty() { p.muted { "Nothing yet." } } @else { div.scroll { table {
                    thead { tr { th { "Time" } th { "Admin" } th { "Action" } th { "Target" } th { "Detail" } } }
                    tbody { @for a in audit { tr {
                        td.muted title=(fmt_ts(a.ts)) { (ago(a.ts)) } td { (a.actor) } td { (a.action) }
                        td { (a.target.as_deref().unwrap_or("")) } td.muted { (a.detail.as_deref().unwrap_or("")) }
                    }}}
                }}}
            }
        },
    )
}

/// A message shown at the top of a page after an action.
pub struct Flash {
    /// A confirmation (`true`) or an error.
    pub ok: bool,
    /// The message.
    pub text: String,
}

impl Flash {
    /// A confirmation.
    pub fn ok(t: impl Into<String>) -> Self {
        Self { ok: true, text: t.into() }
    }
    /// An error.
    pub fn error(t: impl Into<String>) -> Self {
        Self { ok: false, text: t.into() }
    }
}

/// What the Settings page shows.
pub struct SettingsData {
    /// Where the master key comes from.
    pub key_source: KeySource,
    /// A copy of the master key sealed with a passphrase is in the database.
    pub key_in_db: bool,
    /// `ANTERIA_KEY_FILE`, where "move to a key file" writes the key.
    pub key_file: String,
    /// Loaded CPC title index, if any, and where it is stored.
    pub titles: Option<crate::cpc_titles::Status>,
    /// Where the CPC title index is stored.
    pub titles_path: String,
    /// Whether OPS requests are logged with their queries (stored in the database).
    pub log_queries: bool,
    /// Whether arXiv is searched in the local copy rather than by asking arXiv.
    pub arxiv_local: bool,
    /// What the local arXiv copy holds.
    pub arxiv: crate::arxiv_local::Status,
    /// The current or last harvest of the local arXiv copy.
    pub arxiv_progress: crate::arxiv_local::Progress,
    /// Where the local arXiv copy is stored.
    pub arxiv_path: String,
}

/// How an outside service stands, for the Services page and the dashboard summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcState {
    /// Works without a key, and has not been called since the server started.
    NotNeeded,
    /// Needs a key or credentials that are not set: its tools do nothing.
    Missing,
    /// Set, but not called since the server started.
    Untested,
    /// The last answer worked.
    Ok,
    /// The last request failed.
    Failing,
    /// Set and working, but unused for long enough that the service may soon delete the key.
    Expiring,
    /// No key yet; one was requested by email (OpenAlex) and is waiting to be pasted.
    KeyRequested,
}

impl SvcState {
    /// The state in words.
    pub fn label(self) -> &'static str {
        match self {
            SvcState::NotNeeded => "works without a key",
            SvcState::Missing => "not set",
            SvcState::Untested => "set, not used yet",
            SvcState::Ok => "working",
            SvcState::Failing => "failing",
            SvcState::Expiring => "key unused, may be deleted",
            SvcState::KeyRequested => "key requested, check your email",
        }
    }

    /// The state as a coloured badge.
    fn badge(self) -> Markup {
        let class = match self {
            SvcState::NotNeeded => "badge",
            SvcState::Missing | SvcState::Failing => "badge b-bad",
            SvcState::Untested | SvcState::Expiring | SvcState::KeyRequested => "badge b-warn",
            SvcState::Ok => "badge b-ok",
        };
        html! { span class=(class) { (self.label()) } }
    }
}

/// The state of a service from what it needs, whether that is set, and its last answers.
pub fn service_state(
    needs: crate::tools::Needs,
    configured: bool,
    h: Option<&crate::health::Entry>,
) -> SvcState {
    use crate::tools::Needs;
    if matches!(needs, Needs::Key | Needs::Credentials) && !configured {
        return SvcState::Missing;
    }
    let ok_at = h.and_then(|h| h.ok_at);
    let failed_at = h.and_then(|h| h.failed.as_ref().map(|f| f.0));
    match (ok_at, failed_at) {
        (_, Some(f)) if ok_at.is_none_or(|o| f >= o) => SvcState::Failing,
        (Some(_), _) => SvcState::Ok,
        _ if configured => SvcState::Untested,
        _ => SvcState::NotNeeded,
    }
}

/// [`service_state`] with what it does not know: a key unused for long (`unused_days`, for a
/// service that deletes unused keys) and a key requested by email.
pub fn refine_state(
    st: SvcState,
    svc: &crate::tools::ExternalService,
    unused_days: Option<i64>,
    requested: bool,
) -> SvcState {
    let expiring = svc
        .key_unused_days
        .zip(unused_days)
        .is_some_and(|(limit, d)| d >= limit - EXPIRY_WARNING_DAYS);
    match st {
        SvcState::Ok | SvcState::Untested if expiring => SvcState::Expiring,
        SvcState::NotNeeded | SvcState::Ok | SvcState::Untested if requested => {
            SvcState::KeyRequested
        }
        _ => st,
    }
}

/// How many days before a service deletes an unused key the Services page warns.
pub const EXPIRY_WARNING_DAYS: i64 = 15;

/// One outside service on the Services page.
pub struct ServiceRow {
    /// The service.
    pub svc: &'static crate::tools::ExternalService,
    /// How it answered lately.
    pub health: Option<crate::health::Entry>,
    /// Its key's state.
    pub state: SvcState,
    /// For a service whose key is set on this page: the stored key, masked.
    pub stored_key: Option<StoredKey>,
    /// The admin's "Trusted" mark (see `crate::trust`).
    pub trust: Option<crate::trust::Trust>,
    /// For a service that deletes unused keys: days since the key was last used.
    pub unused_days: Option<i64>,
    /// Its tools hidden from users until its key is set.
    pub hidden: Vec<&'static str>,
}

/// EPO OPS's consumer key and secret, for its card on the Services page.
pub struct OpsCredentials {
    /// Masked consumer key and when it was saved.
    pub stored: Option<(String, i64)>,
    /// Whether the running OPS client has credentials loaded.
    pub active: bool,
    /// Why the stored credentials could not be decrypted, if they could not.
    pub load_error: Option<String>,
    /// The address requests go to.
    pub base_url: String,
}

/// What the Services page shows.
pub struct ServicesData {
    /// One row per outside service, in the catalogue's order.
    pub rows: Vec<ServiceRow>,
    /// The OPS credentials.
    pub ops: OpsCredentials,
    /// Why the trusted marks could not be read, if they could not.
    pub marks_error: Option<String>,
    /// The contact address settings (see `crate::contact`), and why they could not be read.
    pub contact: crate::contact::Contact,
    /// Why the contact settings could not be read, if they could not.
    pub contact_error: Option<String>,
    /// The last OpenAlex key request.
    pub key_request: Option<crate::contact::KeyRequest>,
    /// What Crossref requests carry as `mailto=` now.
    pub crossref_mailto: Option<String>,
    /// OpenAlex's budget as its last answer gave it.
    pub openalex_budget: Option<crate::literature::Budget>,
    /// CORE's rate limit as its last answer gave it.
    pub core_limit: Option<crate::literature::CoreLimit>,
    /// Brave's quotas as its last answer gave them.
    pub web_limit: Option<crate::websearch::WebLimit>,
}

/// "9 outside services: 3 working, 1 not set, …", in a fixed order.
pub fn services_summary(states: &[SvcState]) -> String {
    let mut parts = vec![];
    for st in [
        SvcState::Ok,
        SvcState::Failing,
        SvcState::Expiring,
        SvcState::Missing,
        SvcState::KeyRequested,
        SvcState::Untested,
        SvcState::NotNeeded,
    ] {
        let n = states.iter().filter(|x| **x == st).count();
        if n > 0 {
            let label = match st {
                SvcState::NotNeeded if n > 1 => "work without a key",
                SvcState::Expiring => "with a key about to expire",
                SvcState::KeyRequested => "waiting for a key",
                _ => st.label(),
            };
            parts.push(format!("{n} {label}"));
        }
    }
    format!("{} outside services: {}", states.len(), parts.join(", "))
}

/// The Services page: every outside service, its key, health, trust mark and contact address.
pub fn services(s: &Session, d: &ServicesData, flash: Option<&Flash>) -> Markup {
    let states: Vec<SvcState> = d.rows.iter().map(|r| r.state).collect();
    layout(
        "Services",
        Some(s),
        "services",
        html! {
            div.head { div {
                h1 { "Services" }
                p.sub style="margin:0" { "Every outside service the tools call: what it needs, how to get it, which tools "
                    "use it and what they send, and how it last answered. " (services_summary(&states)) ". "
                    (trusted_summary(d)) }
            } }
            @if let Some(f) = flash { (flash_box(f.ok, html! { (f.text) })) }
            @if let Some(e) = &d.marks_error { (flash_box(false, html! { "The trusted marks could not be read: " (e) })) }
            @if let Some(e) = &d.contact_error { (flash_box(false, html! { "The contact address settings could not be read: " (e) })) }
            div.svc-index role="navigation" aria-label="Services" {
                @for r in &d.rows {
                    a href=(format!("#{}", service_anchor(r.svc))) { (short_name(r.svc)) " " (r.state.dot()) }
                }
            }
            @for r in &d.rows {
                div.card style="margin-top:20px" id=(service_anchor(r.svc)) {
                    h2 { (icon("services")) (r.svc.name) span.aside {
                        @if r.trust.is_some() { span.badge.b-trust title="Marked as trusted by an admin" { "trusted" } " " }
                        (r.state.badge())
                    } }
                    table.kv { tbody {
                        tr { th { "Operator" } td { (r.svc.operator) } }
                        tr { th { "Needs" } td {
                            (r.svc.needs.label())
                            @if !r.svc.how.is_empty() {
                                p.muted style="margin:4px 0 0" { (r.svc.how) " "
                                    @if !r.svc.signup.is_empty() { a href=(r.svc.signup) rel="noreferrer" target="_blank" { (r.svc.signup) } } }
                            }
                        } }
                        tr { th { "Used by" } td {
                            @for (i, t) in crate::tools::tools_using(r.svc).iter().enumerate() {
                                @if i > 0 { ", " }
                                a.mono href=(format!("/admin/tools/{}", t.name)) { (t.name) }
                                span.muted { " (" (t.sends.label()) ")" }
                                @if r.hidden.contains(&t.name) {
                                    " " span.badge.b-warn title="Hidden from every token, and refused, until the key is set" { "hidden" }
                                }
                            }
                            @if !r.hidden.is_empty() {
                                p.muted style="margin:4px 0 0" { "Hidden from every token until the key is set: without it, "
                                    (if r.hidden.len() == 1 { "this tool can" } else { "these tools can" }) " do nothing." }
                            }
                        } }
                        tr { th { "Last answer" } td { (last_answer(r)) } }
                        @if let (Some(limit), Some(days)) = (r.svc.key_unused_days, r.unused_days) {
                            tr { th { "Key use" } td {
                                @if days == 0 { "used today" } @else if days == 1 { "last used yesterday" } @else { "last used " (days) " days ago" }
                                @if r.state == SvcState::Expiring {
                                    p.warn style="margin:4px 0 0" {
                                        @if days >= limit { "The service deletes keys unused for " (limit) " days: it may be gone. Test it; if it is refused, create a new one." }
                                        @else { "The service deletes keys unused for " (limit) " days: " (limit - days) " left. Test it to use it, or it will need replacing." }
                                    }
                                } @else {
                                    span.muted { " (the service deletes keys unused for " (limit) " days; this page warns " (EXPIRY_WARNING_DAYS) " days before)" }
                                }
                            } }
                        }
                        tr { th { "Requests kept" } td {
                            (r.svc.retention) " "
                            a href=(r.svc.terms) rel="noreferrer" target="_blank" { "Terms" } " · "
                            a href=(r.svc.privacy) rel="noreferrer" target="_blank" { "Privacy" }
                        } }
                        tr { th { "Trusted" } td { (trust_cell(s, r, d.marks_error.is_some())) } }
                    } }
                    @if r.svc.name == crate::tools::EPO_OPS.name {
                        (ops_credentials_section(s, &d.ops))
                    }
                    @if let (Some(p), Some(stored)) = (r.svc.key, &r.stored_key) {
                        (api_key_section(s, p, stored, d))
                    }
                    @if let Some(a) = crate::contact::Asker::of(r.svc) {
                        (contact_section(s, a, d, r.stored_key.as_ref().is_some_and(|k| matches!(k, Ok(Some(_))))))
                    }
                }
            }
        },
    )
}

/// The id of a service's card: the key's slug for a service with a key (kept, as links use it).
fn service_anchor(svc: &crate::tools::ExternalService) -> String {
    svc.key.map(|p| p.slug().to_string()).unwrap_or_else(|| slugify(short_name(svc)))
}

/// A service's name without what is in brackets, for the index at the top of the page.
fn short_name(svc: &crate::tools::ExternalService) -> &'static str {
    svc.name.split(" (").next().unwrap_or(svc.name)
}

impl SvcState {
    /// A coloured dot, for the index at the top of the Services page.
    fn dot(self) -> Markup {
        let class = match self {
            SvcState::Ok => "dot green",
            SvcState::Missing | SvcState::Failing => "dot red",
            SvcState::Untested | SvcState::Expiring | SvcState::KeyRequested => "dot yellow",
            SvcState::NotNeeded => "dot",
        };
        html! { span class=(class) style=[(self == SvcState::NotNeeded).then_some("background:var(--muted)")] title=(self.label()) {} }
    }
}

/// The "Last answer" cell of a service card.
fn last_answer(r: &ServiceRow) -> Markup {
    html! {
        @match &r.health {
            None => { span.muted { "not called yet" } }
            Some(h) => {
                @if let Some(t) = h.ok_at { "worked " (fmt_ts(t)) span.muted { " (" (ago(t)) ")" } br; }
                @if let Some((t, why)) = &h.failed {
                    span.warn { "failed " (fmt_ts(*t)) ": " (why) } br;
                }
                @if r.state == SvcState::Failing && h.key_refused {
                    p.warn style="margin:4px 0 0" {
                        @if r.svc.refused_hint.is_empty() {
                            "The service refused the key. Check it on the service's site, then test it again here."
                        } @else { (r.svc.refused_hint) }
                    }
                }
                span.muted {
                    @if h.calls == 0 { "no request since the server started" } @else {
                        (h.calls) @if h.calls == 1 { " request" } @else { " requests" }
                        @if h.failures > 0 { ", " (h.failures) " failed" } " since the server started"
                    }
                }
            }
        }
    }
}

/// The contact address part of a service card, for a service that takes one (see `crate::contact`).
fn contact_section(
    s: &Session,
    a: crate::contact::Asker,
    d: &ServicesData,
    key_set: bool,
) -> Markup {
    use crate::contact::{Asker, From};
    let c = &d.contact;
    let own = c.of(a);
    let address = c.address(a);
    let slug = a.slug();
    html! {
        div style="margin-top:16px;border-top:1px solid var(--line);padding-top:12px" id=(format!("{slug}-contact")) {
            h3.sec { (icon("mail")) "Contact address" }
            p.muted { @match a {
                Asker::OpenAlex => { "OpenAlex can send a free key to an email address: it emails a link, and the key works once the link is followed. "
                    "The address is sent " (a.when()) "." }
                Asker::Crossref => { "Crossref serves requests that give a contact address (mailto=) from its faster \"polite\" pool, "
                    "and writes to it before blocking a client that causes trouble. The address is sent " (a.when()) "." }
            } }
            table.kv { tbody {
                tr { th { "Address used" } td {
                    @match address {
                        Some((e, From::Own)) => { span.mono { (e) } span.muted { " (this service's own)" } }
                        Some((e, From::Default)) => { span.mono { (e) } span.muted { " (the default, from your " a href="/admin/account#contact" { "Account" } " page)" } }
                        None => { span.muted { "none: set a default on your " a href="/admin/account#contact" { "Account" } " page, or one for this service below" } }
                    }
                } }
                @if a == Asker::Crossref {
                    tr { th { "Sent with requests" } td {
                        @match &d.crossref_mailto {
                            Some(m) => { span.badge.b-ok { "yes" } " " span.mono { "mailto=" (m) } }
                            None if own.send => { span.badge.b-warn { "on, but no address" } }
                            None => { span.badge { "no" } }
                        }
                    } }
                }
                @if a == Asker::OpenAlex {
                    @if let Some(r) = &d.key_request {
                        tr { th { "Key requested" } td {
                            "for " span.mono { (r.to) } ", " (fmt_ts(r.at)) span.muted { " (" (ago(r.at)) ")" }
                            @if !key_set { p.muted style="margin:4px 0 0" { "Follow the link in OpenAlex's email, then paste the key above and save it." } }
                        } }
                    }
                }
            } }
            form method="post" action=(format!("/admin/services/{slug}/contact")) autocomplete="off" style="margin-top:12px" {
                (csrf(s))
                label for=(format!("{slug}-email")) { "This service's own address " span.hint { "(leave empty to use the default)" } }
                input id=(format!("{slug}-email")) type="email" name="email" maxlength=(crate::contact::EMAIL_MAX)
                    value=[own.email.as_deref()] placeholder=(format!("e.g. name+{slug}@example.org"));
                @if a == Asker::Crossref {
                    label.check { input type="checkbox" name="send" value="on" checked[own.send]; "Send the address with every Crossref request" }
                }
                div.actions style="margin-top:12px" { button.btn type="submit" { (icon("save")) "Save" } }
            }
            @if a == Asker::OpenAlex && !key_set {
                form method="post" action="/admin/services/openalex/request-key" style="margin-top:8px" {
                    (csrf(s))
                    @match address {
                        Some((e, _)) => {
                            button.btn type="submit" { (icon("mail")) "Request a key for " (e) }
                        }
                        None => { button.btn type="submit" disabled { (icon("mail")) "Request a key" } span.muted { " needs an address" } }
                    }
                }
            }
        }
    }
}

/// "3 are marked as trusted …", for the Services page heading.
fn trusted_summary(d: &ServicesData) -> String {
    let n = d.rows.iter().filter(|r| r.trust.is_some()).count();
    let what = "an admin read its terms and found them safe for the requests sent (no training on them, no keeping \
        them longer than needed, no passing them on)";
    match n {
        0 => format!("None is marked as trusted yet: mark one when {what}."),
        1 => format!("1 is marked as trusted: {what}."),
        _ => format!("{n} are marked as trusted: {what}."),
    }
}

/// The "Trusted" row of a service card: the mark with its note and a button to remove it, or the
/// form to make one. No form when the marks could not be read, as saving would drop the others.
fn trust_cell(s: &Session, r: &ServiceRow, unreadable: bool) -> Markup {
    let name = r.svc.name;
    html! {
        @match &r.trust {
            Some(t) => {
                span.badge.b-trust { "trusted" } span.muted { " by " (t.by) ", " (fmt_ts(t.at)) " (" (ago(t.at)) ")" }
                p style="margin:6px 0 0;white-space:pre-wrap" { (t.note) }
                form.inline method="post" action="/admin/services/untrust" style="margin-top:8px"
                    data-confirm=(format!("Remove the trusted mark of {name}?")) {
                    (csrf(s)) input type="hidden" name="service" value=(name);
                    button.btn type="submit" { "Remove the mark" }
                }
            }
            None if unreadable => { span.muted { "not known" } }
            None => {
                span.muted { "not marked. Read the terms and data protection notice linked above; mark the service when \
                    they say requests are not used for training, are not kept longer than needed, and are not passed on." }
                form method="post" action="/admin/services/trust" autocomplete="off" style="margin-top:8px" {
                    (csrf(s)) input type="hidden" name="service" value=(name);
                    @let id = format!("trust-{}", slugify(name));
                    label for=(id) { "What you checked (shown on /doc)" }
                    textarea id=(id) name="note" required maxlength=(crate::trust::NOTE_MAX)
                        placeholder="e.g. Terms §4 and privacy notice, read 2026-11-28: no training on API requests, logs deleted after 30 days." {}
                    div.actions style="margin-top:8px" { button.btn type="submit" { "Mark as trusted" } }
                }
            }
        }
    }
}

/// Letters and digits of `s`, lower case, runs of anything else as one `-`.
fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// The slugs a template's `service:` condition takes.
fn service_slugs() -> String {
    crate::sources::Provider::ALL.iter().map(|p| p.slug()).collect::<Vec<_>>().join(", ")
}

/// A stored API key, masked, with when it was saved, or why it could not be read.
pub type StoredKey = Result<Option<(String, i64)>, String>;

/// The key part of a service card on the Services page (OpenAlex, CORE, Brave Search, USPTO).
/// The consumer key and secret part of the EPO OPS card.
fn ops_credentials_section(s: &Session, c: &OpsCredentials) -> Markup {
    html! {
        div style="margin-top:16px;border-top:1px solid var(--line);padding-top:12px" id="ops-credentials" {
            h3.sec { (icon("key")) "Consumer key and secret" }
            p.muted { "Create an app at " a href="https://developers.epo.org" rel="noreferrer" target="_blank" { "developers.epo.org" }
                " (My Apps) and copy its Consumer Key and Consumer Secret. They are tested before they are saved, and used at once." }
            @if let Some(err) = &c.load_error {
                (flash_box(false, html! { "The stored credentials could not be decrypted at startup: " (err)
                    ". Check that the master key matches the one used to save them, or enter the credentials again." }))
            }
            table { tbody {
                tr { th { "Status" } td {
                    @if c.active { span.badge.b-ok { "in use" } }
                    @else if c.stored.is_some() { span.badge.b-warn { "stored, not loaded" } }
                    @else { span.badge.b-bad { "not set" } }
                }}
                tr { th { "Consumer key" } td.mono { (c.stored.as_ref().map(|s| s.0.clone()).unwrap_or_else(|| "—".into())) } }
                tr { th { "Consumer secret" } td.mono { @if c.stored.is_some() { "•••••••• (encrypted)" } @else { "—" } } }
                tr { th { "Saved" } td { (c.stored.as_ref().map(|s| fmt_ts(s.1)).unwrap_or_else(|| "—".into())) } }
                tr { th { "Endpoint" } td.mono { (c.base_url) } }
            }}
            form method="post" action="/admin/services/ops" autocomplete="off" style="margin-top:12px" {
                (csrf(s))
                label for="ck" { "Consumer key" }
                input #ck type="text" name="consumer_key" required maxlength="256" autocomplete="off" spellcheck="false";
                label for="cs" { "Consumer secret" }
                input #cs type="password" name="consumer_secret" required maxlength="256" autocomplete="new-password";
                div.actions style="margin-top:12px" {
                    button.btn.primary type="submit" { (icon("save")) "Save & test" }
                }
            }
            @if c.active {
                div.actions style="margin-top:8px" {
                    form.inline method="post" action="/admin/services/ops/test" {
                        (csrf(s)) button.btn type="submit" title="Asks OPS for an access token" { (icon("test")) "Test the credentials" }
                    }
                    form.inline method="post" action="/admin/services/ops/delete" data-confirm="Remove the OPS credentials? The tools that call OPS will fail until new ones are entered; the others keep working." {
                        (csrf(s)) button.btn.danger type="submit" { (icon("trash")) "Remove" }
                    }
                }
            }
        }
    }
}

/// The key card of a service set on the Services page (OpenAlex, CORE, Brave, USPTO).
fn api_key_section(
    s: &Session,
    p: crate::sources::Provider,
    stored: &StoredKey,
    d: &ServicesData,
) -> Markup {
    use crate::sources::Provider;
    let (intro, url, shown, without) = match p {
        Provider::OpenAlex => (
            "Without a key, OpenAlex gives every client on this server's IP address one shared budget of $0.10 a day \
             (a search costs $0.001). A free key gives $1 a day of its own.",
            "https://openalex.org/settings/api",
            "openalex.org/settings/api",
            "no key: shared budget",
        ),
        Provider::Core => (
            "Only for searches that ask for the core source. Without a key, CORE allows this server's IP address 100 \
             tokens a day and 10 a minute (a search costs 1 to 5), and searches no full texts for it. A free \
             personal key gives 1,000 tokens a day and 25 a minute.",
            "https://core.ac.uk/services/api",
            "core.ac.uk/services/api",
            "no key: 100 tokens a day",
        ),
        Provider::Brave => (
            "Without a key the tool is off and sends nothing. Each search is billed to the key's Brave account \
             (about $5 per 1,000, with $5 of free credit a month); saving the key runs one test search. \
             Brave keeps query logs up to 90 days for billing and troubleshooting; for confidential work ask \
             Brave for Zero Data Retention (enterprise plans) and have it confirmed in writing.",
            "https://api-dashboard.search.brave.com/",
            "api-dashboard.search.brave.com",
            "no key: web_search off",
        ),
        Provider::Uspto => (
            "Without a key, published_fulltext has no US text of its own: OPS has none, and only from_family gives \
             a family member's. With it, US grants and pre-grant publications are read from the USPTO Open Data \
             Portal (two requests per document, 60 a minute; only the number is sent). The free key needs a \
             USPTO.gov account verified with ID.me and a completed profile; keys unused for 90 days are deleted. \
             Saving the key runs one test search.",
            "https://data.uspto.gov/apis/getting-started",
            "data.uspto.gov",
            "no key: no US text",
        ),
    };
    let tool = match p {
        Provider::Brave => "web_search",
        Provider::Uspto => "published_fulltext",
        _ => "literature_search",
    };
    let slug = p.slug();
    let after = match p {
        Provider::Uspto => "published_fulltext will read no US text from the USPTO.",
        _ => "Searches will use the limits without a key.",
    };
    let confirm = format!("Remove the {} key? {after}", p.label());
    let test_cost = match p {
        Provider::Brave => "Runs one search under the key (billed by Brave like any other)",
        Provider::Uspto => {
            "Searches for US 10,000,000 under the key, which also counts as using it"
        }
        _ => "Runs one small request under the key",
    };
    let saved = stored.as_ref().ok().and_then(Option::as_ref);
    html! {
        div style="margin-top:16px;border-top:1px solid var(--line);padding-top:12px" {
            h3.sec { (icon("key")) (p.label()) " key" }
            p.muted { "Used by " code.mono { (tool) } ". " (intro) " Create it at "
                a href=(url) rel="noreferrer" target="_blank" { (shown) }
                "; it is tested before it is saved, and used at once." }
            @if let Err(e) = stored {
                (flash_box(false, html! { "The stored key could not be decrypted: " (e) ". Enter it again." }))
            }
            table { tbody {
                tr { th { "Status" } td {
                    @match stored {
                        Ok(Some(_)) => { span.badge.b-ok { "key set" } }
                        Ok(None) => { span.badge { (without) } }
                        Err(_) => { span.badge.b-bad { "unreadable" } }
                    }
                }}
                tr { th { "Key" } td.mono { (saved.map(|k| k.0.clone()).unwrap_or_else(|| "—".into())) } }
                tr { th { "Saved" } td { (saved.map(|k| fmt_ts(k.1)).unwrap_or_else(|| "—".into())) } }
                @match p {
                    Provider::OpenAlex => {
                        tr { th { "Budget left" } td {
                            @match &d.openalex_budget {
                                Some(b) => { "$" (format!("{:.3}", b.left_usd)) " of $" (format!("{:.2}", b.of_usd))
                                    span.muted { " · seen " (fmt_ts(b.seen_at)) ", resets " (fmt_ts(b.resets_at)) } }
                                None => { span.muted { "not known until the next search" } }
                            }
                        }}
                    }
                    Provider::Brave => {
                        tr { th { "Monthly quota" } td {
                            @match &d.web_limit {
                                Some(l) => {
                                    @match (l.month_left, l.month_of) {
                                        (Some(left), Some(of)) => { (left) " of " (of) " requests left" }
                                        (Some(left), None) => { (left) " requests left" }
                                        _ => { "no monthly quota" }
                                    }
                                    span.muted { " · seen " (fmt_ts(l.seen_at))
                                        @if let Some(r) = l.month_resets_in { ", resets " (fmt_ts(l.seen_at + r)) } }
                                }
                                None => { span.muted { "not known until the next search" } }
                            }
                        }}
                    }
                    Provider::Uspto => {}
                    Provider::Core => {
                        tr { th { "Rate limit" } td {
                            @match &d.core_limit {
                                Some(l) => { (l.remaining) " of " (l.of) " tokens left in the current window"
                                    span.muted { " · seen " (fmt_ts(l.seen_at))
                                        @if let Some(t) = l.retry_after { ", refused until " (fmt_ts(t)) } } }
                                None => { span.muted { "not known until the next search" } }
                            }
                        }}
                    }
                }
            }}
            form method="post" action=(format!("/admin/services/{slug}")) autocomplete="off" style="margin-top:12px" {
                (csrf(s))
                label for=(format!("{slug}-key")) { @if saved.is_some() { "Replace the key" } @else { "API key" } }
                input id=(format!("{slug}-key")) type="password" name="api_key" required maxlength="256" autocomplete="new-password";
                div.actions style="margin-top:12px" {
                    button.btn.primary type="submit" { (icon("save")) "Save & test" }
                }
            }
            div.actions style="margin-top:8px" {
                @if saved.is_some() {
                    form.inline method="post" action=(format!("/admin/services/{slug}/test")) {
                        (csrf(s)) button.btn type="submit" title=(test_cost) { (icon("test")) "Test the key" }
                    }
                }
                @if !matches!(stored, Ok(None)) {
                    form.inline method="post" action=(format!("/admin/services/{slug}/delete")) data-confirm=(confirm) {
                        (csrf(s)) button.btn.danger type="submit" { (icon("trash")) "Remove" }
                    }
                }
            }
        }
    }
}

/// The Settings page: master key, CPC title list, query log, response limits.
pub fn settings(s: &Session, d: &SettingsData, flash: Option<&Flash>) -> Markup {
    layout(
        "Settings",
        Some(s),
        "settings",
        html! {
            h1 { (icon("settings")) "Settings" }
            p.sub { "The CPC title index, the local arXiv copy, the query log and how stored secrets are encrypted. The keys and credentials of "
                "outside services are on the " a href="/admin/services" { "Services" } " page." }
            @if let Some(f) = flash { (flash_box(f.ok, html! { (f.text) })) }
            div.card {
                h2 { (icon("book")) "CPC title index" }
                p.muted { "Used by the " code.mono { "cpc_title_search" } " tool to find CPC subgroups by the words in their titles. "
                    "It is built from the official CPC Title List published on "
                    a href="https://www.cooperativepatentclassification.org/cpcSchemeAndDefinitions/bulk" rel="noreferrer" target="_blank" { "cooperativepatentclassification.org" }
                    " and stored on this server, so searches call no outside service. Load the version OPS serves, so that titles match "
                    code.mono { "cpc_retrieve" } "; newer CPC versions are published a few times a year." }
                table { tbody {
                    tr { th { "Status" } td {
                        @if d.titles.is_some() { span.badge.b-ok { "loaded" } } @else { span.badge.b-bad { "not loaded" } }
                    }}
                    tr { th { "CPC version" } td.mono { (d.titles.as_ref().map(|t| t.version.clone()).unwrap_or_else(|| "—".into())) } }
                    tr { th { "Entries" } td { (d.titles.as_ref().map(|t| t.entries.to_string()).unwrap_or_else(|| "—".into())) } }
                    tr { th { "Loaded" } td { (d.titles.as_ref().map(|t| fmt_ts(t.loaded_at)).unwrap_or_else(|| "—".into())) } }
                    tr { th { "File" } td.mono { (d.titles_path) } }
                }}
                div.row style="margin-top:8px" {
                    div {
                        form method="post" action="/admin/settings/cpc-titles/download" {
                            (csrf(s))
                            label for="cv" { "Download a version " span.hint { "(e.g. 2026.08; takes about a minute)" } }
                            input #cv type="text" name="version" required pattern=r"[0-9]{4}\.[0-9]{2}" placeholder="2026.08" maxlength="7";
                            p style="margin-top:12px" { button.btn.primary type="submit" { (icon("data")) "Download and load" } }
                        }
                    }
                    div {
                        form method="post" action="/admin/settings/cpc-titles/upload" enctype="multipart/form-data" {
                            (csrf(s))
                            label for="cf" { "Or upload the ZIP " span.hint { "(CPCTitleList…zip, for servers without internet access)" } }
                            input #cf type="file" name="file" accept=".zip,application/zip" required;
                            p style="margin-top:12px" { button.btn type="submit" { (icon("upload")) "Upload and load" } }
                        }
                    }
                }
                p.hint { "The new index replaces the current one only if the whole file checks out; until then the current one stays in use." }
            }
            div.card style="margin-top:20px" #arxiv {
                h2 { (icon("data")) "Local arXiv copy" }
                p.muted { "When on, " code.mono { "literature_search" } " searches arXiv in a copy of arXiv's metadata (titles, "
                    "authors, abstracts, first-version dates) kept on this server, so the query is never sent to arXiv. "
                    "Without a complete copy, arXiv searches say so; they never fall back to asking arXiv. The other sources "
                    "(OpenAlex, Crossref, CORE) still receive the query when chosen." }
                p.muted { "The copy comes from arXiv's OAI-PMH interface, the way arXiv asks bulk metadata to be fetched, one "
                    "request every 3 seconds. The first download takes a few hours (about 2.6 million papers, about 5 GB "
                    "on disk); then the copy is updated once a day with the papers that changed. The metadata is public domain (CC0); "
                    "the papers themselves stay on arxiv.org, where results link." }
                table { tbody {
                    tr { th { "Searching arXiv" } td {
                        @if d.arxiv_local { span.badge.b-ok { "locally" } } @else { span.badge.b-warn { "by asking arXiv" } }
                    }}
                    tr { th { "Papers" } td { (d.arxiv.papers) } }
                    tr { th { "Complete to" } td {
                        @match &d.arxiv.complete_to {
                            Some(day) => { span.mono { (day) } " " span.hint { "(every change arXiv published before this day)" } }
                            None => { "— " span.hint { "(the first download has not finished)" } }
                        }
                    }}
                    tr { th { "Last completed" } td { (d.arxiv.completed_at.map(fmt_ts).unwrap_or_else(|| "—".into())) } }
                    tr { th { "Download" } td {
                        @if d.arxiv_progress.running {
                            span.badge.b-warn { "running" } " "
                            (d.arxiv_progress.pages) " pages, " (d.arxiv_progress.records) " records since "
                            (d.arxiv_progress.started_at.map(fmt_ts).unwrap_or_default())
                        } @else if d.arxiv.unfinished {
                            span.badge.b-warn { "interrupted" } " resumes within 30 minutes while searching locally, or with Update now"
                        } @else { "idle" }
                    }}
                    @if let Some((at, e)) = &d.arxiv_progress.last_error {
                        tr { th { "Last error" } td { (fmt_ts(*at)) ": " (e) } }
                    }
                    tr { th { "File" } td.mono { (d.arxiv_path) } }
                }}
                div.actions style="margin-top:12px" {
                    form.inline method="post" action="/admin/settings/arxiv-local" {
                        (csrf(s))
                        @if d.arxiv_local {
                            input type="hidden" name="enabled" value="off";
                            button.btn type="submit" { (icon("power")) "Ask arXiv again" }
                        } @else {
                            input type="hidden" name="enabled" value="on";
                            button.btn.primary type="submit" { (icon("power")) "Search arXiv locally" }
                        }
                    }
                    @if !d.arxiv_progress.running {
                        form.inline method="post" action="/admin/settings/arxiv-local/update" {
                            (csrf(s)) button.btn type="submit" { (icon("data")) "Update now" }
                        }
                    }
                }
            }
            div.card style="margin-top:20px" {
                h2 { (icon("terminal")) "Query log" }
                p.muted { "For debugging: writes every EPO OPS request to the server log with the account id, the path, the query "
                    "(the CQL " code.mono { "q" } ", " code.mono { "Range" } ", …), the numbers sent and how OPS answered. "
                    "Requests to the other services are not logged this way. "
                    "The switch is stored in the database and stays as set across restarts. "
                    "Queries show what people are researching, so turn it off when you are done." }
                table { tbody {
                    tr { th { "Status" } td {
                        @if d.log_queries { span.badge.b-warn { "on" } } @else { span.badge.b-ok { "off" } }
                    }}
                }}
                form method="post" action="/admin/settings/query-log" style="margin-top:12px" {
                    (csrf(s))
                    @if d.log_queries {
                        input type="hidden" name="enabled" value="off";
                        button.btn type="submit" { (icon("power")) "Turn off" }
                    } @else {
                        input type="hidden" name="enabled" value="on";
                        button.btn type="submit" { (icon("power")) "Turn on" }
                    }
                }
            }
            div.card style="margin-top:20px" #encryption {
                h2 { (icon("lock")) "Encryption" }
                p { "The credentials, API keys and the two-factor secret are encrypted with AES-256-GCM before they are written to the database, "
                    "and decrypted in memory. Secrets are never shown again in this interface." }
                p { "Master key: "
                    @match &d.key_source {
                        KeySource::Env => { strong { "ANTERIA_MASTER_KEY" } " in the configuration." }
                        KeySource::File(f) | KeySource::Generated(f) => { "key file " code.mono { (f) } ". Back this file up separately from the database: without it the stored secrets cannot be decrypted." }
                        KeySource::Passphrase => { "in the database, sealed with a passphrase (Argon2id). After each restart the server stays locked until the passphrase is entered at "
                            code.mono { "/admin" } ". Without the passphrase the stored secrets cannot be decrypted." }
                    }
                }
                @if d.key_in_db && !matches!(d.key_source, KeySource::Passphrase) {
                    div.flash.warn role="status" { (icon("alert")) div {
                        "A copy sealed with a passphrase is also stored, but the server started with the key from the configuration, so it did not ask for the passphrase. "
                        "Remove the key from the configuration to rely on the passphrase."
                    } }
                }
                div.row style="margin-top:8px" {
                    div {
                        form method="post" action="/admin/settings/key/passphrase" autocomplete="off" {
                            (csrf(s))
                            h3 style="font-size:13px;margin:8px 0 0" {
                                @if matches!(d.key_source, KeySource::Passphrase) { "Change the passphrase" } @else { "Protect with a passphrase instead" }
                            }
                            @if let KeySource::File(f) | KeySource::Generated(f) = &d.key_source {
                                p.hint { "Stores the key in the database, sealed with the passphrase, and deletes " code.mono { (f) } "." }
                            }
                            @if matches!(d.key_source, KeySource::Env) {
                                p.hint { "Stores the key in the database, sealed with the passphrase; then remove ANTERIA_MASTER_KEY from the configuration." }
                            }
                            label for="kpp" { "New passphrase " span.hint { "(12 characters or more)" } }
                            input #kpp type="password" name="passphrase" required minlength="12" autocomplete="new-password";
                            label for="kpp2" { "Passphrase again" }
                            input #kpp2 type="password" name="passphrase2" required minlength="12" autocomplete="new-password";
                            label for="kcur" { "Admin password" }
                            input #kcur type="password" name="current" required autocomplete="current-password";
                            p style="margin-top:12px" { button.btn type="submit" { (icon("lock")) "Save passphrase" } }
                        }
                    }
                    @if matches!(d.key_source, KeySource::Passphrase) {
                        div {
                            form method="post" action="/admin/settings/key/file" autocomplete="off"
                                data-confirm="Write the master key to a file? Anyone who can read the file and the database can decrypt the stored secrets." {
                                (csrf(s))
                                h3 style="font-size:13px;margin:8px 0 0" { "Keep the key in a key file instead" }
                                p.hint { "Writes the key to " code.mono { (d.key_file) } " (readable by its owner only) and removes the sealed copy: the server then starts without a passphrase." }
                                label for="fcur" { "Admin password" }
                                input #fcur type="password" name="current" required autocomplete="current-password";
                                p style="margin-top:12px" { button.btn type="submit" { (icon("key")) "Move to a key file" } }
                            }
                        }
                    }
                }
            }
        },
    )
}

/// The 404 page.
pub fn not_found(s: &Session) -> Markup {
    layout(
        "Not found",
        Some(s),
        "",
        html! { h1 { (icon("alert")) "Not found" } a.back href="/admin/users" { (icon("back")) "Back to accounts" } },
    )
}

/// The Watches page: every user's watches, with their runs and quota use.
pub fn watches_list(
    s: &Session,
    list: &[crate::db::WatchRow],
    running: Option<(i64, String)>,
    hours: (u32, u32),
    flash: Option<&str>,
) -> Markup {
    let total: i64 = list.iter().map(|w| w.total_requests).sum();
    layout(
        "Watches",
        Some(s),
        "watches",
        html! {
            div.head { div {
                h1 { (icon("watches")) "Watches" }
                p.sub { "Saved queries and number lists that accounts rerun with the " code.mono { "watch" } " tool. "
                    "Due watches run one at a time between " strong { (hours.0) ":00" } " and " strong { (hours.1) ":00" }
                    " server time (" code.mono { "ANTERIA_WATCH_HOURS" } "), weekly or daily, each in its owner's turn of the fair queue. "
                    "A query watch run uses up to " (crate::watch::MAX_PAGES) " OPS search requests; a numbers watch one inpadoc request per number (at most "
                    (crate::watch::MAX_NUMBERS) "). An account has at most " (crate::watch::MAX_WATCHES) " watches. "
                    "Run now runs a watch at once, at any hour, and spends quota now." }
            } }
            @if let Some(f) = flash { (flash_box(true, html! { (f) })) }
            @if let Some((id, p)) = &running { (flash_box(true, html! { "Running w" (id) ": " (p) })) }
            div.card { div.scroll { table {
                thead { tr { th { "Watch" } th { "Account" } th { "Watches" } th { "Frequency" } th { "Last run" } th { "Next run" }
                    th.r title="OPS requests of the last run" { "Last run req." } th.r title="OPS requests of every run" { "Total req." }
                    th.r title="Changes the account has not read yet" { "Unread" } th {} } }
                tbody {
                    @if list.is_empty() {
                        tr { td colspan="10" { span.muted { "No watches yet. Accounts create them with the watch tool." } } }
                    }
                    @for w in list {
                        tr {
                            td { strong { (w.name) } br; span.mono.muted { "w" (w.id) } }
                            td { a href={ "/admin/users/" (w.user_id) } { (w.user_name) } }
                            td {
                                @if let Some(q) = &w.query { span.mono { (q) } br; span.muted { "new publications" } }
                                @else { (w.numbers.len()) " numbers" br; span.muted.mono title=(w.numbers.join(", ")) {
                                    (w.numbers.iter().take(3).cloned().collect::<Vec<_>>().join(", ")) @if w.numbers.len() > 3 { ", …" } } }
                            }
                            td { (w.frequency) }
                            td {
                                @match w.last_run_at { Some(t) => span title=(fmt_ts(t)) { (ago(t)) }, None => span.muted { "not yet" } }
                                @if let Some(e) = &w.last_error { br; span.badge.b-warn title=(e) { "error" } " " span.muted { (e) } }
                                @if let Some(n) = &w.last_note { br; span.muted { (n) } }
                            }
                            td { @if w.run_now { "queued" } @else { span title={ "due " (fmt_ts(w.next_run_at)) } { (crate::watch::next_window(w.next_run_at.max(crate::db::now()), hours)) } } }
                            td.r { (w.last_requests) }
                            td.r { (w.total_requests) }
                            td.r { (w.unseen) }
                            td.r {
                                form.inline method="post" action={ "/admin/watches/" (w.id) "/run" } {
                                    (csrf(s)) button.btn type="submit" disabled[w.run_now] { "Run now" }
                                }
                                " "
                                form.inline method="post" action={ "/admin/watches/" (w.id) "/delete" }
                                    data-confirm="Delete this watch and its changes?" {
                                    (csrf(s)) button.btn.danger type="submit" { "Delete" }
                                }
                            }
                        }
                    }
                }
            }}}
            p.muted { "OPS requests by all watches so far: " (total) "." }
        },
    )
}
