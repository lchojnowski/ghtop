//! Account profile: which provider an account belongs to, where it lives,
//! and how the collector should reach it.

use super::transport::Transport;

// Defined in the model so `AccountQuota` can carry it without a
// model → collector dependency; re-exported here for profile users.
pub use crate::model::workflow::ProviderKind;

/// One monitored account. `host_or_url` is a bare hostname for GitHub
/// (the `gh` CLI target) and a full base URL for Forgejo (`https://…`).
#[derive(Debug, Clone)]
pub struct Profile {
    /// Short unique label ("work", "codeberg"). Namespaces every cache key.
    pub name: String,
    pub kind: ProviderKind,
    pub host_or_url: String,
    /// `gh` login to pin the account to; `None` = gh's active account.
    /// Read by the multi-account auth/token resolution (main.rs wiring).
    pub gh_user: Option<String>,
    /// Forgejo PAT, or a resolved `GH_TOKEN` for GitHub multi-account.
    pub token: Option<String>,
}

impl Profile {
    /// The implicit single account used before multi-account config
    /// existed: gh's active account on github.com.
    pub fn legacy_github() -> Self {
        Self {
            name: "github".into(),
            kind: ProviderKind::GitHub,
            host_or_url: "github.com".into(),
            gh_user: None,
            token: None,
        }
    }

    /// Build the transport that carries this profile's API traffic.
    pub fn transport(&self) -> Transport {
        match self.kind {
            ProviderKind::GitHub => Transport::Gh {
                hostname: self.host_or_url.clone(),
                token: self.token.clone(),
            },
            ProviderKind::Forgejo => Transport::forgejo(
                self.host_or_url.clone(),
                self.token.clone().unwrap_or_default(),
            ),
        }
    }
}
