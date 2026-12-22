//! Reference guides served as MCP resources (`resources/list`, `resources/read`).
//!
//! The built-in guides are static Markdown compiled into the binary. Admins can add more in the
//! admin pages (stored in the `resources` table, see `db::CustomResource`); they are listed after
//! the built-in ones, under the same `anteria://guides/` prefix. Both are the same for every user: a
//! guide explains how to use the tools, it is not data a permission protects. The `read_guide`
//! tool serves the same texts to clients that do not let the model read resources.

use crate::db::{CustomResource, Db};
use serde_json::{json, Value};

/// A built-in guide, compiled into the binary.
pub struct Guide {
    /// Its resource URI, `anteria://guides/<name>`.
    pub uri: &'static str,
    /// The short name `read_guide` takes.
    pub name: &'static str,
    /// The title clients show.
    pub title: &'static str,
    /// What it covers, shown to the model to decide whether to read it.
    pub description: &'static str,
    /// The guide, in Markdown.
    pub text: &'static str,
}

/// The URI prefix of every guide, built-in or the admin's.
pub const PREFIX: &str = "anteria://guides/";
/// URI of the guide to CQL, the query language of `published_search`.
pub const CQL_URI: &str = "anteria://guides/cql";
/// URI of the glossary of patent and OPS terms.
pub const GLOSSARY_URI: &str = "anteria://guides/glossary";

/// Limits of an admin's resource.
pub const MAX_NAME: usize = 64;
/// Longest title, in characters.
pub const MAX_TITLE: usize = 100;
/// Longest description, in characters.
pub const MAX_DESCRIPTION: usize = 1_000;
/// Longest text, in characters.
pub const MAX_TEXT: usize = 100_000;

/// The built-in guides. Their names are reserved: an admin's resource cannot take one.
static GUIDES: [Guide; 2] = [
    Guide {
        uri: CQL_URI,
        name: "cql",
        title: "CQL for published_search",
        description: "How to write the query of published_search, portfolio_stats and applicant_variants: \
        indices (ti, pa, pd, cpc, ct, …), relations, dates, wildcards, proximity, and what results mean \
        on this server (one hit per simple family, 2,000 positions, the search quota). From the OPS \
        reference guide, appendix 4.2.",
        text: include_str!("guides/cql.md"),
    },
    Guide {
        uri: GLOSSARY_URI,
        name: "glossary",
        title: "Glossary of patent and OPS terms",
        description: "Definitions of the patent terms used by this server's tools (application vs publication, \
            kind codes, number formats, simple and INPADOC families, CPC symbols, legal status, EP Register) and \
            of OPS terms (CQL, constituents, fair use, continuations). Read it when a term in a tool result or a \
            user's question is unclear.",
        text: include_str!("guides/glossary.md"),
    },
];

/// The built-in guides.
pub fn catalog() -> &'static [Guide] {
    &GUIDES
}

/// The built-in guide with this exact URI (the former prefix is not accepted here, see [`read`]).
pub fn find(uri: &str) -> Option<&'static Guide> {
    GUIDES.iter().find(|g| g.uri == uri)
}

/// The entry of `resources/list`.
fn listing(uri: &str, name: &str, title: &str, description: &str, text: &str) -> Value {
    json!({ "uri": uri, "name": name, "title": title, "description": description,
        "mimeType": "text/markdown", "size": text.len() })
}

/// The result of `resources/read`.
fn contents(uri: &str, text: &str) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] })
}

impl Guide {
    /// This guide's entry in `resources/list`.
    pub fn listing(&self) -> Value {
        listing(self.uri, self.name, self.title, self.description, self.text)
    }
}

/// The URI of the guide or admin resource named `name`.
pub fn uri_of(name: &str) -> String {
    format!("{PREFIX}{name}")
}

impl CustomResource {
    /// The URI of this admin resource.
    pub fn uri(&self) -> String {
        uri_of(&self.name)
    }

    /// This admin resource's entry in `resources/list`.
    pub fn listing(&self) -> Value {
        listing(&self.uri(), &self.name, &self.title, &self.description, &self.text)
    }

    /// The result of `resources/read` for this admin resource.
    pub fn contents(&self) -> Value {
        contents(&self.uri(), &self.text)
    }
}

/// `resources/list`: the built-in guides, then the admin's.
pub async fn list_all(db: &Db) -> anyhow::Result<Vec<Value>> {
    let mut all: Vec<Value> = catalog().iter().map(Guide::listing).collect();
    // An admin's resource created before a built-in guide took its name is hidden by the guide.
    all.extend(
        db.resources().await?.iter().filter(|r| !reserved(&r.name)).map(CustomResource::listing),
    );
    Ok(all)
}

