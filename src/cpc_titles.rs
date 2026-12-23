//! Local full-text index of CPC titles, behind the `cpc_title_search` tool.
//!
//! OPS has no way to search the CPC scheme by title text: its `cpc_search` only returns the main
//! groups most often assigned to documents matching some keywords. This module keeps a SQLite
//! FTS5 index of every CPC entry (section to deepest subgroup) built from the official
//! **CPC Title List** bulk file published at
//! <https://www.cooperativepatentclassification.org/cpcSchemeAndDefinitions/bulk>
//! (`CPCTitleList{YYYYMM}.zip`, about 5 MB). Searches run locally and use no OPS quota.
//!
//! ## Source format
//! The ZIP holds one file per section, `cpc-section-{A..H,Y}_{YYYYMMDD}.txt`, with one
//! tab-separated line per entry (Windows line endings):
//!
//! ```text
//! G06F11/07 <TAB> 1 <TAB> Responding to the occurrence of a fault, e.g. fault tolerance
//! ```
//!
//! The second column is empty for sections, classes and subclasses, `0` for main groups and the
//! number of dots (1, 2, …) for subgroups. Text in `{…}` is CPC-specific wording; the braces are
//! dropped. Entries appear in scheme order, so each entry's parent is the nearest preceding entry
//! of a higher level.
//!
//! ## Index
//! Subgroup titles are often fragments ("rigid", "by remote test") that only make sense with their
//! parents, so each entry is indexed with its own title and, in a second column, the titles of its
//! nearest [`ANCESTORS_INDEXED`] ancestors. Ranking is BM25 with the own title weighted 3x. The
//! FTS table is contentless (`content=''`); titles and parents live in the plain `entry` table.
//! Words are stemmed (Porter), so "redundant" also matches "redundancy".
//!
//! ## Results
//! Each result has its own title as the scheme words it (references to other groups included,
//! as they are precedence hints), the symbols above it from its subclass down (`path`), and, for
//! a fragment title, a `full_title` completed with the parent titles it continues. The parents'
//! titles come once per response in `parent_titles`, without references and with section, class
//! and subclass titles in sentence case (the scheme writes them in capitals): results from one area
//! share most of their parents, which made up two thirds of the response when repeated per
//! result. [`TitleIndex::describe`] gives the same readable titles for symbols found elsewhere
//! (bibliographic records, portfolio statistics).
//!
//! The index is a separate SQLite file (`ANTERIA_CPC_TITLES`, by default `cpc-titles.db` next to
//! the main database). A load builds a new file next to it and renames it into place only once
//! every check has passed, so a failed or partial load never replaces a working index.
//!
//! ## Untrusted input
//! The ZIP comes from the internet or an admin upload. It is rejected unless: at most
//! [`MAX_ENTRIES`] files, every name matches the pattern above with one common date, each file at
//! most [`MAX_FILE_BYTES`] and all together at most [`MAX_TOTAL_BYTES`] once decompressed (limits
//! enforced on the bytes actually read, not on the sizes the archive claims), every line well
//! formed, symbols in the file's own section, and at least `min_rows` entries.

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::Mutex;

/// A real title list has about 254,000 entries; anything far below is truncated or not one.
pub const MIN_ROWS: usize = 200_000;
/// Most files accepted in the ZIP (the list has nine, one per section).
pub const MAX_ENTRIES: usize = 20;
/// Largest file accepted once decompressed, in bytes.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Largest total accepted once decompressed, in bytes.
pub const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
/// Largest ZIP accepted for download or upload (the 2026.08 list is 4.7 MB).
pub const MAX_ZIP_BYTES: usize = 50 * 1024 * 1024;
/// How many ancestor titles are indexed with each entry.
pub const ANCESTORS_INDEXED: usize = 4;
/// Where the CPC bulk files are published.
const BULK_URL: &str =
    "https://www.cooperativepatentclassification.org/sites/default/files/cpc/bulk";
/// Most search terms accepted in one query.
const MAX_TERMS: usize = 12;

/// What is loaded, as stored in the index's `meta` table.
#[derive(Clone, Debug)]
pub struct Status {
    /// CPC version, e.g. "2026.08".
    pub version: String,
    /// How many entries the index holds.
    pub entries: i64,
    /// When it was built, in Unix seconds.
    pub loaded_at: i64,
}

