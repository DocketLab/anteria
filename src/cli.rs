//! `anteria-server admin <command>`: what a playbook needs to set a server up without a browser
//! (design and rules: `docs/admin-cli.md`).
//!
//! The commands work on the database and key file directly, with the server's settings: whoever
//! can read those files may run them. Each one can be repeated, says whether it changed anything,
//! never deletes, and takes secrets from a file or stdin, never from the command line.

use crate::db::{self, Db, TokenFields};
use crate::secrets::{self, Cipher};
use crate::sources::Provider;
use crate::{account, config, contact, cpc_titles, desktop, mcp, tools};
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
  account ensure NAME [--tools a,b] [--services a,b] [--update]
                                           create an ordinary account, without a password
  token new-key                            print a new random token key
  token ensure --account NAME --name TOKEN --key-file F [--replace]
                                           create a token with the key in F
  cpc load (--version 2026.08 | --zip F)   build the CPC title index
  backup DIR                               consistent copy of the database into DIR
  status                                   what is set up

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
    AccountEnsure {
        name: String,
        tools: Option<Vec<String>>,
        services: Option<Vec<String>>,
        update: bool,
    },
    NewKey,
    TokenEnsure {
        account: String,
        name: String,
        key_file: String,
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
    let list = |v: Option<String>| {
        v.map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
    };
    let command = match words.as_slice() {
        ["init"] => {
            Command::Init { username: a.need("username")?, password_file: a.need("password-file")? }
        }
        ["source", "set", source] => Command::SourceSet {
            source: Source::parse(source).ok_or_else(|| format!("unknown source {source:?}"))?,
            secret_file: a.need("secret-file")?,
        },
        ["source", "list"] => Command::SourceList,
        ["account", "ensure", name] => Command::AccountEnsure {
            name: name.to_string(),
            tools: list(a.take("tools")),
            services: list(a.take("services")),
            update: a.flag("update"),
        },
        ["token", "new-key"] => Command::NewKey,
        ["token", "ensure"] => Command::TokenEnsure {
            account: a.need("account")?,
            name: a.need("name")?,
            key_file: a.need("key-file")?,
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

/// The names given, checked against those that exist.
fn known(names: &[String], all: &[&str], what: &str) -> Result<Vec<String>> {
    if let Some(n) = names.iter().find(|n| !all.contains(&n.as_str())) {
        bail!("unknown {what} {n:?}; known: {}", all.join(", "));
    }
    if names.is_empty() {
        bail!("give at least one {what}, or leave the option out for all");
    }
    Ok(names.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect())
}

/// Whether two lists hold the same names.
fn same(a: &[String], b: &[String]) -> bool {
    a.iter().collect::<BTreeSet<_>>() == b.iter().collect::<BTreeSet<_>>()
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
        Command::AccountEnsure { name, tools, services, update } => {
            account_ensure(paths, &name, tools, services, update).await
        }
        Command::NewKey => bail!("answered before the settings are read"),
        Command::TokenEnsure { account, name, key_file, replace } => {
            token_ensure(paths, &account, &name, &key_file, replace).await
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

async fn account_ensure(
    paths: &Paths,
    name: &str,
    wanted_tools: Option<Vec<String>>,
    wanted_services: Option<Vec<String>>,
    update: bool,
) -> Result<Value> {
    account::check_username(name)?;
    let all_tools: Vec<&str> = tools::catalog().iter().map(|t| t.name).collect();
    let all_services: Vec<&str> = tools::EXTERNAL_SERVICES.iter().map(|s| s.id).collect();
    let wanted_tools = wanted_tools.map(|t| known(&t, &all_tools, "tool")).transpose()?;
    let wanted_services =
        wanted_services.map(|s| known(&s, &all_services, "service")).transpose()?;
    let db = open_db(paths, false)?;
    let Some(found) = db.sign_in_by_name(name.to_string()).await? else {
        if db.name_taken(name.to_string(), None).await? {
            bail!("an account with this name in another case exists");
        }
        let mut f = account::admin_fields(name);
        f.is_admin = false;
        if let Some(t) = wanted_tools {
            f.allowed_tools = t;
        }
        f.allowed_services = wanted_services;
        let detail = format!("tools: {}", f.allowed_tools.join(", "));
        db.create_user(f).await?;
        db.audit(ACTOR, "create account", Some(name.to_string()), Some(detail)).await?;
        return Ok(json!({ "changed": true }));
    };
    let user = db.get_user(found.id).await?.context("the account has just been deleted")?;
    let tools_differ = wanted_tools.as_ref().is_some_and(|t| !same(t, &user.allowed_tools));
    let services_differ = wanted_services
        .as_ref()
        .is_some_and(|s| user.allowed_services.as_ref().is_none_or(|old| !same(s, old)));
    if !tools_differ && !services_differ {
        return Ok(json!({ "changed": false }));
    }
    if !update {
        bail!(
            "the account {name:?} exists with other tools or services: pass --update to change it"
        );
    }
    let f = db::UserFields {
        name: user.name,
        email: user.email,
        notes: user.notes,
        enabled: user.enabled,
        is_admin: user.is_admin,
        mfa_required: user.mfa_required,
        allowed_tools: wanted_tools.unwrap_or(user.allowed_tools),
        allowed_services: wanted_services.or(user.allowed_services),
        trusted_only: user.trusted_only,
        rate_per_minute: user.rate_per_minute,
        daily_requests: user.daily_requests,
        daily_bytes: user.daily_bytes,
        max_response_chars: user.max_response_chars,
    };
    db.update_user(found.id, f).await?;
    db.audit(ACTOR, "update account", Some(name.to_string()), None).await?;
    Ok(json!({ "changed": true }))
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
    let user = db.sign_in_by_name(account_name.to_string()).await?.with_context(|| {
        format!("there is no account {account_name:?}: run `admin account ensure` first")
    })?;
    if let Some((_, t)) = db.token_by_key_hash(hash.clone()).await? {
        if t.user_id != user.id || t.name != name {
            bail!("this key already belongs to another token");
        }
        let usable = t.enabled && t.expires_at.is_none_or(|e| e > db::now());
        return Ok(json!({ "changed": false, "usable": usable }));
    }
    let existing = db
        .tokens_with_usage(user.id, db::start_of_utc_day())
        .await?
        .into_iter()
        .map(|(t, _)| t)
        .find(|t| t.name.eq_ignore_ascii_case(name));
    let action = match existing {
        Some(_) if !replace => {
            bail!("the token {name:?} exists with another key: pass --replace to change its key")
        }
        // Its restrictions, set in the web UI, stay.
        Some(t) => {
            db.set_token_key(t.id, hash, prefix.clone()).await?;
            "replace token key"
        }
        None => {
            let f = TokenFields { name: name.to_string(), enabled: true, ..Default::default() };
            db.create_token(user.id, f, hash, prefix.clone()).await?;
            "create token"
        }
    };
    let detail = format!("{name} ({prefix}…)");
    db.audit(ACTOR, action, Some(account_name.to_string()), Some(detail)).await?;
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
