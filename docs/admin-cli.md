# Admin commands for unattended setup

How `anteria-server admin` behaves and why. `anteria-server admin --help` lists the commands.

## Why

A playbook can install and start `anteria-server`; these commands let it add source keys, create
accounts and tokens, load the CPC title list and back up the database without a browser.

## Principles

- **Local only.** The commands work on the database and key file directly. There is no new network
  API and no new credential: whoever can read those files may run them.
- **Run as the service user**, with the server's settings (`--env FILE`). On Unix they refuse a
  database (or, for `init`, a folder) that belongs to another user, root included: what they
  created there the server might not be able to read. Give absolute paths in the settings.
- **Safe to repeat.** Each command says whether it changed anything.
- **Additive.** Nothing is deleted, and no password or token is replaced unless asked.
- **Secrets never on the command line** (visible in `ps`): they come from a file or `-` (stdin).
- **Audited** like the web UI, with the actor `cli`.

## Commands

All are `anteria-server admin <command> [--env FILE]`. Only `init` creates a database.

| Command | What it does | If already done |
|---|---|---|
| `init --username NAME --password-file F` | Creates the first admin, and the key file if no key is configured | An admin exists: unchanged, the password is not touched |
| `source set SOURCE --secret-file F` | Seals and stores a source's key (`ops`: consumer key on line 1, secret on line 2) | Same value stored: unchanged |
| `source list` | Which sources have a key. Never prints one | |
| `tool list` | Every tool, the services it uses, whether it is on for the server | |
| `service list` | Every service: its id, its name for `source set`, whether it needs a key and has one, whether it is trusted | |
| `account list`, `account show NAME` | Accounts with their rules, and their tokens with theirs. Never a key, only the first characters | |
| `account ensure NAME [rules]` | Creates an ordinary account, with no password | Same rules: unchanged. Different: refuses without `--update` |
| `token new-key` | Prints a new random token key, to keep in a vault | |
| `token ensure --account NAME --name TOKEN --key-file F [rules]` | Creates a token with the key in `F` | Same key and rules: unchanged. Another key: refuses without `--replace`, which keeps the token's rules. Other rules: refuses without `--update` |
| `cpc load --version 2026.08` or `--zip F` | Builds the CPC title index | Same version loaded: unchanged |
| `backup DIR` | Consistent copy of the database (`VACUUM INTO`) as `DIR/anteria-<UTC time>.db`, mode 0600; never overwrites. Not the key file | |
| `status` | Admin exists, sources with keys, CPC version, how the master key is kept | |

Output is one JSON line, for example `{"changed":true,"restart_needed":true}`. Exit status: 0
done or unchanged, 1 failed or refused, 2 wrong usage. `token new-key` prints the bare key. `token
ensure` also says whether an unchanged token is `usable` (enabled and not expired).

## Rules of accounts and tokens

| Rule option | Values | Meaning |
|---|---|---|
| `--tools a,b` | tool names, or `all` | The tools allowed |
| `--services a,b` | `epo_ops`, `uspto`, `brave`, `openalex`, `arxiv`, `crossref`, `core`, `internet_archive`, `common_crawl`, `software_heritage`, or `all` | The outside services allowed |
| `--trusted-only` | `true`, `false` | Only services marked as trusted |
| `--rate-per-minute`, `--daily-requests` | a number, or `none` | Calls per minute and per day |
| `--daily-mb` | MB, or `none` | Data per day |
| `--max-chars` | characters, or `none` | Largest response |
| `--expires` | `YYYY-MM-DD`, or `none` | Tokens only: the key is refused from that date (UTC) |

A new account or token has no limit unless one is given. A rule left out is not touched, and
changing one of an existing account or token needs `--update`. The rules are checked as the web forms
check them: a token stays within its account, and a tool or service asked for by name that could not
work is refused. Tools that cannot work with the services chosen are left out otherwise. Note that the
source `ops` of `source set` is the service `epo_ops` here.

## Behaviour with a running server

SQLite's WAL mode lets a command write while the server runs.

| Change | Takes effect |
|---|---|
| Accounts, tokens | At once: read from the database on each request |
| First admin | After a restart, if the server was waiting on its setup page |
| Source keys, CPC index | After a restart: the server keeps them in memory (`restart_needed`) |

In Ansible terms, the last two notify a restart handler.

## Decisions

1. **The operator makes the token key** (`token new-key`), keeps it in Ansible Vault and hands the
   same secret to the client; Anteria stores only its hash. Only keys of the generated shape are
   taken. The risk is that one key gets copied to several servers: make one per server.
2. **Passphrase-sealed master key:** `source set` needs the key, so it refuses on a server that
   keeps it only under a passphrase. Unattended installs use `ANTERIA_MASTER_KEY` or a key file.
3. **`ANTERIA_ADMIN_PASSWORD`** is unchanged: it stays the way back in after a lockout. Playbooks
   use `init`.

`source set` does not call the source to test the key, unlike the web UI. It refuses when the
master key does not open the keys already stored.

## Not covered

Two-factor sign-in, trusted marks, the local arXiv copy and other Settings, deleting anything,
restoring a backup (stop the server and put the file back).
