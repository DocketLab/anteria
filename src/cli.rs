//! `anteria-server admin <command>`: what a playbook needs to set a server up without a browser
//! (design and rules: `docs/admin-cli.md`).
//!
//! The commands work on the database and key file directly, with the server's settings: whoever
//! can read those files may run them. Each one can be repeated, says whether it changed anything,
//! never deletes, and takes secrets from a file or stdin, never from the command line.

use crate::admin::{self, TokenChoices, TokenForm, UserForm};
use crate::db::{self, Db, Token, User};
use crate::secrets::{self, Cipher};
use crate::sources::Provider;
use crate::tools::Needs;
use crate::{account, config, contact, cpc_titles, desktop, mcp, server_tools, tools, trust};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Help text of `anteria-server admin`.
const USAGE: &str = "usage: anteria-server admin <command> [--env FILE]

  init --username NAME --password-file F   create the first admin (and the key file)
  source set SOURCE --secret-file F        store a source's key; SOURCE is ops, uspto, brave,
                                           openalex or core (ops: key on line 1, secret on line 2)
  source list                              which sources have a key
  tool list                                the tools, their services, whether the server has them on
  service list                             the services, their keys and trusted marks
  account list                             every account with its rules and tokens (no key)
  account show NAME                        one account
  account ensure NAME [rules] [--update]   create an ordinary account, without a password
  token new-key                            print a new random token key
  token ensure --account NAME --name TOKEN --key-file F [rules] [--expires DATE] [--update]
               [--replace]                 create a token with the key in F
  cpc load (--version 2026.08 | --zip F)   build the CPC title index
  backup DIR                               consistent copy of the database into DIR
  status                                   what is set up

Rules, for an account or a token (one left out is not touched; a new one has no limit):
  --tools a,b | all            --services a,b | all        --trusted-only true|false
  --rate-per-minute N | none   --daily-requests N | none   --daily-mb N | none
  --max-chars N | none         --expires YYYY-MM-DD | none (tokens only)
Changing a rule of an existing account or token needs --update.

A file given as - is read from stdin. The answer is one JSON line; the exit status is 0 (done or
nothing to do), 1 (failed or refused) or 2 (wrong usage).";

/// The actor of the audit log entries.
const ACTOR: &str = "cli";

/// Where the server's files are, and the master key if the settings give it.
#[derive(Clone, Debug)]
struct Paths {
    database: PathBuf,
    cpc_titles: PathBuf,
    key_file: String,
    master_key: Option<String>,
    /// The server's default and ceiling for the size of a response, which `--max-chars` obeys.
    response_chars: (usize, usize),
}

/// The rules given on the command line, as typed; `None`: not given, so not touched.
#[derive(Debug, Default, PartialEq, Eq)]
struct Rules {
    tools: Option<String>,
    services: Option<String>,
    trusted_only: Option<bool>,
    rate_per_minute: Option<String>,
    daily_requests: Option<String>,
    daily_mb: Option<String>,
    max_chars: Option<String>,
    /// Tokens only.
    expires: Option<String>,
}

/// The rules of an account or a token, as their forms in the web UI hold them.
#[derive(Clone, Debug)]
struct Grant {
    /// `None`: all.
    tools: Option<Vec<String>>,
    /// `None`: all.
    services: Option<Vec<String>>,
    trusted_only: bool,
    /// Empty for none, as the other limits.
    rate_per_minute: String,
    daily_requests: String,
    daily_mb: String,
    max_chars: String,
    expires: String,
}

/// A parsed command line.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Init {
        username: String,
        password_file: String,
    },
    SourceSet {
        source: Source,
        secret_file: String,
    },
    SourceList,
    ToolList,
    ServiceList,
    AccountList,
    AccountShow {
        name: String,
    },
    AccountEnsure {
        name: String,
        rules: Rules,
        update: bool,
    },
    NewKey,
    TokenEnsure {
        account: String,
        name: String,
        key_file: String,
        rules: Rules,
        update: bool,
        replace: bool,
    },
    CpcLoad {
        version: Option<String>,
        zip: Option<String>,
    },
    Backup {
        dir: String,
    },
    Status,
}

/// A source that has a stored key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Ops,
    Keyed(Provider),
}

impl Source {
    fn parse(s: &str) -> Option<Self> {
        if s == "ops" {
            return Some(Self::Ops);
        }
        Provider::ALL.into_iter().find(|p| p.slug() == s).map(Self::Keyed)
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Ops => "ops",
            Self::Keyed(p) => p.slug(),
        }
    }

    fn setting(self) -> &'static str {
        match self {
            Self::Ops => secrets::OPS_CREDENTIALS,
            Self::Keyed(p) => p.setting(),
        }
    }

    fn all() -> impl Iterator<Item = Self> {
        std::iter::once(Self::Ops).chain(Provider::ALL.into_iter().map(Self::Keyed))
    }
}

