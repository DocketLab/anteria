# Anteria

**A self-hosted MCP server that gives AI assistants governed access to prior-art and patent sources.**

Connect Claude (or any [MCP](https://modelcontextprotocol.io) client) to worldwide patent data, US full
text, scholarly literature, the web and web archives — while you decide **who** may use it, **which**
tools and sources each person gets, and **how much** of each shared quota they may spend.

![The admin dashboard: filters by account, token and period, the Overview, Services and Tools tabs, tool calls and service requests, calls per day, the busiest services and tools, and recent calls](assets/doc/admin-dashboard.webp)

---

## Contents

- [Why Anteria](#why-anteria)
- [How it works](#how-it-works)
- [Quick start](#quick-start)
- [Sources](#sources)
- [Tools](#tools)
- [Admin UI](#admin-ui)
- [Security](#security)
- [Deployment](#deployment)
- [Development](#development)
- [Full documentation](https://docketlab.github.io/anteria/) (website)
- [Code guide](docs/code-guide.md) (separate page, for reading the source)

---

## Why Anteria

| | |
|---|---|
| 🔎 **One server, many sources** | EPO Open Patent Services (OPS v3.2), the USPTO, OpenAlex, arXiv, Crossref, CORE, Brave Search, the Internet Archive, Common Crawl and Software Heritage, behind 23 MCP tools. |
| 🔐 **Keys stay on the server** | The sources' API keys are stored encrypted on the server. People only ever hold their own token's key. |
| 👥 **Accounts and tokens** | Each person gets an account; each client or script gets its own token, narrowed to the tools, services and limits it needs. |
| ⚖️ **Fair sharing of quotas** | OPS's fair-use limits are respected automatically, and per-account limits split shared quotas between people. |
| 🧭 **Transparent** | Every tool says what it sends where. A public `/doc` page documents the running server. |

---

## How it works

```
                                        ┌─ permission & limit checks (server ∩ account ∩ token)
 MCP clients ──Bearer key──▶  /mcp  ────┼─ usage log (SQLite)
                                        └─ sources ─┬─▶ EPO OPS (OAuth2, paced to its fair-use limits)
                                                    ├─▶ USPTO Open Data Portal (US full text)
                                                    ├─▶ OpenAlex, arXiv, Crossref, CORE (literature)
                                                    ├─▶ Brave Search (web)
                                                    └─▶ Internet Archive, Common Crawl, Software Heritage
 Browser ───────────────────▶ /admin  (accounts, tokens, tools, limits, services and their keys, usage)
 Anyone ────────────────────▶ /doc    (documentation of this server, its tools and where requests go)
```

The server has three entry points:

| Path | For | What it is |
|---|---|---|
| `/mcp` | MCP clients | The MCP endpoint (Streamable HTTP). Clients authenticate with a token's key. |
| `/admin` | People | The web UI: accounts, tokens, tools, services, limits, usage. |
| `/doc` | Anyone | Documentation of *this* running server: how to connect, every tool and setting, where requests go. No sign-in, no account data. |

Written in Rust with [axum](https://github.com/tokio-rs/axum) and the official MCP Rust SDK
([rmcp](https://crates.io/crates/rmcp)); data lives in SQLite.

---

## Quick start

There are two ways to run Anteria:

| | On your computer | As a server |
|---|---|---|
| **For** | One person, nobody else connects | A team, or clients on other machines |
| **Program** | `anteria` — double-click it | `anteria-server`, run as a service |
| **Settings** | None needed | `ANTERIA_*` variables, or a file given with `--env` |
| **Address** | `http://127.0.0.1:8737`, this computer only | `ANTERIA_BIND` (default `127.0.0.1:8080`) |
| **Data** | Your user data folder (see below) | `ANTERIA_DATABASE`, by default the current folder |

### On your computer (double click)

1. Download the file for your system from the [releases](../../releases) and unzip it:

   | System | File | First start |
   |---|---|---|
   | Windows | `anteria-windows-x86_64.zip` → `anteria.exe` | SmartScreen may warn about an unknown publisher: **More info → Run anyway** |
   | macOS (Apple silicon and Intel) | `anteria-macos-universal.zip` → `anteria` | Right-click → **Open** → **Open** (the program is not signed) |
   | Linux (x86_64, ARM64) | `anteria-linux-x86_64.tar.gz` or `anteria-linux-aarch64.tar.gz` → `anteria` | Opens in a terminal window when the file manager runs programs |

2. **Double-click it.** A small window shows the addresses, and the browser opens on the setup page
   with the setup code already filled in.
3. Choose your username and password. Keep the master key in a key file (the default) unless you
   want to type a passphrase at every start.
4. Continue with [3. Add the sources' keys](#3-add-the-sources-keys) and
   [4. Create a token](#4-create-a-token-and-connect-a-client), using `http://127.0.0.1:8737/mcp` as
   the address.

Good to know:

- **To stop Anteria**, close its window. Double-click again to start it; if it is already running,
  that just opens the admin UI.
- **Your data** (database and key file) is kept in:

  | System | Folder |
  |---|---|
  | Windows | `%LOCALAPPDATA%\Anteria` |
  | macOS | `~/Library/Application Support/Anteria` |
  | Linux | `~/.local/share/anteria` (or `$XDG_DATA_HOME/anteria`) |

  Back up `anteria.db` and `anteria.key` together; the key decrypts the stored API keys.
- Watches run whenever the computer is on (a server runs them at night).
- `anteria` started with `ANTERIA_*` settings or next to an `anteria.db` runs as a server, as
  installations from before `anteria-server` expect, with a warning; `anteria --desktop` forces
  desktop mode. Any `ANTERIA_*` setting still applies in desktop mode.

### As a server

#### 1. Install and start the server

1. **Get `anteria-server`**: download `anteria-server-<system>` from the [releases](../../releases)
   (Linux x86_64 and ARM64, Windows, macOS), or build it with `cargo build --release`
   (→ `target/release/anteria-server`).
2. **Write its settings**: copy [`.env.example`](.env.example) to `anteria.env` and edit it. Every
   setting has a default; most servers set `ANTERIA_BIND` and `ANTERIA_DATABASE`.
3. **Start it**:

   ```sh
   anteria-server --env anteria.env
   ```

   Variables already in the environment win over the file, so a service manager or a container can
   set them directly instead.

To keep it running on Linux, a systemd unit such as:

```ini
# /etc/systemd/system/anteria.service
[Unit]
Description=Anteria MCP server
After=network-online.target
Wants=network-online.target

[Service]
User=anteria
WorkingDirectory=/var/lib/anteria
ExecStart=/usr/local/bin/anteria-server --env /etc/anteria/anteria.env
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Then `systemctl enable --now anteria` and `journalctl -u anteria` for the log (and the setup code).

#### 2. Create the admin account

On first start the server writes a one-time **setup code** to the log.

1. Open <http://127.0.0.1:8080/admin/setup> and enter the code.
2. Choose the admin username and password.
3. Choose where the master key is kept: a key file, or the database sealed with a passphrase
   (see [Security](#security)).
4. Optionally turn on two-factor sign-in.

#### Or set it up from the command line

For scripts and playbooks, `anteria-server admin` does the setup without a browser. Run it as the
service's user, with the server's settings, and give absolute paths in them:

```sh
run() { sudo -u anteria anteria-server admin "$@" --env /etc/anteria/anteria.env; }
run init --username admin --password-file -          # type or pipe the password
run source set epo_ops --secret-file -               # consumer key, then secret, one per line
run account ensure hermes --services epo_ops --daily-requests 500   # an account for a client
(umask 077; anteria-server admin token new-key > token.key)   # keep it in a vault
run token ensure --account hermes --name agents --key-file - < token.key
run cpc load --version 2026.08
systemctl restart anteria                            # source keys and CPC titles are read at start
```

`account ensure` and `token ensure` take the tools, services and limits of the web forms;
`tool list`, `service list` and `account list` show what there is.
Every command can be repeated: it answers whether it changed anything. `admin backup DIR` copies the
database while the server runs. Details: [admin commands](docs/admin-cli.md).

### 3. Add the sources' keys

From here on, both ways are the same.


Sign in and open **Services**. Each source has a card where you enter, test and remove its key:

- **Patent tools** need an EPO OPS consumer key and secret (developers.epo.org → My Apps). Enter them
  and click **Save & test**.
- **Literature and archive tools** work without any key.
- Brave Search (web search) and the USPTO (US full text) need their own keys.

![The Services page: a status row of the ten outside services, then a card per service with its operator, what it needs, the tools that use it and what they send, its last answer and what its terms say about requests](assets/doc/admin-services.webp)

### 4. Create a token and connect a client

Under **Tokens**, create a token and copy its key — it is shown **only once** (the server stores its
SHA-256 hash). Then:

```sh
claude mcp add --transport http anteria http://127.0.0.1:8080/mcp \
  --header "Authorization: Bearer anteria_…"
```

### 5. Invite other people (optional)

Under **Accounts**, create an account and send the person its setup link (valid 7 days). They choose
their password and create their own tokens.

---

## Sources

| Source | Used for | Needs |
|---|---|---|
| **EPO Open Patent Services** | Patent search, bibliographic data, full text, images, INPADOC families and legal status, EP Register, CPC | An OPS account (consumer key and secret) |
| **USPTO Open Data Portal** | Full text of US grants and pre-grant publications | An API key; without it, US text comes from OPS where available |
| **OpenAlex, arXiv, Crossref, CORE** | Scholarly literature; Crossref also resolves non-patent citations | Nothing (OpenAlex and CORE keys optional; CORE opt-in; arXiv can be searched in a local copy, so its queries stay on the server) |
| **Brave Search API** | Web search | An API key; the tool is off without one |
| **Internet Archive, Common Crawl, Software Heritage** | Dating online content | Nothing |
| **Local data** | CPC title search, quota status, continuing long results | The CPC title list, loaded under Settings |

Every tool declares what it sends to each source:

- **content query** — words describing an invention leave the server;
- **number lookup** — only numbers or symbols leave the server;
- **nothing** — answered locally.

An admin can mark a service **Trusted** after reading its terms, and switch any tool off for the
whole server.

---

## Tools

Each tool is a separate permission. Details on results, shrinking and caching are in the
[documentation](https://docketlab.github.io/anteria/tools/).

### Patent search

| Tool | What it does |
|---|---|
| `published_search` | CQL search of worldwide publications (one hit per family), or just the count |
| `portfolio_stats` | Statistics of every family matching a query, computed on the server as a background job |
| `applicant_variants` | The spellings of an applicant's name, with counts and ready CQL clauses |
| `watch` | Saved queries and number lists, rerun weekly or daily overnight, reporting what changed |

### Patent documents

| Tool | What it does |
|---|---|
| `published_retrieve` | Bibliographic data, abstract, full cycle, equivalents or image list for up to 100 numbers |
| `published_fulltext` | Description and claims, by language; US documents from the USPTO when a key is set |
| `published_image` | One page of a document image (PDF, PNG, TIFF) |
| `citations` | What a publication cites and who cites it; optionally resolves non-patent citations in Crossref |

### Families and legal status

| Tool | What it does |
|---|---|
| `family` | INPADOC family with a summary per country and kind; or summaries of up to 20 families |
| `legal` | INPADOC legal events in date order, with renewal/lapse status and an expiry estimate |
| `register_search` | CQL search of the EP Register |
| `register_retrieve` | EP Register data: biblio, events, procedural steps, Unitary Patent |

### Classification

| Tool | What it does |
|---|---|
| `cpc_title_search` | Words → CPC entries down to subgroups (local index, no OPS quota) |
| `cpc_search` | Keyword → most-used CPC main groups |
| `cpc_retrieve` | CPC scheme entries with ancestors and children |
| `classification_map` | CPC → IPC concordance |

### Literature and the web

| Tool | What it does |
|---|---|
| `literature_search` | Papers, proceedings and preprints, optionally published before a date |
| `web_search` | Web pages, datasheets and manuals via Brave Search, optionally before a date |
| `date_online_content` | When a web page, document or code repository was first publicly online |

### Utilities

| Tool | What it does |
|---|---|
| `number_convert` | Converts between original, docdb and epodoc number formats |
| `quota_status` | OPS quota free now, and the caller's own limits and usage |
| `continue_result` | The rest of a result that was too long (no extra quota) |
| `read_guide` | The CQL guide and glossary, for clients that cannot read MCP resources |

> **Good to know**
> - Long results are shrunk to stay valid JSON and say what was left out; `continue_result` fetches the rest.
> - Every tool description ends with the quota it draws on, so the model can compare costs.
> - Misspelled arguments are refused with a suggestion *before* any quota is spent.

---


## Admin UI

| Page | What you do there |
|---|---|
| **Dashboard** | Usage in three tabs (**Overview**, **Services**, **Tools**), each service and tool in detail with its quota; filter by account, token and period. Every account sees its own. Refreshes live. |
| **Activity** | Latest tool calls and the audit log of what admins and accounts did |
| **Accounts** | Create accounts, set their **ceiling**: tools, outside services, limits per minute and per day |
| **Tools** | Switch any tool on or off for the whole server; see who may use it |
| **Resources** | The guides the model can read, and Markdown resources you add |
| **Watches** | Every saved watch, its last run and changes; run now or delete |
| **Services** | Each source's keys, health, terms, and the **Trusted** mark |
| **Settings** | CPC title index, OPS query log, master-key storage |
| **Tokens** | Your own tokens: create, narrow, revoke |
| **Account** | Your password, two-factor sign-in, contact address |

### Accounts and limits

An account's page shows its usage against its limits, its history, the tools it used and its tokens.

![An account's page: calls and data today against the limits, calls per day over 30 days, tools used and the account's tokens](assets/doc/admin-user.webp)

Permissions narrow at every level — a token can never do more than its account, and an account
never more than the server:

```
server (tools on, services with keys)  ⊇  account ceiling  ⊇  token
```

| Limit | Set on | Notes |
|---|---|---|
| Tools | account, token | Tools off for the server are greyed out |
| Outside services | account, token | A tool whose only service is out of reach is hidden |
| Calls per minute | account, token | Over-limit calls wait their turn (up to 30 s, or 65 s when the client gets progress messages) before being refused |
| Calls per day, data per day | account, token | Reset at 00:00 UTC; empty means no limit. Each request to OPS counts as a call: a batch or a portfolio job counts as many as it sends |
| Largest response | account, token | Never above the server's ceiling |

### Tokens

Everyone manages their own tokens: one per client or script, each with only what it needs.

![An account's Tokens page: two tokens with key prefix, status, tools and services, calls today against the token's own limit, expiry and last use](assets/doc/admin-tokens.webp)

> **Clients cache tool lists.** A newly granted tool appears only when the client fetches the list
> again — usually on reconnect (`/mcp` in Claude Code). Mistral Vibe caches it for 24 hours in
> `~/.vibe/logs/mcp-descriptors/`: remove the server's file there and restart Vibe.

---

## Security

| Topic | How it is handled |
|---|---|
| **Source keys** | Encrypted with AES-256-GCM in the database, never shown again after saving |
| **Master key** | Either in a key file / environment variable, or sealed in the database with a passphrase (Argon2id). With a passphrase, the server starts **locked** and must be unlocked in `/admin` after each restart |
| **Token keys** | Shown once; only the SHA-256 hash is stored |
| **Sign-in** | Passwords hashed with Argon2; optional or required two-factor sign-in; failed attempts slowed per account and per address, apart for browsers that have signed in before; an admin's password is asked again before a setup link, two-factor off or new admin rights |
| **MCP auth** | `Authorization: Bearer <key>`; no OAuth. `Origin` checked against `ANTERIA_ALLOWED_ORIGINS` |
| **Query privacy** | The OPS query log is off by default, because queries reveal what people research |

> ⚠️ Keep the master key (or passphrase) **separate from database backups**. If a passphrase is lost,
> the stored source keys cannot be recovered and must be entered again.

Details: [Credentials at rest](https://docketlab.github.io/anteria/data-and-security/#credentials-at-rest).

---

## Deployment

- **Use a TLS reverse proxy** for anything beyond localhost, and set `ANTERIA_COOKIE_SECURE=true`.
- Behind a proxy that sets `X-Forwarded-For`, set `ANTERIA_TRUST_PROXY=true`.
- **Back up** the SQLite database (`ANTERIA_DATABASE`): accounts, token hashes, encrypted keys,
  usage, audit log, watches. Use `anteria-server admin backup DIR`: copying the file of a running
  server can give a bad copy.
- The CPC title index (`ANTERIA_CPC_TITLES`, ~85 MB) can be rebuilt any time from Settings; no backup
  needed.
- The local arXiv copy (`ANTERIA_ARXIV_INDEX`, ~5 GB, only when turned on under Settings) is
  downloaded again if lost (a few hours); no backup needed.
- Sessions live in memory: a restart signs everyone out.

More in the [configuration page](https://docketlab.github.io/anteria/configuration/#deployment): sign-in throttling, logs,
retention.

---

## Development

```sh
cargo test                  # unit tests + end-to-end tests against a mock OPS server
cargo clippy --all-targets
cargo fmt --check           # rustfmt.toml: 100 columns
cargo run                   # anteria-server (cargo run --bin anteria for the double-click one)
cargo build && ci/inspector-smoke.sh target/debug/anteria-server   # needs Node 22.23+ and jq
```

| Topic | Where |
|---|---|
| Reading the code | [Code guide](docs/code-guide.md): module map, life of a call, where to find what; `cargo doc --no-deps --document-private-items` for the item docs |
| Programs | `src/lib.rs` is the server; `src/main.rs` (`anteria`) and `src/bin/anteria-server.rs` only pick the mode (`src/desktop.rs`) |
| Releases | `.github/workflows/release.yml` builds both programs for Linux, Windows and macOS on a `v*` tag, which must be the version in `Cargo.toml` (`v0.1.0-alpha.1`); a version with a hyphen is published as a pre-release |
| Smoke test | `ci/inspector-smoke.sh` creates an account and a token, then drives `/mcp` with the [MCP Inspector](https://github.com/modelcontextprotocol/inspector) CLI |
| CI | `.github/workflows/ci.yml`: format, clippy (warnings as errors), tests and the smoke test on every push to `main` and every pull request |
| Format on commit | `git config core.hooksPath .githooks` once per clone |
| Documentation website | <https://docketlab.github.io/anteria/>, in its own repository, [DocketLab/DocketLab.github.io](https://github.com/DocketLab/DocketLab.github.io) (`content/anteria/`): change its pages together with the behaviour they describe |
| Screenshots | `assets/doc/`, served by `/doc`; copied to the website repository (`static/images/anteria/admin/`) when they change |
| Logo and favicon | `assets/brand/`, served by the server's pages; the website repository has a copy of the logo (`static/images/anteria/`) |
| OPS reference material | The EPO publishes the OPS reference guide, OpenAPI spec and schemas at <https://developers.epo.org> |

## Licence

[MIT](LICENSE). Data returned by the outside services stays under their own terms.
