//! Desktop mode: Anteria started with a double click, for one person on their own computer.
//!
//! There are two programs, built from the same code (see [`Program`]):
//! - `anteria-server` always runs as a server, configured by `ANTERIA_*` variables, optionally
//!   read from a file with `--env FILE`;
//! - `anteria`, the one to double-click, enters desktop mode when it is started with no
//!   arguments, no `ANTERIA_*` setting and no database in the current
//!   folder — what a double click looks like — or with `--desktop`. Otherwise it runs as a
//!   server, as installations from before the split expect, with a warning to use
//!   `anteria-server`.
//!
//! In desktop mode only the defaults change (any `ANTERIA_*` setting still wins):
//! - the database and the master key file live in the user's data folder ([`data_dir`]), not in
//!   whatever folder the file manager started the program in;
//! - the server listens on [`DEFAULT_BIND`], on this computer only;
//! - watches run whenever the computer is on, not only at night;
//! - the browser opens on the admin UI, on the install wizard with the setup code filled in the
//!   first time;
//! - started again while it already runs, it opens the browser on the running one and exits;
//! - on Linux, started without a terminal (a file manager), it reopens itself in one, so that
//!   there is a window to close to stop it;
//! - an error at startup waits for Enter, so the window does not vanish before it can be read.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;

/// Where a desktop Anteria listens: this computer only, on a fixed port so that the MCP clients'
/// configuration keeps working across restarts.
pub const DEFAULT_BIND: &str = "127.0.0.1:8737";

/// Which of the two programs is running: `anteria`, the double-click one, or `anteria-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    /// `anteria`, the double-click program.
    Anteria,
    /// `anteria-server`.
    Server,
}

/// How this start runs (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// As a server, with the defaults of `anteria-server`.
    Server,
    /// For one person on this computer, with the desktop defaults.
    Desktop,
}

/// What to do, from the command line: the mode, and an environment file to read first.
#[derive(Debug, PartialEq, Eq)]
pub struct Launch {
    /// Server or desktop.
    pub mode: Mode,
    /// `--env FILE`: a file of `KEY=value` lines to load into the environment first.
    pub env_file: Option<String>,
}

/// Help text of `anteria`.
const USAGE: &str = "usage: anteria [--desktop]

Runs Anteria for one person on this computer: data in the user's data folder, the admin UI
opens in the browser. Started with a double click, that is what it does; --desktop forces it.
Found ANTERIA_* settings or an anteria.db in the current folder, it runs as a server, as
anteria-server would (use that one for servers).";

/// Help text of `anteria-server`.
const SERVER_USAGE: &str = "usage: anteria-server [--env FILE]
       anteria-server admin <command> [--env FILE]   (setup without a browser; admin --help)

Runs the Anteria server, configured by ANTERIA_* environment variables (see .env.example).
  --env FILE  read the settings from FILE (KEY=value lines) first; variables already set win";

/// The launch from the program, its arguments and the surroundings. `Err` carries the text to
/// print (usage, or the version) and whether it is an error.
pub fn launch(
    program: Program,
    args: &[String],
    env: &[(String, String)],
    db_here: bool,
) -> Result<Launch, (String, bool)> {
    let name = match program {
        Program::Anteria => "anteria",
        Program::Server => "anteria-server",
    };
    let usage = || match program {
        Program::Anteria => USAGE.to_string(),
        Program::Server => SERVER_USAGE.to_string(),
    };
    match args {
        [a] if a == "--help" || a == "-h" => return Err((usage(), false)),
        [a] if a == "--version" || a == "-V" => {
            return Err((format!("{name} {}", env!("CARGO_PKG_VERSION")), false))
        }
        _ => {}
    }
    match (program, args) {
        (Program::Server, []) => Ok(Launch { mode: Mode::Server, env_file: None }),
        (Program::Server, [a, f]) if a == "--env" => {
            Ok(Launch { mode: Mode::Server, env_file: Some(f.clone()) })
        }
        (Program::Anteria, [a]) if a == "--desktop" => {
            Ok(Launch { mode: Mode::Desktop, env_file: None })
        }
        (Program::Anteria, []) => {
            let configured =
                env.iter().any(|(k, v)| !v.trim().is_empty() && k.starts_with("ANTERIA_"));
            let mode = if configured || db_here { Mode::Server } else { Mode::Desktop };
            Ok(Launch { mode, env_file: None })
        }
        _ => Err((usage(), true)),
    }
}

