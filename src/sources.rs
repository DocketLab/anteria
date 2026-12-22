//! The outside sources the tools call, and the keys set on the admin Services page. Patent offices
//! come first: EPO OPS ([`crate::ops`]) and the USPTO ([`crate::uspto`]); then the literature
//! sources ([`crate::literature`]) and the web search ([`crate::websearch`]). (The web and code
//! archives of `date_online_content` need no key and live in [`crate::online`].)
//!
//! OPS takes a consumer key and secret, which its client holds; every other keyed service takes
//! one key, named by [`Provider`].

use crate::literature::Literature;
use crate::ops::OpsClient;
use crate::tools::{ExternalService, EPO_OPS};
use crate::uspto::Uspto;
use crate::websearch::WebSearch;
use std::sync::Arc;
use std::time::Duration;

/// An outside service that takes an API key, set on the admin Services page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    /// OpenAlex, whose key raises its daily budget.
    OpenAlex,
    /// CORE, whose key raises its daily allowance and gives full texts.
    Core,
    /// Brave Search API, for `web_search` (see [`crate::websearch`]).
    Brave,
    /// USPTO Open Data Portal, for US full text in `published_fulltext` (see [`crate::uspto`]).
    Uspto,
}

impl Provider {
    /// Every provider.
    pub const ALL: [Provider; 4] =
        [Provider::OpenAlex, Provider::Core, Provider::Brave, Provider::Uspto];

    /// The setting that holds the encrypted key.
    pub fn setting(self) -> &'static str {
        match self {
            Provider::OpenAlex => "openalex_key",
            Provider::Core => "core_key",
            Provider::Brave => "brave_key",
            Provider::Uspto => "uspto_key",
        }
    }

    /// The provider's name as people know it.
    pub fn label(self) -> &'static str {
        match self {
            Provider::OpenAlex => "OpenAlex",
            Provider::Core => "CORE",
            Provider::Brave => "Brave Search",
            Provider::Uspto => "USPTO",
        }
    }

    /// In admin URLs: `/admin/services/<slug>`.
    pub fn slug(self) -> &'static str {
        match self {
            Provider::OpenAlex => "openalex",
            Provider::Core => "core",
            Provider::Brave => "brave",
            Provider::Uspto => "uspto",
        }
    }
}

/// The services' base URLs (replaced in tests).
#[derive(Clone)]
pub struct Bases {
    /// OpenAlex API.
    pub openalex: String,
    /// arXiv API.
    pub arxiv: String,
    /// Crossref API.
    pub crossref: String,
    /// CORE API.
    pub core: String,
    /// Brave Search API, for [`crate::websearch`].
    pub brave: String,
    /// USPTO Open Data Portal, for [`crate::uspto`].
    pub uspto: String,
}

impl Default for Bases {
    fn default() -> Self {
        Bases {
            openalex: "https://api.openalex.org".into(),
            arxiv: "https://export.arxiv.org/api/query".into(),
            crossref: "https://api.crossref.org/works".into(),
            core: "https://api.core.ac.uk/v3".into(),
            brave: "https://api.search.brave.com/res/v1".into(),
            uspto: crate::uspto::BASE.into(),
        }
    }
}

/// The clients of the sources.
pub struct Sources {
    /// EPO Open Patent Services.
    pub ops: Arc<OpsClient>,
    /// USPTO Open Data Portal, for US full text.
    pub uspto: Uspto,
    /// Literature sources, for `literature_search`.
    pub literature: Literature,
    /// The web search, for `web_search`.
    pub web: WebSearch,
}

impl Sources {
    /// `ops` as built, and the other sources without keys.
    pub fn new(ops: OpsClient, bases: Bases) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("anteria/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Sources {
            ops: Arc::new(ops),
            uspto: Uspto::new(http.clone(), bases.uspto.clone())?,
            web: WebSearch::new(http.clone(), bases.brave.clone()),
            literature: Literature::new(http, bases),
        })
    }

    /// Replace the key of `p` (`None` removes it). What was learnt about the old key is forgotten.
    pub fn set_key(&self, p: Provider, key: Option<String>) {
        match p {
            Provider::Uspto => self.uspto.set_key(key),
            Provider::OpenAlex => self.literature.set_openalex_key(key),
            Provider::Core => self.literature.set_core_key(key),
            Provider::Brave => self.web.set_key(key),
        }
    }

    /// Whether the key of `p` is set.
    pub fn has_key(&self, p: Provider) -> bool {
        match p {
            Provider::Uspto => self.uspto.has_key(),
            Provider::OpenAlex => self.literature.has_openalex_key(),
            Provider::Core => self.literature.has_core_key(),
            Provider::Brave => self.web.has_key(),
        }
    }

    /// Check a key with a small request: Ok with what the provider allows it.
    pub async fn test_key(&self, p: Provider, key: &str) -> Result<String, String> {
        match p {
            Provider::Uspto => self.uspto.test_key(key).await,
            Provider::OpenAlex => self.literature.test_openalex_key(key).await,
            Provider::Core => self.literature.test_core_key(key).await,
            Provider::Brave => self.web.test_key(key).await,
        }
    }

    /// Whether `svc` has its credentials or key; false for a service that takes none.
    pub fn configured(&self, svc: &ExternalService) -> bool {
        match svc.key {
            Some(p) => self.has_key(p),
            None => svc.name == EPO_OPS.name && self.ops.credentials().is_some(),
        }
    }

    /// How `svc` last answered. OPS keeps its own record since the start; the saved one serves
    /// before that.
    pub fn health(&self, svc: &ExternalService) -> Option<crate::health::Entry> {
        if svc.name == EPO_OPS.name {
            let st = self.ops.status();
            if st.last_ok.is_some() || st.last_error.is_some() {
                return Some(crate::health::Entry {
                    ok_at: st.last_ok,
                    failed: st.last_error.clone(),
                    key_refused: st
                        .last_error
                        .as_ref()
                        .is_some_and(|f| f.1.contains("401") || f.1.contains("403")),
                    calls: st.requests,
                    failures: 0,
                });
            }
        }
        crate::health::get(svc.name)
    }
}