/// One line of the title list.
#[derive(Debug, PartialEq)]
struct Entry {
    /// The CPC symbol, e.g. `G06F11/07`.
    symbol: String,
    /// 0 section, 1 class, 2 subclass, 3 main group, 4+ subgroups (3 + number of dots).
    rank: u8,
    /// The title as the scheme words it, braces dropped.
    title: String,
}

/// The name of a rank, as results give it (`kind`).
fn kind_name(rank: i64) -> &'static str {
    match rank {
        0 => "section",
        1 => "class",
        2 => "subclass",
        3 => "main group",
        _ => "subgroup",
    }
}

/// Why a title search has no result.
#[derive(Debug)]
pub enum SearchError {
    /// No title list is loaded yet: the admin loads one on the CPC titles page.
    NotLoaded,
    /// The query cannot be searched; the text says why.
    BadQuery(String),
    /// The index failed (an SQLite error).
    Internal(anyhow::Error),
}

/// The title index: one read-only SQLite connection, replaced when a new list is loaded.
pub struct TitleIndex {
    /// The index file.
    path: PathBuf,
    /// The open index; `None` until a list is loaded.
    conn: Mutex<Option<Connection>>,
    /// Held for the whole of a load, so that two loads cannot run at once.
    loading: Mutex<()>,
}

impl TitleIndex {
    /// Open the index at `path` if it exists. A missing or unreadable file leaves the index
    /// unloaded (searches then return [`SearchError::NotLoaded`]).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let conn = if path.exists() {
            match open_read_only(&path) {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!("CPC title index {} not usable: {e:#}", path.display());
                    None
                }
            }
        } else {
            None
        };
        Self { path, conn: Mutex::new(conn), loading: Mutex::new(()) }
    }

    /// The index file's path, for the admin page.
    pub fn path(&self) -> String {
        self.path.display().to_string()
    }

    /// What is loaded, or `None` when nothing is.
    pub fn status(&self) -> Option<Status> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        read_status(guard.as_ref()?).ok()
    }

    /// Validate a CPC Title List ZIP, build a new index from it and swap it in. Blocking.
    pub fn load_zip(&self, zip: &[u8], min_rows: usize) -> Result<Status> {
        let _busy = self
            .loading
            .try_lock()
            .map_err(|_| anyhow!("another load of the CPC title list is running"))?;
        let (version, entries) = read_title_zip(zip)?;
        if entries.len() < min_rows {
            bail!(
                "the title list has only {} entries, expected at least {min_rows}",
                entries.len()
            );
        }
        let tmp = self.path.with_extension("db.loading");
        let _ = std::fs::remove_file(&tmp);
        let built = build_index(&tmp, &version, &entries);
        if let Err(e) = built {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.install(&tmp)
    }

    /// Move a fully built index from `built` into place and start using it. If it cannot be
    /// moved, the current index stays in use.
    fn install(&self, built: &std::path::Path) -> Result<Status> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // Close the current file first: some platforms cannot replace a file that is open.
        *guard = None;
        if let Err(e) = std::fs::rename(built, &self.path) {
            let _ = std::fs::remove_file(built);
            *guard = open_read_only(&self.path).ok();
            return Err(e).with_context(|| format!("cannot replace {}", self.path.display()));
        }
        let conn = open_read_only(&self.path)?;
        let status = read_status(&conn)?;
        *guard = Some(conn);
        Ok(status)
    }

    /// Whether `symbol` is in the loaded scheme; `None` when no index is loaded.
    pub fn contains(&self, symbol: &str) -> Option<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let conn = guard.as_ref()?;
        conn.query_row("SELECT 1 FROM entry WHERE symbol = ?1", [symbol], |_| Ok(()))
            .optional()
            .ok()
            .map(|r| r.is_some())
    }

    /// Search titles. `within` limits results to symbols starting with that prefix.
    pub fn search(
        &self,
        query: &str,
        within: Option<&str>,
        limit: usize,
    ) -> Result<Value, SearchError> {
        let fts = fts_query(query).map_err(SearchError::BadQuery)?;
        let within = within.map(normalize_prefix).transpose().map_err(SearchError::BadQuery)?;
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let conn = guard.as_ref().ok_or(SearchError::NotLoaded)?;
        run_search(conn, &fts, within.as_deref(), limit).map_err(SearchError::Internal)
    }
}

