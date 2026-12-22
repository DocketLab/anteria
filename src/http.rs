//! Reading the answers of outside services with a size limit.
//!
//! `reqwest`'s `bytes()` and `text()` buffer whatever a server sends. A misbehaving source could
//! make this server hold an answer of any size in memory, so every answer is read in chunks and
//! given up past a ceiling chosen for its source.

use std::fmt;

// Ceilings per kind of answer.

/// Every EPO OPS data answer (all but the OAuth token), document images included.
pub const OPS_MAX: usize = 32 * 1024 * 1024;
/// OAuth token answers from the EPO, which are a few hundred bytes of JSON.
pub const OAUTH_MAX: usize = 64 * 1024;
/// JSON APIs: literature sources, Brave, the web archives.
pub const API_MAX: usize = 8 * 1024 * 1024;
/// USPTO full-text XML, which embeds tables and can be long for a large patent.
pub const USPTO_MAX: usize = 64 * 1024 * 1024;

/// Why an answer could not be read in full.
#[derive(Debug)]
pub enum BodyError {
    /// The connection failed while the answer was read.
    Cut(reqwest::Error),
    /// The answer went past the ceiling (in bytes).
    TooLarge(usize),
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BodyError::Cut(e) => write!(f, "answer cut off ({})", WithoutUrl(e)),
            BodyError::TooLarge(max) => {
                write!(f, "answer larger than {} MB, not read", max.div_ceil(1024 * 1024).max(1))
            }
        }
    }
}

/// A reqwest error shown without the URL it was for (which may carry a key).
struct WithoutUrl<'a>(&'a reqwest::Error);

impl fmt::Display for WithoutUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = self.0.to_string();
        if let Some(u) = self.0.url() {
            s = s.replace(&format!(" for url ({u})"), "").replace(u.as_str(), "…");
        }
        f.write_str(&s)
    }
}

/// The whole body of `resp`, at most `max` bytes, counted for the current call as received from
/// the outside service named `service` (see `crate::progress::Meter`).
pub async fn bytes(
    service: &'static str,
    mut resp: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, BodyError> {
    let out = read(&mut resp, max).await;
    if let Ok(b) = &out {
        crate::progress::count_bytes(service, b.len());
    }
    out
}

/// Reads the body chunk by chunk, giving up as soon as the total would pass `max`. A declared
/// `Content-Length` above `max` is refused before anything is read.
async fn read(resp: &mut reqwest::Response, max: usize) -> Result<Vec<u8>, BodyError> {
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(BodyError::TooLarge(max));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(BodyError::Cut)? {
        if out.len() + chunk.len() > max {
            return Err(BodyError::TooLarge(max));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// The body of `resp` as text (invalid UTF-8 replaced), at most `max` bytes (see [`bytes`]).
pub async fn text(
    service: &'static str,
    resp: reqwest::Response,
    max: usize,
) -> Result<String, BodyError> {
    let b = bytes(service, resp, max).await?;
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};

    #[tokio::test]
    async fn reads_up_to_the_ceiling() {
        let app = Router::new()
            .route("/small", get(|| async { "hello" }))
            .route("/big", get(|| async { "x".repeat(5000) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::new();
        let get = |p: &str| http.get(format!("http://{addr}{p}")).send();
        assert_eq!(text("test", get("/small").await.unwrap(), 100).await.unwrap(), "hello");
        let e = bytes("test", get("/big").await.unwrap(), 1000).await.unwrap_err();
        assert!(matches!(e, BodyError::TooLarge(1000)), "{e:?}");
        assert_eq!(e.to_string(), "answer larger than 1 MB, not read");
        assert_eq!(bytes("test", get("/big").await.unwrap(), 5000).await.unwrap().len(), 5000);
    }
}
