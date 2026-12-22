//! A local copy of arXiv's metadata, so that `literature_search` can search arXiv without sending
//! the query to arXiv (admin Settings, "Local arXiv index").
//!
//! ## Source
//! arXiv's OAI-PMH interface (<https://oaipmh.arxiv.org/oai>), which arXiv names as "the preferred
//! way to bulk-download or keep an up-to-date copy of arXiv metadata"
//! (<https://info.arxiv.org/help/bulk_data.html>). The metadata, abstracts included, is CC0
//! (<https://info.arxiv.org/help/license/index.html>); the papers themselves are not copied, and
//! results link to `arxiv.org` for them, as arXiv's terms ask.
//!
//! The records are harvested in the `arXivRaw` format, not `arXiv`: only `arXivRaw` lists every
//! version with its date, and prior art needs the date of the first version (the `arXiv` format's
//! `created` can be a later version's). Its titles and author lists are the submitter's TeX; the
//! common accents are turned into letters ([`detex`]).
//!
//! ## Harvest
//! The first harvest asks for every record (about 2.6 million, in pages of about 1,300: some
//! 2,000 requests). Later ones ask for the records changed since the day the last complete harvest
//! started (`from`), which also brings deleted records, removed here. Requests follow arXiv's API
//! terms (<https://info.arxiv.org/help/api/tou.html>): one at a time, one every 3 seconds, sharing
//! the pacing of `literature_search`'s live arXiv requests ([`crate::literature::Spacing`]), and an
//! HTTP 503 is waited out for as long as its `Retry-After` asks.
//!
//! Each page is stored in one transaction together with the resumption token that continues it, so
//! an interrupted harvest resumes where it stopped. arXiv's tokens expire at the end of the day
//! (UTC); a harvest resumed with an expired token starts that run again (records already stored
//! are kept and simply rewritten).
//!
//! ## Index
//! A separate SQLite file (`ANTERIA_ARXIV_INDEX`, by default `arxiv.db` next to the main database,
//! about 5 GB once complete), in WAL mode so that searches read while a harvest writes. Table
//! `paper` holds one row per paper; `paper_fts` is an FTS5 index over its title, abstract and
//! authors (external content, kept in step by triggers), stemmed (Porter) and without diacritics.
//! Ranking is BM25 with the title weighted 3x and the authors 0.5x.
//!
//! ## Untrusted input
//! Pages come from the internet: a page over [`MAX_PAGE_BYTES`] is refused, a record whose id does
//! not look like an arXiv id is skipped, and fields are cut to [`MAX_FIELD_CHARS`].

use anyhow::{anyhow, bail, Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// arXiv's OAI-PMH base URL.
pub const OAI_BASE: &str = "https://oaipmh.arxiv.org/oai";
/// The metadata format harvested (see the module docs).
const PREFIX: &str = "arXivRaw";
/// Largest page accepted, in bytes (a page of 1,300 records is about 3.5 MB).
pub const MAX_PAGE_BYTES: usize = 50 * 1024 * 1024;
/// Longest field kept, in characters (abstracts are at most 1,920 characters on submission).
pub const MAX_FIELD_CHARS: usize = 20_000;
/// Longest wait accepted from a `Retry-After`, in seconds.
const MAX_RETRY_AFTER: u64 = 600;
/// Times a page is asked for again after a 503 or a network error before the run stops.
const RETRIES: usize = 6;
/// Most authors stored per paper (with the total).
const MAX_AUTHORS_STORED: usize = 30;

/// What the index holds, from its `meta` table.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Papers in the index.
    pub papers: i64,
    /// The day the last complete harvest started (`YYYY-MM-DD`): the index has every change
    /// arXiv published before it. `None` until the first harvest completes.
    pub complete_to: Option<String>,
    /// When the last complete harvest ended, in Unix seconds.
    pub completed_at: Option<i64>,
    /// A harvest was interrupted and will resume where it stopped.
    pub unfinished: bool,
}

/// The harvest as it runs, for the admin page.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// A harvest is running.
    pub running: bool,
    /// When the current or last run started, in Unix seconds.
    pub started_at: Option<i64>,
    /// Pages stored in the current or last run.
    pub pages: u64,
    /// Records stored (or removed) in the current or last run.
    pub records: u64,
    /// How the last run ended in error, with when.
    pub last_error: Option<(i64, String)>,
}

/// Why a search has no result.
#[derive(Debug)]
pub enum SearchError {
    /// Nothing is harvested yet.
    NotLoaded,
    /// The index failed (an SQLite error).
    Internal(anyhow::Error),
}

/// One paper as stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Paper {
    /// The arXiv id, without version, e.g. `2410.07680` or `cond-mat/0501001`.
    pub id: String,
    /// The first version's date, `YYYY-MM-DD`.
    pub date: String,
    /// The title.
    pub title: String,
    /// The first authors (at most [`MAX_AUTHORS_STORED`]).
    pub authors: Vec<String>,
    /// How many authors the paper has.
    pub authors_total: usize,
    /// The abstract.
    pub summary: String,
    /// The DOI, if the paper was published.
    pub doi: Option<String>,
    /// The journal reference, if the paper was published.
    pub journal_ref: Option<String>,
    /// The arXiv categories, space-separated.
    pub categories: String,
    /// The licence URL the submitter chose.
    pub license: Option<String>,
}