/// The CPC version of a title list ZIP, such as "2026.08".
pub fn zip_version(zip: &[u8]) -> Result<String> {
    Ok(read_title_zip(zip)?.0)
}

/// Download `CPCTitleList{YYYYMM}.zip` for a version such as "2026.08".
pub async fn download(version: &str) -> Result<Vec<u8>> {
    let v = version.trim();
    let ok = v.len() == 7
        && v.as_bytes()[4] == b'.'
        && v.chars().enumerate().all(|(i, c)| i == 4 || c.is_ascii_digit());
    if !ok {
        bail!("the version must look like 2026.08");
    }
    // Checked above: seven ASCII characters, so these byte offsets fall on character boundaries.
    let url = format!("{BULK_URL}/CPCTitleList{}{}.zip", &v[..4], &v[5..]);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut resp = client.get(&url).send().await.with_context(|| format!("cannot reach {url}"))?;
    if !resp.status().is_success() {
        bail!("{url} answered {} (is {v} a published CPC version?)", resp.status());
    }
    if resp.content_length().is_some_and(|n| n > MAX_ZIP_BYTES as u64) {
        bail!("{url} is larger than {} MB", MAX_ZIP_BYTES / 1_048_576);
    }
    let mut body = Vec::new();
    while let Some(chunk) =
        resp.chunk().await.with_context(|| format!("download of {url} failed"))?
    {
        if body.len() + chunk.len() > MAX_ZIP_BYTES {
            bail!("{url} is larger than {} MB", MAX_ZIP_BYTES / 1_048_576);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

// ----- reading the bulk file ----------------------------------------------------------

/// "cpc-section-G_20260801.txt" -> ('G', "20260801").
fn parse_file_name(name: &str) -> Option<(char, &str)> {
    let rest = name.strip_prefix("cpc-section-")?.strip_suffix(".txt")?;
    let (section, date) = rest.split_once('_')?;
    let mut chars = section.chars();
    let s = chars.next().filter(|c| matches!(c, 'A'..='H' | 'Y'))?;
    (chars.next().is_none() && date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        .then_some((s, date))
}

/// The CPC version and every entry of a title-list ZIP, after the checks of the module docs.
fn read_title_zip(zip: &[u8]) -> Result<(String, Vec<Entry>)> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).context("not a ZIP archive")?;
    if archive.len() > MAX_ENTRIES {
        bail!("the archive has {} files, expected at most {MAX_ENTRIES}", archive.len());
    }
    let mut files = Vec::new();
    let mut date: Option<String> = None;
    let mut total = 0u64;
    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        if file.is_dir() {
            continue;
        }
        let name = file.name()?.into_owned();
        let (section, file_date) = parse_file_name(&name).ok_or_else(|| {
            anyhow!("unexpected file '{name}' in the archive (expected cpc-section-X_YYYYMMDD.txt)")
        })?;
        match &date {
            Some(d) if d != file_date => {
                bail!("files from different releases in one archive ({d} and {file_date})")
            }
            None => date = Some(file_date.to_string()),
            _ => {}
        }
        let mut buf = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > MAX_FILE_BYTES {
            bail!("'{name}' is larger than {} MB", MAX_FILE_BYTES / 1_048_576);
        }
        total += buf.len() as u64;
        if total > MAX_TOTAL_BYTES {
            bail!("the archive holds more than {} MB of text", MAX_TOTAL_BYTES / 1_048_576);
        }
        files.push((section, name, buf));
    }
    let date = date.ok_or_else(|| anyhow!("the archive contains no cpc-section-*.txt file"))?;
    files.sort_by_key(|f| f.0);
    let mut entries = Vec::new();
    for (section, name, buf) in files {
        let text =
            std::str::from_utf8(&buf).with_context(|| format!("'{name}' is not UTF-8 text"))?;
        parse_lines(text, section, &mut entries).with_context(|| format!("in '{name}'"))?;
    }
    Ok((format!("{}.{}", &date[..4], &date[4..6]), entries))
}

/// Whether `s` looks like a CPC symbol of `section`.
fn valid_symbol(s: &str, section: char) -> bool {
    s.len() <= 20
        && s.starts_with(section)
        && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '/')
}

