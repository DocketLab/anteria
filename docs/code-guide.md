# Anteria code guide

A map of the source for people reading or reviewing the code: where things are, how a request
flows through the server, and the conventions the code follows. What the server *does* is in the
[README](../README.md) and the [documentation](https://docketlab.github.io/anteria/). This page covers where that
behaviour lives in the code.

Every module starts with a `//!` comment that explains its purpose, and every item has a doc
comment. To browse them with links:

```sh
cargo doc --no-deps --document-private-items --open
```

## Contents

- [At a glance](#at-a-glance)
- [Where to find what](#where-to-find-what)
- [Module map](#module-map)
- [Life of an MCP tool call](#life-of-an-mcp-tool-call)
- [Startup](#startup)
- [Where state lives](#where-state-lives)
- [Conventions](#conventions)
- [Tests and checks](#tests-and-checks)

## At a glance

- **One crate, two binaries.** `src/main.rs` (`anteria`, the double-click program) and
  `src/bin/anteria-server.rs` (`anteria-server`) both call `anteria::start` in `src/lib.rs`.
  `desktop.rs` decides between server mode and desktop mode.
- **One HTTP server (axum)** serves three things on the same port:
  - `/mcp`, the MCP endpoint (rmcp, Streamable HTTP, no sessions): `mcp.rs`
  - `/admin/…`, the admin web UI, rendered on the server with maud: `admin/`
  - `/doc`, the public documentation pages: `admin/doc.rs`
  - the logo and favicon (`/brand/…`, `/favicon.ico`), served by both the full and the startup app: `admin/brand.rs`
- **One SQLite file** holds accounts, tokens, settings, usage and watches (`db.rs`). The CPC
  title index is a second SQLite file (`cpc_titles.rs`).
- **Outside services** each have their own client module: OPS (`ops.rs`), USPTO (`uspto.rs`),
  the literature APIs (`literature.rs`), Brave (`websearch.rs`) and the web archives
  (`online.rs`). `sources.rs` holds together all but the archives, which take no key.
- **No `unwrap()` outside tests.** `src/lib.rs` denies `clippy::unwrap_used` for non-test code.
  Every `expect()` says why it cannot fail.

## Where to find what

| I want to… | Look in |
|---|---|
| See every route | `admin::router` (`src/admin/mod.rs`), `mcp::router` (`src/mcp.rs`), `app` (`src/lib.rs`) |
| Add or change a tool's name, description or input schema | `CATALOG` in `src/tools.rs` |
| Change a tool's output schema | `outputs::schema` (`src/outputs.rs`) |
| See how tool arguments become an OPS request | `tools::build_request` (`src/tools.rs`) |
| See which code handles a tool | `tools::call` (`src/tools.rs`): one branch per tool that does more than one OPS request |
| Change how a result is made compact | `biblio.rs` (records), `family.rs`, `legal.rs`, `register.rs`, `fulltext.rs`, `cpc.rs`, chosen by `Compact` in `tools.rs` |
| Change how long results are shrunk | `fit.rs` (shrinking), `cache.rs` (`ResultCache`, for `continue_result`) |
| Follow authentication of an MCP request | `mcp::guard` then `mcp::authenticate` (`src/mcp.rs`) |
| Follow per-call limits (per minute, per day) | `mcp::call_tool` and `RateLimiter` (`src/mcp.rs`), `queue.rs` |
| Follow OPS pacing and fair-use handling | `Pacer` and `OpsClient::send_inner` (`src/ops.rs`) |
| See what an account or a token may do | `db::effective`, `User::may_use` / `may_reach` (`src/db.rs`), `server_tools::restrict` |
| Change the trusted-services rule | `trust.rs`, `tools::grant_reach` |
| Add a built-in prompt or skill (none ships) | the catalogues in `prompts.rs` and `skills.rs` |
| Change a guide (MCP resource) | `src/guides/*.md`; serving in `guides.rs` |
| Change an admin page | the handler in `admin/mod.rs` (or `signin.rs`, `tokens.rs`, `overrides.rs`), the HTML in `admin/views.rs` (dashboard: `admin/views/stats.rs`) |
| Change the install wizard or unlock page | `admin/setup.rs` |
| Change password, two-factor or session rules | `account.rs`, `admin/signin.rs`, `Sessions` in `admin/mod.rs` |
| Change how secrets are encrypted | `secrets.rs` |
| Add a configuration variable | `Config::from_env` (`src/config.rs`) and `.env.example` |
| Add a database column or table | `SCHEMA` and `ADDED_COLUMNS` (`src/db.rs`) |
| See what is counted for the dashboard | `db::log_usage` (calls), `progress::Meter` (requests to outside services) |
| Change the background watch runner | `watch.rs` |
| Change the portfolio harvest | `portfolio.rs` |

## Module map

### Entry points and wiring

| Module | Lines | What it does |
|---|---|---|
| `main.rs`, `bin/anteria-server.rs` | 6 each | The two binaries; both call `anteria::start`. |
| `lib.rs` | ~490 + tests | `AppState`, the HTTP app (`app`), security headers, startup (`start`, `run`), background tasks. Most of the end-to-end tests are here too. |
| `desktop.rs` | 370 | Server or desktop mode, data folder, opening the browser, `--env FILE`. |
| `config.rs` | 270 | `ANTERIA_*` variables, read once. |
| `cli.rs` | 1200 | `anteria-server admin`: setup and backup without a browser (see [admin commands](admin-cli.md)). |

### MCP protocol

| Module | What it does |
|---|---|
| `mcp.rs` | `/mcp`: Origin check, bearer-key authentication (`guard`), the `ServerHandler` (tools, prompts, skills, resources, logging), per-call limits (`RateLimiter`), usage logging, streaming after 500 ms. |
| `tools.rs` | The tool catalogue (`CATALOG`), the outside services (`EXTERNAL_SERVICES`), argument checks, OPS request building, dispatch (`call`), batch calls (`family`/`legal` with `numbers`). |
| `outputs.rs` | Each tool's `outputSchema`, and the `structuredContent` built from a result. |
| `prompts.rs` | The prompt catalogue (empty in this version) and its template language (`{{var}}`, `{{#if}}`, `{{#step}}`). |
| `skills.rs` | The skill catalogue (empty in this version; SEP-2640), each mirroring a prompt, served as `skill://` resources. |
| `guides.rs` | The built-in guides and the admins' resources (`anteria://guides/…`). |
| `progress.rs` | Task-local call context: user id, progress messages, the `Meter` of outside requests. |
| `fit.rs` | Shrinks a JSON or text result to the size limit without breaking it, keeping the rest. |
| `cache.rs` | In-memory caches: result rests (`continue_result`), families (`FamilyMemo`), search pages (`SearchCache`). |
| `queue.rs` | A fair (round-robin per user) waiting line for a per-minute budget. |

### Outside services

| Module | Service | Notes |
|---|---|---|
| `sources.rs` | All but the archives | `Sources`: the clients, patent offices first; the API keys (`Provider`), and whether each service is configured and how it last answered. |
| `ops.rs` | EPO OPS | OAuth token, pacing per throttling bucket (`Pacer`), suspensions, fair-use headers, retry in XML. |
| `uspto.rs` | USPTO Open Data Portal | US full text; the key goes to `api.uspto.gov` only. Not yet checked against the live API. |
| `literature.rs` | OpenAlex, arXiv, Crossref, CORE | `literature_search` and NPL resolution. |
| `websearch.rs` | Brave Search | `web_search`. |
| `online.rs` | Internet Archive, Common Crawl, Software Heritage | `date_online_content`. |
| `http.rs` | all | Reads answers in chunks, with a size ceiling per source. |
| `xml.rs` | all XML | The text of XML events (references, CDATA), for every reader of XML answers. |
| `health.rs` | all | Last success and failure of each service, for the Services page. |
| `contact.rs` | OpenAlex, Crossref | The contact email some services ask for. |
| `trust.rs` | all | The admin's "trusted" mark on a service. |

### Patent data shaping

| Module | Used by |
|---|---|
| `biblio.rs` | Bibliographic records (`published_search`, `published_retrieve`, `family`), name grouping for applicants and inventors. |
| `family.rs` | INPADOC families (`family`, `legal`), `granted_as`. |
| `legal.rs` | Legal events and the status per country. |
| `expiry.rs` | Estimated end of term of each member. |
| `register.rs` | EP Register documents. |
| `fulltext.rs` | Claims and descriptions. |
| `cpc.rs` | CPC scheme responses (`cpc_retrieve`, `cpc_search`). |
| `cpc_titles.rs` | Local FTS5 index of CPC titles (`cpc_title_search`), loaded from the official ZIP. |
| `arxiv_local.rs` | Local copy of arXiv's metadata (OAI-PMH harvest, FTS5 index), searched by `literature_search` instead of arXiv when the admin turns it on. |
| `portfolio.rs` | `portfolio_stats` (background harvest jobs) and `applicant_variants`. |
| `watch.rs` | Saved queries and numbers rerun in the background (`watch` tool and scheduler). |

### Accounts, storage and security

| Module | What it does |
|---|---|
| `db.rs` | The SQLite schema and every query. Each query runs on a blocking thread (`Db::call`). |
| `account.rs` | Password rules and Argon2 hashing, TOTP codes, the admin account from the configuration. |
| `secrets.rs` | AES-256-GCM sealing of stored secrets; the master key from a file, the environment or a passphrase. |
| `server_tools.rs` | Tools switched off for the whole server; `restrict` narrows a user to what is on and reachable. |

### Admin UI (`src/admin/`)

| Module | What it does |
|---|---|
| `mod.rs` | All admin routes, sessions and sign-in throttling, CSRF check, and the handlers for accounts, tools, resources, watches, services and settings. |
| `setup.rs` | The app served before the full one: unlock page and install wizard (`Gate`). |
| `signin.rs` | Sign-in, two-factor, setup links, the Account page, moving the master key. |
| `tokens.rs` | An account's own tokens. |
| `overrides.rs` | One editor for prompts and skills, server-wide or per account (`Kind` trait). |
| `doc.rs` | `/doc` and the guide pages, generated from the catalogues. |
| `views.rs` | The HTML of every admin page (maud), the style sheet and the small scripts. |
| `views/stats.rs` | The dashboard's tabs and detail views. |

## Life of an MCP tool call

A `tools/call` request goes through these steps, in this order:

1. **`mcp::guard`**: refuses a browser `Origin` that is not allowed. `mcp::authenticate` then
   looks up the bearer key by its SHA-256 and checks the account and token: both enabled,
   token not expired, two-factor set up if required. `db::effective` gives the user the call
   acts as (the account narrowed by the token), and `server_tools::restrict` removes the tools
   that are off for the server or whose services are out of reach.
2. **rmcp** parses the JSON-RPC and calls `OpsServer::call_tool`. That goes to
   `mcp::run_reporting`, which creates the call's `progress::Meter` and runs the call inside
   `progress::scope`, so that code deep in the call can report progress. After 500 ms
   (`STREAM_AFTER`) the response becomes an SSE stream that carries progress notifications.
3. **`mcp::call_tool`** counts the call as running and refuses a tool the user may not call
   (`Outcome::Denied`). It checks the daily limits of the account and of the token
   (`Outcome::Limited`), then waits in the per-minute line (`RateLimiter::acquire`) for at most
   `ops::max_hold()`. From there on the call counts: one whose client goes away is logged as an
   error by the `Unfinished` guard.
4. **`tools::call`** checks the arguments (unknown names are refused) and resolves the response
   size. It then answers locally (`continue_result`, `read_guide`, `cpc_title_search`), hands
   the call to a module (`portfolio`, `watch`, `online`, `literature`, `websearch`, batch
   `family`/`legal`…), or builds one OPS request (`build_request`).
5. **`OpsClient::send`** waits for an OPS pacing slot (`Pacer`, fair across users through
   `queue::FairQueue`), refuses while OPS suspends the bucket, and gets or refreshes the OAuth
   token. It records the fair-use headers of the answer.
6. **The answer is shaped**: `Compact` picks the module that makes it compact, then `Fitter`
   shrinks it to the size limit and keeps the rest for `continue_result`.
7. **Back in `mcp::call_tool`**: the call is written to the usage log (`db::log_usage`), and
   `structuredContent` is added when the tool has an output schema. When the `Meter` is dropped,
   the requests to each outside service are written to `service_usage`.

Prompts, skills and resources are simpler. They are rendered for the user's tools in
`list_prompts`, `get_prompt`, `list_skills`, `read_resource` and the rest, through
`prompts::with_services`.

## Startup

`lib::start` reads the command line (`desktop::launch`) and starts the Tokio runtime, then calls
`run`:

1. Read the configuration and open the database (`Db::open` creates and migrates the schema).
2. `decide_start`: if the master key is known and an admin account exists, build the full app.
   Otherwise serve `admin::setup::Gate` (unlock page or install wizard) until it hands over the
   master key. `dispatch` swaps the full app in on the same listener.
3. Build `AppState`: the sources (OPS with the decrypted credentials, the others with their
   keys), CPC title index, caches and the watch scheduler.
4. Start the background tasks: the watch scheduler (`watch::spawn`), saving service health once
   a minute (`health::save`), and pruning old usage entries (`ANTERIA_USAGE_RETENTION_DAYS`).

## Where state lives

| State | Where | Survives a restart |
|---|---|---|
| Accounts, tokens, grants, limits | `users`, `tokens` tables | yes |
| Settings, sealed secrets, trusted marks, service health | `settings` table (one row per setting) | yes |
| Usage log, per-service use | `usage`, `service_usage` tables | yes (pruned after the retention period) |
| Audit log | `audit` table | yes (kept for good, never pruned) |
| Prompt and skill overrides, admin resources | `prompt_overrides`, `skill_overrides`, `resources` | yes |
| Watches and their changes | `watches`, `watch_changes` | yes |
| CPC titles | separate SQLite file (`ANTERIA_CPC_TITLES`) | yes |
| Local arXiv copy, and where its harvest stands | separate SQLite file (`ANTERIA_ARXIV_INDEX`) | yes; a harvest resumes from its last stored page |
| Master key | key file, `ANTERIA_MASTER_KEY`, or sealed in `settings` | yes |
| Admin sessions, sign-in failure counts | `admin::Sessions` | no: everyone signs in again |
| Result rests, search and family caches | `cache.rs` | no |
| Per-minute windows, running calls | `mcp::RateLimiter` | no |
| OPS token, pacing, fair-use status | `ops::OpsClient` | no |
| `portfolio_stats` jobs | `portfolio::Jobs` | no |

## Conventions

- **Errors.** `anyhow::Result` for internal failures. Tool failures are `tools::ToolError`, which
  `mcp.rs` turns into a tool error result. A refusal that passes with time carries
  `retry_after`. Unexpected failures are logged in full; the client sees only "Internal error".
- **No blind unwraps.** Outside tests, use `expect` and say why it cannot fail. Locks are
  never taken with `expect`: a poisoned lock is taken over with
  `unwrap_or_else(|e| e.into_inner())`, so one panic cannot break a tool until a restart. Every
  lock guards caches, keys or counters that a few plain operations keep consistent. Indexing and slicing that are not obviously in range have a comment
  saying why they are.
- **Secrets.** Keys and secrets are stored sealed (`secrets.rs`). Token keys and setup links are
  stored only as SHA-256 hashes. A URL that may carry a key is never logged
  (`http::WithoutUrl`, `reqwest::Error::without_url`).
- **Permissions narrow, never widen.** Account ceiling → token → tools off for the server →
  services out of reach → "trusted only" checked at each call.
- **HTML.** Pages are rendered with maud, which escapes every value. Every POST form carries
  the session's CSRF token (`check_csrf`). The Content-Security-Policy allows only the inline
  scripts the pages carry, by hash (`content_security_policy`).
- **Outside answers are untrusted.** They are read with size ceilings (`http.rs`), and
  uploaded ZIPs are checked before use (`cpc_titles.rs`), and so are the
  harvested arXiv pages (`arxiv_local.rs`).
- **Style.** `rustfmt.toml` sets a width of 100. Comments say *why*, in plain sentences.

## Tests and checks

| What | Where | Run with |
|---|---|---|
| Unit tests | `#[cfg(test)] mod tests` at the end of each module | `cargo test` |
| End-to-end HTTP tests (MCP and admin pages through `app`) | `src/lib.rs` tests | `cargo test` |
| Recorded OPS and USPTO answers | `fixtures/ops/`, `fixtures/uspto/` | used by the tests |
| Lints | | `cargo clippy --all-targets` |
| Doc comments and links | | `cargo doc --no-deps --document-private-items` |
| Smoke test with the MCP Inspector | `ci/inspector-smoke.sh` | after `cargo build --release` |
| CPC classification evaluation | `eval/` (see its README) | manual |

Tests never reach the real outside services: each client takes its base URL from its
constructor, and the tests point it at a local stub.