/// The `KEY=value` lines of an environment file, as `.env.example` writes them: blank lines and
/// `#` comments are skipped, `export ` is allowed, matching quotes around the value are removed.
pub fn parse_env_file(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut vars = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("line {}: expected KEY=value", n + 1));
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("line {}: {k:?} is not a variable name", n + 1));
        }
        let v = v.trim();
        let v = [('"', '"'), ('\'', '\'')]
            .iter()
            .find_map(|(a, b)| {
                v.strip_prefix(*a).and_then(|r| r.strip_suffix(*b)).filter(|_| v.len() >= 2)
            })
            .unwrap_or(v);
        vars.push((k.to_string(), v.to_string()));
    }
    Ok(vars)
}

/// Reads `path` into the environment, keeping variables already set. Called before any thread
/// is started.
pub fn load_env_file(path: &str) -> anyhow::Result<usize> {
    use anyhow::Context;
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {path}"))?;
    let vars = parse_env_file(&text).map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    let mut n = 0;
    for (k, v) in vars {
        if std::env::var_os(&k).is_none() {
            std::env::set_var(k, v);
            n += 1;
        }
    }
    Ok(n)
}

/// Whether a database of the default name is in the current folder: a server set up with the
/// defaults, which must keep finding its data there.
pub fn db_in_current_dir() -> bool {
    std::path::Path::new("anteria.db").exists()
}

/// The folder for a desktop Anteria's data: `%LOCALAPPDATA%\Anteria` on Windows,
/// `~/Library/Application Support/Anteria` on macOS, `$XDG_DATA_HOME/anteria` (by default
/// `~/.local/share/anteria`) elsewhere.
pub fn data_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        var("LOCALAPPDATA").or_else(|| var("APPDATA")).map(|d| d.join("Anteria"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/Anteria"))
    } else {
        var("XDG_DATA_HOME")
            .filter(|d| d.is_absolute())
            .or_else(|| var("HOME").map(|h| h.join(".local/share")))
            .map(|d| d.join("anteria"))
    }
}

/// Creates the data folder (private to the user) and makes it the default place of the database
/// and the key file, and [`DEFAULT_BIND`] the default address. Settings already given are kept.
/// Called before any thread is started.
pub fn apply_defaults() -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let dir = data_dir()
        .context("cannot tell where to keep Anteria's data: no home folder in the environment")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let set = |k: &str, v: String| {
        if std::env::var_os(k).is_none_or(|v| v.is_empty()) {
            std::env::set_var(k, v);
        }
    };
    set("ANTERIA_DATABASE", dir.join("anteria.db").display().to_string());
    set("ANTERIA_KEY_FILE", dir.join("anteria.key").display().to_string());
    set("ANTERIA_BIND", DEFAULT_BIND.into());
    // A laptop is rarely on at night, when a server runs its watches.
    set("ANTERIA_WATCH_HOURS", "0-24".into());
    Ok(dir)
}

/// Whether the terminal understands colour codes (the Windows console may not).
pub fn ansi() -> bool {
    !cfg!(windows) && std::io::stdout().is_terminal()
}

/// On Linux, started by a file manager (no terminal): starts itself again with `--desktop` in a
/// terminal window and returns true. False when it has a terminal, or none could be started (it
/// then runs without a window; started again, it opens the browser on the running one).
pub fn relaunch_in_terminal() -> bool {
    if !cfg!(target_os = "linux")
        || std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
    {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.display().to_string();
    // Each terminal's way of running a program with its arguments.
    let terminals: [(&str, &[&str]); 7] = [
        ("x-terminal-emulator", &["-e"]),
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xfce4-terminal", &["-x"]),
        ("mate-terminal", &["-x"]),
        ("kitty", &[]),
        ("xterm", &["-e"]),
    ];
    for (term, flags) in terminals {
        let started = std::process::Command::new(term)
            .args(flags)
            .arg(&exe)
            .arg("--desktop")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if started.is_ok() {
            return true;
        }
    }
    false
}

/// Opens `url` in the default browser; a failure is only logged (the address is printed anyway).
pub fn open_browser(url: &str) {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    let r = cmd
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(e) = r {
        tracing::warn!("could not open the browser ({e}); open {url} yourself");
    }
}

/// Whether an Anteria answers at `addr` (its `/healthz` says ok, setup, locked or starting).
pub async fn anteria_at(addr: SocketAddr) -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(3)).build()
    else {
        return false;
    };
    match client.get(format!("http://{addr}/healthz")).send().await {
        Ok(r) => {
            r.text().await.is_ok_and(|t| matches!(t.trim(), "ok" | "setup" | "locked" | "starting"))
        }
        Err(_) => false,
    }
}

