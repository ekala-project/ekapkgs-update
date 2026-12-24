//! The review portal (`/review`): reviewers log in with GitHub, go through
//! ekapkgs-update's open PRs one by one and merge them through a queue.
//!
//! - **Login** ([`oauth`], [`session`]): the GitHub App's user
//!   authorization. Sessions (with the user token) live in memory.
//! - **List** ([`order`]): PRs with open proposals in `updates`, security
//!   fixes first, then the oldest.
//! - **Review page**: the PR, its diff ([`diff`]), checks ([`checks`]) and
//!   conversation from GitHub ([`github`], cached briefly), plus the
//!   packages' state from the database.
//! - **Actions**: Merge (approve as the reviewer, then queue), request
//!   changes / comment (as the reviewer), close (as the app), skip. Only
//!   reviewers with write access to the PR's repository may act.
//! - **Queue** ([`queue`], [`store`]): merged as the app once checks pass.
//!
//! The portal is enabled when the GitHub App, its client secret and the
//! public URL are configured (see `main.rs`).

pub mod checks;
pub mod diff;
pub mod github;
pub mod oauth;
pub mod order;
pub mod queue;
pub mod session;
pub mod store;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration as StdDuration, Instant};

use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use oauth::OAuthApp;
use session::{Session, Sessions};

/// How long GitHub data of a PR page is reused.
const DETAIL_TTL: StdDuration = StdDuration::from_secs(60);
/// How long a reviewer's permission on a repository is trusted.
const PERMISSION_TTL: StdDuration = StdDuration::from_secs(300);
/// PR pages cached at most.
const MAX_CACHED: usize = 500;

/// A pull request on GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PrKey {
    pub owner: String,
    pub repo: String,
    pub number: i64,
}

impl PrKey {
    pub fn new(owner: &str, repo: &str, number: i64) -> Self {
        Self {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            number,
        }
    }

    /// From a PR's web URL, `https://github.com/<owner>/<repo>/pull/<n>`.
    pub fn from_url(url: &str) -> Option<Self> {
        let rest = url
            .trim()
            .strip_prefix("https://github.com/")?
            .trim_end_matches('/');
        let mut parts = rest.split('/');
        let (owner, repo, pull, number) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || pull != "pull" || owner.is_empty() || repo.is_empty() {
            return None;
        }
        let number = number.parse::<i64>().ok().filter(|n| *n > 0)?;
        Some(Self::new(owner, repo, number))
    }

    /// The PR's web URL.
    pub fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.repo, self.number
        )
    }

    /// Valid GitHub owner and repository names (so they can go in API
    /// paths as they are).
    pub fn is_valid(&self) -> bool {
        let name = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                && s != "."
                && s != ".."
        };
        name(&self.owner) && name(&self.repo) && self.number > 0
    }
}

impl fmt::Display for PrKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}#{}", self.owner, self.repo, self.number)
    }
}

/// The first 7 characters of a commit id.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Settings of the portal.
#[derive(Debug, Clone)]
pub struct PortalConfig {
    /// The site's public URL, without a trailing slash
    /// (`https://updates.example.org`).
    pub public_url: String,
    pub oauth: OAuthApp,
    /// `merge`, `squash` or `rebase`.
    pub merge_method: String,
    /// How long a queued PR may wait for its checks / mergeability.
    pub merge_wait: Duration,
}

impl PortalConfig {
    /// `scheme://host[:port]` of the public URL, compared with the `Origin`
    /// of state-changing requests.
    pub fn origin(&self) -> String {
        reqwest::Url::parse(&self.public_url).map_or_else(
            |_| self.public_url.clone(),
            |u| u.origin().ascii_serialization(),
        )
    }

    pub fn secure_cookies(&self) -> bool {
        self.public_url.starts_with("https://")
    }
}

/// (login, owner, repo) → (when asked, permission), all lowercase.
type PermissionCache = HashMap<(String, String, String), (Instant, String)>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The portal's state, shared by the handlers and the queue worker.
pub struct Portal {
    pub config: PortalConfig,
    pub sessions: Sessions,
    /// Wakes the queue worker (a PR was queued).
    pub queue_wake: Notify,
    details: Mutex<HashMap<PrKey, (Instant, Value)>>,
    permissions: Mutex<PermissionCache>,
    /// PRs found closed or merged on GitHub (or merged by the queue): kept
    /// out of the list until the database catches up.
    gone: Mutex<HashSet<PrKey>>,
}

impl Portal {
    pub fn new(config: PortalConfig) -> Self {
        Self {
            config,
            sessions: Sessions::default(),
            queue_wake: Notify::new(),
            details: Mutex::default(),
            permissions: Mutex::default(),
            gone: Mutex::default(),
        }
    }

    /// GitHub data of a PR page fetched within [`DETAIL_TTL`].
    pub fn cached_detail(&self, key: &PrKey) -> Option<Value> {
        lock(&self.details)
            .get(key)
            .filter(|(at, _)| at.elapsed() < DETAIL_TTL)
            .map(|(_, v)| v.clone())
    }