/// The local index: a read connection for searches; harvests open their own.
pub struct ArxivIndex {
    /// The index file.
    path: PathBuf,
    /// The OAI-PMH base URL harvested ([`OAI_BASE`], replaced in tests).
    base: String,
    /// Searches' connection; `None` until the file exists.
    reader: Mutex<Option<Connection>>,
    /// Set for the whole of a harvest, so that two cannot run at once.
    running: AtomicBool,
    /// What the current or last harvest did.
    progress: Mutex<Progress>,
}

impl ArxivIndex {
    /// The index at `path`; opened when it exists, otherwise created by the first harvest.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let reader = if path.exists() {
            match open_reader(&path) {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!("arXiv index {} not usable: {e:#}", path.display());
                    None
                }
            }
        } else {
            None
        };
        Self {
            path,
            base: OAI_BASE.into(),
            reader: Mutex::new(reader),
            running: AtomicBool::new(false),
            progress: Mutex::default(),
        }
    }

    /// The same index harvested from another OAI-PMH server.
    #[cfg(test)]
    pub fn with_base(mut self, base: &str) -> Self {
        self.base = base.into();
        self
    }

    /// The index file's path, for the admin page.
    pub fn path(&self) -> String {
        self.path.display().to_string()
    }

    /// What the index holds; an empty status when there is no index yet.
    pub fn status(&self) -> Status {
        let guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|c| read_status(c).ok()).unwrap_or_default()
    }

    /// What the current or last harvest did.
    pub fn progress(&self) -> Progress {
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
        p.running = self.running.load(Ordering::SeqCst);
        p
    }

    /// Whether a harvest is running.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Search with an FTS5 expression (built by `literature::fts_query`): the papers, best first,
    /// and how many match. `before` ("YYYY-MM-DD") keeps papers first submitted strictly before.
    pub fn search(
        &self,
        fts: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Paper>, u64), SearchError> {
        let mut guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() && self.path.exists() {
            *guard = open_reader(&self.path).ok();
        }
        let conn = guard.as_ref().ok_or(SearchError::NotLoaded)?;
        let st = read_status(conn).map_err(SearchError::Internal)?;
        if st.papers == 0 {
            return Err(SearchError::NotLoaded);
        }
        run_search(conn, fts, before, limit).map_err(|e| SearchError::Internal(e.into()))
    }

    /// Mark a harvest as started; `false` if one is already running.
    fn begin(&self) -> bool {
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        *p = Progress {
            started_at: Some(crate::db::now()),
            last_error: p.last_error.take(),
            ..Default::default()
        };
        true
    }

    /// Mark the harvest as ended, with its error if it failed.
    fn end(&self, error: Option<String>) {
        {
            let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            p.last_error = error.map(|e| (crate::db::now(), e));
        }
        self.running.store(false, Ordering::SeqCst);
    }

    /// Count a stored page.
    fn note_page(&self, records: usize) {
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        p.pages += 1;
        p.records += records as u64;
    }

    /// Open the read connection once the first page is stored.
    fn ensure_reader(&self) {
        let mut guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = open_reader(&self.path).ok();
        }
    }
}

// ----- the harvest ---------------------------------------------------------------------

/// The harvest's way to pace its requests: waits for arXiv's next slot.
pub type Pace = Arc<crate::literature::Spacing>;

/// Run a harvest to its end in the background, unless one is already running. `true` if started.
pub fn spawn(index: Arc<ArxivIndex>, pace: Pace) -> bool {
    if !index.begin() {
        return false;
    }
    tokio::spawn(async move {
        let base = index.base.clone();
        let r = harvest(&index, &pace, &base).await;
        match &r {
            Ok(()) => {
                let p = index.progress();
                tracing::info!("arXiv harvest complete: {} pages, {} records", p.pages, p.records);
            }
            Err(e) => {
                tracing::warn!("arXiv harvest stopped: {e:#}; it resumes at the next attempt")
            }
        }
        index.end(r.err().map(|e| format!("{e:#}")));
    });
    true
}

/// Whether a harvest is due: the last one is more than 20 hours old (or none completed) and,
/// after a failed run, 30 minutes have passed.
pub fn due(index: &ArxivIndex, now: i64) -> bool {
    if index.running() {
        return false;
    }
    let p = index.progress();
    if p.last_error.as_ref().is_some_and(|(at, _)| now - at < 30 * 60) {
        return false;
    }
    let st = index.status();
    st.unfinished || st.completed_at.is_none_or(|at| now - at > 20 * 3600)
}

/// Ask for pages until the list ends, storing each. Resumes an unfinished run.
async fn harvest(index: &ArxivIndex, pace: &Pace, base: &str) -> Result<()> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(300))
        .connect_timeout(Duration::from_secs(20))
        .build()?;
    let path = index.path.clone();
    let mut conn = blocking({
        let path = path.clone();
        move || open_writer(&path)
    })
    .await?;
    loop {
        let (state, c) = blocking(move || read_run(&conn).map(|s| (s, conn))).await?;
        conn = c;
        let query: Vec<(&str, String)> = match &state.token {
            Some(t) => vec![("verb", "ListRecords".into()), ("resumptionToken", t.clone())],
            None => {
                let mut q = vec![("verb", "ListRecords".into()), ("metadataPrefix", PREFIX.into())];
                if let Some(from) = &state.from {
                    q.push(("from", from.clone()));
                }
                q
            }
        };
        let body = fetch(&http, pace, base, &query).await?;
        let page = parse_page(&body)?;
        match page.error.as_ref().map(|(code, msg)| (code.as_str(), msg)) {
            Some(("noRecordsMatch", _)) => {}
            Some(("badResumptionToken", _)) if state.token.is_some() => {
                tracing::info!(
                    "arXiv resumption token expired; the run starts again from its first page"
                );
                conn = blocking(move || restart_run(&conn).map(|()| conn)).await?;
                continue;
            }
            Some((code, msg)) => bail!("arXiv answered the error {code}: {msg}"),
            None => {}
        }
        let n = page.records.len() + page.deleted.len();
        let done = page.token.is_none();
        let first = state.started.is_none();
        conn = blocking(move || {
            let mut conn = conn;
            store_page(&mut conn, &page, first).map(|()| conn)
        })
        .await?;
        index.note_page(n);
        index.ensure_reader();
        if done {
            return Ok(());
        }
    }
}