/// The options and plain words left after the command's name.
struct Args {
    words: Vec<String>,
    options: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Args {
    /// Splits `args`: `--update` and `--replace` stand alone, other `--x` take the next argument.
    fn split(args: &[String]) -> Result<Self, String> {
        let mut a = Args { words: vec![], options: vec![], flags: vec![] };
        let mut it = args.iter();
        while let Some(x) = it.next() {
            match x.strip_prefix("--") {
                Some(f @ ("update" | "replace")) => a.flags.push(f.to_string()),
                Some(name) => {
                    let value = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                    if a.options.iter().any(|(k, _)| k == name) {
                        return Err(format!("--{name} is given twice"));
                    }
                    a.options.push((name.to_string(), value.clone()));
                }
                None => a.words.push(x.clone()),
            }
        }
        Ok(a)
    }

    fn take(&mut self, name: &str) -> Option<String> {
        let i = self.options.iter().position(|(k, _)| k == name)?;
        Some(self.options.remove(i).1)
    }

    fn need(&mut self, name: &str) -> Result<String, String> {
        self.take(name).ok_or_else(|| format!("--{name} is required"))
    }

    /// The rules options, `--expires` apart.
    fn rules(&mut self) -> Result<Rules, String> {
        let trusted_only = match self.take("trusted-only").as_deref() {
            None => None,
            Some("true") => Some(true),
            Some("false") => Some(false),
            Some(_) => return Err("--trusted-only takes true or false".to_string()),
        };
        Ok(Rules {
            tools: self.take("tools"),
            services: self.take("services"),
            trusted_only,
            rate_per_minute: self.take("rate-per-minute"),
            daily_requests: self.take("daily-requests"),
            daily_mb: self.take("daily-mb"),
            max_chars: self.take("max-chars"),
            expires: None,
        })
    }

    fn flag(&mut self, name: &str) -> bool {
        let before = self.flags.len();
        self.flags.retain(|f| f != name);
        self.flags.len() != before
    }
}

/// The command and the `--env` file of the arguments after `admin`.
fn parse(args: &[String]) -> Result<(Command, Option<String>), String> {
    let mut a = Args::split(args)?;
    let env = a.take("env");
    let words = std::mem::take(&mut a.words);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let command = match words.as_slice() {
        ["init"] => {
            Command::Init { username: a.need("username")?, password_file: a.need("password-file")? }
        }
        ["source", "set", source] => Command::SourceSet {
            source: Source::parse(source).ok_or_else(|| format!("unknown source {source:?}"))?,
            secret_file: a.need("secret-file")?,
        },
        ["source", "list"] => Command::SourceList,
        ["tool", "list"] => Command::ToolList,
        ["service", "list"] => Command::ServiceList,
        ["account", "list"] => Command::AccountList,
        ["account", "show", name] => Command::AccountShow { name: name.to_string() },
        ["account", "ensure", name] => Command::AccountEnsure {
            name: name.to_string(),
            rules: a.rules()?,
            update: a.flag("update"),
        },
        ["token", "new-key"] => Command::NewKey,
        ["token", "ensure"] => Command::TokenEnsure {
            account: a.need("account")?,
            name: a.need("name")?,
            key_file: a.need("key-file")?,
            rules: Rules { expires: a.take("expires"), ..a.rules()? },
            update: a.flag("update"),
            replace: a.flag("replace"),
        },
        ["cpc", "load"] => {
            let (version, zip) = (a.take("version"), a.take("zip"));
            if version.is_some() == zip.is_some() {
                return Err("cpc load needs --version or --zip".to_string());
            }
            Command::CpcLoad { version, zip }
        }
        ["backup", dir] => Command::Backup { dir: dir.to_string() },
        ["status"] => Command::Status,
        _ => return Err("unknown command".to_string()),
    };
    if let Some(extra) = a.options.first().map(|(k, _)| k).or(a.flags.first()) {
        return Err(format!("--{extra} does not apply to this command"));
    }
    Ok((command, env))
}

/// Runs `anteria-server admin` with the arguments after `admin`.
pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let (command, env) = match parse(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = (|| {
        // Before any thread starts: settings are environment variables.
        if let Some(f) = &env {
            desktop::load_env_file(f)?;
        }
        if command == Command::NewKey {
            println!("{}", mcp::generate_key().0);
            return Ok(None);
        }
        let c = config::Config::from_env()?;
        let paths = Paths {
            database: c.database_path.into(),
            cpc_titles: c.cpc_titles_path.into(),
            key_file: c.key_file,
            master_key: c.master_key,
            response_chars: (c.max_response_chars, c.max_response_chars_ceiling),
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(execute(command, &paths)).map(Some)
    })();
    match result {
        Ok(answer) => {
            if let Some(a) = answer {
                println!("{a}");
            }
            ExitCode::SUCCESS
        }
        Err::<_, anyhow::Error>(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Refuses to write where another user's files are: what this one creates there (a key file, the
/// database's journal) the server might not be able to read.
#[cfg(unix)]
fn check_owner(database: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let folder = match database.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let theirs = if database.exists() { database } else { folder };
    let owner = std::fs::metadata(theirs)
        .with_context(|| format!("cannot read {}", theirs.display()))?
        .uid();
    // A file just created belongs to the user running this.
    let probe = std::env::temp_dir().join(format!(
        "anteria-owner-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let me = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.metadata())
        .map(|m| m.uid());
    let _ = std::fs::remove_file(&probe);
    let me = me.context("cannot tell which user is running this")?;
    if owner != me {
        bail!(
            "{} belongs to another user (uid {owner}, running as uid {me}): run this as the \
             server's user",
            theirs.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owner(_: &Path) -> Result<()> {
    Ok(())
}

/// The database, which only `init` may create.
fn open_db(paths: &Paths, create: bool) -> Result<Db> {
    if !create && !paths.database.exists() {
        bail!(
            "there is no database at {}: check ANTERIA_DATABASE (--env), or run `admin init` first",
            paths.database.display()
        );
    }
    check_owner(&paths.database)?;
    Db::open(&paths.database.display().to_string())
}

/// The text of `file` (`-`: stdin) without its final line break.
fn read_input(file: &str) -> Result<String> {
    let mut text = String::new();
    if file == "-" {
        std::io::stdin().read_to_string(&mut text).context("cannot read stdin")?;
    } else {
        text = std::fs::read_to_string(file).with_context(|| format!("cannot read {file}"))?;
    }
    Ok(text.trim_end_matches(['\n', '\r']).to_string())
}

/// The master key the server would start with, for sealing a new secret.
async fn cipher(paths: &Paths, db: &Db) -> Result<Cipher> {
    let wrapped = secrets::load_wrapped_key(db).await?;
    let configured = Cipher::load_configured(paths.master_key.as_deref(), &paths.key_file)?;
    let Some((c, _)) = configured else {
        if wrapped.is_some() {
            bail!(
                "the master key is sealed with a passphrase: enter source keys in the web UI, or \
                 give the key in ANTERIA_MASTER_KEY or a key file"
            );
        }
        bail!("there is no master key yet: run `admin init` first");
    };
    if wrapped.is_some_and(|w| w.key_id != c.key_id()) {
        bail!(
            "the configured master key is not the one sealed with the passphrase in the database"
        );
    }
    // Sealing with another key than the stored secrets' would leave the server unable to read some.
    for s in Source::all() {
        if let Some((sealed, _)) = db.get_setting(s.setting()).await? {
            c.open(s.setting(), &sealed).with_context(|| {
                format!("the master key does not open the stored {} key", s.slug())
            })?;
        }
    }
    Ok(c)
}

/// A source key as the web UI accepts it.
fn check_secret(v: &str) -> Result<()> {
    if !secrets::valid_credential(v) {
        bail!("a key or secret is up to 256 printable characters, without spaces");
    }
    Ok(())
}

/// The names in a `--tools` or `--services` list, checked against those that exist; `None`: all.
fn names(value: &str, all: &[&str], what: &str) -> Result<Option<Vec<String>>> {
    if value.trim() == "all" {
        return Ok(None);
    }
    let list: BTreeSet<&str> = value.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if let Some(n) = list.iter().find(|n| !all.contains(n)) {
        bail!("unknown {what} {n:?}; known: {}", all.join(", "));
    }
    if list.is_empty() {
        bail!("give at least one {what}, or all");
    }
    Ok(Some(list.into_iter().map(String::from).collect()))
}

/// A limit as the web forms show it, so that the same value written another way is not a change.
fn limit(value: &str) -> String {
    match value.trim() {
        "none" => String::new(),
        v => v.parse::<i64>().map_or_else(|_| v.to_string(), |n| n.to_string()),
    }
}

/// [`limit`] for MB, which are stored as bytes.
fn megabytes(value: &str) -> String {
    match value.trim() {
        "none" => String::new(),
        v => match v.parse::<f64>() {
            Ok(mb) if mb > 0.0 && mb < 10_000_000.0 => {
                ((mb * 1_048_576.0).round() / 1_048_576.0).to_string()
            }
            _ => v.to_string(),
        },
    }
}

/// Whether two lists hold the same names (`None`: all).
fn same(a: &Option<Vec<String>>, b: &Option<Vec<String>>) -> bool {
    let set = |l: &Option<Vec<String>>| {
        l.as_ref().map(|l| l.iter().cloned().collect::<BTreeSet<String>>())
    };
    set(a) == set(b)
}

impl Grant {
    /// A new account or token: everything, without limits.
    fn open() -> Self {
        Self {
            tools: None,
            services: None,
            trusted_only: false,
            rate_per_minute: String::new(),
            daily_requests: String::new(),
            daily_mb: String::new(),
            max_chars: String::new(),
            expires: String::new(),
        }
    }

    /// These rules with those given in their place.
    fn with(&self, r: &Rules) -> Result<Self> {
        let all_tools: Vec<&str> = tools::catalog().iter().map(|t| t.name).collect();
        let all_services: Vec<&str> = tools::EXTERNAL_SERVICES.iter().map(|s| s.id).collect();
        let mut g = self.clone();
        if let Some(v) = &r.tools {
            g.tools = names(v, &all_tools, "tool")?;
        }
        if let Some(v) = &r.services {
            g.services = names(v, &all_services, "service")?;
        }
        if let Some(v) = r.trusted_only {
            g.trusted_only = v;
        }
        for (field, value) in [
            (&mut g.rate_per_minute, &r.rate_per_minute),
            (&mut g.daily_requests, &r.daily_requests),
            (&mut g.max_chars, &r.max_chars),
        ] {
            if let Some(v) = value {
                *field = limit(v);
            }
        }
        if let Some(v) = &r.daily_mb {
            g.daily_mb = megabytes(v);
        }
        if let Some(v) = &r.expires {
            g.expires = if v == "none" { String::new() } else { v.clone() };
        }
        Ok(g)
    }

    fn differs(&self, o: &Self) -> bool {
        !same(&self.tools, &o.tools)
            || !same(&self.services, &o.services)
            || self.trusted_only != o.trusted_only
            || self.rate_per_minute != o.rate_per_minute
            || self.daily_requests != o.daily_requests
            || self.daily_mb != o.daily_mb
            || self.max_chars != o.max_chars
            || self.expires != o.expires
    }

    /// An account lists its tools even when it has all of them.
    fn of_account(u: &User) -> Self {
        let f = UserForm::from_user(u);
        Self {
            tools: Some(f.tools),
            services: u.allowed_services.clone(),
            trusted_only: f.trusted_only,
            rate_per_minute: f.rate_per_minute,
            daily_requests: f.daily_requests,
            daily_mb: f.daily_mb,
            max_chars: f.max_chars,
            expires: String::new(),
        }
    }

    fn of_token(t: &Token) -> Self {
        let f = admin::form_from_token(t);
        Self {
            tools: t.allowed_tools.clone(),
            services: t.allowed_services.clone(),
            trusted_only: f.trusted_only,
            rate_per_minute: f.rate_per_minute,
            daily_requests: f.daily_requests,
            daily_mb: f.daily_mb,
            max_chars: f.max_chars,
            expires: f.expires,
        }
    }
}

/// The web forms drop what could not work; a command asked for it by name is refused instead.
fn check_kept(
    asked: &Option<String>,
    wanted: &Option<Vec<String>>,
    kept: Option<&[String]>,
    why: &str,
) -> Result<()> {
    if let (Some(_), Some(wanted), Some(kept)) = (asked, wanted, kept) {
        let dropped: Vec<&str> =
            wanted.iter().filter(|w| !kept.contains(w)).map(String::as_str).collect();
        if !dropped.is_empty() {
            bail!("{}: {why}", dropped.join(", "));
        }
    }
    Ok(())
}

const UNRUNNABLE: &str = "cannot work with the services chosen";
const UNTRUSTED: &str = "not marked as trusted";

/// The account fields for these rules, checked as the web UI's account form checks them.
fn account_fields(
    mut form: UserForm,
    g: &Grant,
    r: &Rules,
    paths: &Paths,
    marks: trust::Marks,
) -> Result<db::UserFields> {
    form.tools = g.tools.clone().unwrap_or_else(tools::all_names);
    form.all_services = g.services.is_none();
    form.services = g.services.clone().unwrap_or_default();
    form.trusted_only = g.trusted_only;
    form.rate_per_minute = g.rate_per_minute.clone();
    form.daily_requests = g.daily_requests.clone();
    form.daily_mb = g.daily_mb.clone();
    form.max_chars = g.max_chars.clone();
    form.server_limits = paths.response_chars;
    form.marks = marks;
    let f = form.validate().map_err(|e| anyhow::anyhow!("{}", e.join(" ")))?;
    check_kept(&r.services, &g.services, f.allowed_services.as_deref(), UNTRUSTED)?;
    check_kept(&r.tools, &g.tools, Some(&f.allowed_tools), UNRUNNABLE)?;
    Ok(f)
}

/// The token fields for these rules, checked as the web UI's token form checks them: within the
/// account's. `old` is the token being changed.
fn token_fields(
    name: &str,
    old: Option<&Token>,
    g: &Grant,
    r: &Rules,
    account: &User,
    marks: trust::Marks,
) -> Result<db::TokenFields> {
    let reach =
        tools::grant_reach(account.allowed_services.as_deref(), account.trusted_only, &marks);
    let services: Vec<_> = tools::EXTERNAL_SERVICES.iter().copied().filter(|s| reach(s)).collect();
    let tools: Vec<_> = tools::catalog()
        .iter()
        .filter(|t| account.allowed_tools.iter().any(|n| n == t.name))
        .collect();
    drop(reach);
    let offered_tools: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    let offered_services: Vec<String> = services.iter().map(|s| s.id.to_string()).collect();
    check_kept(&r.tools, &g.tools, Some(&offered_tools), "not among the account's tools")?;
    check_kept(&r.services, &g.services, Some(&offered_services), "out of the account's reach")?;
    // An expiry that stays is not checked again: it may be past.
    let kept_expiry = old.filter(|_| r.expires.is_none()).map(|t| t.expires_at);
    let form = TokenForm {
        name: name.to_string(),
        enabled: old.is_none_or(|t| t.enabled),
        expires: if kept_expiry.is_some() { String::new() } else { g.expires.clone() },
        same_tools: g.tools.is_none(),
        tools: g.tools.iter().flatten().filter(|n| offered_tools.contains(n)).cloned().collect(),
        same_services: g.services.is_none(),
        services: g.services.clone().unwrap_or_default(),
        trusted_only: g.trusted_only,
        rate_per_minute: g.rate_per_minute.clone(),
        daily_requests: g.daily_requests.clone(),
        daily_mb: g.daily_mb.clone(),
        max_chars: g.max_chars.clone(),
    };
    let choices = TokenChoices { tools, services, marks };
    let mut f = admin::validate_token(&form, account, &choices, db::now())
        .map_err(|e| anyhow::anyhow!("{}", e.join(" ")))?;
    if let Some(e) = kept_expiry {
        f.expires_at = e;
    }
    check_kept(&r.services, &g.services, f.allowed_services.as_deref(), UNTRUSTED)?;
    check_kept(&r.tools, &g.tools, f.allowed_tools.as_deref(), UNRUNNABLE)?;
    Ok(f)
}

/// Does `command`, and answers with what to print.
async fn execute(command: Command, paths: &Paths) -> Result<Value> {
    match command {
        Command::Init { username, password_file } => init(paths, &username, &password_file).await,
        Command::SourceSet { source, secret_file } => source_set(paths, source, &secret_file).await,
        Command::SourceList => {
            let db = open_db(paths, false)?;
            Ok(json!({ "changed": false, "sources": stored_sources(&db).await? }))
        }
        Command::ToolList => tool_list(paths).await,
        Command::ServiceList => service_list(paths).await,
        Command::AccountList => account_list(paths).await,
        Command::AccountShow { name } => account_show(paths, &name).await,
        Command::AccountEnsure { name, rules, update } => {
            account_ensure(paths, &name, &rules, update).await
        }
        Command::NewKey => bail!("answered before the settings are read"),
        Command::TokenEnsure { account, name, key_file, rules, update, replace } => {
            token_ensure(paths, &account, &name, &key_file, &rules, update, replace).await
        }
        Command::CpcLoad { version, zip } => {
            cpc_load(paths, version, zip, cpc_titles::MIN_ROWS).await
        }
        Command::Backup { dir } => backup(paths, Path::new(&dir)).await,
        Command::Status => status(paths).await,
    }
}

async fn init(paths: &Paths, username: &str, password_file: &str) -> Result<Value> {
    account::check_username(username)?;
    let db = open_db(paths, true)?;
    if db.admin_count().await? > 0 {
        return Ok(json!({ "changed": false }));
    }
    let password = read_input(password_file)?;
    account::check_password(&password)?;
    if db.name_taken(username.to_string(), None).await? {
        bail!("an account named {username:?} exists and is not an admin");
    }
    if secrets::load_wrapped_key(&db).await?.is_none() {
        Cipher::load(paths.master_key.as_deref(), &paths.key_file)?;
    }
    account::create_admin(&db, username, account::hash_password(&password)?).await?;
    db.audit(ACTOR, "create account", Some(username.to_string()), Some("admin".into())).await?;
    // A server waiting on its setup page does not look for the account again.
    Ok(json!({ "changed": true, "restart_needed": true }))
}

async fn source_set(paths: &Paths, source: Source, secret_file: &str) -> Result<Value> {
    let text = read_input(secret_file)?;
    let db = open_db(paths, false)?;
    let cipher = cipher(paths, &db).await?;
    match source {
        Source::Ops => {
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            let [key, secret] = lines.as_slice() else {
                bail!("give the OPS consumer key on the first line and the secret on the second");
            };
            check_secret(key)?;
            check_secret(secret)?;
            let old = secrets::load_ops_credentials(&db, &cipher).await?;
            if old.is_some_and(|(c, _)| c.consumer_key == *key && c.consumer_secret == *secret) {
                return Ok(json!({ "changed": false }));
            }
            let creds = crate::ops::Credentials {
                consumer_key: key.to_string(),
                consumer_secret: secret.to_string(),
            };
            secrets::save_ops_credentials(&db, &cipher, &creds).await?;
            let masked = crate::ops::mask(key);
            db.audit(ACTOR, "update OPS credentials", None, Some(format!("consumer key {masked}")))
                .await?;
        }
        Source::Keyed(p) => {
            let key = text.trim();
            check_secret(key)?;
            let old = secrets::load_api_key(&db, &cipher, p).await?;
            if old.is_some_and(|(k, _)| k == key) {
                return Ok(json!({ "changed": false }));
            }
            secrets::save_api_key(&db, &cipher, p, key).await?;
            if p == Provider::OpenAlex {
                // As in the web UI: the key asked for by email has arrived.
                contact::set_key_request(&db, None).await?;
            }
            let action = format!("update {} API key", p.label());
            db.audit(ACTOR, &action, None, Some(crate::ops::mask(key))).await?;
        }
    }
    Ok(json!({ "changed": true, "restart_needed": true }))
}

async fn stored_sources(db: &Db) -> Result<Vec<&'static str>> {
    let mut stored = vec![];
    for s in Source::all() {
        if db.get_setting(s.setting()).await?.is_some() {
            stored.push(s.slug());
        }
    }
    Ok(stored)
}

async fn account_ensure(paths: &Paths, name: &str, rules: &Rules, update: bool) -> Result<Value> {
    account::check_username(name)?;
    let db = open_db(paths, false)?;
    let marks = trust::load(&db).await?;
    let Some(found) = db.sign_in_by_name(name.to_string()).await? else {
        if db.name_taken(name.to_string(), None).await? {
            bail!("an account with this name in another case exists");
        }
        let form = UserForm { name: name.to_string(), enabled: true, ..Default::default() };
        let f = account_fields(form, &Grant::open().with(rules)?, rules, paths, marks)?;
        let detail = format!("tools: {}", f.allowed_tools.join(", "));
        db.create_user(f).await?;
        db.audit(ACTOR, "create account", Some(name.to_string()), Some(detail)).await?;
        return Ok(json!({ "changed": true }));
    };
    let user = db.get_user(found.id).await?.context("the account has just been deleted")?;
    let old = Grant::of_account(&user);
    let new = old.with(rules)?;
    // "all" tools of an account: every tool there is.
    let new = Grant { tools: Some(new.tools.clone().unwrap_or_else(tools::all_names)), ..new };
    if !new.differs(&old) {
        return Ok(json!({ "changed": false }));
    }
    if !update {
        bail!("the account {name:?} exists with other rules: pass --update to change it");
    }
    let f = account_fields(UserForm::from_user(&user), &new, rules, paths, marks)?;
    db.update_user(found.id, f).await?;
    db.audit(ACTOR, "update account", Some(name.to_string()), None).await?;
    Ok(json!({ "changed": true }))
}

async fn tool_list(paths: &Paths) -> Result<Value> {
    let db = open_db(paths, false)?;
    let off = server_tools::load(&db).await?;
    let tools: Vec<Value> = tools::catalog()
        .iter()
        .map(|t| {
            let services: Vec<&str> = t.external_services().iter().map(|s| s.id).collect();
            json!({ "name": t.name, "services": services, "enabled": off.is_on(t.name) })
        })
        .collect();
    Ok(json!({ "changed": false, "tools": tools }))
}

async fn service_list(paths: &Paths) -> Result<Value> {
    let db = open_db(paths, false)?;
    let marks = trust::load(&db).await?;
    let stored = stored_sources(&db).await?;
    let services: Vec<Value> = tools::EXTERNAL_SERVICES
        .iter()
        .map(|s| {
            // The name `source set` takes, for a service with a key.
            let source = match s.needs {
                Needs::Credentials => Some(Source::Ops),
                _ => s.key.map(Source::Keyed),
            }
            .map(Source::slug);
            let key = match s.needs {
                Needs::Nothing => "none",
                Needs::OptionalKey => "optional",
                Needs::Key | Needs::Credentials => "required",
            };
            json!({
                "id": s.id,
                "name": s.name,
                "key": key,
                "source": source,
                "key_stored": source.is_some_and(|x| stored.contains(&x)),
                "trusted": marks.is_trusted(s),
            })
        })
        .collect();
    Ok(json!({ "changed": false, "services": services }))
}

/// The rules of an account or a token, named as the options that set them: `"all"` for every tool
/// or service (a token: all its account's), null for no limit.
fn rules_json(g: &Grant) -> serde_json::Map<String, Value> {
    let list = |l: &Option<Vec<String>>| l.as_ref().map_or_else(|| json!("all"), |l| json!(l));
    let number = |v: &str| v.parse::<i64>().map_or(Value::Null, |n| json!(n));
    let mut m = serde_json::Map::new();
    m.insert("tools".into(), list(&g.tools));
    m.insert("services".into(), list(&g.services));
    m.insert("trusted_only".into(), json!(g.trusted_only));
    m.insert("rate_per_minute".into(), number(&g.rate_per_minute));
    m.insert("daily_requests".into(), number(&g.daily_requests));
    m.insert("daily_mb".into(), g.daily_mb.parse::<f64>().map_or(Value::Null, |n| json!(n)));
    m.insert("max_chars".into(), number(&g.max_chars));
    m
}

async fn account_json(db: &Db, user: &User) -> Result<Value> {
    let mut a = rules_json(&Grant::of_account(user));
    a.insert("name".into(), json!(user.name));
    a.insert("admin".into(), json!(user.is_admin));
    a.insert("enabled".into(), json!(user.enabled));
    let tokens: Vec<Value> = db
        .tokens_with_usage(user.id, db::start_of_utc_day())
        .await?
        .into_iter()
        .map(|(t, _)| {
            let g = Grant::of_token(&t);
            let mut m = rules_json(&g);
            m.insert("name".into(), json!(t.name));
            m.insert("key_prefix".into(), json!(t.key_prefix));
            m.insert("enabled".into(), json!(t.enabled));
            m.insert("expires".into(), json!((!g.expires.is_empty()).then_some(g.expires)));
            Value::Object(m)
        })
        .collect();
    a.insert("tokens".into(), Value::Array(tokens));
    Ok(Value::Object(a))
}

async fn account_list(paths: &Paths) -> Result<Value> {
    let db = open_db(paths, false)?;
    let mut accounts = vec![];
    for (user, _) in db.users_with_quota_usage().await? {
        accounts.push(account_json(&db, &user).await?);
    }
    Ok(json!({ "changed": false, "accounts": accounts }))
}

async fn account_show(paths: &Paths, name: &str) -> Result<Value> {
    let db = open_db(paths, false)?;
    let found = db
        .sign_in_by_name(name.to_string())
        .await?
        .with_context(|| format!("there is no account {name:?}"))?;
    let user = db.get_user(found.id).await?.context("the account has just been deleted")?;
    Ok(json!({ "changed": false, "account": account_json(&db, &user).await? }))
}

/// Whether `key` has the shape of the keys [`mcp::generate_key`] makes: nothing weaker is taken.
fn check_token_key(key: &str) -> Result<()> {
    let ok = key.strip_prefix("anteria_").is_some_and(|h| {
        h.len() == 48 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if !ok {
        bail!("not a token key: make one with `admin token new-key`");
    }
    Ok(())
}

async fn token_ensure(
    paths: &Paths,
    account_name: &str,
    name: &str,
    key_file: &str,
    rules: &Rules,
    update: bool,
    replace: bool,
) -> Result<Value> {
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        bail!("the token's name must be 1 to 64 characters");
    }
    let key = read_input(key_file)?;
    let key = key.trim();
    check_token_key(key)?;
    let (hash, prefix) = (mcp::hash_key(key), key[..14].to_string());
    let db = open_db(paths, false)?;
    let found = db.sign_in_by_name(account_name.to_string()).await?.with_context(|| {
        format!("there is no account {account_name:?}: run `admin account ensure` first")
    })?;
    let user = db.get_user(found.id).await?.context("the account has just been deleted")?;
    let marks = trust::load(&db).await?;
    // The token this key belongs to, else the one of this name.
    let holder = db.token_by_key_hash(hash.clone()).await?.map(|(_, t)| t);
    if holder.as_ref().is_some_and(|t| t.user_id != user.id || t.name != name) {
        bail!("this key already belongs to another token");
    }
    let new_key = holder.is_none();
    let existing = match holder {
        Some(t) => Some(t),
        None => db
            .tokens_with_usage(user.id, db::start_of_utc_day())
            .await?
            .into_iter()
            .map(|(t, _)| t)
            .find(|t| t.name.eq_ignore_ascii_case(name)),
    };
    let detail = format!("{name} ({prefix}…)");
    let Some(t) = existing else {
        let g = Grant::open().with(rules)?;
        let f = token_fields(name, None, &g, rules, &user, marks)?;
        db.create_token(user.id, f, hash, prefix).await?;
        db.audit(ACTOR, "create token", Some(account_name.to_string()), Some(detail)).await?;
        return Ok(json!({ "changed": true }));
    };
    if new_key && !replace {
        bail!("the token {name:?} exists with another key: pass --replace to change its key");
    }
    let old = Grant::of_token(&t);
    let new = old.with(rules)?;
    let changes = new.differs(&old);
    if changes && !update {
        bail!("the token {name:?} exists with other rules: pass --update to change it");
    }
    if !changes && !new_key {
        let usable = t.enabled && t.expires_at.is_none_or(|e| e > db::now());
        return Ok(json!({ "changed": false, "usable": usable }));
    }
    // Checked before anything is written.
    let fields =
        changes.then(|| token_fields(&t.name, Some(&t), &new, rules, &user, marks)).transpose()?;
    if new_key {
        db.set_token_key(t.id, hash, prefix).await?;
        let account = Some(account_name.to_string());
        db.audit(ACTOR, "replace token key", account, Some(detail.clone())).await?;
    }
    if let Some(f) = fields {
        db.update_token(user.id, t.id, f).await?;
        db.audit(ACTOR, "update token", Some(account_name.to_string()), Some(detail)).await?;
    }
    Ok(json!({ "changed": true }))
}

async fn cpc_load(
    paths: &Paths,
    version: Option<String>,
    zip: Option<String>,
    min_rows: usize,
) -> Result<Value> {
    let db = open_db(paths, false)?;
    check_owner(&paths.cpc_titles)?;
    let index = cpc_titles::TitleIndex::open(&paths.cpc_titles);
    let loaded = index.status().map(|s| s.version);
    let unchanged = |v: &str| json!({ "changed": false, "version": v });
    let (bytes, source) = match (version, zip) {
        (Some(v), _) => {
            let v = v.trim().to_string();
            if loaded.as_deref() == Some(v.as_str()) {
                return Ok(unchanged(&v));
            }
            (cpc_titles::download(&v).await?, format!("download of version {v}"))
        }
        (None, Some(file)) => {
            let bytes = std::fs::read(&file).with_context(|| format!("cannot read {file}"))?;
            let v = cpc_titles::zip_version(&bytes)?;
            if loaded.as_deref() == Some(v.as_str()) {
                return Ok(unchanged(&v));
            }
            (bytes, file)
        }
        (None, None) => bail!("cpc load needs --version or --zip"),
    };
    let st = index.load_zip(&bytes, min_rows)?;
    let detail = format!("version {}, {} entries, from {source}", st.version, st.entries);
    db.audit(ACTOR, "load CPC titles", None, Some(detail)).await?;
    Ok(json!({ "changed": true, "restart_needed": true, "version": st.version }))
}

async fn backup(paths: &Paths, dir: &Path) -> Result<Value> {
    let db = open_db(paths, false)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let file = dir.join(format!("anteria-{}.db", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
    // Created first, so that it is never readable by others and nothing is overwritten.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&file).with_context(|| format!("cannot create {}", file.display()))?;
    if let Err(e) = db.copy_to(file.display().to_string()).await {
        let _ = std::fs::remove_file(&file);
        return Err(e).context("the backup failed");
    }
    Ok(json!({ "changed": true, "file": file.display().to_string() }))
}

async fn status(paths: &Paths) -> Result<Value> {
    let db = open_db(paths, false)?;
    let master_key = if secrets::load_wrapped_key(&db).await?.is_some() {
        "passphrase"
    } else if paths.master_key.is_some() {
        "environment"
    } else if Path::new(&paths.key_file).exists() {
        "key file"
    } else {
        "none"
    };
    let titles = cpc_titles::TitleIndex::open(&paths.cpc_titles).status();
    Ok(json!({
        "changed": false,
        "admin": db.admin_count().await? > 0,
        "sources": stored_sources(&db).await?,
        "cpc_titles": titles.map(|s| s.version),
        "master_key": master_key,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("anteria-cli-{:x}", rand::random::<u64>()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn file(&self, name: &str, text: &str) -> String {
            let p = self.0.join(name);
            std::fs::write(&p, text).unwrap();
            p.display().to_string()
        }

        fn paths(&self) -> Paths {
            Paths {
                database: self.0.join("anteria.db"),
                cpc_titles: self.0.join("cpc-titles.db"),
                key_file: self.0.join("anteria.key").display().to_string(),
                master_key: None,
                response_chars: (100_000, 100_000),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn ok(p: &Paths, args: &[&str]) -> Value {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        execute(parse(&args).unwrap().0, p).await.unwrap()
    }

    async fn refused(p: &Paths, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        format!("{:#}", execute(parse(&args).unwrap().0, p).await.unwrap_err())
    }

    async fn set_up(s: &Scratch) -> Paths {
        let p = s.paths();
        let pw = s.file("password", "a long enough password\n");
        ok(&p, &["init", "--username", "admin", "--password-file", &pw]).await;
        p
    }

    #[test]
    fn command_lines() {
        let p = |a: &str| parse(&a.split(' ').map(String::from).collect::<Vec<_>>());
        assert_eq!(p("status --env a.env").unwrap(), (Command::Status, Some("a.env".into())));
        assert!(p("source set nope --secret-file f").is_err());
        assert!(p("status --replace").is_err() && p("status --username x").is_err());
        assert!(p("cpc load").is_err() && p("cpc load --version 2026.08 --zip f").is_err());
        assert!(p("init --username a").is_err() && p("init --username").is_err());
    }

    #[tokio::test]
    async fn init_creates_the_admin_once() {
        let s = Scratch::new();
        let p = s.paths();
        assert!(refused(&p, &["status"]).await.contains("no database"));
        assert!(!p.database.exists(), "only init creates the database");
        let pw = s.file("password", "a long enough password\n");
        let args = ["init", "--username", "admin", "--password-file", &pw];
        assert_eq!(ok(&p, &args).await["changed"], true);
        assert_eq!(ok(&p, &args).await["changed"], false);
        let db = open_db(&p, false).unwrap();
        let a = db.sign_in_by_name("admin".into()).await.unwrap().unwrap();
        assert!(account::verify_password(&a.password_hash.unwrap(), "a long enough password"));
        let st = ok(&p, &["status"]).await;
        assert_eq!((&st["admin"], &st["master_key"]), (&json!(true), &json!("key file")));
    }

    #[tokio::test]
    async fn source_keys_are_sealed_once() {
        let s = Scratch::new();
        let p = set_up(&s).await;
        let ops = s.file("ops", "consumer\nsecret\n");
        let brave = s.file("brave", "brave-key\n");
        for args in [
            ["source", "set", "ops", "--secret-file", &ops],
            ["source", "set", "brave", "--secret-file", &brave],
        ] {
            assert_eq!(ok(&p, &args).await["changed"], true);
            assert_eq!(ok(&p, &args).await["changed"], false);
        }
        assert_eq!(ok(&p, &["source", "list"]).await["sources"], json!(["ops", "brave"]));
        let db = open_db(&p, false).unwrap();
        let c = cipher(&p, &db).await.unwrap();
        let creds = secrets::load_ops_credentials(&db, &c).await.unwrap().unwrap().0;
        assert_eq!(
            (creds.consumer_key.as_str(), creds.consumer_secret.as_str()),
            ("consumer", "secret")
        );

        // Another master key must not be mixed in.
        let other = Paths { master_key: Some("A".repeat(43) + "="), ..p.clone() };
        let e = refused(&other, &["source", "set", "uspto", "--secret-file", &brave]).await;
        assert!(e.contains("does not open the stored ops key"), "{e}");
        let one = s.file("one", "only-one-line");
        assert!(refused(&p, &["source", "set", "ops", "--secret-file", &one])
            .await
            .contains("second"));
    }

    #[tokio::test]
    async fn accounts_and_tokens() {
        let s = Scratch::new();
        let p = set_up(&s).await;
        let args = ["account", "ensure", "hermes", "--tools", "family,legal"];
        assert_eq!(ok(&p, &args).await["changed"], true);
        assert_eq!(ok(&p, &args).await["changed"], false);
        assert_eq!(ok(&p, &["account", "ensure", "hermes"]).await["changed"], false);
        let other = ["account", "ensure", "hermes", "--tools", "family"];
        assert!(refused(&p, &other).await.contains("--update"));
        assert_eq!(ok(&p, &[&other[..], &["--update"]].concat()).await["changed"], true);
        assert!(refused(&p, &["account", "ensure", "x", "--tools", "nope"])
            .await
            .contains("unknown tool"));

        let key = mcp::generate_key().0;
        check_token_key(&key).unwrap();
        let file = s.file("key", &format!("{key}\n"));
        let token =
            ["token", "ensure", "--account", "hermes", "--name", "agents", "--key-file", &file];
        assert_eq!(ok(&p, &token).await["changed"], true);
        assert_eq!(ok(&p, &token).await, json!({ "changed": false, "usable": true }));
        let db = open_db(&p, false).unwrap();
        let (u, t) = db.token_by_key_hash(mcp::hash_key(&key)).await.unwrap().unwrap();
        assert_eq!((u.name.as_str(), t.name.as_str(), u.is_admin), ("hermes", "agents", false));

        let newer = s.file("newer", &mcp::generate_key().0);
        let token =
            ["token", "ensure", "--account", "hermes", "--name", "agents", "--key-file", &newer];
        assert!(refused(&p, &token).await.contains("--replace"));
        assert_eq!(ok(&p, &[&token[..], &["--replace"]].concat()).await["changed"], true);
        assert!(db.token_by_key_hash(mcp::hash_key(&key)).await.unwrap().is_none(), "old key");

        let weak = s.file("weak", "anteria_password");
        let token = ["token", "ensure", "--account", "hermes", "--name", "w", "--key-file", &weak];
        assert!(refused(&p, &token).await.contains("new-key"));
    }

    /// The account or token rules as stored.
    async fn stored(p: &Paths, key: &str) -> (User, Token) {
        let db = open_db(p, false).unwrap();
        db.token_by_key_hash(mcp::hash_key(key)).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn rules_of_accounts_and_tokens() {
        let s = Scratch::new();
        let p = set_up(&s).await;
        let account = [
            "account",
            "ensure",
            "hermes",
            "--tools",
            "family,legal,published_search",
            "--services",
            "epo_ops",
            "--rate-per-minute",
            "30",
            "--daily-requests",
            "1000",
            "--daily-mb",
            "200",
            "--max-chars",
            "50000",
        ];
        assert_eq!(ok(&p, &account).await["changed"], true);
        assert_eq!(ok(&p, &account).await["changed"], false);
        let same = [
            "account",
            "ensure",
            "hermes",
            "--daily-mb",
            "200.0",
            "--tools",
            "legal,family,published_search",
        ];
        assert_eq!(ok(&p, &same).await["changed"], false);

        let key = mcp::generate_key().0;
        let file = s.file("key", &key);
        let base =
            ["token", "ensure", "--account", "hermes", "--name", "agents", "--key-file", &file];
        let with = |extra: &[&'static str]| [&base[..], extra].concat();
        for (extra, why) in [
            (&["--tools", "cpc_search"][..], "not among the account's tools"),
            (&["--services", "brave"][..], "out of the account's reach"),
            (&["--rate-per-minute", "31"][..], "at most the account's 30"),
            (&["--daily-mb", "0"][..], "above 0"),
            (&["--expires", "2000-01-01"][..], "after today"),
        ] {
            let e = refused(&p, &with(extra)).await;
            assert!(e.contains(why), "{extra:?}: {e}");
        }
        let narrow = with(&[
            "--tools",
            "family",
            "--services",
            "epo_ops",
            "--daily-requests",
            "100",
            "--expires",
            "2999-01-01",
        ]);
        assert_eq!(ok(&p, &narrow).await["changed"], true);
        assert_eq!(ok(&p, &narrow).await["changed"], false);
        assert_eq!(ok(&p, &base).await["changed"], false, "rules left out are not touched");
        let (u, t) = stored(&p, &key).await;
        assert_eq!((u.rate_per_minute, u.daily_bytes), (Some(30), Some(200 * 1_048_576)));
        assert_eq!(t.allowed_tools, Some(vec!["family".to_string()]));
        assert_eq!((t.daily_requests, t.expires_at.is_some()), (Some(100), true));

        let wider = with(&["--daily-requests", "none", "--tools", "all"]);
        assert!(refused(&p, &wider).await.contains("--update"));
        assert_eq!(ok(&p, &[&wider[..], &["--update"]].concat()).await["changed"], true);
        let (_, t) = stored(&p, &key).await;
        assert_eq!((t.allowed_tools, t.daily_requests), (None, None));
        assert!(t.expires_at.is_some() && t.allowed_services.is_some(), "kept");

        let lift = [
            "account",
            "ensure",
            "hermes",
            "--rate-per-minute",
            "none",
            "--services",
            "all",
            "--update",
        ];
        assert_eq!(ok(&p, &lift).await["changed"], true);
        let (u, _) = stored(&p, &key).await;
        assert_eq!(
            (u.rate_per_minute, u.allowed_services, u.daily_requests),
            (None, None, Some(1000))
        );
        let trusted = ["account", "ensure", "t", "--services", "epo_ops", "--trusted-only", "true"];
        assert!(refused(&p, &trusted).await.contains("trusted"));
    }

    #[tokio::test]
    async fn lists_and_show() {
        let s = Scratch::new();
        let p = set_up(&s).await;
        let brave = s.file("brave", "brave-key");
        ok(&p, &["source", "set", "brave", "--secret-file", &brave]).await;
        let find = |v: &Value, k: &str, n: &str| {
            v.as_array().unwrap().iter().find(|x| x[k] == n).unwrap().clone()
        };
        let tools = ok(&p, &["tool", "list"]).await["tools"].clone();
        assert_eq!(find(&tools, "name", "family")["services"], json!(["epo_ops"]));
        let services = ok(&p, &["service", "list"]).await["services"].clone();
        let (b, o) = (find(&services, "id", "brave"), find(&services, "id", "epo_ops"));
        assert_eq!((&b["source"], &b["key_stored"]), (&json!("brave"), &json!(true)));
        assert_eq!(
            (&o["source"], &o["key_stored"], &o["key"]),
            (&json!("ops"), &json!(false), &json!("required"))
        );

        ok(&p, &["account", "ensure", "hermes", "--tools", "family", "--daily-mb", "1.5"]).await;
        let key = mcp::generate_key().0;
        let file = s.file("key", &key);
        ok(&p, &["token", "ensure", "--account", "hermes", "--name", "a", "--key-file", &file])
            .await;
        let shown = ok(&p, &["account", "show", "hermes"]).await["account"].clone();
        assert_eq!((&shown["tools"], &shown["services"]), (&json!(["family"]), &json!("all")));
        assert_eq!((&shown["daily_mb"], &shown["rate_per_minute"]), (&json!(1.5), &Value::Null));
        assert_eq!(
            (&shown["tokens"][0]["tools"], &shown["tokens"][0]["expires"]),
            (&json!("all"), &Value::Null)
        );
        let all = ok(&p, &["account", "list"]).await;
        assert_eq!(all["accounts"].as_array().unwrap().len(), 2);
        assert!(!all.to_string().contains(&key) && !all.to_string().contains(&mcp::hash_key(&key)));
        assert!(refused(&p, &["account", "show", "nobody"]).await.contains("no account"));
    }

    #[tokio::test]
    async fn titles_and_backup() {
        let s = Scratch::new();
        let p = set_up(&s).await;
        let zip = s.0.join("titles.zip");
        std::fs::write(&zip, cpc_titles::tests::sample_zip()).unwrap();
        let zip = Some(zip.display().to_string());
        let first = cpc_load(&p, None, zip.clone(), 1).await.unwrap();
        assert_eq!(first["changed"], true);
        assert_eq!(cpc_load(&p, None, zip, 1).await.unwrap()["changed"], false);
        let version = first["version"].as_str().unwrap().to_string();
        assert_eq!(cpc_load(&p, Some(version), None, 1).await.unwrap()["changed"], false);

        let dir = s.0.join("backups").display().to_string();
        let file = ok(&p, &["backup", &dir]).await["file"].as_str().unwrap().to_string();
        assert_eq!(Db::open(&file).unwrap().admin_count().await.unwrap(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