    pub fn store_detail(&self, key: &PrKey, value: Value) {
        let mut map = lock(&self.details);
        map.retain(|_, (at, _)| at.elapsed() < DETAIL_TTL);
        if map.len() < MAX_CACHED {
            map.insert(key.clone(), (Instant::now(), value));
        }
    }

    /// Drop the cached GitHub data of `key` (after acting on it).
    pub fn invalidate(&self, key: &PrKey) {
        lock(&self.details).remove(key);
    }

    /// `key` is closed or merged: drop it from the list.
    pub fn forget(&self, key: &PrKey) {
        self.invalidate(key);
        lock(&self.gone).insert(key.clone());
    }

    pub fn gone(&self) -> HashSet<PrKey> {
        lock(&self.gone).clone()
    }

    /// `login`'s permission on `key`'s repository (`admin`, `write`,
    /// `read`, `none`), asked as the app and cached briefly.
    pub async fn permission(&self, key: &PrKey, login: &str) -> anyhow::Result<String> {
        let cache_key = (
            login.to_ascii_lowercase(),
            key.owner.to_ascii_lowercase(),
            key.repo.to_ascii_lowercase(),
        );
        if let Some((at, p)) = lock(&self.permissions).get(&cache_key) {
            if at.elapsed() < PERMISSION_TTL {
                return Ok(p.clone());
            }
        }
        let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo).await?;
        let permission = github::permission(key, login, &token).await?;
        lock(&self.permissions).insert(cache_key, (Instant::now(), permission.clone()));
        Ok(permission)
    }

    /// The reviewer's user token, refreshed when it is about to expire.
    /// `None` when the session can no longer act (log in again).
    pub async fn user_token(&self, session_id: &str, session: &Session) -> Option<String> {
        let now = Utc::now();
        if !session.token.needs_refresh(now) {
            return Some(session.token.access.clone());
        }
        if !session.token.can_refresh(now) {
            self.sessions.remove(session_id);
            return None;
        }
        let refresh = session.token.refresh.as_deref()?;
        match self.config.oauth.refresh(refresh).await {
            Ok(token) => {
                let access = token.access.clone();
                self.sessions.update(session_id, |s| s.token = token);
                Some(access)
            },
            Err(e) => {
                tracing::info!("Logging {} out: {e:#}", session.login);
                self.sessions.remove(session_id);
                None
            },
        }
    }
}

/// Whether a permission allows reviewing and merging.
pub fn can_write(permission: &str) -> bool {
    matches!(permission, "admin" | "maintain" | "write")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_urls() {
        for (url, expected) in [
            (
                "https://github.com/ekala-project/corepkgs/pull/42",
                Some(PrKey::new("ekala-project", "corepkgs", 42)),
            ),
            (
                "https://github.com/o/r/pull/7/",
                Some(PrKey::new("o", "r", 7)),
            ),
            ("https://github.com/o/r/issues/7", None),
            ("https://github.com/o/r/pull/7/files", None),
            ("https://github.com/o/r/pull/x", None),
            ("https://github.com/o/r/pull/0", None),
            ("https://gitlab.com/o/r/pull/7", None),
            ("https://github.com//r/pull/7", None),
        ] {
            assert_eq!(PrKey::from_url(url), expected, "{url}");
        }
        let key = PrKey::new("o", "r", 7);
        assert_eq!(PrKey::from_url(&key.url()), Some(key.clone()));
        assert_eq!(key.to_string(), "o/r#7");
    }

    #[test]
    fn valid_keys() {
        for (owner, repo, number, valid) in [
            ("ekala-project", "corepkgs", 1, true),
            ("o", "r.github.io", 1, true),
            ("o", "r_x-y", 1, true),
            ("o", "..", 1, false),
            ("o/x", "r", 1, false),
            ("o", "r?x", 1, false),
            ("", "r", 1, false),
            ("o", "r", 0, false),
        ] {
            assert_eq!(
                PrKey::new(owner, repo, number).is_valid(),
                valid,
                "{owner}/{repo}#{number}"
            );
        }
    }

    #[test]
    fn origins_and_permissions() {
        let config = PortalConfig {
            public_url: "https://updates.example.org/".to_owned(),
            oauth: OAuthApp {
                client_id: String::new(),
                client_secret: String::new(),
                redirect_uri: String::new(),
            },
            merge_method: "merge".to_owned(),
            merge_wait: Duration::hours(12),
        };
        assert_eq!(config.origin(), "https://updates.example.org");
        assert!(config.secure_cookies());
        assert!(can_write("admin") && can_write("write") && can_write("maintain"));
        assert!(!can_write("read") && !can_write("triage") && !can_write("none"));
        assert_eq!(short_sha("0123456789abcdef"), "0123456");
        assert_eq!(short_sha("abc"), "abc");
    }
}
