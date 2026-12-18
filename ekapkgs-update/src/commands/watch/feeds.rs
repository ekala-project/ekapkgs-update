//! Feed polling for upstream release detection.
//!
//! Supports two strategies:
//! - **RSS/Atom feeds** (GitHub releases then tags, PyPI) — parsed with `feed-rs`
//! - **API polling** (GitLab, SourceHut, DirectoryListing) — reuses existing
//!   platform clients via [`UpstreamSource::fetch_all_releases`]

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::future::Future;

use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use tracing::{debug, warn};

use crate::database::{SourceHealth, UpstreamIndexEntry};
use crate::github::parse_github_url;
use crate::vcs_sources::{
    HttpStatusError, Release, UpstreamSource, compare_version_components, is_version_acceptable,
};

/// Decide whether an indexed package should be updated, given the releases
/// polled for its upstream source.
///
/// Applies the entry's recorded version policy (semver strategy, prerelease
/// handling, version regex) and returns the target version only when it is
/// strictly newer than the indexed version.
pub fn update_version_for_entry(
    entry: &UpstreamIndexEntry,
    releases: &[Release],
) -> Option<String> {
    let current = entry.current_version.as_deref().filter(|v| !v.is_empty())?;
    let (_, version) = entry
        .version_policy()
        .best_release(releases.to_vec(), current)?;
    (compare_version_components(&version, current) == Ordering::Greater).then_some(version)
}

/// Whether any package tracking a source can use `releases`: for at least one
/// entry, a release passes its version policy (prerelease and regex filters)
/// and is either its current version (the feed shows it is up to date) or a
/// newer one its strategy accepts. A feed whose entries are all filtered out
/// (a monorepo's feed full of other components' tags, only a new major under
/// a `minor` strategy, or only releases older than the package) is not an
/// answer: the next feed or the API may list more.
pub fn releases_usable(entries: &[UpstreamIndexEntry], releases: &[Release]) -> bool {
    entries.iter().any(|entry| {
        let Some(current) = entry.current_version.as_deref().filter(|v| !v.is_empty()) else {
            return false;
        };
        let policy = entry.version_policy();
        releases.iter().any(|release| {
            if release.is_prerelease && !policy.include_prereleases {
                return false;
            }
            let Ok(version) = release.resolved_version(policy.version_regex.as_deref(), current)
            else {
                return false;
            };
            if !policy.include_prereleases && release.looks_prerelease(&version) {
                return false;
            }
            compare_version_components(&version, current) == Ordering::Equal
                || is_version_acceptable(current, &version, policy.strategy)
        })
    })
}

/// Releases polled from an upstream source.
#[derive(Debug, Default)]
pub struct PolledSource {
    pub releases: Vec<Release>,
    /// Where the source answered from when it redirected to another
    /// repository (a GitHub rename or transfer), as `owner/repo`.
    pub moved_to: Option<String>,
    /// The releases came from an RSS/Atom feed, which carries no prerelease
    /// (GitHub) or yanked (PyPI) flags, and lists GitHub tags before their
    /// release is published: see [`lookup_feed_release`].
    pub from_feed: bool,
    /// When the feed first listed each tag (the entry's earliest
    /// `published`/`updated` time; for a bare GitHub tag, when it was
    /// pushed). Empty for API polls.
    pub listed_at: HashMap<String, DateTime<Utc>>,
}

/// One feed's answer: its releases, when each was listed, and the
/// repository it redirected to (`owner/repo`, see [`relocation`]).
#[derive(Debug, Default)]
pub struct FeedPage {
    pub releases: Vec<Release>,
    pub listed_at: HashMap<String, DateTime<Utc>>,
    pub relocated: Option<String>,
}

/// Shared by a poll cycle's sources: once a platform's API throttled us
/// (429, or a 403 with rate-limit headers: [`HttpStatusError::is_rate_limited`]),
/// the rest of the cycle makes no more API requests to that platform
/// ([`UpstreamSource::api_platform`]: GitHub, each GitLab instance, PyPI, ...). Other
/// platforms are unaffected, and feeds (not rate limited the same way) are
/// still read.
#[derive(Debug, Default)]
pub struct ApiGate {
    limited: std::sync::Mutex<HashSet<String>>,
}

impl ApiGate {
    fn limited(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.limited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn is_rate_limited(&self, platform: &str) -> bool {
        self.limited().contains(platform)
    }

    /// Note an API failure of `platform`; returns whether it was a rate limit.
    pub fn note_error(&self, platform: &str, err: &anyhow::Error) -> bool {
        let limited = HttpStatusError::find(err).is_some_and(HttpStatusError::is_rate_limited);
        if limited && self.limited().insert(platform.to_owned()) {
            warn!("{platform} API rate limited ({err:#}); no more {platform} API polls this cycle");
        }
        limited
    }
}

/// A source was not polled: it needs the API, which is rate limited for the
/// rest of the cycle. Nothing is recorded for it, so it stays due.
#[derive(Debug)]
pub struct ApiSkipped;

impl std::fmt::Display for ApiSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("API rate limited, poll skipped")
    }
}