/// Add the entries of one section file to `out`, failing on the first malformed line (with its
/// number).
fn parse_lines(text: &str, section: char, out: &mut Vec<Entry>) -> Result<()> {
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let bad = |why: &str| anyhow!("line {}: {why}", n + 1);
        let mut cols = line.split('\t');
        let (Some(symbol), Some(dots), Some(title), None) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            return Err(bad("expected 3 tab-separated columns"));
        };
        if !valid_symbol(symbol, section) {
            return Err(bad(&format!("'{symbol}' is not a section {section} CPC symbol")));
        }
        let rank = if dots.is_empty() {
            match symbol.len() {
                1 => 0,
                3 => 1,
                4 => 2,
                _ => {
                    return Err(bad(&format!(
                        "'{symbol}' has no level but is not a section, class or subclass"
                    )))
                }
            }
        } else {
            match dots.parse::<u8>() {
                Ok(d) if d <= 30 => 3 + d,
                _ => return Err(bad(&format!("level '{dots}' is not a number from 0 to 30"))),
            }
        };
        let title: String = title.chars().filter(|c| !matches!(c, '{' | '}')).collect();
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() || title.len() > 4000 {
            return Err(bad("empty or overlong title"));
        }
        out.push(Entry { symbol: symbol.to_string(), rank, title });
    }
    Ok(())
}

// ----- building and reading the index -------------------------------------------------

/// Open a built index read-only, checking that it has its `meta` rows.
fn open_read_only(path: &std::path::Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open {}", path.display()))?;
    read_status(&conn)?;
    Ok(conn)
}

/// Write a new index file at `path` holding `entries` (see the module docs for its tables).
fn build_index(path: &std::path::Path, version: &str, entries: &[Entry]) -> Result<()> {
    let mut conn =
        Connection::open(path).with_context(|| format!("cannot create {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE entry (id INTEGER PRIMARY KEY, symbol TEXT NOT NULL UNIQUE, rank INTEGER NOT NULL,
                             title TEXT NOT NULL, parent INTEGER);
         CREATE VIRTUAL TABLE entry_fts USING fts5(title, ancestors, content='',
                             tokenize='porter unicode61 remove_diacritics 2');",
    )?;
    let tx = conn.transaction()?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO entry (id, symbol, rank, title, parent) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut fts =
            tx.prepare("INSERT INTO entry_fts (rowid, title, ancestors) VALUES (?1, ?2, ?3)")?;
        // (rank, id, title) of the open ancestors, outermost first.
        let mut stack: Vec<(u8, i64, &str)> = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let id = i as i64 + 1;
            while stack.last().is_some_and(|(r, _, _)| *r >= e.rank) {
                stack.pop();
            }
            let parent = stack.last().map(|(_, id, _)| *id);
            let ancestors = stack
                .iter()
                .rev()
                .take(ANCESTORS_INDEXED)
                .map(|(_, _, t)| *t)
                .collect::<Vec<_>>()
                .join(" ");
            ins.execute(params![id, e.symbol, e.rank, e.title, parent])
                .with_context(|| format!("duplicate or invalid entry {}", e.symbol))?;
            fts.execute(params![id, e.title, ancestors])?;
            stack.push((e.rank, id, &e.title));
        }
        let mut meta = tx.prepare("INSERT INTO meta (key, value) VALUES (?1, ?2)")?;
        meta.execute(params!["version", version])?;
        meta.execute(params!["entries", entries.len().to_string()])?;
        meta.execute(params!["loaded_at", crate::db::now().to_string()])?;
    }
    tx.commit()?;
    conn.execute_batch("INSERT INTO entry_fts (entry_fts) VALUES ('optimize'); VACUUM;")?;
    Ok(())
}

/// The `meta` rows of an index.
fn read_status(conn: &Connection) -> Result<Status> {
    let get = |k: &str| -> Result<String> {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [k], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("index has no '{k}'"))
    };
    Ok(Status {
        version: get("version")?,
        entries: get("entries")?.parse()?,
        loaded_at: get("loaded_at")?.parse()?,
    })
}