/// Run blocking SQLite work off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| anyhow!("index task failed: {e}"))?
}

/// One page, paced, waiting out 503s (with their `Retry-After`) and retrying network errors.
async fn fetch(
    http: &reqwest::Client,
    pace: &Pace,
    base: &str,
    query: &[(&str, String)],
) -> Result<String> {
    let mut tries = 0;
    loop {
        tries += 1;
        pace.wait().await;
        let wait = match http.get(base).query(query).send().await {
            Ok(resp) if resp.status().is_success() => {
                if resp.content_length().is_some_and(|n| n > MAX_PAGE_BYTES as u64) {
                    bail!("arXiv sent a page larger than {} MB", MAX_PAGE_BYTES / 1_048_576);
                }
                match read_limited(resp).await {
                    Ok(body) => return Ok(body),
                    Err(e) if tries <= RETRIES => {
                        tracing::info!("arXiv page download failed ({e:#}); asking again");
                        30
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(resp) if resp.status().as_u16() == 503 && tries <= RETRIES => {
                let after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(30);
                tracing::info!("arXiv asks to wait {after} s");
                after.clamp(1, MAX_RETRY_AFTER)
            }
            Ok(resp) => bail!("arXiv answered HTTP {}", resp.status()),
            Err(e) if tries <= RETRIES => {
                tracing::info!("arXiv not reached ({e}); trying again");
                30
            }
            Err(e) => return Err(e).context("arXiv not reached"),
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// The body as text, refusing more than [`MAX_PAGE_BYTES`].
async fn read_limited(mut resp: reqwest::Response) -> Result<String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("download interrupted")? {
        if body.len() + chunk.len() > MAX_PAGE_BYTES {
            bail!("arXiv sent a page larger than {} MB", MAX_PAGE_BYTES / 1_048_576);
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).context("arXiv sent a page that is not UTF-8")
}

// ----- reading a page ------------------------------------------------------------------

/// One `ListRecords` page.
#[derive(Debug, Default)]
struct Page {
    /// The day of the answer, `YYYY-MM-DD` (`responseDate`).
    response_day: Option<String>,
    /// An OAI error: code and message.
    error: Option<(String, String)>,
    /// The papers.
    records: Vec<Paper>,
    /// Ids of deleted records.
    deleted: Vec<String>,
    /// The token for the next page; `None` on the last one.
    token: Option<String>,
}

/// Read a `ListRecords` answer. Records with an id that is not an arXiv id are skipped.
fn parse_page(xml: &str) -> Result<Page> {
    let mut reader = Reader::from_str(xml);
    let mut page = Page::default();
    let mut path: Vec<String> = vec![];
    let mut text = String::new();
    let mut cur: Option<Paper> = None;
    let mut deleted = false;
    let mut header_id = String::new();
    let mut version: Option<String> = None;
    let mut first_date: Option<String> = None;
    let mut error_code = None;
    let mut authors_raw = String::new();
    loop {
        let ev = reader
            .read_event()
            .map_err(|e| anyhow!("unreadable XML at byte {}: {e}", reader.buffer_position()))?;
        match ev {
            Event::Start(e) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match name.as_str() {
                    "record" => {
                        cur = Some(Paper::default());
                        deleted = false;
                        header_id.clear();
                        first_date = None;
                        authors_raw.clear();
                    }
                    "header" => deleted = attr(&e, b"status").as_deref() == Some("deleted"),
                    "version" => version = attr(&e, b"version"),
                    "error" => error_code = attr(&e, b"code"),
                    _ => {}
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                if e.local_name().as_ref() == b"header" {
                    deleted = attr(&e, b"status").as_deref() == Some("deleted");
                }
            }
            Event::Text(t) => {
                text.push_str(&t.unescape().map_err(|e| anyhow!("bad XML text: {e}"))?)
            }
            Event::CData(t) => text.push_str(&String::from_utf8_lossy(&t)),
            Event::End(_) => {
                let name = path.pop().unwrap_or_default();
                let parent = path.last().map(String::as_str).unwrap_or("");
                let value = std::mem::take(&mut text);
                match (parent, name.as_str()) {
                    (_, "responseDate") => {
                        page.response_day = value.trim().get(..10).map(str::to_string)
                    }
                    (_, "error") => {
                        page.error = Some((error_code.take().unwrap_or_default(), squash(&value)))
                    }
                    (_, "resumptionToken") => {
                        page.token = Some(value.trim().to_string()).filter(|t| !t.is_empty())
                    }
                    ("header", "identifier") => {
                        header_id = value.trim().trim_start_matches("oai:arXiv.org:").to_string();
                    }
                    ("version", "date") => {
                        // The first version listed is v1; keep it even if not labelled.
                        if first_date.is_none() || version.as_deref() == Some("v1") {
                            if let Some(d) = rfc2822_day(&value) {
                                first_date = Some(d);
                            }
                        }
                    }
                    ("arXivRaw", field) => {
                        if let Some(p) = cur.as_mut() {
                            let v = cut(&squash(&value));
                            match field {
                                "id" => p.id = v,
                                "title" => p.title = detex(&v),
                                "authors" => authors_raw = v,
                                "abstract" => p.summary = v,
                                "doi" => p.doi = v.split_whitespace().next().map(str::to_string),
                                "journal-ref" => p.journal_ref = Some(v).filter(|s| !s.is_empty()),
                                "categories" => p.categories = v,
                                "license" => p.license = Some(v).filter(|s| !s.is_empty()),
                                _ => {}
                            }
                        }
                    }
                    (_, "record") => {
                        if let Some(mut p) = cur.take() {
                            if deleted {
                                if valid_id(&header_id) {
                                    page.deleted.push(header_id.clone());
                                }
                            } else if valid_id(&p.id) && !p.title.is_empty() {
                                p.date = first_date.take().unwrap_or_default();
                                let all = split_authors(&authors_raw);
                                p.authors_total = all.len();
                                p.authors = all.into_iter().take(MAX_AUTHORS_STORED).collect();
                                page.records.push(p);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(page)
}

/// The value of attribute `key`.
fn attr(e: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == key)
        .map(|a| a.unescape_value().map(|v| v.to_string()).unwrap_or_default())
}

/// Whitespace runs made one space, ends trimmed.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most [`MAX_FIELD_CHARS`] characters.
fn cut(s: &str) -> String {
    match s.char_indices().nth(MAX_FIELD_CHARS) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// "Sun, 20 Sep 2009 23:37:34 GMT" -> "2009-09-20".
fn rfc2822_day(s: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc2822(s.trim()).ok().map(|d| d.format("%Y-%m-%d").to_string())
}

/// An arXiv id: `2410.07680` (four digits, a dot, four or five) or `cond-mat/0501001` (archive,
/// optional `.XX` subject class, slash, seven digits).
fn valid_id(id: &str) -> bool {
    if let Some((a, b)) = id.split_once('.') {
        if a.len() == 4 && a.bytes().all(|c| c.is_ascii_digit()) {
            return matches!(b.len(), 4 | 5) && b.bytes().all(|c| c.is_ascii_digit());
        }
    }
    match id.split_once('/') {
        Some((archive, num)) => {
            let name = archive.split_once('.').map_or(archive, |(n, _)| n);
            !name.is_empty()
                && archive.len() <= 20
                && archive.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-' || c == b'.')
                && num.len() == 7
                && num.bytes().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// An `arXivRaw` author list ("A. Smith (MIT), B. Jones and C. Lee") as names: affiliations in
/// parentheses dropped, split at commas and " and ", TeX accents made letters.
fn split_authors(raw: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut depth = 0usize;
    for c in raw.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let plain = detex(&plain).replace(" and ", ",").replace(", and ", ",");
    plain
        .split([',', ';'])
        .map(squash)
        .filter(|n| !n.is_empty() && n != "et al." && n != "et al")
        .collect()
}

/// TeX accents and a few TeX letters as Unicode: `\'e`, `\'{e}`, `{\"o}`, `\~n`, `\c{c}`, `\ss`…
/// Braces left alone around words are dropped; math (`$…$`) is kept as written.
pub fn detex(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut in_math = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '$' {
            in_math = !in_math;
            out.push(c);
            i += 1;
            continue;
        }
        if in_math {
            out.push(c);
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            let a = chars[i + 1];
            // Letter accents (\u, \v, \H, \c, \k) only when not the start of a longer command
            // such as \vec or \cdot.
            let letter_cmd =
                a.is_ascii_alphabetic() && chars.get(i + 2).is_some_and(char::is_ascii_alphabetic);
            if "'`^\"~=.uvHck".contains(a) && !letter_cmd {
                let mut j = i + 2;
                while a.is_ascii_alphabetic() && chars.get(j) == Some(&' ') {
                    j += 1;
                }
                // The accented letter: `e`, `{e}`, `\i` or `{\i}`.
                let braced = chars.get(j) == Some(&'{');
                let k = if braced { j + 1 } else { j };
                let (base, mut next) =
                    if chars.get(k) == Some(&'\\') && chars.get(k + 1) == Some(&'i') {
                        ('i', k + 2)
                    } else {
                        (chars.get(k).copied().unwrap_or(' '), k + 1)
                    };
                if braced && chars.get(next) == Some(&'}') {
                    next += 1;
                } else if !braced && base == 'i' && chars.get(next) == Some(&' ') {
                    // The space after the control word \i ends it.
                    next += 1;
                }
                if let Some(l) = accent(a, base) {
                    out.push(l);
                    i = next;
                    continue;
                }
            }
            // TeX letters: \ss, \o, \O, \aa, \AA, \ae, \AE, \oe, \l, \L, \i.
            let word: String =
                chars[i + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
            let letter = match word.as_str() {
                "ss" => Some("ß"),
                "o" => Some("ø"),
                "O" => Some("Ø"),
                "aa" => Some("å"),
                "AA" => Some("Å"),
                "ae" => Some("æ"),
                "AE" => Some("Æ"),
                "oe" => Some("œ"),
                "l" => Some("ł"),
                "L" => Some("Ł"),
                "i" => Some("ı"),
                _ => None,
            };
            if let Some(l) = letter {
                out.push_str(l);
                i += 1 + word.len();
                // The space after a control word ends it.
                if chars.get(i) == Some(&' ') {
                    i += 1;
                }
                continue;
            }
            if a == '&' {
                out.push('&');
                i += 2;
                continue;
            }
        }
        if c == '{' || c == '}' {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    squash(&out)
}

/// The letter `base` with the TeX accent `a`, when it has a precomposed form.
fn accent(a: char, base: char) -> Option<char> {
    let (from, to): (&str, &str) = match a {
        '\'' => ("aeiouyAEIOUYcnszCNSZ", "áéíóúýÁÉÍÓÚÝćńśźĆŃŚŹ"),
        '`' => ("aeiouAEIOU", "àèìòùÀÈÌÒÙ"),
        '^' => ("aeiouAEIOU", "âêîôûÂÊÎÔÛ"),
        '"' => ("aeiouyAEIOU", "äëïöüÿÄËÏÖÜ"),
        '~' => ("anoANO", "ãñõÃÑÕ"),
        '=' => ("aeiouAEIOU", "āēīōūĀĒĪŌŪ"),
        '.' => ("zeZEI", "żėŻĖİ"),
        'u' => ("agAG", "ăğĂĞ"),
        'v' => ("cszrnedCSZRNED", "čšžřňěďČŠŽŘŇĚĎ"),
        'H' => ("ouOU", "őűŐŰ"),
        'c' => ("cstCST", "çşţÇŞŢ"),
        'k' => ("aeAE", "ąęĄĘ"),
        _ => return None,
    };
    from.chars().position(|c| c == base).and_then(|i| to.chars().nth(i))
}

// ----- the database --------------------------------------------------------------------

/// Open the index for searches (it must have its tables). Opened read-write but only read from:
/// a read-only connection cannot always open a WAL file whose `-shm` file is missing.
fn open_reader(path: &std::path::Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open {}", path.display()))?;
    read_status(&conn)?;
    Ok(conn)
}

/// Open (creating if needed) the index for a harvest.
fn open_writer(path: &std::path::Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("cannot open or create {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS paper (
             id INTEGER PRIMARY KEY, arxiv_id TEXT NOT NULL UNIQUE, created TEXT NOT NULL,
             title TEXT NOT NULL, authors TEXT NOT NULL, authors_total INTEGER NOT NULL,
             summary TEXT NOT NULL, doi TEXT, journal_ref TEXT, categories TEXT NOT NULL, license TEXT);
         CREATE INDEX IF NOT EXISTS paper_created ON paper (created);
         CREATE VIRTUAL TABLE IF NOT EXISTS paper_fts USING fts5(title, summary, authors,
             content='paper', content_rowid='id', tokenize='porter unicode61 remove_diacritics 2');
         CREATE TRIGGER IF NOT EXISTS paper_ai AFTER INSERT ON paper BEGIN
             INSERT INTO paper_fts (rowid, title, summary, authors) VALUES (new.id, new.title, new.summary, new.authors);
         END;
         CREATE TRIGGER IF NOT EXISTS paper_ad AFTER DELETE ON paper BEGIN
             INSERT INTO paper_fts (paper_fts, rowid, title, summary, authors)
                 VALUES ('delete', old.id, old.title, old.summary, old.authors);
         END;
         CREATE TRIGGER IF NOT EXISTS paper_au AFTER UPDATE ON paper BEGIN
             INSERT INTO paper_fts (paper_fts, rowid, title, summary, authors)
                 VALUES ('delete', old.id, old.title, old.summary, old.authors);
             INSERT INTO paper_fts (rowid, title, summary, authors) VALUES (new.id, new.title, new.summary, new.authors);
         END;",
    )?;
    Ok(conn)
}

/// A `meta` value.
fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

/// Set (`Some`) or remove (`None`) a `meta` value.
fn set_meta(conn: &Connection, key: &str, value: Option<&str>) -> Result<()> {
    match value {
        Some(v) => conn
            .execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", params![key, v])?,
        None => conn.execute("DELETE FROM meta WHERE key = ?1", [key])?,
    };
    Ok(())
}

/// What the index holds.
fn read_status(conn: &Connection) -> Result<Status> {
    // Counted after each page (see `store_page`): counting 2.6 million rows on every search is slow.
    let papers = meta(conn, "papers")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    Ok(Status {
        papers,
        complete_to: meta(conn, "complete_to")?,
        completed_at: meta(conn, "completed_at")?.and_then(|v| v.parse().ok()),
        unfinished: meta(conn, "run_started")?.is_some(),
    })
}

/// Where the harvest stands: the token of the next page, or where a new run starts.
#[derive(Debug, PartialEq)]
struct Run {
    /// The resumption token of the next page of an unfinished run.
    token: Option<String>,
    /// `from` of the run (none: every record).
    from: Option<String>,
    /// The day the run's first page was answered; `None` before the first page.
    started: Option<String>,
}

/// The run to continue, or a new one from the day the last complete one started.
fn read_run(conn: &Connection) -> Result<Run> {
    let started = meta(conn, "run_started")?;
    if started.is_some() {
        return Ok(Run { token: meta(conn, "run_token")?, from: meta(conn, "run_from")?, started });
    }
    Ok(Run { token: None, from: meta(conn, "complete_to")?, started: None })
}

/// Forget the run's token so that it starts again from its first page (an expired token).
fn restart_run(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    set_meta(&tx, "run_token", None)?;
    set_meta(&tx, "run_started", None)?;
    tx.commit()?;
    Ok(())
}

/// Store a page and where the run stands, in one transaction. `first`: the run's first page.
fn store_page(conn: &mut Connection, page: &Page, first: bool) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut up = tx.prepare_cached(
            "INSERT INTO paper (arxiv_id, created, title, authors, authors_total, summary, doi, journal_ref, categories, license)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (arxiv_id) DO UPDATE SET created = excluded.created, title = excluded.title,
                 authors = excluded.authors, authors_total = excluded.authors_total, summary = excluded.summary,
                 doi = excluded.doi, journal_ref = excluded.journal_ref, categories = excluded.categories,
                 license = excluded.license",
        )?;
        for p in &page.records {
            up.execute(params![
                p.id,
                p.date,
                p.title,
                p.authors.join("\n"),
                p.authors_total as i64,
                p.summary,
                p.doi,
                p.journal_ref,
                p.categories,
                p.license
            ])?;
        }
        let mut del = tx.prepare_cached("DELETE FROM paper WHERE arxiv_id = ?1")?;
        for id in &page.deleted {
            del.execute([id])?;
        }
    }
    let papers: i64 = tx.query_row("SELECT count(*) FROM paper", [], |r| r.get(0))?;
    set_meta(&tx, "papers", Some(&papers.to_string()))?;
    if first {
        // The run's `from` is kept as it was asked; its start day becomes the next run's `from`.
        let from = meta(&tx, "complete_to")?;
        set_meta(&tx, "run_from", from.as_deref())?;
        let day = page
            .response_day
            .clone()
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d").to_string());
        set_meta(&tx, "run_started", Some(&day))?;
    }
    match &page.token {
        Some(t) => set_meta(&tx, "run_token", Some(t))?,
        None => {
            let started = meta(&tx, "run_started")?;
            set_meta(&tx, "complete_to", started.as_deref())?;
            set_meta(&tx, "completed_at", Some(&crate::db::now().to_string()))?;
            for k in ["run_token", "run_started", "run_from"] {
                set_meta(&tx, k, None)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// The best matches of `fts` and how many match.
fn run_search(
    conn: &Connection,
    fts: &str,
    before: Option<&str>,
    limit: usize,
) -> rusqlite::Result<(Vec<Paper>, u64)> {
    let mut stmt = conn.prepare_cached(
        "SELECT p.arxiv_id, p.created, p.title, p.authors, p.authors_total, p.summary, p.doi, p.journal_ref,
                p.categories, p.license
         FROM paper_fts JOIN paper p ON p.id = paper_fts.rowid
         WHERE paper_fts MATCH ?1 AND (?2 IS NULL OR (p.created <> '' AND p.created < ?2))
         ORDER BY bm25(paper_fts, 3.0, 1.0, 0.5) LIMIT ?3",
    )?;
    let papers = stmt
        .query_map(params![fts, before, limit as i64], |r| {
            let authors: String = r.get(3)?;
            Ok(Paper {
                id: r.get(0)?,
                date: r.get(1)?,
                title: r.get(2)?,
                authors: authors
                    .split('\n')
                    .filter(|a| !a.is_empty())
                    .map(str::to_string)
                    .collect(),
                authors_total: r.get::<_, i64>(4)? as usize,
                summary: r.get(5)?,
                doi: r.get(6)?,
                journal_ref: r.get(7)?,
                categories: r.get(8)?,
                license: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total: i64 = conn.query_row(
        "SELECT count(*) FROM paper_fts JOIN paper p ON p.id = paper_fts.rowid
         WHERE paper_fts MATCH ?1 AND (?2 IS NULL OR (p.created <> '' AND p.created < ?2))",
        params![fts, before],
        |r| r.get(0),
    )?;
    Ok((papers, total as u64))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A page as arXiv sends it (shortened): two papers, a deleted record, a resumption token.
    pub const PAGE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
  <responseDate>2026-12-17T01:00:54Z</responseDate>
  <request verb="ListRecords" metadataPrefix="arXivRaw">http://oaipmh.arxiv.org/oai</request>
  <ListRecords>
    <record>
      <header><identifier>oai:arXiv.org:0909.3662</identifier><datestamp>2026-12-17</datestamp></header>
      <metadata>
        <arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/">
          <id>0909.3662</id>
          <submitter>Mauro Patr\~ao</submitter>
          <version version="v1"><date>Sun, 20 Sep 2009 23:37:34 GMT</date><size>2kb</size></version>
          <version version="v2"><date>Tue, 15 Dec 2026 21:12:21 GMT</date><size>89kb</size></version>
          <title>An elementary definition of
            surface area</title>
          <authors>Mauro Patr\~ao (UnB), Jos\'{e} Sm{\o}rgrav and Fran\c{c}ois M\"uller</authors>
          <categories>math.GM</categories>
          <license>http://arxiv.org/licenses/nonexclusive-distrib/1.0/</license>
          <abstract>  In this paper, we introduce a definition of the area of a continuous surface.
          </abstract>
        </arXivRaw>
      </metadata>
    </record>
    <record>
      <header><identifier>oai:arXiv.org:cond-mat/0501001</identifier><datestamp>2026-12-17</datestamp></header>
      <metadata>
        <arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/">
          <id>cond-mat/0501001</id>
          <version version="v1"><date>Sat, 1 Jan 2005 10:00:00 GMT</date></version>
          <title>Silicon carbide trench MOSFET gate oxide reliability</title>
          <authors>A. Author</authors>
          <categories>cond-mat.mtrl-sci</categories>
          <doi>10.1000/xyz 10.1000/abc</doi>
          <journal-ref>J. Appl. Phys. 97, 1 (2005)</journal-ref>
          <abstract>Gate oxide reliability of SiC trench MOSFETs under high field stress.</abstract>
        </arXivRaw>
      </metadata>
    </record>
    <record>
      <header status="deleted"><identifier>oai:arXiv.org:1005.4427</identifier><datestamp>2026-12-17</datestamp></header>
    </record>
    <record>
      <header><identifier>oai:arXiv.org:junk</identifier></header>
      <metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>../junk</id><title>x</title></arXivRaw></metadata>
    </record>
    <resumptionToken expirationDate="2026-12-19T00:00:00Z">verb%3DListRecords%26skip%3D1300</resumptionToken>
  </ListRecords>
</OAI-PMH>"#;

    /// A fresh index file in the temporary directory.
    pub fn temp_path(name: &str) -> PathBuf {
        crate::cpc_titles::tests::temp_path(&format!("arxiv-{name}"))
    }

    /// Store [`PAGE`] (two papers) in the index at `path`, as an unfinished first run.
    pub fn load_sample(path: &std::path::Path) {
        let mut conn = open_writer(path).unwrap();
        store_page(&mut conn, &parse_page(PAGE).unwrap(), true).unwrap();
    }

    #[test]
    fn reads_arxiv_raw_pages() {
        let page = parse_page(PAGE).unwrap();
        assert_eq!(page.response_day.as_deref(), Some("2026-12-17"));
        assert_eq!(page.token.as_deref(), Some("verb%3DListRecords%26skip%3D1300"));
        assert_eq!(page.deleted, ["1005.4427"]);
        assert_eq!(page.records.len(), 2, "the record with a bad id is skipped");
        let p = &page.records[0];
        assert_eq!(
            (p.id.as_str(), p.date.as_str()),
            ("0909.3662", "2009-09-20"),
            "the first version's date"
        );
        assert_eq!(p.title, "An elementary definition of surface area");
        assert_eq!(p.authors, ["Mauro Patrão", "José Smørgrav", "François Müller"]);
        assert_eq!(
            p.summary,
            "In this paper, we introduce a definition of the area of a continuous surface."
        );
        let q = &page.records[1];
        assert_eq!(q.doi.as_deref(), Some("10.1000/xyz"));
        assert_eq!(q.journal_ref.as_deref(), Some("J. Appl. Phys. 97, 1 (2005)"));
    }

    #[test]
    fn reads_oai_errors_and_the_last_page() {
        let xml = r#"<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/"><responseDate>2026-12-18T00:00:00Z</responseDate>
            <error code="badResumptionToken">The value of the resumptionToken argument is invalid or expired.</error></OAI-PMH>"#;
        let page = parse_page(xml).unwrap();
        assert_eq!(page.error.as_ref().map(|e| e.0.as_str()), Some("badResumptionToken"));
        let last = PAGE
            .replace(r#"verb%3DListRecords%26skip%3D1300</resumptionToken>"#, "</resumptionToken>");
        assert_eq!(parse_page(&last).unwrap().token, None, "an empty token ends the list");
    }

    #[test]
    fn tex_accents_become_letters() {
        assert_eq!(
            detex(r#"G\"{o}del, Erd\H{o}s, \v{S}koda, {\'E}cole, Stra\ss e, na\"\i ve"#),
            "Gödel, Erdős, Škoda, École, Straße, naïve"
        );
        assert_eq!(
            detex(r"The $\alpha{}$-{T}ransform"),
            r"The $\alpha{}$-Transform",
            "math is kept"
        );
    }

    #[test]
    fn arxiv_ids_are_checked() {
        for ok in
            ["2410.07680", "0909.3662", "cond-mat/0501001", "math.GT/0309136", "hep-th/9901001"]
        {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in ["", "../junk", "2410.076", "cond-mat/05010", "a/b/0501001", "2410.07680v1"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn pages_are_stored_searched_and_resumed() {
        let path = temp_path("store");
        let index = ArxivIndex::open(&path);
        assert!(matches!(index.search("\"surface\"", None, 10), Err(SearchError::NotLoaded)));
        let mut conn = open_writer(&path).unwrap();
        assert_eq!(read_run(&conn).unwrap(), Run { token: None, from: None, started: None });
        let page = parse_page(PAGE).unwrap();
        store_page(&mut conn, &page, true).unwrap();
        let run = read_run(&conn).unwrap();
        assert_eq!(run.token.as_deref(), Some("verb%3DListRecords%26skip%3D1300"));
        assert_eq!(run.started.as_deref(), Some("2026-12-17"));
        index.ensure_reader();
        let st = index.status();
        assert_eq!((st.papers, st.unfinished, st.complete_to), (2, true, None));

        let (found, total) = index.search("\"trench\" AND \"mosfets\"", None, 10).unwrap();
        assert_eq!((found.len(), total), (1, 1), "stemmed: MOSFETs matches MOSFET");
        assert_eq!(found[0].id, "cond-mat/0501001");
        let (found, _) = index.search("\"surface\"", Some("2009-09-20"), 10).unwrap();
        assert!(found.is_empty(), "first submitted on the cut-off day: not before it");
        let (found, _) = index.search("\"francois\"", None, 10).unwrap();
        assert_eq!(found.len(), 1, "authors are searched, without diacritics");

        // The last page: the run completes, the next one starts from the day this one started.
        let mut last = parse_page(PAGE).unwrap();
        last.token = None;
        last.records[0].title = "A new title".into();
        last.deleted = vec!["cond-mat/0501001".into()];
        store_page(&mut conn, &last, false).unwrap();
        let st = index.status();
        assert_eq!(
            (st.papers, st.unfinished, st.complete_to.as_deref()),
            (1, false, Some("2026-12-17"))
        );
        assert!(st.completed_at.is_some());
        assert_eq!(
            read_run(&conn).unwrap(),
            Run { token: None, from: Some("2026-12-17".into()), started: None }
        );
        assert!(index.search("\"trench\"", None, 10).unwrap().0.is_empty(), "deleted");
        assert!(
            index.search("\"elementary\"", None, 10).unwrap().0.is_empty(),
            "the old title left the index"
        );
        assert_eq!(index.search("\"new\" AND \"title\"", None, 10).unwrap().0.len(), 1);
        assert!(!due(&index, crate::db::now()), "just completed");
        assert!(due(&index, crate::db::now() + 21 * 3600), "a day later");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_expired_token_restarts_the_run() {
        let path = temp_path("restart");
        let mut conn = open_writer(&path).unwrap();
        store_page(&mut conn, &parse_page(PAGE).unwrap(), true).unwrap();
        restart_run(&conn).unwrap();
        assert_eq!(read_run(&conn).unwrap(), Run { token: None, from: None, started: None });
        let _ = std::fs::remove_file(&path);
    }

    /// Against arXiv itself (run by hand: `cargo test live_arxiv -- --ignored --nocapture`): the
    /// changes of one recent day, every page of them, then a search.
    #[tokio::test]
    #[ignore = "asks arXiv; run by hand"]
    async fn live_arxiv_one_day() {
        let path = temp_path("live");
        let day = (chrono::Utc::now() - chrono::Duration::days(2)).format("%Y-%m-%d").to_string();
        {
            let conn = open_writer(&path).unwrap();
            set_meta(&conn, "complete_to", Some(&day)).unwrap();
        }
        let index = Arc::new(ArxivIndex::open(&path));
        let pace: Pace = Arc::new(crate::literature::Spacing::new(Duration::from_secs(3)));
        assert!(index.begin());
        let t = std::time::Instant::now();
        harvest(&index, &pace, OAI_BASE).await.unwrap();
        let st = index.status();
        let p = index.progress();
        println!(
            "from {day}: {} pages, {} records, {} papers in {:?}",
            p.pages,
            p.records,
            st.papers,
            t.elapsed()
        );
        assert!(st.papers > 100 && !st.unfinished);
        let conn = open_reader(&path).unwrap();
        let (min, max): (String, String) = conn
            .query_row("SELECT min(created), max(created) FROM paper", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        println!("first-version dates from {min} to {max}");
        assert!(min.len() == 10 && max.len() == 10);
        let (found, total) = index.search("\"neural\" AND \"network\"", None, 3).unwrap();
        for f in &found {
            println!(
                "{} {} {:?} | {}",
                f.id,
                f.date,
                f.authors.iter().take(3).collect::<Vec<_>>(),
                f.title
            );
        }
        println!("{total} match 'neural network'");
        let _ = std::fs::remove_file(&path);
    }

    /// Harvest from a mock OAI server: two pages, a 503 in between, then searches.
    #[tokio::test]
    async fn harvests_from_an_oai_server() {
        use axum::{
            extract::Query, http::StatusCode, response::IntoResponse, routing::get, Router,
        };
        use std::collections::HashMap;
        use std::sync::atomic::AtomicUsize;
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let app = Router::new().route(
            "/oai",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let c = c.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    match (q.get("resumptionToken").map(String::as_str), n) {
                        (None, _) => {
                            assert_eq!(
                                q.get("metadataPrefix").map(String::as_str),
                                Some("arXivRaw")
                            );
                            assert!(
                                !q.contains_key("from"),
                                "the first harvest asks for everything"
                            );
                            PAGE.replace("verb%3DListRecords%26skip%3D1300", "a%3Db")
                                .into_response()
                        }
                        (Some("a%3Db"), 1) => {
                            (StatusCode::SERVICE_UNAVAILABLE, [("Retry-After", "1")], "busy")
                                .into_response()
                        }
                        (Some("a%3Db"), _) => PAGE
                            .replace("verb%3DListRecords%26skip%3D1300", "")
                            .replace("0909.3662", "2001.00001")
                            .into_response(),
                        (t, _) => panic!("unexpected token {t:?}"),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let path = temp_path("harvest");
        let index = Arc::new(ArxivIndex::open(&path));
        let pace: Pace = Arc::new(crate::literature::Spacing::new(Duration::from_millis(10)));
        assert!(index.begin());
        harvest(&index, &pace, &format!("http://{addr}/oai")).await.unwrap();
        index.end(None);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let st = index.status();
        assert_eq!((st.papers, st.unfinished), (3, false));
        assert_eq!(index.progress().pages, 2);
        let _ = std::fs::remove_file(&path);
    }
}