impl std::error::Error for ApiSkipped {}

/// Poll a single upstream source for its releases.
///
/// Uses RSS/Atom feeds when available (GitHub releases then tags, PyPI); the
/// first feed with entries `usable` accepts wins, so the common case stays
/// one request. Otherwise the platform API is asked
/// ([`UpstreamSource::fetch_all_releases`]); when it fails or lists nothing,
/// the first non-empty feed is used anyway. A feed that redirects to another
/// repository marks the source as moved (the GitHub API redirects to a
/// numeric repository id, so only the feed shows the new name).
pub async fn poll_source(
    source: &UpstreamSource,
    usable: impl Fn(&[Release]) -> bool,
    gate: &ApiGate,
) -> anyhow::Result<PolledSource> {
    let label = format!("{}/{}", source.source_type(), source.source_key());
    poll_with(
        &label,
        &source.api_platform(),
        source.feed_urls(),
        |url| async move {
            let (entries, final_url) = poll_feed(&url).await?;
            Ok(feed_page(entries, relocation(source, &final_url)))
        },
        || async {
            source
                .fetch_all_releases()
                .await
                .with_context(|| format!("API poll failed for {label}"))
        },
        usable,
        gate,
    )
    .await
}

/// [`poll_source`] with the requests passed in (tested without network).
/// `feed` returns a feed's releases and the relocation it showed.
pub async fn poll_with<F, FFut, A, AFut>(
    label: &str,
    platform: &str,
    feed_urls: Vec<String>,
    feed: F,
    api: A,
    usable: impl Fn(&[Release]) -> bool,
    gate: &ApiGate,
) -> anyhow::Result<PolledSource>
where
    F: Fn(String) -> FFut,
    FFut: Future<Output = anyhow::Result<FeedPage>>,
    A: FnOnce() -> AFut,
    AFut: Future<Output = anyhow::Result<Vec<Release>>>,
{
    let mut moved_to = None;
    // First feed that had entries, none of them usable.
    let mut unusable: Option<FeedPage> = None;
    for feed_url in feed_urls {
        match feed(feed_url.clone()).await {
            Ok(page) => {
                if moved_to.is_none() {
                    moved_to.clone_from(&page.relocated);
                }
                if page.releases.is_empty() {
                    debug!("{label}: feed {feed_url} returned no entries");
                } else if usable(&page.releases) {
                    return Ok(PolledSource {
                        releases: page.releases,
                        moved_to,
                        from_feed: true,
                        listed_at: page.listed_at,
                    });
                } else {
                    debug!("{label}: no entry of feed {feed_url} is usable");
                    unusable.get_or_insert(page);
                }
            },
            Err(e) => debug!("{label}: feed {feed_url} failed: {e:#}"),
        }
    }

    let from_feed = |page: FeedPage| PolledSource {
        releases: page.releases,
        moved_to: moved_to.clone(),
        from_feed: true,
        listed_at: page.listed_at,
    };
    if gate.is_rate_limited(platform) {
        return match unusable {
            Some(page) => Ok(from_feed(page)),
            None => Err(ApiSkipped.into()),
        };
    }
    match api().await {
        Ok(releases) if releases.is_empty() && unusable.is_some() => {
            Ok(from_feed(unusable.unwrap_or_default()))
        },
        Ok(releases) => Ok(PolledSource {
            releases,
            moved_to,
            from_feed: false,
            listed_at: HashMap::new(),
        }),
        Err(e) => {
            gate.note_error(platform, &e);
            match unusable {
                Some(page) => {
                    debug!("{label}: API fallback failed, using the feed: {e:#}");
                    Ok(from_feed(page))
                },
                None => Err(e),
            }
        },
    }
}

/// A [`FeedPage`] from parsed feed entries ([`parse_feed_entries`]).
fn feed_page(
    entries: Vec<(Release, Option<DateTime<Utc>>)>,
    relocated: Option<String>,
) -> FeedPage {
    let mut listed_at: HashMap<String, DateTime<Utc>> = HashMap::new();
    let releases = entries
        .into_iter()
        .map(|(release, at)| {
            if let Some(at) = at {
                listed_at
                    .entry(release.tag_name.clone())
                    .and_modify(|t| *t = (*t).min(at))
                    .or_insert(at);
            }
            release
        })
        .collect();
    FeedPage {
        releases,
        listed_at,
        relocated,
    }
}

/// What the platform says about a release a feed listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseLookup {
    /// Published; `prerelease` when flagged as one (GitHub's release
    /// `prerelease`) or withdrawn (a yanked PyPI version).
    Published { prerelease: bool },
    /// A GitHub tag without a published release (`releases/tags/<tag>` is
    /// 404): a bare tag, or a release still being drafted (assets may be
    /// missing).
    NotPublished,
}

