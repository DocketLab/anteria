//! US full text from the USPTO Open Data Portal (ODP), for `published_fulltext`.
//!
//! OPS has no full text for US documents. The ODP serves the XML of each US grant and pre-grant
//! publication (ICE DTD, the format of the USPTO's bulk products), with the claims, description
//! and abstract. Reading one takes two requests:
//!
//! 1. A search for the application, on `applicationMetaData.patentNumber:<n>` (a grant) or
//!    `applicationMetaData.earliestPublicationNumber:US<n>A*` (a publication). The record links
//!    to the XML in `grantDocumentMetaData.fileLocationURI` and
//!    `pgpubDocumentMetaData.fileLocationURI`; when a search hit lacks them,
//!    `/applications/{n}/associated-documents` gives them.
//! 2. The XML file. Its address on `api.uspto.gov` answers with a redirect to the file itself.
//!    The key is sent to `api.uspto.gov` only: the redirect is followed here, without the key.
//!
//! The key (header `X-API-Key`) comes from data.uspto.gov, which needs a USPTO.gov account
//! verified with ID.me and a completed profile. Without a key nothing is sent, and
//! `published_fulltext` works as before (OPS, then `from_family`).
//!
//! **Not checked against the live API**: written without a key, from the swagger and the
//! recorded answers of the MIT-licensed Go client patent-dev/uspto-odp (its grant XML is in
//! `fixtures/uspto/`). Check it with a real key before relying on it.

use crate::tools::{bad, Args, Fitter, ToolError, ToolOutput};
use quick_xml::events::Event;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// The Open Data Portal's API.
pub const BASE: &str = "https://api.uspto.gov";
/// Parsed documents kept: a publication's text never changes.
const CACHE_MAX: usize = 100;
/// The ODP allows 60 requests a minute (docs.patentclient.com; not confirmed by the USPTO).
const GAP: Duration = Duration::from_millis(1000);

/// A US publication number as the ODP stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsNumber {
    /// A grant: `patentNumber` without leading zeros, with its series letters ("11646472",
    /// "D987654", "RE48500"), and the kind code asked for, if any.
    Grant(String, Option<String>),
    /// A pre-grant publication: year and 7-digit serial ("20210210819"), with its kind code.
    Publication(String, Option<String>),
}

impl UsNumber {
    /// Reads `US11646472B2`, `US.11646472.B2`, `US 11,646,472 B2`, `US2021210819A1` (epodoc,
    /// serial without its leading zero), `US20210210819A1` or `US.2021210819.A1`. None for a number
    /// of another office or a shape not recognised.
    pub fn parse(n: &str) -> Option<UsNumber> {
        let n: String = n
            .trim()
            .to_uppercase()
            .chars()
            .filter(|c| !matches!(c, '.' | ',' | ' ' | '/' | '-'))
            .collect();
        let rest = n.strip_prefix("US")?;
        let series_len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let (series, rest) = rest.split_at(series_len);
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (digits, kind) = rest.split_at(digits_len);
        if digits.is_empty() {
            return None;
        }
        let kind_ok = |k: &str| {
            let b = k.as_bytes();
            matches!(b.len(), 1 | 2)
                && b[0].is_ascii_alphabetic()
                && (b.len() == 1 || b[1].is_ascii_digit())
        };
        if !kind.is_empty() && !kind_ok(kind) {
            return None;
        }
        let kind = (!kind.is_empty()).then(|| kind.to_string());
        let year_like =
            digits.len() >= 10 && (digits.starts_with("19") || digits.starts_with("20"));
        let is_pub = series.is_empty()
            && match kind.as_deref() {
                Some(k) => k.starts_with('A') && year_like,
                None => year_like,
            };
        if is_pub {
            // `digits` is ASCII and at least 10 long (`year_like`), so slicing at 4 is safe.
            let serial = digits[4..].trim_start_matches('0');
            if serial.len() > 7 {
                return None;
            }
            return Some(UsNumber::Publication(format!("{}{serial:0>7}", &digits[..4]), kind));
        }
        if !matches!(series, "" | "D" | "RE" | "PP" | "H" | "T") || digits.len() > 8 {
            return None;
        }
        // A kind starting with A on a short number is an old publication OPS knows, not a grant.
        if kind.as_deref().is_some_and(|k| k.starts_with('A')) {
            return None;
        }
        let d = digits.trim_start_matches('0');
        Some(UsNumber::Grant(format!("{series}{}", if d.is_empty() { "0" } else { d }), kind))
    }

    /// The ODP search query that finds the application.
    fn query(&self) -> String {
        match self {
            UsNumber::Grant(n, _) => format!("applicationMetaData.patentNumber:{n}"),
            // The earliest publication of an application is usually A1, so any kind is searched.
            UsNumber::Publication(n, _) => {
                format!("applicationMetaData.earliestPublicationNumber:US{n}A*")
            }
        }
    }

