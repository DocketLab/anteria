//! Runtime configuration from `ANTERIA_*` environment variables.
//!
//! `anteria-server --env FILE` loads the file into the environment first (see `desktop`); every
//! variable is then read once, here, at startup.

use anyhow::{bail, Context, Result};
use std::net::SocketAddr;

/// Runtime configuration, read from environment variables (see `.env.example`).
#[derive(Clone, Debug)]
pub struct Config {
    /// Address and port the HTTP server listens on (`ANTERIA_BIND`, default `127.0.0.1:8080`).
    pub bind: SocketAddr,
    /// Path of the SQLite database (`ANTERIA_DATABASE`, default `anteria.db`).
    pub database_path: String,
    /// CPC title index for `cpc_title_search` (see `cpc_titles`). Defaults to `cpc-titles.db`
    /// in the same directory as the main database.
    pub cpc_titles_path: String,
    /// Local copy of arXiv's metadata for `literature_search` (see `arxiv_local`). Defaults to
    /// `arxiv.db` in the same directory as the main database.
    pub arxiv_index_path: String,
    /// Base URL of OPS including the version, e.g. `https://ops.epo.org/3.2`.
    pub ops_base_url: String,
    /// Base64 master key for encrypting stored secrets. Takes precedence over `key_file`.
    pub master_key: Option<String>,
    /// Master key file, generated on first start when `master_key` is not set.
    pub key_file: String,
    /// Admin sign-in from the configuration (`ANTERIA_ADMIN_USER`, `ANTERIA_ADMIN_PASSWORD`).
    /// Normally unset: the install wizard stores the account in the database. When the password
    /// is set it replaces the stored one at each start and turns two-factor sign-in off (see
    /// `account::apply_config`), a way back in for a locked-out admin.
    pub admin_username: Option<String>,
    /// See `admin_username`. Checked against the password rules at startup.
    pub admin_password: Option<String>,
    /// Set the `Secure` flag on the admin session cookie (enable behind HTTPS).
    pub cookie_secure: bool,
    /// Take the client address from `X-Forwarded-For` (set by the proxy in front) when counting
    /// failed sign-ins.
    pub trust_proxy: bool,
    /// Browser origins allowed to call `/mcp`. Requests without an `Origin` header are always allowed.
    pub allowed_origins: Vec<String>,
    /// Responses returned to the model are shrunk to this many characters (see `fit`), unless
    /// the call asks for another limit with `max_chars`.
    pub max_response_chars: usize,
    /// The most a call may ask for with `max_chars`, for every user; a user's own ceiling can
    /// only be lower. Defaults to `max_response_chars`, so calls can only ask for less.
    pub max_response_chars_ceiling: usize,
    /// Room for the parts of results that did not fit (see `cache`), in MB of text; 0 turns the
    /// cache off.
    pub result_cache_mb: usize,
    /// How long such a part is kept, in minutes.
    pub result_cache_minutes: u64,
    /// Usage log entries older than this many days are deleted (0 keeps everything).
    pub usage_retention_days: i64,
    /// Hours of the server's local day when due watches run (see `watch`): from the first,
    /// included, to the second, excluded; `(0, 24)` is any time.
    pub watch_hours: (u32, u32),
}

/// `ANTERIA_WATCH_HOURS`: "start-end" in whole hours, e.g. "1-6" or "22-5" (across midnight).
fn parse_hours(v: &str) -> Result<(u32, u32)> {
    let (a, b) = v.split_once('-').context("ANTERIA_WATCH_HOURS must be 'start-end', e.g. 1-6")?;
    let (a, b): (u32, u32) = (
        a.trim().parse().context("ANTERIA_WATCH_HOURS: the start must be an hour from 0 to 23")?,
        b.trim().parse().context("ANTERIA_WATCH_HOURS: the end must be an hour from 1 to 24")?,
    );
    if a > 23 || b > 24 || a == b {
        bail!("ANTERIA_WATCH_HOURS must be 'start-end' with start 0-23, end 1-24 and start != end (0-24 for any time)");
    }
    Ok((a, b))
}

/// The variable `name`, treating an empty or blank value as unset.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The default response size must fit under the ceiling, and both must leave room for a result.
fn check_response_limits(default: usize, ceiling: usize) -> Result<()> {
    if default < 1_000 {
        bail!("ANTERIA_MAX_RESPONSE_CHARS must be at least 1000");
    }
    if ceiling < default {
        bail!(
            "ANTERIA_MAX_RESPONSE_CHARS_CEILING ({ceiling}) must be at least ANTERIA_MAX_RESPONSE_CHARS ({default}), \
             the size a call gets when it does not ask for one"
        );
    }
    Ok(())
}

/// Refuses a configured admin password that would not be accepted in the admin UI either.
fn check_admin_password(p: &str) -> Result<()> {
    crate::account::check_password(p).context("ANTERIA_ADMIN_PASSWORD")
}