/// Ask the platform about a release a feed listed (`tag`). Feeds carry no
/// prerelease or yanked flags, and GitHub's feeds list tags whose release is
/// not published yet. One API request; only asked for a release about to be
/// dispatched. Other platforms' releases come from their APIs already.
pub async fn lookup_feed_release(
    source: &UpstreamSource,
    tag: &str,
) -> anyhow::Result<ReleaseLookup> {
    match source {
        UpstreamSource::GitHub { owner, repo } => {
            let token = crate::github::auth::read_token().await;
            Ok(
                match crate::github::fetch_github_release_by_tag(owner, repo, tag, token.as_deref())
                    .await?
                {
                    Some(release) => ReleaseLookup::Published {
                        prerelease: release.prerelease,
                    },
                    None => ReleaseLookup::NotPublished,
                },
            )
        },
        UpstreamSource::PyPI { pname } => Ok(ReleaseLookup::Published {
            prerelease: crate::pypi::release_is_yanked(pname, tag).await?,
        }),
        UpstreamSource::GitLab { .. }
        | UpstreamSource::SourceHut { .. }
        | UpstreamSource::DirectoryListing { .. }
        | UpstreamSource::Script { .. } => Ok(ReleaseLookup::Published { prerelease: false }),
    }
}

/// Whether the source publishes releases at all (GitHub: any published
/// release, [`crate::github::has_published_releases`]). Projects that only
/// push tags never publish one, so their tags are dispatched as they come.
pub async fn source_publishes_releases(source: &UpstreamSource) -> anyhow::Result<bool> {
    match source {
        UpstreamSource::GitHub { owner, repo } => {
            let token = crate::github::auth::read_token().await;
            crate::github::has_published_releases(owner, repo, token.as_deref()).await
        },
        _ => Ok(true),
    }
}

/// How long a GitHub tag may go without a published release before it is
/// dispatched anyway: a project that publishes releases may still push the
/// odd tag without one.
pub const UNPUBLISHED_TAG_GRACE_HOURS: i64 = 24;

/// What to do with a feed release about to be dispatched
/// ([`feed_release_verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedVerdict {
    /// Dispatch it.
    Dispatch,
    /// Flagged as a prerelease (or yanked) and the package excludes those:
    /// pick the target again without it.
    Prerelease,
    /// Not published yet: dispatch nothing for the source this cycle.
    Defer,
    /// Not published, and too recent to dispatch anyway: whether the source
    /// publishes releases at all decides ([`source_publishes_releases`]).
    AskSource,
}

/// Decide about a feed release about to be dispatched (pure).
///
/// - `lookup`: [`lookup_feed_release`]'s answer, `None` when it failed (not
///   rate limited): dispatched as before the check existed.
/// - `listed_for`: how long ago the feed first listed the tag, if known.
/// - `publishes`: [`source_publishes_releases`], `None` when not asked yet.
///
/// A tag without a published release is deferred while it is younger than
/// [`UNPUBLISHED_TAG_GRACE_HOURS`] and the source publishes releases: its
/// release (and assets) are most likely still being drafted. Tags-only
/// projects, and tags that never got a release, are dispatched.
pub fn feed_release_verdict(
    lookup: Option<ReleaseLookup>,
    include_prereleases: bool,
    listed_for: Option<Duration>,
    publishes: Option<bool>,
) -> FeedVerdict {
    match lookup {
        None => FeedVerdict::Dispatch,
        Some(ReleaseLookup::Published { prerelease }) => {
            if prerelease && !include_prereleases {
                FeedVerdict::Prerelease
            } else {
                FeedVerdict::Dispatch
            }
        },
        Some(ReleaseLookup::NotPublished) => {
            if listed_for.is_some_and(|age| age >= Duration::hours(UNPUBLISHED_TAG_GRACE_HOURS)) {
                return FeedVerdict::Dispatch;
            }
            match publishes {
                None => FeedVerdict::AskSource,
                Some(true) => FeedVerdict::Defer,
                Some(false) => FeedVerdict::Dispatch,
            }
        },
    }
}

/// The repository a source answered from, when a request for it was
/// redirected elsewhere (`owner/repo`). Case-only differences are not moves.
pub fn relocation(source: &UpstreamSource, final_url: &str) -> Option<String> {
    let UpstreamSource::GitHub { owner, repo } = source else {
        return None;
    };
    let actual = parse_github_url(final_url)?;
    (!actual.owner.eq_ignore_ascii_case(owner) || !actual.repo.eq_ignore_ascii_case(repo))
        .then(|| format!("{}/{}", actual.owner, actual.repo))
}

/// Health of a source whose poll failed with `err`.
pub fn failure_health(err: &anyhow::Error) -> SourceHealth {
    if HttpStatusError::find(err).is_some_and(HttpStatusError::is_not_found) {
        SourceHealth::NotFound
    } else {
        SourceHealth::Error
    }
}

/// Fetch and parse an RSS or Atom feed, returning its entries and the URL
/// that answered (after redirects).
async fn poll_feed(url: &str) -> anyhow::Result<(Vec<(Release, Option<DateTime<Utc>>)>, String)> {
    let client = reqwest::Client::builder()
        .user_agent("ekapkgs-update/0.1")
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetch feed {url}"))?;

    if !response.status().is_success() {
        anyhow::bail!("feed {} returned HTTP {}", url, response.status());
    }
    let final_url = response.url().to_string();

    let body = response
        .bytes()
        .await
        .with_context(|| format!("read feed body from {url}"))?;

    Ok((parse_feed_entries(&body)?, final_url))
}