/// Turn user words into an FTS5 expression that cannot be misread as syntax: every term is
/// quoted, terms are ANDed. `word*` keeps a prefix search, `"two words"` an exact phrase, and a
/// hyphenated word such as `real-time` becomes the phrase "real time" (how titles are tokenized).
pub fn fts_query(input: &str) -> Result<String, String> {
    let mut terms: Vec<String> = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (chunk, quoted, next) = if let Some(after) = rest.strip_prefix('"') {
            match after.find('"') {
                Some(end) => (&after[..end], true, &after[end + 1..]),
                None => (after, true, ""),
            }
        } else {
            let end = rest.find(|c: char| c.is_whitespace() || c == '"').unwrap_or(rest.len());
            (&rest[..end], false, &rest[end..])
        };
        rest = next;
        let prefix = !quoted && chunk.ends_with('*');
        let words: Vec<&str> =
            chunk.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        if words.is_empty() {
            continue;
        }
        terms.push(format!("\"{}\"{}", words.join(" "), if prefix { "*" } else { "" }));
    }
    if terms.is_empty() {
        return Err("'query' must contain at least one word".into());
    }
    if terms.len() > MAX_TERMS {
        return Err(format!("'query' has {} terms; use at most {MAX_TERMS}", terms.len()));
    }
    Ok(terms.join(" AND "))
}

/// "g06f 11/07" -> "G06F11/07"; only symbol characters are accepted.
fn normalize_prefix(p: &str) -> Result<String, String> {
    let s: String = p.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase();
    let ok = !s.is_empty()
        && s.len() <= 20
        && matches!(s.chars().next(), Some('A'..='H' | 'Y'))
        && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '/');
    if ok {
        Ok(s)
    } else {
        Err(format!(
            "'within' must be the start of a CPC symbol, e.g. 'G06F' or 'G06F11', not '{p}'"
        ))
    }
}

/// One row of the `entry` table.
struct Row {
    /// The CPC symbol.
    symbol: String,
    /// See [`Entry::rank`].
    rank: i64,
    /// The title as the scheme words it.
    title: String,
    /// The `id` of the entry above it, `None` for a section.
    parent: Option<i64>,
}

/// The entries above `parent` (included) down from the subclass, outermost first. Sections and
/// classes are left out: the subclass symbol names them, and their titles are too broad to help.
fn lineage(conn: &Connection, mut parent: Option<i64>) -> rusqlite::Result<Vec<Row>> {
    let mut stmt =
        conn.prepare_cached("SELECT symbol, rank, title, parent FROM entry WHERE id = ?1")?;
    let mut out = Vec::new();
    while let Some(id) = parent {
        let row = stmt.query_row([id], |r| {
            Ok(Row { symbol: r.get(0)?, rank: r.get(1)?, title: r.get(2)?, parent: r.get(3)? })
        })?;
        if row.rank < 2 {
            break;
        }
        parent = row.parent;
        out.push(row);
    }
    out.reverse();
    Ok(out)
}

/// A subgroup title that only completes its parent's, such as "by remote test": it starts in
/// lower case (45% of subgroups in the 2026.08 scheme).
fn is_fragment(title: &str) -> bool {
    title.chars().next().is_some_and(char::is_lowercase)
}

/// A fragment title completed with the titles above it, up to the first one that reads on its own
/// (at most the main group), joined with " > " and without references to other groups, e.g.
/// "Vertical DMOS \[VDMOS\] FETs > having trench gate electrodes, e.g. UMOS transistors".
/// `None` when the title is not a fragment.
fn full_title(title: &str, rank: i64, lineage: &[Row]) -> Option<String> {
    if rank < 4 || !is_fragment(title) {
        return None;
    }
    let mut parts = vec![crate::cpc::strip_references(title)];
    for a in lineage.iter().rev().filter(|a| a.rank >= 3) {
        let t = crate::cpc::strip_references(&a.title);
        let done = !is_fragment(&t);
        parts.push(t);
        if done {
            break;
        }
    }
    parts.reverse();
    Some(parts.join(" > "))
}

impl TitleIndex {
    /// A readable title for each symbol: references to other groups dropped, sections, classes
    /// and subclasses in sentence case, and fragments completed as in [`full_title`]; `null` for a symbol not in the scheme (e.g. retired by a
    /// revision). `None` when no index is loaded.
    pub fn describe<'a>(
        &self,
        symbols: impl IntoIterator<Item = &'a str>,
    ) -> Option<Map<String, Value>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let conn = guard.as_ref()?;
        let mut out = Map::new();
        for symbol in symbols {
            if out.contains_key(symbol) {
                continue;
            }
            let title = describe_one(conn, symbol).unwrap_or_else(|e| {
                tracing::warn!("CPC title lookup of {symbol} failed: {e}");
                None
            });
            out.insert(symbol.to_string(), title.map_or(Value::Null, Value::String));
        }
        Some(out)
    }
}