impl Config {
    /// Reads every variable, applying defaults, and fails with a message naming the variable at fault.
    pub fn from_env() -> Result<Self> {
        let bind = var("ANTERIA_BIND")
            .unwrap_or_else(|| "127.0.0.1:8080".into())
            .parse()
            .context("ANTERIA_BIND must be a socket address such as 127.0.0.1:8080")?;

        let admin_password = var("ANTERIA_ADMIN_PASSWORD");
        if let Some(p) = &admin_password {
            check_admin_password(p)?;
        }

        let database_path = var("ANTERIA_DATABASE").unwrap_or_else(|| "anteria.db".into());
        let cpc_titles_path = var("ANTERIA_CPC_TITLES").unwrap_or_else(|| {
            std::path::Path::new(&database_path)
                .with_file_name("cpc-titles.db")
                .display()
                .to_string()
        });
        let arxiv_index_path = var("ANTERIA_ARXIV_INDEX").unwrap_or_else(|| {
            std::path::Path::new(&database_path).with_file_name("arxiv.db").display().to_string()
        });
        let max_response_chars: usize = var("ANTERIA_MAX_RESPONSE_CHARS")
            .map(|v| v.parse())
            .transpose()
            .context("ANTERIA_MAX_RESPONSE_CHARS must be a number")?
            .unwrap_or(100_000);
        let max_response_chars_ceiling: usize = var("ANTERIA_MAX_RESPONSE_CHARS_CEILING")
            .map(|v| v.parse())
            .transpose()
            .context("ANTERIA_MAX_RESPONSE_CHARS_CEILING must be a number")?
            .unwrap_or(max_response_chars);
        check_response_limits(max_response_chars, max_response_chars_ceiling)?;
        let result_cache_mb: usize = var("ANTERIA_RESULT_CACHE_MB")
            .map(|v| v.parse())
            .transpose()
            .context("ANTERIA_RESULT_CACHE_MB must be a whole number of MB")?
            .unwrap_or(200);
        let result_cache_minutes: u64 = var("ANTERIA_RESULT_CACHE_MINUTES")
            .map(|v| v.parse())
            .transpose()
            .context("ANTERIA_RESULT_CACHE_MINUTES must be a whole number of minutes")?
            .unwrap_or(15);

        Ok(Self {
            bind,
            database_path,
            cpc_titles_path,
            arxiv_index_path,
            ops_base_url: var("ANTERIA_OPS_BASE_URL")
                .unwrap_or_else(|| "https://ops.epo.org/3.2".into())
                .trim_end_matches('/')
                .to_string(),
            master_key: var("ANTERIA_MASTER_KEY"),
            key_file: var("ANTERIA_KEY_FILE").unwrap_or_else(|| "anteria.key".into()),
            admin_username: var("ANTERIA_ADMIN_USER").map(|u| u.trim().to_string()),
            admin_password,
            cookie_secure: var("ANTERIA_COOKIE_SECURE")
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
                .unwrap_or(false),
            trust_proxy: var("ANTERIA_TRUST_PROXY")
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
                .unwrap_or(false),
            allowed_origins: var("ANTERIA_ALLOWED_ORIGINS")
                .map(|v| {
                    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
                })
                .unwrap_or_default(),
            max_response_chars,
            max_response_chars_ceiling,
            result_cache_mb,
            result_cache_minutes,
            usage_retention_days: var("ANTERIA_USAGE_RETENTION_DAYS")
                .map(|v| v.parse())
                .transpose()
                .context("ANTERIA_USAGE_RETENTION_DAYS must be a number")?
                .unwrap_or(365),
            watch_hours: var("ANTERIA_WATCH_HOURS")
                .map(|v| parse_hours(&v))
                .transpose()?
                .unwrap_or((1, 6)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_limits_are_consistent() {
        assert!(check_response_limits(100_000, 100_000).is_ok());
        assert!(check_response_limits(100_000, 400_000).is_ok());
        let e = check_response_limits(100_000, 50_000).unwrap_err().to_string();
        assert!(e.contains("CEILING (50000) must be at least") && e.contains("(100000)"), "{e}");
        assert!(check_response_limits(10, 10).is_err());
    }

    #[test]
    fn watch_hours() {
        assert_eq!(parse_hours("1-6").unwrap(), (1, 6));
        assert_eq!(parse_hours(" 22 - 5 ").unwrap(), (22, 5));
        assert_eq!(parse_hours("0-24").unwrap(), (0, 24));
        for bad in ["6", "3-3", "24-2", "1-25", "a-b"] {
            assert!(parse_hours(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn admin_password_length_counts_characters() {
        assert!(check_admin_password("correct horse battery").is_ok());
        assert!(check_admin_password("123456789012").is_ok());
        assert!(check_admin_password("12345678901").is_err());
        assert!(check_admin_password("éééééé").is_err(), "12 bytes, 6 characters");
        assert!(check_admin_password("éééééééééééé").is_ok());
    }
}