/// Parse raw RSS/Atom feed bytes into releases.
///
/// Separated from [`poll_feed`] so feed parsing can be tested with fixture data.
#[cfg(test)]
pub fn parse_feed_bytes(data: &[u8]) -> anyhow::Result<Vec<Release>> {
    Ok(parse_feed_entries(data)?
        .into_iter()
        .map(|(release, _)| release)
        .collect())
}

/// [`parse_feed_bytes`], with each entry's earliest `published`/`updated`
/// time (a bare GitHub tag's entry carries when it was pushed; a published
/// release's, when it was published).
pub fn parse_feed_entries(data: &[u8]) -> anyhow::Result<Vec<(Release, Option<DateTime<Utc>>)>> {
    let feed = feed_rs::parser::parse(data).context("parse feed")?;

    let releases = feed
        .entries
        .into_iter()
        .filter_map(|entry| {
            // GitHub release feeds link to `/releases/tag/<tag>`; the entry
            // title is the release *name*, which is often not the tag
            // (e.g. "Release 1.2.3"). PyPI uses the version as the title.
            let tag_from_link = entry
                .links
                .iter()
                .find_map(|link| tag_from_release_link(&link.href));
            let tag_name = tag_from_link
                .or_else(|| entry.title.map(|t| t.content.trim().to_owned()))
                .or_else(|| {
                    // Fall back to the last path segment of the entry link
                    entry.links.first().and_then(|link| {
                        link.href
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .map(String::from)
                    })
                })?;

            if tag_name.is_empty() {
                return None;
            }

            let listed_at = match (entry.published, entry.updated) {
                (Some(p), Some(u)) => Some(p.min(u)),
                (p, u) => p.or(u),
            };
            Some((
                Release {
                    tag_name,
                    is_prerelease: false, // RSS feeds don't carry prerelease info
                },
                listed_at,
            ))
        })
        .collect();

    Ok(releases)
}

/// Extract the tag from a GitHub release link
/// (`https://github.com/o/r/releases/tag/v1.2.3`), percent-decoded.
fn tag_from_release_link(href: &str) -> Option<String> {
    let (_, tag) = href.split_once("/releases/tag/")?;
    let tag = tag.split(['?', '#']).next()?.trim_end_matches('/');
    if tag.is_empty() {
        return None;
    }
    Some(percent_decode(tag))
}