/// The readable title of `symbol` (completed with its parents for a fragment), `None` when the
/// index does not have it.
fn describe_one(conn: &Connection, symbol: &str) -> rusqlite::Result<Option<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT rank, title, parent FROM entry WHERE symbol = ?1")?;
    let Some((rank, title, parent)) = stmt
        .query_row([symbol], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    if rank >= 4 && is_fragment(&title) {
        return Ok(full_title(&title, rank, &lineage(conn, parent)?));
    }
    Ok(Some(crate::cpc::readable_title(&title, rank < 3)))
}

/// Run an FTS5 query (already built from the user's terms), optionally only under the symbol
/// prefix `within`, and shape the results (see the module docs).
fn run_search(conn: &Connection, fts: &str, within: Option<&str>, limit: usize) -> Result<Value> {
    let pattern = within.map(|w| format!("{w}%"));
    let mut stmt = conn.prepare_cached(
        "SELECT e.symbol, e.rank, e.title, e.parent FROM entry_fts f JOIN entry e ON e.id = f.rowid
         WHERE entry_fts MATCH ?1 AND (?2 IS NULL OR e.symbol LIKE ?2)
         ORDER BY bm25(entry_fts, 3.0, 1.0) LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![fts, pattern, limit as i64], |r| {
            Ok(Row { symbol: r.get(0)?, rank: r.get(1)?, title: r.get(2)?, parent: r.get(3)? })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut results = Vec::new();
    // Each parent's title once for all results: they share most of their parents.
    let mut parent_titles = Map::new();
    for row in rows {
        let lineage = lineage(conn, row.parent)?;
        let mut r = Map::new();
        r.insert("symbol".into(), json!(row.symbol));
        r.insert("kind".into(), json!(kind_name(row.rank)));
        if let Some(full) = full_title(&row.title, row.rank, &lineage) {
            r.insert("full_title".into(), json!(full));
        }
        r.insert("title".into(), json!(row.title));
        if !lineage.is_empty() {
            r.insert(
                "path".into(),
                json!(lineage.iter().map(|a| a.symbol.as_str()).collect::<Vec<_>>()),
            );
        }
        for a in lineage {
            parent_titles
                .entry(a.symbol)
                .or_insert_with(|| json!(crate::cpc::readable_title(&a.title, a.rank < 3)));
        }
        results.push(Value::Object(r));
    }
    let status = read_status(conn)?;
    let mut out = json!({ "cpc_version": status.version, "results": results });
    if !parent_titles.is_empty() {
        out["parent_titles"] = Value::Object(parent_titles);
    }
    if out["results"].as_array().is_some_and(Vec::is_empty) {
        out["note"] = json!(
            "No title contains all these words. Use fewer or more general technical words, \
            try word stems with '*' (e.g. 'redundan*'), or widen 'within'."
        );
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    /// A tiny but realistic title list (2026.08 wording) for tests.
    pub const SAMPLE_G: &str = "G\t\tPHYSICS\r\n\
G06\t\tCOMPUTING OR CALCULATING; COUNTING\r\n\
G06F\t\tELECTRIC DIGITAL DATA PROCESSING\r\n\
G06F11/00\t0\tError detection; Error correction; Monitoring\r\n\
G06F11/07\t1\tResponding to the occurrence of a fault, e.g. fault tolerance\r\n\
G06F11/0703\t2\t{Error or fault processing not based on redundancy}\r\n\
G06F11/0706\t3\t{the processing taking place on a specific hardware platform or in a specific software environment}\r\n\
G06F11/0709\t4\t{in a distributed system consisting of a plurality of standalone computer nodes, e.g. clusters, client-server systems}\r\n\
G06F11/0766\t3\t{Error or fault reporting or storing}\r\n\
G06F11/0784\t4\t{Routing of error reports, e.g. with a specific transmission path or data flow}\r\n\
G06F11/16\t1\tError detection or correction of the data by redundancy in hardware\r\n\
G06F11/1629\t2\t{Error detection by comparing the output of redundant processing systems}\r\n\
G06F11/22\t1\tDetection or location of defective computer hardware by testing during standby operation or during idle time\r\n\
G06F11/2294\t2\t{by remote test}\r\n\
G06F2201/00\t0\tIndexing scheme relating to error detection, to error correction, and to monitoring\r\n\
G06F2201/805\t1\tReal-time\r\n";

    pub const SAMPLE_H: &str = "H\t\tELECTRICITY\r\n\
H02\t\tGENERATION; CONVERSION OR DISTRIBUTION OF ELECTRIC POWER\r\n\
H02J\t\tCIRCUIT ARRANGEMENTS OR SYSTEMS FOR SUPPLYING OR DISTRIBUTING ELECTRIC POWER\r\n\
H02J3/00\t0\tCircuit arrangements for ac mains or ac distribution networks\r\n\
H02J3/001\t1\t{Arrangements for handling faults or abnormalities, e.g. emergencies or contingencies}\r\n";

    pub fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in files {
            w.start_file(*name, opts).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    pub fn sample_zip() -> Vec<u8> {
        make_zip(&[
            ("cpc-section-G_20260801.txt", SAMPLE_G),
            ("cpc-section-H_20260801.txt", SAMPLE_H),
        ])
    }

    pub fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "anteria-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{tag}.db"))
    }

    #[test]
    fn parses_lines_and_levels() {
        let mut out = Vec::new();
        parse_lines(SAMPLE_G, 'G', &mut out).unwrap();
        assert_eq!(out.len(), 16);
        assert_eq!(out[0], Entry { symbol: "G".into(), rank: 0, title: "PHYSICS".into() });
        assert_eq!(out[2].rank, 2);
        assert_eq!(out[3].rank, 3);
        assert_eq!(out[7], Entry {
            symbol: "G06F11/0709".into(),
            rank: 7,
            title: "in a distributed system consisting of a plurality of standalone computer nodes, e.g. clusters, client-server systems".into()
        });
        for (bad, why) in [
            ("G06F11/00\t0\n", "3 tab-separated"),
            ("H01M\t\tBATTERIES\n", "section G"),
            ("G06F11/00\tx\tTitle\n", "level 'x'"),
            ("G06F1\t\tTitle\n", "no level"),
            ("G06F11/00\t0\t{}\n", "empty"),
        ] {
            let err = parse_lines(bad, 'G', &mut Vec::new()).unwrap_err().to_string();
            assert!(err.contains(why), "{bad:?}: {err}");
        }
    }

    #[test]
    fn builds_safe_fts_queries() {
        assert_eq!(fts_query("remote test").unwrap(), r#""remote" AND "test""#);
        assert_eq!(
            fts_query("redundan* \"error report\"").unwrap(),
            r#""redundan"* AND "error report""#
        );
        assert_eq!(fts_query("real-time fault").unwrap(), r#""real time" AND "fault""#);
        assert_eq!(
            fts_query("NOT fault OR NEAR(x)").unwrap(),
            r#""NOT" AND "fault" AND "OR" AND "NEAR x""#
        );
        assert_eq!(fts_query("it's \"unclosed").unwrap(), r#""it s" AND "unclosed""#);
        assert!(fts_query("  *** \"\" ").is_err());
        assert!(fts_query(&"a ".repeat(13)).is_err());
    }

    #[test]
    fn reads_archives_strictly() {
        let (version, entries) = read_title_zip(&sample_zip()).unwrap();
        assert_eq!((version.as_str(), entries.len()), ("2026.08", 21));
        assert_eq!(entries[0].symbol, "G", "sections are sorted");

        let cases: [(Vec<u8>, &str); 4] = [
            (b"not a zip".to_vec(), "not a ZIP"),
            (make_zip(&[("evil/../x.txt", "G\t\tPHYSICS\n")]), "unexpected file"),
            (
                make_zip(&[
                    ("cpc-section-G_20260801.txt", SAMPLE_G),
                    ("cpc-section-H_20260101.txt", SAMPLE_H),
                ]),
                "different releases",
            ),
            (make_zip(&[("cpc-section-H_20260801.txt", SAMPLE_G)]), "section H"),
        ];
        for (zip, why) in cases {
            let err = format!("{:#}", read_title_zip(&zip).unwrap_err());
            assert!(err.contains(why), "{why}: {err}");
        }
    }

    #[test]
    fn loads_and_searches() {
        let path = temp_path("titles");
        let index = TitleIndex::open(&path);
        assert!(index.status().is_none());
        assert!(matches!(index.search("fault", None, 10), Err(SearchError::NotLoaded)));
        assert!(index
            .load_zip(&sample_zip(), 1000)
            .unwrap_err()
            .to_string()
            .contains("only 21 entries"));

        let status = index.load_zip(&sample_zip(), 1).unwrap();
        assert_eq!((status.version.as_str(), status.entries), ("2026.08", 21));
        assert!(!path.with_extension("db.loading").exists());

        // A fragment title is found through its own words, with its parents for context.
        let r = index.search("remote test", None, 5).unwrap();
        assert_eq!(r["cpc_version"], "2026.08");
        assert_eq!(r["results"][0]["symbol"], "G06F11/2294");
        assert_eq!(r["results"][0]["kind"], "subgroup");
        // The whole path from the subclass, each parent's title once, and the fragment completed.
        assert_eq!(r["results"][0]["path"], json!(["G06F", "G06F11/00", "G06F11/22"]));
        assert_eq!(r["results"][0]["title"], "by remote test");
        assert_eq!(
            r["results"][0]["full_title"],
            "Detection or location of defective computer hardware by testing during standby operation or \
             during idle time > by remote test"
        );
        assert_eq!(r["parent_titles"]["G06F"], "Electric digital data processing");
        assert!(r["parent_titles"].get("G06").is_none(), "no sections or classes");

        // Ancestor titles count too: "fault" is only in the parents of G06F11/0709.
        let r = index.search("fault distributed", Some("g06f"), 5).unwrap();
        assert_eq!(r["results"][0]["symbol"], "G06F11/0709");
        // Fragments are completed up to the first title that reads on its own.
        assert_eq!(
            r["results"][0]["full_title"],
            "Error or fault processing not based on redundancy > the processing taking place on a specific \
             hardware platform or in a specific software environment > in a distributed system consisting of a \
             plurality of standalone computer nodes, e.g. clusters, client-server systems"
        );
        assert_eq!(
            r["results"][0]["path"],
            json!(["G06F", "G06F11/00", "G06F11/07", "G06F11/0703", "G06F11/0706"])
        );
        // A title that reads on its own gets no full_title.
        let r = index.search("redundant comparing", None, 5).unwrap();
        assert!(r["results"][0].get("full_title").is_none());
        // Without `within`, the power-grid group also matches.
        let all = index.search("fault distribut*", None, 10).unwrap();
        assert!(all["results"].as_array().unwrap().iter().any(|x| x["symbol"] == "H02J3/001"));

        // Stemming: "redundant" matches "redundancy".
        let r = index.search("redundant comparing", None, 5).unwrap();
        assert_eq!(r["results"][0]["symbol"], "G06F11/1629");
        assert_eq!(
            index.search("\"real time\"", None, 5).unwrap()["results"][0]["symbol"],
            "G06F2201/805"
        );

        let none = index.search("quantum teleportation", None, 5).unwrap();
        assert!(none["results"].as_array().unwrap().is_empty() && none["note"].is_string());
        assert!(matches!(index.search("x", Some("G06F%"), 5), Err(SearchError::BadQuery(_))));

        let d =
            index.describe(["G06F11/2294", "G06F11/16", "H02J", "A61K39/46", "G06F11/16"]).unwrap();
        assert_eq!(d.len(), 4);
        assert!(d["G06F11/2294"].as_str().unwrap().ends_with("> by remote test"));
        assert_eq!(
            d["G06F11/16"],
            "Error detection or correction of the data by redundancy in hardware"
        );
        assert_eq!(d["A61K39/46"], Value::Null);

        assert_eq!(index.contains("G06F11/0709"), Some(true));
        assert_eq!(index.contains("A61K39/46"), Some(false));
        // Reopening finds the stored index.
        drop(index);
        assert_eq!(TitleIndex::open(&path).status().unwrap().entries, 21);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn failed_load_keeps_the_previous_index() {
        let path = temp_path("keep");
        let index = TitleIndex::open(&path);
        index.load_zip(&sample_zip(), 1).unwrap();
        assert!(index.load_zip(b"garbage", 1).is_err());
        assert_eq!(index.status().unwrap().entries, 21);
        // A built index that cannot be moved into place leaves the current one in use.
        assert!(index.install(&path.with_extension("db.missing")).is_err());
        assert_eq!(index.status().unwrap().entries, 21);
        assert_eq!(
            index.search("remote test", None, 1).unwrap()["results"][0]["symbol"],
            "G06F11/2294"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
