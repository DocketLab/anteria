//! Tools turned off for the whole server.
//!
//! The admin can switch a tool off on the Tools page. A tool that is off is hidden from and refused
//! to every user, whatever their own grants say: what a user may call is the tools they are granted
//! that are on for the server. A user's grants can only narrow the server's set, never widen it.
//!
//! A user's stored grants are kept as they are when a tool is switched off, so switching it back on
//! gives it back to the users who had it. The rule is applied in one place, [`restrict`], to the
//! user that each MCP request and each scheduled watch run acts as.
//!
//! The switched-off tools are kept in one setting, [`SERVER_TOOLS_OFF`], as a JSON list of names.
//! Keeping the ones that are off (rather than those that are on) leaves a tool added to the
//! catalogue in a later release on for the server; it still reaches no user until granted.

use std::collections::BTreeSet;

use anyhow::{Context, Result};

use crate::db::{Db, User};
use crate::tools;

/// Setting holding the names of the tools that are off, as a JSON list.
pub const SERVER_TOOLS_OFF: &str = "server_tools_off";

/// The tools that are off for the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Off(BTreeSet<String>);

impl Off {
    /// Whether `tool` is switched off for the whole server.
    pub fn is_off(&self, tool: &str) -> bool {
        self.0.contains(tool)
    }

    /// Whether `tool` is on for the server (it still reaches only the users granted it).
    pub fn is_on(&self, tool: &str) -> bool {
        !self.is_off(tool)
    }

    /// How many tools of the catalogue are off.
    pub fn count(&self) -> usize {
        tools::catalog().iter().filter(|t| self.is_off(t.name)).count()
    }

    /// `user` with the tools that are off removed from their grants.
    pub fn restrict(&self, user: &mut User) {
        user.allowed_tools.retain(|t| self.is_on(t));
    }

    #[cfg(test)]
    pub fn of(names: &[&str]) -> Self {
        Self(names.iter().map(|s| s.to_string()).collect())
    }
}

/// The stored set. Names no longer in the catalogue are dropped.
pub async fn load(db: &Db) -> Result<Off> {
    let Some((raw, _)) = db.get_setting(SERVER_TOOLS_OFF).await? else {
        return Ok(Off::default());
    };
    let mut set: BTreeSet<String> = serde_json::from_str(&raw)
        .context("the stored list of tools turned off is not valid JSON")?;
    set.retain(|n| tools::catalog().iter().any(|t| t.name == n));
    Ok(Off(set))
}

/// Turn `tool` on or off for the server.
pub async fn set(db: &Db, tool: &str, on: bool) -> Result<()> {
    let Off(mut set) = load(db).await?;
    if on {
        set.remove(tool);
    } else {
        set.insert(tool.to_string());
    }
    if set.is_empty() {
        db.delete_setting(SERVER_TOOLS_OFF).await
    } else {
        db.set_setting(SERVER_TOOLS_OFF, serde_json::to_string(&set)?).await
    }
}

/// `user` as the server lets them act: their grants less the tools that are off, and less the
/// tools that can do nothing, their services having no key yet or being out of the user's reach
/// (see [`tools::unusable`]).
///
/// With "trusted only" (the account's or the token's), the services in reach are narrowed to
/// those marked as trusted now: a service whose mark is removed stops being reached at the next
/// call, and one marked later is reached only if the grant already listed it (or lists all).
pub async fn restrict(db: &Db, sources: &crate::sources::Sources, user: &mut User) -> Result<()> {
    load(db).await?.restrict(user);
    if user.trusted_only {
        let marks = crate::trust::load(db).await?;
        let listed = user.allowed_services.take();
        let reach = tools::grant_reach(listed.as_deref(), true, &marks);
        user.allowed_services = Some(
            tools::EXTERNAL_SERVICES
                .iter()
                .filter(|s| reach(s))
                .map(|s| s.id.to_string())
                .collect(),
        );
    }
    let reach = user.allowed_services.clone();
    let unusable = tools::unusable(
        |p| sources.has_key(p),
        |id| reach.as_ref().is_none_or(|r| r.iter().any(|x| x == id)),
    );
    user.allowed_tools.retain(|t| !unusable.contains(&t.as_str()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(tools: &[&str]) -> User {
        User {
            id: 1,
            name: "u".into(),
            email: None,
            notes: None,
            is_admin: false,
            mfa_on: false,
            mfa_required: false,
            has_password: true,
            allowed_services: None,
            trusted_only: false,
            token: None,
            enabled: true,
            allowed_tools: tools.iter().map(|s| s.to_string()).collect(),
            rate_per_minute: None,
            daily_requests: None,
            daily_bytes: None,
            max_response_chars: None,
            created_at: 0,
            last_used_at: None,
        }
    }

    #[tokio::test]
    async fn switching_off_hides_a_granted_tool_and_on_gives_it_back() {
        let db = Db::open_in_memory().unwrap();
        let lit = crate::sources::Sources::new(
            crate::ops::OpsClient::new("http://127.0.0.1:9".into(), None).unwrap(),
            Default::default(),
        )
        .unwrap();
        let mut u = user(&["published_search", "legal"]);
        restrict(&db, &lit, &mut u).await.unwrap();
        assert_eq!(u.allowed_tools, vec!["published_search", "legal"], "nothing is off by default");

        set(&db, "legal", false).await.unwrap();
        let mut u = user(&["published_search", "legal"]);
        restrict(&db, &lit, &mut u).await.unwrap();
        assert_eq!(u.allowed_tools, vec!["published_search"]);
        assert!(!u.may_use("legal"));

        set(&db, "legal", true).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), Off::default());
        assert!(
            db.get_setting(SERVER_TOOLS_OFF).await.unwrap().is_none(),
            "an empty set is not stored"
        );
    }

    #[tokio::test]
    async fn a_tool_whose_service_has_no_key_is_hidden_until_it_has_one() {
        let db = Db::open_in_memory().unwrap();
        let lit = crate::sources::Sources::new(
            crate::ops::OpsClient::new("http://127.0.0.1:9".into(), None).unwrap(),
            Default::default(),
        )
        .unwrap();
        let mut u = user(&["web_search", "literature_search", "published_fulltext"]);
        restrict(&db, &lit, &mut u).await.unwrap();
        // literature_search and published_fulltext work without their optional keys.
        assert_eq!(u.allowed_tools, vec!["literature_search", "published_fulltext"]);
        lit.set_key(crate::sources::Provider::Brave, Some("k".into()));
        let mut u = user(&["web_search"]);
        restrict(&db, &lit, &mut u).await.unwrap();
        assert!(u.may_use("web_search"));
    }

    #[tokio::test]
    async fn names_no_longer_in_the_catalogue_are_dropped() {
        let db = Db::open_in_memory().unwrap();
        db.set_setting(SERVER_TOOLS_OFF, r#"["legal","gone_tool"]"#.into()).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), Off::of(&["legal"]));
    }
}