    /// The number as the cache knows it, e.g. `US10000000` or `US20210210819`.
    fn key(&self) -> String {
        match self {
            UsNumber::Grant(n, _) => format!("US{n}"),
            UsNumber::Publication(n, _) => format!("US{n}"),
        }
    }
}

/// The text of one US document, parsed from its XML.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doc {
    /// docdb style, e.g. "US.10000000.B2".
    pub publication: String,
    /// The title, when the XML has one.
    pub title: Option<String>,
    /// The abstract's paragraphs.
    pub abstract_: Vec<String>,
    /// One line per `claim-text` (a claim's preamble and each of its elements), as OPS gives
    /// claims.
    pub claims: Vec<String>,
    /// One item per heading or paragraph; a table row is one item, cells joined with " | ".
    pub description: Vec<String>,
}

/// The part of the document the parser is in.
#[derive(PartialEq, Clone, Copy)]
enum Part {
    /// Outside the abstract, claims and description.
    None,
    /// In `<abstract>`.
    Abstract,
    /// In `<claims>`.
    Claims,
    /// In `<description>`.
    Description,
}

/// Whitespace runs made one space, ends trimmed.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parses a `us-patent-grant` or `us-patent-application` document.
pub fn parse(xml: &[u8]) -> Result<Doc, String> {
    let xml = String::from_utf8_lossy(xml);
    let mut r = quick_xml::Reader::from_str(&xml);
    // A bare `&` is text, not a reason to lose the document.
    r.config_mut().allow_dangling_amp = true;
    let mut doc = Doc::default();
    let mut root_seen = false;
    let mut part = Part::None;
    let mut path: Vec<String> = vec![];
    // The text gathered for the current line, and the cells of the current table row.
    let mut buf = String::new();
    let mut cells: Vec<String> = vec![];
    let mut cell: Option<String> = None;
    // Depth of nested elements whose text is skipped (maths, the bibliographic data but the
    // number and title).
    let mut skip = 0usize;
    let mut pub_ref: Vec<String> = vec![];
    let mut title = String::new();
    let mut in_title = false;
    let mut in_pub_ref = false;
    let mut item: Option<String> = None;

    fn flush(buf: &mut String, out: &mut Vec<String>) {
        let s = squash(buf);
        if !s.is_empty() {
            out.push(s);
        }
        buf.clear();
    }
    fn out(doc: &mut Doc, part: Part) -> Option<&mut Vec<String>> {
        match part {
            Part::Abstract => Some(&mut doc.abstract_),
            Part::Claims => Some(&mut doc.claims),
            Part::Description => Some(&mut doc.description),
            Part::None => None,
        }
    }

    loop {
        let ev = r.read_event().map_err(|e| {
            format!("the XML could not be read at byte {}: {e}", r.buffer_position())
        })?;
        match ev {
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                if !root_seen {
                    if name != "us-patent-grant" && name != "us-patent-application" {
                        return Err(format!(
                            "not a US grant or application document (root '{name}')"
                        ));
                    }
                    root_seen = true;
                }
                if skip > 0 {
                    skip += 1;
                    path.push(name);
                    continue;
                }
                match name.as_str() {
                    "abstract" => part = Part::Abstract,
                    "claims" => part = Part::Claims,
                    "description" => part = Part::Description,
                    "publication-reference" if part == Part::None && pub_ref.is_empty() => {
                        in_pub_ref = true
                    }
                    "country" | "doc-number" | "kind" if in_pub_ref => item = Some(name.clone()),
                    "invention-title" if part == Part::None => in_title = true,
                    "maths" if part != Part::None => {
                        buf.push_str(" [formula] ");
                        skip = 1;
                    }
                    "claim-text" if part == Part::Claims => {
                        if let Some(o) = out(&mut doc, part) {
                            flush(&mut buf, o);
                        }
                    }
                    "p" | "heading" if part != Part::None && cell.is_none() => {
                        if let Some(o) = out(&mut doc, part) {
                            flush(&mut buf, o);
                        }
                    }
                    "row" if part != Part::None => {
                        // A table inside a paragraph: the text before it is a line of its own.
                        if let Some(o) = out(&mut doc, part) {
                            flush(&mut buf, o);
                        }
                        cells.clear();
                    }
                    "entry" if part != Part::None => cell = Some(String::new()),
                    _ => {}
                }
                path.push(name);
            }
            Event::End(_) => {
                let name = path.pop().unwrap_or_default();
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                match name.as_str() {
                    "abstract" | "claims" | "description" => {
                        if let Some(o) = out(&mut doc, part) {
                            flush(&mut buf, o);
                        }
                        part = Part::None;
                    }
                    "publication-reference" if in_pub_ref => in_pub_ref = false,
                    "country" | "doc-number" | "kind" => item = None,
                    "invention-title" => in_title = false,
                    "claim-text" | "p" | "heading" if cell.is_none() => {
                        if let Some(o) = out(&mut doc, part) {
                            flush(&mut buf, o);
                        }
                    }
                    "entry" => {
                        if let Some(c) = cell.take() {
                            cells.push(squash(&c));
                        }
                    }
                    "row" => {
                        let line = cells
                            .iter()
                            .filter(|c| !c.is_empty())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" | ");
                        if let (Some(o), false) = (out(&mut doc, part), line.is_empty()) {
                            o.push(line);
                        }
                        cells.clear();
                    }
                    _ => {}
                }
            }
            Event::Empty(e) if skip == 0 && part != Part::None => {
                if e.name().as_ref() == "br" {
                    match cell.as_mut() {
                        Some(c) => c.push(' '),
                        None => buf.push(' '),
                    }
                }
            }
            Event::Eof => break,
            ev if skip == 0 => {
                let s = match (crate::xml::text(&ev), &ev) {
                    (Some(Ok(s)), _) => s,
                    // An entity only the document type defines: kept as written.
                    (Some(Err(_)), Event::GeneralRef(r)) => format!("&{};", &**r).into(),
                    _ => continue,
                };
                if in_pub_ref && item.is_some() {
                    pub_ref.push(s.trim().to_string());
                } else if in_title {
                    title.push_str(&s);
                } else if part != Part::None {
                    match cell.as_mut() {
                        Some(c) => c.push_str(&s),
                        None => buf.push_str(&s),
                    }
                }
            }
            _ => {}
        }
    }
    if !root_seen {
        return Err("the answer is not an XML document".into());
    }
    doc.publication = pub_ref.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(".");
    let title = squash(&title);
    doc.title = (!title.is_empty()).then_some(title);
    Ok(doc)
}