/// `resources/read`: a built-in guide, else an admin's resource; None when neither has that URI.
pub async fn read(db: &Db, uri: &str) -> anyhow::Result<Option<Value>> {
    let Some(name) = uri.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    if let Some(g) = GUIDES.iter().find(|g| g.name == name) {
        return Ok(Some(contents(uri, g.text)));
    }
    if !valid_name(name) {
        return Ok(None);
    }
    Ok(db.resource(name.to_string()).await?.map(|r| contents(uri, &r.text)))
}

/// A resource name: lower-case letters, digits and `-` or `_`, starting with a letter or digit.
pub fn valid_name(n: &str) -> bool {
    n.len() <= MAX_NAME
        && n.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Whether a built-in guide has this name, which an admin's resource then may not take.
pub fn reserved(n: &str) -> bool {
    GUIDES.iter().any(|g| g.name == n)
}

/// What is wrong with an admin's resource texts (the name is checked on creation only).
pub fn check_texts(title: &str, description: &str, text: &str) -> Vec<String> {
    let mut errors = vec![];
    if title.is_empty() || title.chars().count() > MAX_TITLE || title.contains('\n') {
        errors.push(format!("The title is required, on one line (up to {MAX_TITLE} characters)."));
    }
    if description.is_empty() || description.chars().count() > MAX_DESCRIPTION {
        errors.push(format!(
            "The description is required (up to {MAX_DESCRIPTION} characters): clients show it to the model to decide whether to read the resource."
        ));
    }
    if text.trim().is_empty() || text.chars().count() > MAX_TEXT {
        errors.push(format!("The Markdown text is required (up to {MAX_TEXT} characters)."));
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guides_are_listed_and_readable() {
        for g in catalog() {
            assert_eq!(find(g.uri).map(|f| f.name), Some(g.name));
            assert!(g.text.starts_with("# "), "{}", g.uri);
            assert_eq!(contents(g.uri, g.text)["contents"][0]["text"], g.text);
        }
        let cql = find(CQL_URI).unwrap().text;
        // The caveats a model most needs, and the source.
        for needle in [
            "One hit per simple family",
            "`not` applies before",
            "position 2,000",
            "Reference Guide",
        ] {
            assert!(cql.contains(needle), "{needle}");
        }
        let glossary = find(GLOSSARY_URI).unwrap().text;
        for needle in
            ["Simple family", "INPADOC family", "Kind code", "epodoc format", "`continue_result`"]
        {
            assert!(glossary.contains(needle), "{needle}");
        }
        assert!(find("anteria://guides/none").is_none());
    }

    #[test]
    fn names_and_texts_are_checked() {
        for ok in ["house", "house-style", "a_1", "9"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-x", "Glossary", "a b", "a/b", "é", &"x".repeat(MAX_NAME + 1)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(reserved("cql") && reserved("glossary") && !reserved("house"));
        assert!(check_texts("T", "D", "# x").is_empty());
        assert_eq!(check_texts("", "", " ").len(), 3);
        assert_eq!(check_texts("a\nb", "D", "x").len(), 1);
    }

    #[tokio::test]
    async fn custom_resources_follow_the_built_in_ones() {
        let db = Db::open_in_memory().unwrap();
        let r = CustomResource {
            name: "house".into(),
            title: "Glossary".into(),
            description: "Terms".into(),
            text: "# House\n".into(),
            updated_at: 0,
            updated_by: "admin".into(),
        };
        assert!(db.create_resource(r.clone()).await.unwrap());
        assert!(!db.create_resource(r.clone()).await.unwrap(), "name taken");
        let list = list_all(&db).await.unwrap();
        assert_eq!(list.len(), catalog().len() + 1);
        assert_eq!(list.last().unwrap()["uri"], "anteria://guides/house");
        assert_eq!(list.last().unwrap()["size"], 8);
        let read_text =
            |v: Option<Value>| v.unwrap()["contents"][0]["text"].as_str().unwrap().to_string();
        assert_eq!(read_text(read(&db, "anteria://guides/house").await.unwrap()), "# House\n");
        assert!(read_text(read(&db, CQL_URI).await.unwrap()).starts_with("# CQL"));
        assert!(read(&db, "anteria://guides/nope").await.unwrap().is_none());

        assert!(db
            .update_resource(CustomResource { text: "# New".into(), ..r.clone() })
            .await
            .unwrap());
        assert_eq!(read_text(read(&db, "anteria://guides/house").await.unwrap()), "# New");
        assert!(db.delete_resource("house".into()).await.unwrap());
        assert!(!db.update_resource(r.clone()).await.unwrap());
        assert_eq!(list_all(&db).await.unwrap().len(), catalog().len());

        // One stored before a built-in guide took its name: hidden, the guide is served.
        let shadowed = CustomResource { name: "glossary".into(), text: "# Old".into(), ..r };
        assert!(db.create_resource(shadowed).await.unwrap());
        assert_eq!(list_all(&db).await.unwrap().len(), catalog().len());
        assert!(
            read_text(read(&db, GLOSSARY_URI).await.unwrap()).starts_with("# Glossary of patent")
        );
    }
}