/// Minimal `%XX` decoder (invalid escapes are kept verbatim).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(byte) = s
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// Reconstruct an [`UpstreamSource`] from database index fields.
///
/// This is the inverse of [`UpstreamSource::source_type`] +
/// [`UpstreamSource::source_key`] + [`UpstreamSource::instance`].
pub fn upstream_source_from_index(
    upstream_type: &str,
    upstream_key: &str,
    instance: Option<&str>,
) -> Option<UpstreamSource> {
    match upstream_type {
        "github" => {
            let (owner, repo) = upstream_key.split_once('/')?;
            Some(UpstreamSource::GitHub {
                owner: owner.to_owned(),
                repo: repo.to_owned(),
            })
        },
        "gitlab" => {
            let (owner, project) = upstream_key.split_once('/')?;
            Some(UpstreamSource::GitLab {
                instance: instance?.to_owned(),
                owner: owner.to_owned(),
                project: project.to_owned(),
            })
        },
        "sourcehut" => {
            // Older indexes stored `~~owner/repo`.
            let key = upstream_key.trim_start_matches('~');
            let (owner, repo) = key.split_once('/')?;
            Some(UpstreamSource::SourceHut {
                owner: format!("~{owner}"),
                repo: repo.to_owned(),
            })
        },
        "pypi" => Some(UpstreamSource::PyPI {
            pname: upstream_key.to_owned(),
        }),
        "directory" => {
            // upstream_key is the base_url; recover the pname from it. GNU
            // listings end in `/<pname>/`, SourceForge ones in
            // `/projects/<pname>/files/` (see `UpstreamSource::from_url`).
            let trimmed = upstream_key.trim_end_matches('/');
            let pname = trimmed
                .strip_suffix("/files")
                .and_then(|rest| rest.rsplit_once("/projects/"))
                .map(|(_, pname)| pname)
                .or_else(|| trimmed.rsplit('/').next())
                .unwrap_or(upstream_key);
            Some(UpstreamSource::DirectoryListing {
                base_url: upstream_key.to_owned(),
                pname: pname.to_owned(),
            })
        },
        "script" => Some(UpstreamSource::Script {
            script_path: upstream_key.to_owned(),
        }),
        other => {
            warn!("Unknown upstream type in index: {}", other);
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn releases(tags: &[&str]) -> Vec<Release> {
        tags.iter()
            .map(|t| Release {
                tag_name: (*t).to_owned(),
                is_prerelease: false,
            })
            .collect()
    }

    fn entry(current: &str, regex: Option<&str>, strategy: Option<&str>) -> UpstreamIndexEntry {
        UpstreamIndexEntry {
            repo_name: String::new(),
            attr_path: "foo".into(),
            upstream_type: "github".into(),
            upstream_key: "o/r".into(),
            instance: None,
            current_version: Some(current.into()),
            src_url: None,
            drv_path: None,
            pname: None,
            semver_strategy: strategy.map(str::to_owned),
            version_regex: regex.map(str::to_owned),
            include_prereleases: false,
            allowed_suffixes: Vec::new(),
        }
    }

    #[test]
    fn releases_usable_cases() {
        let monorepo = releases(&["vscode-v0.3.0", "vscode-v0.2.0"]);
        let regex = Some(r"^cli-v(.+)$");
        assert!(!releases_usable(&[entry("1.0.0", regex, None)], &monorepo));
        assert!(releases_usable(
            &[entry("1.0.0", regex, None)],
            &releases(&["cli-v1.0.0"])
        ));
        // Without a regex, other components' tags don't resolve to the
        // package's versions either.
        assert!(!releases_usable(&[entry("1.0.0", None, None)], &monorepo));
        // Only a new major under a minor strategy: not usable.
        assert!(!releases_usable(
            &[entry("1.4.0", None, Some("minor"))],
            &releases(&["v2.0.0"])
        ));
        // Any package of the source suffices.
        assert!(releases_usable(
            &[
                entry("1.0.0", regex, None),
                entry("0.2.0", Some(r"^vscode-v(.+)$"), None)
            ],
            &monorepo
        ));
        // The current version: up to date, usable. Only older ones: not.
        assert!(releases_usable(
            &[entry("1.4.0", None, Some("minor"))],
            &releases(&["v2.0.0", "v1.4.0"])
        ));
        assert!(!releases_usable(
            &[entry("1.4.0", None, None)],
            &releases(&["v1.3.0", "v1.2.0"])
        ));
        assert!(!releases_usable(&[entry("1.0.0", None, None)], &[]));
        assert!(!releases_usable(&[], &monorepo));
    }

    /// Feed outcome: `None` = request failed.
    type Canned = Vec<(&'static str, Option<Vec<Release>>)>;

    async fn run_poll(
        feeds: Canned,
        api: Option<Vec<Release>>,
        api_status: Option<reqwest::StatusCode>,
        usable: impl Fn(&[Release]) -> bool,
        gate: &ApiGate,
    ) -> (anyhow::Result<PolledSource>, Vec<String>) {
        let calls = std::sync::Mutex::new(Vec::new());
        let urls = feeds.iter().map(|(u, _)| (*u).to_owned()).collect();
        let result = poll_with(
            "test",
            "github",
            urls,
            |url: String| {
                calls.lock().unwrap().push(url.clone());
                let canned = feeds
                    .iter()
                    .find(|(u, _)| *u == url)
                    .and_then(|(_, r)| r.clone());
                async move {
                    canned
                        .map(|releases| FeedPage {
                            releases,
                            ..FeedPage::default()
                        })
                        .ok_or_else(|| anyhow::anyhow!("feed failed"))
                }
            },
            || {
                calls.lock().unwrap().push("api".to_owned());
                async move {
                    match (api, api_status) {
                        (Some(r), _) => Ok(r),
                        (None, Some(status)) => {
                            Err(HttpStatusError::new("GitHub tags API request", status).into())
                        },
                        (None, None) => Err(anyhow::anyhow!("api failed")),
                    }
                }
            },
            usable,
            gate,
        )
        .await;
        (result, calls.into_inner().unwrap())
    }

    #[tokio::test]
    async fn poll_falls_back_until_usable() {
        let wanted = |r: &[Release]| r.iter().any(|r| r.tag_name.starts_with("cli-"));
        let tags = |r: &anyhow::Result<PolledSource>| -> Vec<String> {
            r.as_ref()
                .unwrap()
                .releases
                .iter()
                .map(|r| r.tag_name.clone())
                .collect()
        };
        let gate = ApiGate::default();

        // Usable releases feed: one request.
        let (r, calls) = run_poll(
            vec![
                ("releases", Some(releases(&["cli-v1.0"]))),
                ("tags", Some(releases(&["cli-v0.9"]))),
            ],
            None,
            None,
            wanted,
            &gate,
        )
        .await;
        assert_eq!(
            (tags(&r), calls),
            (vec!["cli-v1.0".into()], vec!["releases".into()])
        );
        assert!(r.unwrap().from_feed);

        // Releases feed without usable entries: tags feed.
        let (r, calls) = run_poll(
            vec![
                ("releases", Some(releases(&["vscode-v1.0"]))),
                ("tags", Some(releases(&["cli-v1.0"]))),
            ],
            None,
            None,
            wanted,
            &gate,
        )
        .await;
        assert_eq!(tags(&r), vec!["cli-v1.0"]);
        assert_eq!(calls, vec!["releases", "tags"]);

        // No feed usable: the API.
        let (r, calls) = run_poll(
            vec![
                ("releases", Some(releases(&["vscode-v1.0"]))),
                ("tags", Some(Vec::new())),
            ],
            Some(releases(&["cli-v1.0", "vscode-v1.0"])),
            None,
            wanted,
            &gate,
        )
        .await;
        assert_eq!(tags(&r), vec!["cli-v1.0", "vscode-v1.0"]);
        assert_eq!(calls, vec!["releases", "tags", "api"]);
        assert!(!r.unwrap().from_feed);

        // API failed or empty: the unusable feed is still an answer.
        for api in [None, Some(Vec::new())] {
            let (r, _) = run_poll(
                vec![("releases", Some(releases(&["vscode-v1.0"])))],
                api,
                None,
                wanted,
                &gate,
            )
            .await;
            assert_eq!(tags(&r), vec!["vscode-v1.0"]);
        }

        // Every feed failed, API failed: the API's error.
        let (r, _) = run_poll(vec![("releases", None)], None, None, wanted, &gate).await;
        assert_eq!(r.unwrap_err().to_string(), "api failed");
        assert!(!gate.is_rate_limited("github"));
    }

    #[tokio::test]
    async fn rate_limit_stops_api_fallbacks() {
        let gate = ApiGate::default();
        let any = |_: &[Release]| true;
        // A 403 without rate-limit headers is a permission error.
        let (r, _) = run_poll(
            Vec::new(),
            None,
            Some(reqwest::StatusCode::FORBIDDEN),
            any,
            &gate,
        )
        .await;
        assert!(HttpStatusError::find(&r.unwrap_err()).is_some());
        assert!(!gate.is_rate_limited("github"));

        let (r, _) = run_poll(
            Vec::new(),
            None,
            Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
            any,
            &gate,
        )
        .await;
        assert!(HttpStatusError::find(&r.unwrap_err()).is_some());
        assert!(gate.is_rate_limited("github"));
        // Only that platform.
        assert!(!gate.is_rate_limited("gitlab:gitlab.com"));

        // Later sources needing the API are skipped without a request.
        let (r, calls) = run_poll(
            vec![("releases", Some(Vec::new()))],
            Some(releases(&["v1"])),
            None,
            any,
            &gate,
        )
        .await;
        assert!(r.unwrap_err().downcast_ref::<ApiSkipped>().is_some());
        assert_eq!(calls, vec!["releases"]);
        // ... unless a feed listed something.
        let (r, calls) = run_poll(
            vec![("releases", Some(releases(&["v0"])))],
            Some(releases(&["v1"])),
            None,
            |_: &[Release]| false,
            &gate,
        )
        .await;
        assert_eq!(r.unwrap().releases[0].tag_name, "v0");
        assert_eq!(calls, vec!["releases"]);
    }

    #[test]
    fn feed_release_verdict_cases() {
        use FeedVerdict::{AskSource, Defer, Dispatch, Prerelease};
        let published = |prerelease| Some(ReleaseLookup::Published { prerelease });
        let unpublished = Some(ReleaseLookup::NotPublished);
        let hours = |h| Some(Duration::hours(h));
        for (lookup, include_prereleases, listed_for, publishes, expected) in [
            // Published: dispatched, unless a prerelease the package excludes.
            (published(false), false, None, None, Dispatch),
            (published(true), false, None, None, Prerelease),
            (published(true), true, None, None, Dispatch),
            // The lookup failed (not rate limited): dispatched as before.
            (None, false, hours(1), Some(true), Dispatch),
            // Not published (pkl 0.33.2, a draft until 19:58): deferred while
            // young in a project that publishes releases ...
            (unpublished, false, hours(1), None, AskSource),
            (unpublished, true, hours(1), Some(true), Defer),
            (unpublished, false, None, Some(true), Defer),
            (unpublished, false, hours(23), Some(true), Defer),
            // ... dispatched for tags-only projects ...
            (unpublished, false, hours(1), Some(false), Dispatch),
            (unpublished, false, None, Some(false), Dispatch),
            // ... and once the tag has gone a day without a release.
            (unpublished, false, hours(24), None, Dispatch),
            (unpublished, false, hours(24 * 30), Some(true), Dispatch),
        ] {
            assert_eq!(
                feed_release_verdict(lookup, include_prereleases, listed_for, publishes),
                expected,
                "{lookup:?} include={include_prereleases} {listed_for:?} {publishes:?}"
            );
        }
    }

    #[test]
    fn feed_entries_carry_when_they_were_listed() -> anyhow::Result<()> {
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Release notes from foo</title>
  <entry>
    <id>tag:github.com,2008:Repository/1/v2.0.0</id>
    <title>v2.0.0</title>
    <link rel="alternate" type="text/html" href="https://github.com/o/foo/releases/tag/v2.0.0"/>
    <updated>2026-12-17T18:49:02Z</updated>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/v1.0.0</id>
    <title>v1.0.0</title>
    <link rel="alternate" type="text/html" href="https://github.com/o/foo/releases/tag/v1.0.0"/>
  </entry>
</feed>"#;
        let page = feed_page(parse_feed_entries(atom)?, None);
        let tags: Vec<&str> = page.releases.iter().map(|r| r.tag_name.as_str()).collect();
        assert_eq!(tags, ["v2.0.0", "v1.0.0"]);
        assert_eq!(
            page.listed_at.get("v2.0.0").map(DateTime::to_rfc3339),
            Some("2026-12-17T18:49:02+00:00".to_owned())
        );
        assert!(!page.listed_at.contains_key("v1.0.0"));
        Ok(())
    }

    #[test]
    fn github_feed_uses_tag_from_link_not_release_name() {
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Release notes from foo</title>
  <entry>
    <id>tag:github.com,2008:Repository/1/v2.0.0</id>
    <title>Foo 2.0: the big one</title>
    <link rel="alternate" type="text/html" href="https://github.com/o/foo/releases/tag/v2.0.0"/>
    <updated>2026-01-01T00:00:00Z</updated>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/release%2B1.9</id>
    <title>1.9</title>
    <link rel="alternate" type="text/html" href="https://github.com/o/foo/releases/tag/release%2B1.9"/>
    <updated>2025-01-01T00:00:00Z</updated>
  </entry>
</feed>"#;
        let tags: Vec<String> = parse_feed_bytes(atom)
            .unwrap()
            .into_iter()
            .map(|r| r.tag_name)
            .collect();
        assert_eq!(tags, vec!["v2.0.0", "release+1.9"]);
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(
            tag_from_release_link("https://pypi.org/project/x/1.0/"),
            None
        );
    }

    #[test]
    fn roundtrip_github() {
        let source = UpstreamSource::GitHub {
            owner: "BurntSushi".to_owned(),
            repo: "ripgrep".to_owned(),
        };
        let reconstructed = upstream_source_from_index(
            source.source_type(),
            &source.source_key(),
            source.instance(),
        )
        .unwrap();
        assert_eq!(reconstructed.source_type(), "github");
        assert_eq!(reconstructed.source_key(), "BurntSushi/ripgrep");
        assert_eq!(
            reconstructed.feed_urls(),
            vec![
                "https://github.com/BurntSushi/ripgrep/releases.atom".to_owned(),
                "https://github.com/BurntSushi/ripgrep/tags.atom".to_owned(),
            ]
        );
    }

    #[test]
    fn roundtrip_gitlab() {
        let source = UpstreamSource::GitLab {
            instance: "gitlab.freedesktop.org".to_owned(),
            owner: "mesa".to_owned(),
            project: "mesa".to_owned(),
        };
        let reconstructed = upstream_source_from_index(
            source.source_type(),
            &source.source_key(),
            source.instance(),
        )
        .unwrap();
        assert_eq!(reconstructed.source_type(), "gitlab");
        assert_eq!(reconstructed.source_key(), "mesa/mesa");
        assert_eq!(reconstructed.instance(), Some("gitlab.freedesktop.org"));
        assert!(reconstructed.feed_urls().is_empty());
    }

    #[test]
    fn roundtrip_pypi() {
        let source = UpstreamSource::PyPI {
            pname: "requests".to_owned(),
        };
        let reconstructed = upstream_source_from_index(
            source.source_type(),
            &source.source_key(),
            source.instance(),
        )
        .unwrap();
        assert_eq!(reconstructed.source_type(), "pypi");
        assert_eq!(reconstructed.source_key(), "requests");
        assert_eq!(
            reconstructed.feed_urls(),
            vec!["https://pypi.org/rss/project/requests/releases.xml".to_owned()]
        );
    }

    #[test]
    fn roundtrip_sourcehut() {
        let source = UpstreamSource::SourceHut {
            owner: "~sircmpwn".to_owned(),
            repo: "scdoc".to_owned(),
        };
        assert_eq!(source.source_key(), "~sircmpwn/scdoc");
        // Keys written before the doubled `~` was fixed still resolve.
        for key in ["~sircmpwn/scdoc", "~~sircmpwn/scdoc"] {
            let reconstructed =
                upstream_source_from_index(source.source_type(), key, source.instance()).unwrap();
            assert_eq!(reconstructed.source_type(), "sourcehut");
            assert_eq!(reconstructed.source_key(), "~sircmpwn/scdoc");
            assert!(matches!(
                reconstructed,
                UpstreamSource::SourceHut { ref owner, .. } if owner == "~sircmpwn"
            ));
        }
    }

    #[test]
    fn roundtrip_directory() {
        let source = UpstreamSource::DirectoryListing {
            base_url: "https://ftp.gnu.org/gnu/autoconf/".to_owned(),
            pname: "autoconf".to_owned(),
        };
        let reconstructed = upstream_source_from_index(
            source.source_type(),
            &source.source_key(),
            source.instance(),
        )
        .unwrap();
        assert_eq!(reconstructed.source_type(), "directory");
        assert_eq!(
            reconstructed.source_key(),
            "https://ftp.gnu.org/gnu/autoconf/"
        );
    }

    #[test]
    fn unknown_type_returns_none() {
        assert!(upstream_source_from_index("bitbucket", "foo/bar", None).is_none());
    }

    #[test]
    fn roundtrip_sourceforge_directory_keeps_pname() {
        let source = UpstreamSource::DirectoryListing {
            base_url: "https://sourceforge.net/projects/libpng/files/".to_owned(),
            pname: "libpng".to_owned(),
        };
        let reconstructed = upstream_source_from_index(
            source.source_type(),
            &source.source_key(),
            source.instance(),
        )
        .unwrap();
        assert_eq!(
            reconstructed.description(),
            source.description(),
            "pname must survive the index round-trip"
        );

        let explicit = upstream_source_from_index(
            "directory",
            "https://sourceforge.net/projects/libpng/files/",
            None,
        )
        .unwrap();
        assert_eq!(
            explicit.description(),
            "Directory listing: libpng (https://sourceforge.net/projects/libpng/files/)"
        );
    }

    #[test]
    fn relocation_cases() {
        let gh = UpstreamSource::GitHub {
            owner: "rust-lang-nursery".to_owned(),
            repo: "rustfmt".to_owned(),
        };
        for (final_url, expected) in [
            (
                "https://github.com/rust-lang-nursery/rustfmt/releases.atom",
                None,
            ),
            (
                "https://github.com/Rust-Lang-Nursery/RustFmt/releases.atom",
                None,
            ),
            (
                "https://github.com/rust-lang/rustfmt/releases.atom",
                Some("rust-lang/rustfmt"),
            ),
            (
                "https://github.com/rust-lang-nursery/rustfmt-old/tags.atom",
                Some("rust-lang-nursery/rustfmt-old"),
            ),
            ("https://github.com/login?return_to=x", None),
        ] {
            assert_eq!(
                relocation(&gh, final_url).as_deref(),
                expected,
                "{final_url}"
            );
        }
        let pypi = UpstreamSource::PyPI {
            pname: "requests".to_owned(),
        };
        assert_eq!(
            relocation(&pypi, "https://pypi.org/rss/project/other/releases.xml"),
            None
        );
    }

    #[test]
    fn failure_health_cases() {
        use reqwest::StatusCode;
        let status = |code| -> anyhow::Error {
            anyhow::Error::new(HttpStatusError::new("GitHub tags API request", code))
                .context("API poll failed for github/o/r")
        };
        assert_eq!(
            failure_health(&status(StatusCode::NOT_FOUND)),
            SourceHealth::NotFound
        );
        assert_eq!(
            failure_health(&status(StatusCode::GONE)),
            SourceHealth::NotFound
        );
        assert_eq!(
            failure_health(&status(StatusCode::FORBIDDEN)),
            SourceHealth::Error
        );
        assert_eq!(
            failure_health(&anyhow::anyhow!("error sending request")),
            SourceHealth::Error
        );
    }

    #[test]
    fn tag_from_release_link_cases() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "https://github.com/madler/zlib/releases/tag/v1.3.2",
                Some("v1.3.2"),
            ),
            (
                "https://github.com/o/r/releases/tag/v1.0%2Bbuild.1",
                Some("v1.0+build.1"),
            ),
            ("https://github.com/o/r/releases/tag/", None),
            ("https://pypi.org/project/requests/2.32.3/", None),
            // Invalid escapes are kept verbatim.
            ("https://github.com/o/r/releases/tag/100%zz", Some("100%zz")),
        ];
        for (href, expected) in cases {
            assert_eq!(tag_from_release_link(href).as_deref(), *expected, "{href}");
        }
    }

    #[test]
    fn github_releases_feed_uses_tag_not_release_name() -> anyhow::Result<()> {
        // Trimmed from https://github.com/madler/zlib/releases.atom
        let feed = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="en-US">
  <id>tag:github.com,2008:https://github.com/madler/zlib/releases</id>
  <title>Release notes from zlib</title>
  <updated>2026-02-17T00:00:00Z</updated>
  <entry>
    <id>tag:github.com,2008:Repository/1/v1.3.2</id>
    <updated>2026-02-17T00:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/madler/zlib/releases/tag/v1.3.2"/>
    <title>zlib 1.3.2</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/v1.3.1</id>
    <updated>2024-01-22T00:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/madler/zlib/releases/tag/v1.3.1"/>
    <title>zlib 1.3.1</title>
  </entry>
</feed>"#;
        let releases = parse_feed_bytes(feed)?;
        let tags: Vec<&str> = releases.iter().map(|r| r.tag_name.as_str()).collect();
        assert_eq!(tags, vec!["v1.3.2", "v1.3.1"]);
        Ok(())
    }

    #[test]
    fn pypi_feed_uses_title() -> anyhow::Result<()> {
        let feed = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>PyPI recent updates for requests</title>
    <link>https://pypi.org/project/requests/</link>
    <description>Recent updates to the Python Package Index for requests</description>
    <item>
      <title>2.32.3</title>
      <link>https://pypi.org/project/requests/2.32.3/</link>
    </item>
  </channel>
</rss>"#;
        let releases = parse_feed_bytes(feed)?;
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].tag_name, "2.32.3");
        Ok(())
    }
}