/// Where the record links to the XML of a grant and of a publication.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    /// The application number, e.g. "16123456".
    pub application: String,
    /// The invention title.
    pub title: Option<String>,
    /// The patent number, for a granted application.
    pub patent_number: Option<String>,
    /// e.g. "US20210210819A1".
    pub earliest_publication: Option<String>,
    /// Address of the grant XML, when there is one.
    pub grant_xml: Option<String>,
    /// Address of the pre-grant publication XML, when there is one.
    pub pgpub_xml: Option<String>,
}

impl Record {
    /// The record of one search hit or file wrapper; `None` without an application number.
    fn from_json(w: &Value) -> Option<Record> {
        let st = |p: &str| {
            w.pointer(p).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
        };
        Some(Record {
            application: st("/applicationNumberText")?,
            title: st("/applicationMetaData/inventionTitle"),
            patent_number: st("/applicationMetaData/patentNumber"),
            earliest_publication: st("/applicationMetaData/earliestPublicationNumber"),
            grant_xml: st("/grantDocumentMetaData/fileLocationURI"),
            pgpub_xml: st("/pgpubDocumentMetaData/fileLocationURI"),
        })
    }

    /// Fills the XML links from an `associated-documents` answer.
    fn absorb(&mut self, v: &Value) {
        let Some(w) = v.pointer("/patentFileWrapperDataBag/0") else { return };
        if let Some(o) = Record::from_json(&json!({"applicationNumberText": self.application,
            "grantDocumentMetaData": w.get("grantDocumentMetaData"), "pgpubDocumentMetaData": w.get("pgpubDocumentMetaData")}))
        {
            self.grant_xml = self.grant_xml.take().or(o.grant_xml);
            self.pgpub_xml = self.pgpub_xml.take().or(o.pgpub_xml);
        }
    }
}

/// "US20210210819A1" in docdb style, "US.20210210819.A1".
fn docdb(n: &str) -> String {
    let rest = n.strip_prefix("US").unwrap_or(n);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (d, k) = rest.split_at(digits);
    if k.is_empty() {
        format!("US.{d}")
    } else {
        format!("US.{d}.{k}")
    }
}

/// The USPTO client: the key, the pacing and a cache of parsed documents.
pub struct Uspto {
    /// For the API calls, which carry the key.
    http: reqwest::Client,
    /// For the XML: its address answers with a redirect, followed here without the key.
    no_redirect: reqwest::Client,
    /// The API base URL (replaced in tests).
    base: String,
    /// The ODP key from the Services page, if any.
    key: RwLock<Option<String>>,
    /// Parsed documents by number and document address (`UsNumber::key`, a newline, the XML URI);
    /// emptied when full.
    cache: Mutex<HashMap<String, Doc>>,
    /// When the next request may be sent (see [`GAP`]).
    next: tokio::sync::Mutex<Instant>,
    /// The time between two requests.
    gap: Duration,
}