/// What the console window shows once the server listens.
pub fn banner(addr: SocketAddr, data: &std::path::Path) -> String {
    format!(
        "\n  Anteria is running on this computer.\n\n\
         \x20 Admin UI      http://{addr}/admin\n\
         \x20 MCP endpoint  http://{addr}/mcp\n\
         \x20 Data folder   {}\n\n\
         \x20 Close this window (or press Ctrl+C) to stop Anteria.\n",
        data.display()
    )
}

/// Keeps the window open after an error until Enter is pressed, when there is someone to read it.
pub fn pause() {
    if std::io::stdin().is_terminal() {
        eprintln!("\nPress Enter to close this window.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn anteria(
        args: &[&str],
        env: &[(String, String)],
        db_here: bool,
    ) -> Result<Launch, (String, bool)> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        launch(Program::Anteria, &args, env, db_here)
    }

    fn server(args: &[&str]) -> Result<Launch, (String, bool)> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        launch(Program::Server, &args, &[], false)
    }

    fn mode(r: Result<Launch, (String, bool)>) -> Option<Mode> {
        r.ok().map(|l| l.mode)
    }

    #[test]
    fn double_click_means_desktop() {
        let none = env(&[("HOME", "/home/x"), ("PATH", "/bin")]);
        assert_eq!(mode(anteria(&[], &none, false)), Some(Mode::Desktop));
        assert_eq!(
            mode(anteria(&["--desktop"], &env(&[("ANTERIA_BIND", "x")]), true)),
            Some(Mode::Desktop)
        );
    }

    #[test]
    fn configured_or_existing_servers_stay_servers() {
        assert_eq!(
            mode(anteria(&[], &env(&[("ANTERIA_BIND", "0.0.0.0:80")]), false)),
            Some(Mode::Server)
        );
        assert_eq!(
            mode(anteria(&[], &[], true)),
            Some(Mode::Server),
            "a database in the current folder"
        );
        // An empty setting is no setting; RUST_LOG alone does not make a server.
        assert_eq!(mode(anteria(&[], &env(&[("ANTERIA_BIND", " ")]), false)), Some(Mode::Desktop));
        assert_eq!(mode(anteria(&[], &env(&[("RUST_LOG", "debug")]), false)), Some(Mode::Desktop));
    }

    #[test]
    fn the_server_program_is_always_a_server() {
        assert_eq!(server(&[]), Ok(Launch { mode: Mode::Server, env_file: None }));
        assert_eq!(
            server(&["--env", "a.env"]),
            Ok(Launch { mode: Mode::Server, env_file: Some("a.env".into()) })
        );
        assert!(matches!(server(&["--desktop"]), Err((_, true))));
        assert!(matches!(server(&["--env"]), Err((_, true))));
        assert!(
            matches!(server(&["--version"]), Err((v, false)) if v.starts_with("anteria-server "))
        );
    }

    #[test]
    fn bad_arguments() {
        assert!(
            matches!(anteria(&["--help"], &[], false), Err((u, false)) if u.contains("--desktop"))
        );
        assert!(
            matches!(anteria(&["--version"], &[], false), Err((v, false)) if v.starts_with("anteria "))
        );
        assert!(matches!(anteria(&["--nope"], &[], false), Err((_, true))));
        assert!(
            matches!(anteria(&["--env", "x"], &[], false), Err((_, true))),
            "--env is anteria-server's"
        );
    }

    #[test]
    fn env_files() {
        let text =
            "# comment\n\nANTERIA_BIND=127.0.0.1:8080\nexport RUST_LOG = debug\nA=\"quoted value\"\nB='x'\nC=\nD=\"\n";
        let vars = parse_env_file(text).unwrap();
        let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("ANTERIA_BIND"), Some("127.0.0.1:8080"));
        assert_eq!(get("RUST_LOG"), Some("debug"));
        assert_eq!(get("A"), Some("quoted value"));
        assert_eq!(get("B"), Some("x"));
        assert_eq!(get("C"), Some(""));
        assert_eq!(get("D"), Some("\""), "a lone quote is kept");
        assert!(parse_env_file("just words").unwrap_err().contains("line 1"));
        assert!(parse_env_file("BAD KEY=1").is_err());
    }

    #[test]
    fn data_dir_is_per_user() {
        let d = data_dir().unwrap();
        assert!(d.is_absolute());
        assert!(d.ends_with("anteria") || d.ends_with("Anteria"));
    }
}