impl Uspto {
    /// A client without a key. Builds the second HTTP client, which does not follow redirects.
    pub fn new(http: reqwest::Client, base: String) -> anyhow::Result<Self> {
        let no_redirect = reqwest::Client::builder()
            .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Uspto {
            http,
            no_redirect,
            base,
            key: RwLock::default(),
            cache: Mutex::default(),
            next: tokio::sync::Mutex::new(Instant::now()),
            gap: GAP,
        })
    }

    /// Replace the key (`None` removes it).
    pub fn set_key(&self, key: Option<String>) {
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = key;
    }

    /// Whether a key is set.
    pub fn has_key(&self) -> bool {
        self.key.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// The key, if set.
    fn key(&self) -> Option<String> {
        self.key.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    fn unpaced(mut self) -> Self {
        self.gap = Duration::ZERO;
        self
    }

    /// Wait until a request may be sent, and book the next slot.
    async fn pace(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + self.gap;
    }

    /// The failure for an error answer, with the USPTO's own message when it gives one.
    fn failure(status: u16, body: &str) -> Failure {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let detail = ["/detailedMessage", "/errorDetails", "/message", "/error"]
            .iter()
            .find_map(|p| v.pointer(p).and_then(Value::as_str))
            .map(|d| format!(": {}", d.chars().take(200).collect::<String>().trim_end_matches('.')))
            .unwrap_or_default();
        match status {
            404 => Failure::NotFound,
            401 | 403 => Failure::Other(format!(
                "the USPTO refused the key, HTTP {status}{detail}. Keys unused for 90 days are deleted, and keys of \
                 accounts without a completed profile were deactivated on 2026-10-08"
            )),
            429 => Failure::Other(format!("the USPTO refused the request (rate limit), HTTP 429{detail}")),
            _ => Failure::Other(format!("the USPTO answered with an error, HTTP {status}{detail}")),
        }
    }

    /// One JSON request to the ODP with the key.
    async fn api(&self, key: &str, req: reqwest::RequestBuilder) -> Result<Value, Failure> {
        self.pace().await;
        let resp = req
            .header("X-API-Key", key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| Failure::Other(unreachable(e)))?;
        let status = resp.status().as_u16();
        let body = crate::http::text(crate::tools::USPTO.name, resp, crate::http::API_MAX)
            .await
            .map_err(|e| Failure::Other(format!("the USPTO's {e}")))?;
        if !(200..300).contains(&status) {
            return Err(Uspto::failure(status, &body));
        }
        serde_json::from_str(&body)
            .map_err(|_| Failure::Other("the USPTO answered something that is not JSON".into()))
    }

    /// The first application matching the ODP query `q`, `None` when nothing matches.
    async fn search(&self, key: &str, q: &str) -> Result<Option<Record>, Failure> {
        let body = json!({ "q": q, "pagination": { "offset": 0, "limit": 1 } });
        let req =
            self.http.post(format!("{}/api/v1/patent/applications/search", self.base)).json(&body);
        match self.api(key, req).await {
            Ok(v) => Ok(v.pointer("/patentFileWrapperDataBag/0").and_then(Record::from_json)),
            Err(Failure::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The application record of `n`, with its XML links.
    async fn record(&self, key: &str, n: &UsNumber) -> Result<Option<Record>, Failure> {
        let Some(mut rec) = self.search(key, &n.query()).await? else { return Ok(None) };
        if rec.grant_xml.is_none() && rec.pgpub_xml.is_none() {
            let app: String = rec.application.chars().filter(char::is_ascii_alphanumeric).collect();
            let req = self.http.get(format!(
                "{}/api/v1/patent/applications/{app}/associated-documents",
                self.base
            ));
            match self.api(key, req).await {
                Ok(v) => rec.absorb(&v),
                Err(Failure::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(rec))
    }

    /// The XML at `uri`, which must be on the ODP's own host (the key goes nowhere else).
    async fn xml(&self, key: &str, uri: &str) -> Result<Vec<u8>, Failure> {
        let host = |u: &str| {
            reqwest::Url::parse(u).ok().map(|u| {
                (
                    u.scheme().to_string(),
                    u.host_str().map(str::to_string),
                    u.port_or_known_default(),
                )
            })
        };
        if host(uri).is_none() || host(uri) != host(&self.base) {
            return Err(Failure::Other(format!(
                "the record links to its XML on another host ({uri}); not followed"
            )));
        }
        self.pace().await;
        let resp = self
            .no_redirect
            .get(uri)
            .header("X-API-Key", key)
            .send()
            .await
            .map_err(|e| Failure::Other(unreachable(e)))?;
        let status = resp.status();
        let resp = if status.is_redirection() {
            let to = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| reqwest::Url::parse(uri).ok()?.join(l).ok())
                .ok_or_else(|| {
                    Failure::Other(
                        "the USPTO redirected the XML download without saying where".into(),
                    )
                })?;
            // Without the key: the file is on a storage host, not the API.
            self.no_redirect.get(to).send().await.map_err(|e| Failure::Other(unreachable(e)))?
        } else {
            resp
        };
        let status = resp.status().as_u16();
        let body = crate::http::bytes(crate::tools::USPTO.name, resp, crate::http::USPTO_MAX)
            .await
            .map_err(|e| Failure::Other(format!("the XML download failed: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(Uspto::failure(status, &String::from_utf8_lossy(&body)));
        }
        Ok(body.to_vec())
    }

    /// Check a key with a one-result search for US 10,000,000.
    pub async fn test_key(&self, key: &str) -> Result<String, String> {
        let r = self.search(key, &UsNumber::Grant("10000000".into(), None).query()).await;
        crate::health::record(
            crate::tools::USPTO.name,
            r.as_ref().map(|_| ()).map_err(|e| e.text()),
        );
        match r {
            Ok(Some(_)) => Ok("the test search for US 10,000,000 found it".into()),
            Ok(None) => {
                Err("the key was accepted, but the test search for US 10,000,000 found nothing"
                    .into())
            }
            Err(e) => Err(e.text().to_string()),
        }
    }

    /// The text of `n` and the record it came from.
    async fn document(&self, key: &str, n: &UsNumber) -> Result<(Doc, Record), Failure> {
        let rec = self.record(key, n).await?.ok_or(Failure::NotFound)?;
        let (uri, which) = match n {
            UsNumber::Grant(..) => (rec.grant_xml.clone(), "grant"),
            UsNumber::Publication(..) => (rec.pgpub_xml.clone(), "pre-grant publication"),
        };
        let Some(uri) = uri else {
            return Err(Failure::NoXml(format!(
                "The USPTO knows application {} but links no XML of its {which} (the ODP has publications from 2001 \
                 and grants from 1976 on, as full text).",
                rec.application
            )));
        };
        let cache_key = format!("{}\n{uri}", n.key());
        if let Some(d) =
            self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&cache_key).cloned()
        {
            return Ok((d, rec));
        }
        let xml = self.xml(key, &uri).await?;
        let doc = parse(&xml)
            .map_err(|e| Failure::Other(format!("the USPTO's XML could not be read: {e}")))?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(cache_key, doc.clone());
        Ok((doc, rec))
    }
}

/// Why the USPTO gave no document.
#[derive(Debug)]
enum Failure {
    /// No such application or publication.
    NotFound,
    /// The application exists, without the XML asked for.
    NoXml(String),
    /// Any other failure, with its text.
    Other(String),
}

impl Failure {
    /// The failure's text.
    fn text(&self) -> &str {
        match self {
            Failure::NotFound => "not found",
            Failure::NoXml(m) | Failure::Other(m) => m,
        }
    }
}

/// The text of a request that got no answer (without the URL, which can carry the query).
fn unreachable(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "the USPTO gave no answer in time".to_string()
    } else {
        format!("the USPTO could not be reached ({})", e.without_url())
    }
}

/// `published_fulltext` for a US number read from the USPTO: None when it does not apply (no
/// key, another office, not a publication number, or nothing found while `from_family` lets OPS
/// try the family).
pub async fn fulltext(
    u: &Uspto,
    a: &Args,
    fit: &Fitter<'_>,
) -> Result<Option<ToolOutput>, ToolError> {
    let Some(key) = u.key() else { return Ok(None) };
    if crate::tools::s(a, "reference_type")?.is_some_and(|t| t != "publication") {
        return Ok(None);
    }
    let Some(raw) = crate::tools::s(a, "number")? else { return Ok(None) };
    let Some(n) = UsNumber::parse(raw) else { return Ok(None) };
    let part = crate::tools::s(a, "part")?.unwrap_or("claims");
    if !matches!(part, "claims" | "description" | "inquiry") {
        return Err(bad("'part' must be one of description, claims, inquiry"));
    }
    let from_family = crate::tools::bool_arg(a, "from_family")?;
    let language = crate::tools::s(a, "language")?.map(str::to_lowercase);

    let r = if part == "inquiry" {
        u.record(&key, &n).await.and_then(|r| r.ok_or(Failure::NotFound)).map(|rec| (None, rec))
    } else {
        u.document(&key, &n).await.map(|(d, rec)| (Some(d), rec))
    };
    crate::health::record(
        crate::tools::USPTO.name,
        match &r {
            Ok(_) | Err(Failure::NotFound) | Err(Failure::NoXml(_)) => Ok(()),
            Err(Failure::Other(m)) => Err(m.as_str()),
        },
    );
    let (doc, rec) = match r {
        Ok(x) => x,
        Err(Failure::NotFound | Failure::NoXml(_)) if from_family => return Ok(None),
        Err(Failure::NotFound) => {
            return Err(ToolError::NotFound(format!(
                "The USPTO has no {} {raw}. Check the number, or set 'from_family' to read a family member's text \
                 from OPS.",
                match n {
                    UsNumber::Grant(..) => "grant",
                    UsNumber::Publication(..) =>
                        "pre-grant publication (as the earliest publication of an application)",
                }
            )))
        }
        Err(Failure::NoXml(m)) => {
            return Err(ToolError::NotFound(format!("{m} Set 'from_family' to read a family member's text from OPS.")))
        }
        Err(Failure::Other(m)) => return Err(ToolError::Unavailable(format!("USPTO Open Data Portal: {m}."))),
    };

    let mut out = Map::new();
    let Some(doc) = doc else {
        // Inquiry: which texts the record links to. The XML holds claims and description in English.
        let mut available = vec![];
        if rec.pgpub_xml.is_some() {
            let p = rec
                .earliest_publication
                .as_deref()
                .map(docdb)
                .unwrap_or_else(|| "pre-grant publication".into());
            available.push(json!({"publication": p, "claims": ["en"], "description": ["en"]}));
        }
        if rec.grant_xml.is_some() {
            let p = rec
                .patent_number
                .as_deref()
                .map(|n| format!("US.{n}"))
                .unwrap_or_else(|| "grant".into());
            available.push(json!({"publication": p, "claims": ["en"], "description": ["en"]}));
        }
        out.insert("number".into(), json!(raw));
        out.insert("application".into(), json!(rec.application));
        out.insert("available".into(), json!(available));
        out.insert("source".into(), json!("USPTO Open Data Portal"));
        return Ok(Some(ToolOutput::text(fit.json(Value::Object(out)), 0)));
    };

    out.insert("publication".into(), json!(doc.publication));
    if let Some(t) = &doc.title {
        out.insert("title".into(), json!(t));
    }
    out.insert("application".into(), json!(rec.application));
    let asked_kind = match &n {
        UsNumber::Grant(_, k) | UsNumber::Publication(_, k) => k.clone(),
    };
    if let Some(k) = asked_kind {
        if !doc.publication.ends_with(&format!(".{k}")) {
            out.insert(
                "kind_note".into(),
                json!(format!("asked for kind {k}; this is the text of {}", doc.publication)),
            );
        }
    }
    let lines = if part == "claims" { &doc.claims } else { &doc.description };
    out.insert(part.into(), json!({ "en": lines }));
    if language.as_deref().is_some_and(|l| l != "en") {
        out.insert(
            "language_note".into(),
            json!(format!(
                "not available in '{}': all the languages it has are given",
                language.unwrap_or_default()
            )),
        );
    }
    out.insert("source".into(), json!("USPTO Open Data Portal"));
    Ok(Some(ToolOutput::text(fit.json(Value::Object(out)), 0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/fixtures/uspto/{name}", env!("CARGO_MANIFEST_DIR")))
            .expect("fixture")
    }

    #[test]
    fn reads_us_numbers() {
        let g = |n: &str, k: Option<&str>| Some(UsNumber::Grant(n.into(), k.map(str::to_string)));
        let p =
            |n: &str, k: Option<&str>| Some(UsNumber::Publication(n.into(), k.map(str::to_string)));
        assert_eq!(UsNumber::parse("US11646472B2"), g("11646472", Some("B2")));
        assert_eq!(UsNumber::parse("US.11646472.B2"), g("11646472", Some("B2")));
        assert_eq!(UsNumber::parse("us 11,646,472 b2"), g("11646472", Some("B2")));
        assert_eq!(UsNumber::parse("US5123456"), g("5123456", None));
        assert_eq!(UsNumber::parse("US05123456A"), None);
        assert_eq!(UsNumber::parse("USD987654S"), g("D987654", Some("S")));
        assert_eq!(UsNumber::parse("USRE48500E"), g("RE48500", Some("E")));
        assert_eq!(UsNumber::parse("US2021210819A1"), p("20210210819", Some("A1")));
        assert_eq!(UsNumber::parse("US20210210819A1"), p("20210210819", Some("A1")));
        assert_eq!(UsNumber::parse("US.2021210819.A1"), p("20210210819", Some("A1")));
        assert_eq!(UsNumber::parse("US2021210819"), p("20210210819", None));
        assert_eq!(UsNumber::parse("EP3346425B1"), None);
        assert_eq!(UsNumber::parse("USX"), None);
        assert_eq!(UsNumber::parse("US11646472BB"), None);
        assert_eq!(
            UsNumber::parse("US2021210819A1").map(|n| n.query()).as_deref(),
            Some("applicationMetaData.earliestPublicationNumber:US20210210819A*")
        );
    }

    #[test]
    fn parses_a_grant() {
        let d = parse(&fixture("grant_us10000000b2.xml")).unwrap();
        assert_eq!(d.publication, "US.10000000.B2");
        assert_eq!(
            d.title.as_deref(),
            Some("Coherent LADAR using intra-pixel quadrature detection")
        );
        assert_eq!(d.abstract_.len(), 1);
        assert!(d.abstract_[0].starts_with("A frequency modulated (coherent) laser detection"));
        assert_eq!(d.claims[0], "1. A laser detection and ranging (LADAR) system, comprising:");
        assert!(d.claims[1].starts_with("a two-dimensional array of detector elements"));
        assert!(d.claims.iter().any(|c| c.starts_with("20. ")));
        assert_eq!(d.description[0], "TECHNICAL FIELD");
        assert!(d.description[1].starts_with("The present disclosure is directed"));
        // Character references, figure references and bold reference signs are kept as text.
        assert!(d.description.iter().any(|p| p.contains("M×N pixels")));
        assert!(d
            .description
            .iter()
            .any(|p| p.starts_with("FIG. 1A diagrammatically illustrates")));
        assert!(d.description.iter().any(|p| p.contains("[formula]")));
        assert!(!d.description.iter().any(|p| p.contains('\u{2061}')));
    }

    #[test]
    fn parses_tables_and_line_breaks() {
        let d = parse(&fixture("application_tables.xml")).unwrap();
        assert_eq!(d.publication, "US.20210000001.A1");
        assert_eq!(d.abstract_, vec!["A widget with a sprocket."]);
        assert_eq!(
            d.claims,
            vec![
                "1. A widget comprising:",
                "a sprocket; and",
                "a lever.",
                "2. The widget of claim 1, wherein the lever is steel."
            ]
        );
        assert_eq!(
            d.description,
            vec![
                "BACKGROUND",
                "Results are shown in Table 1:",
                "Sample | Load (N)",
                "A | 12",
                "B | 15 kN",
                "Line one line two."
            ]
        );
        assert!(parse(b"<other/>").is_err());
        assert!(parse(b"not xml").is_err());
    }

    #[test]
    fn reads_records() {
        let v: Value =
            serde_json::from_str(include_str!("../fixtures/uspto/search_publication.json"))
                .unwrap();
        let r = v.pointer("/patentFileWrapperDataBag/0").and_then(Record::from_json).unwrap();
        assert_eq!(r.application, "18597857");
        assert_eq!(r.earliest_publication.as_deref(), Some("US20240362478A1"));
        assert!(r.pgpub_xml.as_deref().unwrap().ends_with("18597857_20240362478.xml"));
        assert_eq!(r.grant_xml, None);
        assert_eq!(docdb("US20240362478A1"), "US.20240362478.A1");
        let mut r = Record { application: "17248024".into(), ..Default::default() };
        r.absorb(
            &serde_json::from_str(include_str!("../fixtures/uspto/associated_documents.json"))
                .unwrap(),
        );
        assert!(r.grant_xml.as_deref().unwrap().ends_with("17248024_11646472.xml"));
        assert!(r.pgpub_xml.as_deref().unwrap().ends_with("17248024_20210210819.xml"));
    }

    mod live {
        use super::*;
        use axum::{
            body::Bytes,
            extract::{Path, State},
            http::{HeaderMap, StatusCode},
            response::{IntoResponse, Redirect, Response},
            routing::{get, post},
            Json, Router,
        };
        use std::sync::Arc;

        #[derive(Default)]
        struct Seen {
            /// (path, key sent)
            requests: Mutex<Vec<(String, Option<String>)>>,
        }

        /// Records the request; true when it came with the good key.
        fn note(s: &Seen, p: &str, h: &HeaderMap) -> bool {
            let k = h.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::to_string);
            s.requests.lock().unwrap().push((p.to_string(), k.clone()));
            k.as_deref() == Some("good")
        }

        async fn mock() -> (String, Arc<Seen>) {
            let seen = Arc::new(Seen::default());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let b = base.clone();
            let app = Router::new()
                .route(
                    "/api/v1/patent/applications/search",
                    post(move |State(s): State<Arc<Seen>>, h: HeaderMap, body: Bytes| {
                        let b = b.clone();
                        async move {
                            if !note(&s, "search", &h) {
                                return (StatusCode::UNAUTHORIZED, Json(json!({"message": "Unauthorized"}))).into_response();
                            }
                            let q: Value = serde_json::from_slice(&body).unwrap();
                            match q["q"].as_str().unwrap() {
                                "applicationMetaData.patentNumber:10000000" => Json(json!({"count": 1, "patentFileWrapperDataBag": [{
                                    "applicationNumberText": "14643719",
                                    "applicationMetaData": {"patentNumber": "10000000", "inventionTitle": "Coherent LADAR"},
                                    "grantDocumentMetaData": {"fileLocationURI": format!("{b}/api/v1/datasets/products/files/PTGRXML-SPLT/2018/ipg180619/14643719_10000000.xml")}
                                }]})).into_response(),
                                // A hit without the links: they come from associated-documents.
                                "applicationMetaData.earliestPublicationNumber:US20210000001A*" => Json(json!({"count": 1, "patentFileWrapperDataBag": [{
                                    "applicationNumberText": "17000001",
                                    "applicationMetaData": {"earliestPublicationNumber": "US20210000001A1"}
                                }]})).into_response(),
                                _ => (StatusCode::NOT_FOUND, Json(json!({"code": "404", "detailedMessage": "No matching records found"}))).into_response(),
                            }
                        }
                    }),
                )
                .route(
                    "/api/v1/patent/applications/{app}/associated-documents",
                    get({
                        let b = base.clone();
                        move |State(s): State<Arc<Seen>>, Path(app): Path<String>, h: HeaderMap| {
                            let b = b.clone();
                            async move {
                                note(&s, "associated", &h);
                                Json(json!({"count": 1, "patentFileWrapperDataBag": [{"applicationNumberText": app,
                                    "pgpubDocumentMetaData": {"fileLocationURI": format!("{b}/api/v1/datasets/products/files/APPXML-SPLT/2021/x/{app}.xml")}}]}))
                            }
                        }
                    }),
                )
                .route(
                    "/api/v1/datasets/products/files/{product}/{year}/{week}/{file}",
                    get(|State(s): State<Arc<Seen>>, Path((p, _, _, f)): Path<(String, String, String, String)>, h: HeaderMap| async move {
                        note(&s, "file", &h);
                        Redirect::to(&format!("/storage/{p}/{f}")).into_response()
                    }),
                )
                .route(
                    "/storage/{product}/{file}",
                    get(|State(s): State<Arc<Seen>>, Path((p, _)): Path<(String, String)>, h: HeaderMap| async move {
                        note(&s, "storage", &h);
                        let f = if p.starts_with("PTGR") { "grant_us10000000b2.xml" } else { "application_tables.xml" };
                        let r: Response = fixture(f).into_response();
                        r
                    }),
                )
                .with_state(seen.clone());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (base, seen)
        }

        fn args(v: Value) -> Args {
            v.as_object().unwrap().clone()
        }

        /// The result as JSON, or the error as "<kind>: <message>".
        async fn call(u: &Uspto, a: Value) -> Result<Option<Value>, String> {
            let results = crate::cache::ResultCache::new(1 << 20, Duration::from_secs(900));
            let fit = Fitter { max: 1_000_000, cache: &results, user_id: 1 };
            match fulltext(u, &args(a), &fit).await {
                Ok(o) => Ok(o.map(|o| {
                    serde_json::from_str(o.content[0]["text"].as_str().unwrap()).unwrap()
                })),
                Err(ToolError::NotFound(m)) => Err(format!("not found: {m}")),
                Err(ToolError::Unavailable(m)) => Err(format!("unavailable: {m}")),
                Err(e) => Err(format!("other: {e}")),
            }
        }

        #[tokio::test]
        async fn reads_us_text_with_a_key_only() {
            let (base, seen) = mock().await;
            let u = Uspto::new(reqwest::Client::new(), base).unwrap().unpaced();
            // Without a key nothing is sent and OPS keeps the call.
            assert!(call(&u, json!({"number": "US10000000B2"})).await.unwrap().is_none());
            assert!(seen.requests.lock().unwrap().is_empty());

            u.set_key(Some("good".into()));
            // Another office, or an application number: OPS keeps the call.
            assert!(call(&u, json!({"number": "EP1000000B1"})).await.unwrap().is_none());
            assert!(call(&u, json!({"number": "US10000000", "reference_type": "application"}))
                .await
                .unwrap()
                .is_none());

            let v = call(&u, json!({"number": "US.10000000.B2", "format": "docdb"}))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(v["publication"], "US.10000000.B2");
            assert_eq!(v["application"], "14643719");
            assert_eq!(v["source"], "USPTO Open Data Portal");
            assert_eq!(
                v["claims"]["en"][0],
                "1. A laser detection and ranging (LADAR) system, comprising:"
            );
            // The key went to the API, and not to the storage host the file redirected to.
            let reqs: Vec<_> = seen.requests.lock().unwrap().drain(..).collect();
            assert_eq!(
                reqs,
                vec![
                    ("search".into(), Some("good".into())),
                    ("file".into(), Some("good".into())),
                    ("storage".into(), None)
                ]
            );
            // Cached: only the search is sent again.
            let v = call(
                &u,
                json!({"number": "US10000000B2", "part": "description", "language": "de"}),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(v["description"]["en"][0], "TECHNICAL FIELD");
            assert!(v["language_note"].is_string());
            assert_eq!(seen.requests.lock().unwrap().drain(..).count(), 1);

            let v = call(&u, json!({"number": "US2021000001A1"})).await.unwrap().unwrap();
            assert_eq!(v["publication"], "US.20210000001.A1");
            assert_eq!(v["claims"]["en"][1], "a sprocket; and");
            let v = call(&u, json!({"number": "US2021000001", "part": "inquiry"}))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(v["available"][0]["publication"], "US.20210000001.A1");

            // Not found: an error, unless OPS may try the family.
            let e = call(&u, json!({"number": "US9999999B2"})).await.unwrap_err();
            assert!(e.starts_with("not found:") && e.contains("from_family"), "{e}");
            assert!(call(&u, json!({"number": "US9999999B2", "from_family": true}))
                .await
                .unwrap()
                .is_none());

            u.set_key(Some("bad".into()));
            let e = call(&u, json!({"number": "US5000000B2"})).await.unwrap_err();
            assert!(e.starts_with("unavailable:") && e.contains("refused the key"), "{e}");
            assert!(u.test_key("bad").await.is_err());
            assert!(u.test_key("good").await.is_ok());
        }

        #[tokio::test]
        async fn sends_the_key_to_the_api_host_only() {
            let (base, _) = mock().await;
            let u = Uspto::new(reqwest::Client::new(), base).unwrap().unpaced();
            let e = u.xml("good", "https://elsewhere.example/file.xml").await.unwrap_err();
            assert!(e.text().contains("another host"));
        }
    }
}
