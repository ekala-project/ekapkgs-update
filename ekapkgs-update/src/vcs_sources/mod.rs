//! VCS source abstraction for GitHub, GitLab, and other code hosting platforms

use std::borrow::Cow;
use std::str::FromStr;
use std::sync::OnceLock;
use std::{env, fmt};

use anyhow::Context;
use regex::Regex;
use tokio::process::Command;
use tracing::{debug, info, trace, warn};

mod http_status;
mod tag_template;
mod version_order;

pub use http_status::{HttpStatusError, RateLimited};
pub use tag_template::infer_tag_regex;
pub use version_order::compare_version_components;

use crate::github::{fetch_github_releases, fetch_github_tags, parse_github_url};
use crate::gitlab::{fetch_gitlab_releases, fetch_gitlab_tags, parse_gitlab_url};
use crate::pypi::fetch_pypi_releases;
use crate::sourcehut::{fetch_sourcehut_tags, parse_sourcehut_url};

/// Release information from a VCS source
#[derive(Debug, Clone)]
pub struct Release {
    pub tag_name: String,
    pub is_prerelease: bool,
}

impl Release {
    /// Extract the clean version string from this release.
    ///
    /// Removes common tag prefixes like `v`, `release-`, etc. by delegating to
    /// [`extract_version_from_tag`], and writes an underscore-separated
    /// version with dots ([`underscores_as_dots`]: `R_2_6_0` → `2.6.0`).
    pub fn version(&self) -> Cow<'_, str> {
        underscores_as_dots(extract_version_from_tag(&self.tag_name))
    }

    /// This release's version as a package at `current_version` reads it
    /// ([`extract_version_from_tag_like`]): libnl's `libnl3_12_0` is `3.12.0`
    /// for a package at `3.11.0`, where [`Release::version`] alone says `12.0`.
    pub fn version_like(&self, current_version: &str) -> Cow<'_, str> {
        underscores_as_dots(extract_version_from_tag_like(
            &self.tag_name,
            current_version,
        ))
    }

    /// Resolve this release's version for a package at `current_version`,
    /// optionally via a regex extractor.
    ///
    /// When `version_regex` is `None`, falls back to [`Release::version_like`],
    /// which strips common tag prefixes. A regex capture separated by
    /// underscores only is written with dots, as the default parsing writes
    /// it ([`underscores_as_dots`]: `NSS_3_135_RTM` with
    /// `^NSS_([0-9_]+)_RTM$` is `3.135`). Pass the package's version wherever
    /// it is known, so the version selected, compared and written is the same;
    /// `""` reads the tag without context, like [`Release::version`].
    ///
    /// # Errors
    /// Returns an error if `version_regex` is `Some` and the regex either fails
    /// to compile or fails to match the tag.
    pub fn resolved_version(
        &self,
        version_regex: Option<&str>,
        current_version: &str,
    ) -> anyhow::Result<String> {
        match version_regex {
            Some(regex) => extract_version_with_regex(&self.tag_name, regex)
                .map(|version| underscores_as_dots(&version).into_owned()),
            None => Ok(self.version_like(current_version).into_owned()),
        }
    }

    /// Whether this release looks like a prerelease, given its resolved
    /// `version`: the version itself, or what follows it in the tag. A
    /// `version-regex` capture can leave the marker out
    /// (`release-([0-9.]+)` on `release-2.0.0-rc1` captures `2.0.0`); the
    /// part of the tag before the version (a package name) is not checked.
    pub fn looks_prerelease(&self, version: &str) -> bool {
        if version_looks_prerelease(version) {
            return true;
        }
        self.tag_name
            .rfind(version)
            .filter(|_| !version.is_empty())
            .is_some_and(|i| version_looks_prerelease(&self.tag_name[i + version.len()..]))
    }

    /// Check whether this release passes `policy` and the version-prefix filter.
    ///
    /// A release matches when all of the following hold:
    /// 1. it is not a prerelease (unless the policy includes prereleases),
    /// 2. its resolved version has no suffix the policy disallows
    ///    ([`VersionPolicy::disallowed_suffix`]),
    /// 3. its resolved version starts with `version_prefix` (when supplied),
    /// 4. its resolved version is acceptable per the policy's strategy
    ///    relative to `current_version`.
    ///
    /// A regex-extraction failure is treated as "does not match" (logged at
    /// debug, not propagated): the release is simply skipped, mirroring the
    /// previous closure-based behavior.
    pub fn matches(
        &self,
        current_version: &str,
        policy: &VersionPolicy,
        version_prefix: Option<&str>,
    ) -> bool {
        let include_prereleases = policy.include_prereleases;
        if self.is_prerelease && !include_prereleases {
            return false;
        }

        let version = match self.resolved_version(policy.version_regex.as_deref(), current_version)
        {
            Ok(v) => v,
            Err(e) => {
                debug!(
                    "Skipping release {} - version extraction failed: {}",
                    self.tag_name, e
                );
                return false;
            },
        };

        // Detect prereleases from version string even if the API didn't flag them
        if !include_prereleases && self.looks_prerelease(&version) {
            debug!(
                "Skipping release {} - version string contains prerelease indicator",
                version
            );
            return false;
        }

        if let Some(suffix) = policy.disallowed_suffix(&version, current_version) {
            debug!(
                "Skipping release {} - version {} has suffix '{}' (not in allowed-suffixes)",
                self.tag_name, version, suffix
            );
            return false;
        }

        if let Some(prefix) = version_prefix {
            if !matches_version_prefix(&version, prefix) {
                debug!(
                    "Skipping release {} - doesn't match version prefix {}",
                    version, prefix
                );
                return false;
            }
        }

        is_version_acceptable(current_version, &version, policy.strategy)
    }
}

/// Whether `version` belongs to the series `prefix` (a variant's `1.2`):
/// it starts with the prefix at a component boundary, so `1.2` takes
/// `1.2.5` but not `1.20.0`.
fn matches_version_prefix(version: &str, prefix: &str) -> bool {
    version
        .strip_prefix(prefix)
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// Semver update strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SemverStrategy {
    /// Accept any newer non-prerelease version (current behavior)
    #[default]
    Latest,
    /// Allow major version updates (same as Latest)
    Major,
    /// Only update to latest minor version within the same major version
    Minor,
    /// Only update to latest patch version within the same major.minor version
    Patch,
}

impl FromStr for SemverStrategy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s.to_lowercase().as_str() {
            "latest" => Ok(SemverStrategy::Latest),
            "major" => Ok(SemverStrategy::Major),
            "minor" => Ok(SemverStrategy::Minor),
            "patch" => Ok(SemverStrategy::Patch),
            _ => anyhow::bail!(
                "Invalid semver strategy: '{s}'. Valid options: latest, major, minor, patch"
            ),
        }
    }
}

impl fmt::Display for SemverStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            SemverStrategy::Latest => "latest",
            SemverStrategy::Major => "major",
            SemverStrategy::Minor => "minor",
            SemverStrategy::Patch => "patch",
        };
        f.write_str(s)
    }
}

/// Per-package constraints on which upstream release an automated update may
/// target.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VersionPolicy {
    pub strategy: SemverStrategy,
    pub include_prereleases: bool,
    pub version_regex: Option<String>,
    /// Words a release version may carry besides the ones every version may
    /// (`passthru.ekapkgs-update.allowed-suffixes`); see
    /// [`VersionPolicy::disallowed_suffix`].
    pub allowed_suffixes: Vec<String>,
}

/// Words of ordinary releases: PEP 440 post-releases (`1.2.post1`).
const RELEASE_WORDS: [&str; 1] = ["post"];

/// The words (runs of ASCII letters) of a version string, lowercased.
fn version_words(version: &str) -> impl Iterator<Item = String> + '_ {
    version
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
}

impl VersionPolicy {
    /// Pick the newest release this policy allows relative to `current_version`.
    ///
    /// Returns the release together with its resolved version string, or
    /// `None` when no release qualifies.
    pub fn best_release(
        &self,
        releases: Vec<Release>,
        current_version: &str,
    ) -> Option<(Release, String)> {
        let release = find_best_release(releases, current_version, self, None, None).ok()?;
        let version = release
            .resolved_version(self.version_regex.as_deref(), current_version)
            .ok()?;
        Some((release, version))
    }

    /// The first word of `version` that marks it as something other than a
    /// release this policy accepts, e.g. `branchpoint` in `1.10-branchpoint`
    /// (a tag anchoring `git describe`), `osx` in `2.0.1-osx` or `labs` in
    /// `1.29.0-labs`. `None` when every word is acceptable.
    ///
    /// A word is a run of ASCII letters, compared case-insensitively. These
    /// are acceptable:
    /// - single letters (tzdata's `2024a`, tmux's `3.3a`, bash's `5.3p3`),
    /// - `post` (PEP 440 post-releases),
    /// - prerelease markers (`beta`, `rc`, `nightly`, … in the sense of
    ///   [`compare_version_components`]), when the policy includes
    ///   prereleases,
    /// - any other word of `current_version`, so a package that already
    ///   follows suffixed releases keeps following them (godot's
    ///   `4.7.2-stable`, cmark-gfm's `0.29.0.gfm.13`),
    /// - any word of an `allowed_suffixes` entry (`"lts-lgpl"` allows `lts`
    ///   and `lgpl`).
    pub fn disallowed_suffix(&self, version: &str, current_version: &str) -> Option<String> {
        version_words(version).find(|word| {
            if word.len() == 1 || RELEASE_WORDS.contains(&word.as_str()) {
                return false;
            }
            if version_order::is_prerelease_word(word) {
                return !self.include_prereleases;
            }
            !(version_words(current_version).any(|w| w == *word)
                || self
                    .allowed_suffixes
                    .iter()
                    .any(|allowed| version_words(allowed).any(|w| w == *word)))
        })
    }
}

/// Upstream VCS source (GitHub, GitLab, SourceHut, PyPI, etc.)
#[derive(Debug)]
pub enum UpstreamSource {
    GitHub {
        owner: String,
        repo: String,
    },
    GitLab {
        instance: String,
        owner: String,
        project: String,
    },
    SourceHut {
        owner: String,
        repo: String,
    },
    PyPI {
        pname: String,
    },
    /// Directory listing-based source (GNU FTP, SourceForge, etc.)
    /// `base_url` is the directory listing URL, `pname` is the project name
    /// used to extract versions from filenames like `<pname>-<version>.tar.*`
    DirectoryListing {
        base_url: String,
        pname: String,
    },
    /// Custom script that outputs available versions, one per line to stdout.
    /// The `script_path` is a Nix store path obtained from
    /// `passthru.ekapkgs-update.update-script`.
    Script {
        script_path: String,
    },
}

/// Parse PyPI URL to extract package name
///
/// Matches URLs like:
/// - `https://files.pythonhosted.org/packages/.../package-1.0.0.tar.gz`
/// - `https://pypi.org/project/package/`
/// - `https://pypi.python.org/packages/.../package-1.0.0.tar.gz`
/// - `mirror://pypi/a/azure-mgmt-advisor/azure-mgmt-advisor-9.0.0.zip`
///
/// Returns the package name if found.
///
/// # Failure modes
///
/// All shapes that fail to parse collapse to `None`. The distinct branches
/// (malformed `mirror://pypi/` path, no regex match, heuristic miss on
/// `pythonhosted.org`, completely unrelated URL) are emitted at
/// `tracing::trace` level so the silent failure can be diagnosed without
/// changing the return type.
///
/// The hard-coded PyPI regex is compiled at most once via [`OnceLock`]; a
/// regex-compile bug surfaces as a panic at first call (via `expect`) rather
/// than as a silent `None`.
fn parse_pypi_url(url: &str) -> Option<String> {
    // Match mirror://pypi/{first-letter}/{package-name}/{filename}
    // Format: mirror://pypi/a/azure-mgmt-advisor/azure-mgmt-advisor-9.0.0.zip
    if url.starts_with("mirror://pypi/") {
        let parts: Vec<&str> = url.split('/').collect();
        // Expected format: ["mirror:", "", "pypi", "{letter}", "{package-name}", "{filename}"]
        // Extract package name from the path (4th element, 0-indexed)
        if let Some(package) = parts.get(4) {
            return Some((*package).to_owned());
        }
        trace!(
            "parse_pypi_url: mirror://pypi/ URL too short (got {} segments): {url}",
            parts.len()
        );
    }

    // Match pypi.org/project/{pname}
    static PYPI_PROJECT_REGEX: OnceLock<Regex> = OnceLock::new();
    let pypi_project_regex = PYPI_PROJECT_REGEX.get_or_init(|| {
        Regex::new(r"pypi\.(?:python\.)?org/project/([^/]+)")
            .expect("hard-coded PyPI project regex must compile")
    });
    if let Some(caps) = pypi_project_regex.captures(url) {
        return caps.get(1).map(|m| m.as_str().to_owned());
    }

    // Match files.pythonhosted.org or pypi.python.org packages
    // URL format: https://files.pythonhosted.org/packages/hash/hash/package-version.tar.gz
    // or https://files.pythonhosted.org/packages/source/p/package/package-version.tar.gz
    if url.contains("pythonhosted.org") || url.contains("pypi.python.org") {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        let segments: Vec<&str> = path.split('/').collect();
        if let Some(pos) = segments.iter().position(|s| *s == "source") {
            if let Some(name) = segments.get(pos + 2).filter(|n| !n.is_empty()) {
                if pos + 3 < segments.len() {
                    return Some((*name).to_owned());
                }
            }
        }
        let filename = segments.last().copied().unwrap_or_default();
        // Heuristic: the name ends before the first `-` that starts a version
        // (`zope.interface-5.0.tar.gz`, `foo_bar-1.0-py3-none-any.whl`).
        if let Some(name) = name_before_version(filename) {
            return Some(name.to_owned());
        }
        trace!("parse_pypi_url: pythonhosted heuristic: no `-<version>` in {filename}");
    } else {
        trace!("parse_pypi_url: URL does not match any PyPI shape: {url}");
    }

    None
}

/// The project name of a PyPI file name: everything before the first `-`
/// followed by a digit.
fn name_before_version(filename: &str) -> Option<&str> {
    let idx = filename
        .match_indices('-')
        .map(|(i, _)| i)
        .find(|&i| filename[i + 1..].starts_with(|c: char| c.is_ascii_digit()))?;
    Some(&filename[..idx]).filter(|name| !name.is_empty())
}

/// GitHub releases as [`Release`]s, leaving out drafts (unpublished, and
/// possibly without a tag).
fn published_github_releases(releases: Vec<crate::github::GithubRelease>) -> Vec<Release> {
    releases
        .into_iter()
        .filter(|r| !r.draft)
        .map(|r| Release {
            tag_name: r.tag_name,
            is_prerelease: r.prerelease,
        })
        .collect()
}

/// PyPI releases as [`Release`]s, leaving out yanked ones (every file
/// yanked, PEP 592) and ones without files: neither can be fetched or
/// installed. A release with only some files yanked is still available.
/// Prereleases are recognised by their version.
fn available_pypi_releases<I>(releases: I) -> Vec<Release>
where
    I: IntoIterator<Item = (String, Vec<crate::pypi::PypiArtifact>)>,
{
    releases
        .into_iter()
        .filter(|(_, files)| files.iter().any(|f| !f.yanked))
        .map(|(version, _)| Release {
            is_prerelease: version_order::is_prerelease(&version),
            tag_name: version,
        })
        .collect()
}

impl UpstreamSource {
    /// The repository name a fetcher for this upstream binds as `repo`, for
    /// upstreams whose releases are git tags (GitHub, GitLab, SourceHut).
    ///
    /// Other upstreams' `Release::tag_name` is a bare version, not a tag.
    pub fn git_repo_name(&self) -> Option<&str> {
        match self {
            UpstreamSource::GitHub { repo, .. } | UpstreamSource::SourceHut { repo, .. } => {
                Some(repo)
            },
            UpstreamSource::GitLab { project, .. } => project.rsplit('/').next(),
            _ => None,
        }
    }

    /// Parse a URL and return the appropriate UpstreamSource
    ///
    /// Tries to parse the URL as GitHub first, then GitLab, then SourceHut, then PyPI.
    ///
    /// # Arguments
    /// * `url` - Source URL to parse
    ///
    /// # Returns
    /// `Some(UpstreamSource)` if the URL matches a known VCS platform, `None` otherwise
    pub fn from_url(url: &str) -> Option<Self> {
        // Normalize mirror:// URLs to their real hosts before parsing.
        // mirror://github/owner/repo/... → https://github.com/owner/repo/...
        let normalized = if let Some(rest) = url.strip_prefix("mirror://github/") {
            format!("https://github.com/{rest}")
        } else {
            url.to_owned()
        };
        let url = &normalized;

        // Handle mirror://gnu/<pkg>/... and mirror://sourceforge/<pkg>/...
        // These map to directory listings where we scrape tarball filenames.
        if let Some(rest) = url.strip_prefix("mirror://gnu/") {
            // rest = "autoconf/autoconf-2.73.tar.xz" → pname = "autoconf"
            let pname = rest.split('/').next()?;
            return Some(UpstreamSource::DirectoryListing {
                base_url: format!("https://ftp.gnu.org/gnu/{pname}/"),
                pname: pname.to_owned(),
            });
        }
        if let Some(rest) = url.strip_prefix("mirror://sourceforge/") {
            // Also seen: mirror://sourceforge/project/<pkg>/... and
            // mirror://sourceforge//<pkg>/...
            let mut segments = rest.split('/').filter(|s| !s.is_empty()).peekable();
            if segments
                .peek()
                .is_some_and(|s| *s == "project" || *s == "projects")
            {
                segments.next();
            }
            let pname = segments.next()?;
            return Some(UpstreamSource::DirectoryListing {
                base_url: format!("https://sourceforge.net/projects/{pname}/files/"),
                pname: pname.to_owned(),
            });
        }

        if let Some(github_repo) = parse_github_url(url) {
            return Some(UpstreamSource::GitHub {
                owner: github_repo.owner,
                repo: github_repo.repo,
            });
        }
        if let Some(gitlab_project) = parse_gitlab_url(url) {
            return Some(UpstreamSource::GitLab {
                instance: gitlab_project.instance,
                owner: gitlab_project.owner,
                project: gitlab_project.project,
            });
        }
        if let Some(sourcehut_repo) = parse_sourcehut_url(url) {
            return Some(UpstreamSource::SourceHut {
                owner: sourcehut_repo.owner,
                repo: sourcehut_repo.repo,
            });
        }
        parse_pypi_url(url).map(|pypi_pname| UpstreamSource::PyPI { pname: pypi_pname })
    }

    /// Fetch all releases/tags from the upstream VCS platform without filtering
    ///
    /// Handles authentication tokens and release-to-tags fallback for each
    /// platform. Returns the full unfiltered list of releases.
    ///
    /// # Errors
    /// Returns an error if the API request fails.
    pub async fn fetch_all_releases(&self) -> anyhow::Result<Vec<Release>> {
        match self {
            UpstreamSource::GitHub { owner, repo } => {
                let token = crate::github::auth::read_token().await;

                if token.is_none() {
                    warn!(
                        "No GITHUB_TOKEN or GitHub App - using unauthenticated GitHub API (60 \
                         requests/hour rate limit)"
                    );
                }

                let all_releases = fetch_github_releases(owner, repo, token.as_deref()).await;
                if let Err(e) = &all_releases {
                    debug!("GitHub releases endpoint failed, falling back to tags: {e}");
                }

                let releases = all_releases.map(published_github_releases);
                releases_or_tags(releases, || async {
                    Ok(fetch_github_tags(owner, repo, token.as_deref())
                        .await?
                        .into_iter()
                        .map(|t| Release {
                            tag_name: t.name,
                            is_prerelease: false,
                        })
                        .collect())
                })
                .await
            },
            UpstreamSource::GitLab {
                instance,
                owner,
                project,
            } => {
                let token = env::var("GITLAB_TOKEN").ok();

                if token.is_none() {
                    warn!(
                        "GITLAB_TOKEN not set - using unauthenticated GitLab API (~300 \
                         requests/hour rate limit)"
                    );
                }

                let all_releases =
                    fetch_gitlab_releases(instance, owner, project, token.as_deref()).await;
                if let Err(e) = &all_releases {
                    debug!("GitLab releases endpoint failed, falling back to tags: {e}");
                }

                let releases = all_releases.map(|releases| {
                    releases
                        .into_iter()
                        .map(|r| Release {
                            tag_name: r.tag_name,
                            is_prerelease: r.upcoming_release,
                        })
                        .collect()
                });
                releases_or_tags(releases, || async {
                    Ok(
                        fetch_gitlab_tags(instance, owner, project, token.as_deref())
                            .await?
                            .into_iter()
                            .map(|t| Release {
                                tag_name: t.name,
                                is_prerelease: false,
                            })
                            .collect(),
                    )
                })
                .await
            },
            UpstreamSource::SourceHut { owner, repo } => {
                let token = env::var("SOURCEHUT_TOKEN").ok();

                if token.is_none() {
                    warn!(
                        "SOURCEHUT_TOKEN not set - using unauthenticated SourceHut API (limited \
                         rate limit)"
                    );
                }

                let tags = fetch_sourcehut_tags(owner, repo, token.as_deref()).await?;
                Ok(tags
                    .into_iter()
                    .map(|t| Release {
                        tag_name: t.name,
                        is_prerelease: false,
                    })
                    .collect())
            },
            UpstreamSource::PyPI { pname } => {
                let pypi_response = fetch_pypi_releases(pname).await?;
                Ok(available_pypi_releases(pypi_response.releases))
            },
            UpstreamSource::DirectoryListing { base_url, pname } => {
                fetch_directory_listing_releases(base_url, pname).await
            },
            UpstreamSource::Script { script_path } => fetch_script_releases(script_path).await,
        }
    }

    /// Get the best compatible release based on a version policy
    ///
    /// Fetches all releases/tags from the VCS platform and filters them with
    /// `policy` (semver strategy, prereleases, version regex, allowed
    /// suffixes) to find the best match for the current version.
    ///
    /// # Arguments
    /// * `current_version` - The current version to compare against
    /// * `policy` - The version policy to apply
    /// * `version_prefix` - Optional version prefix to filter releases (e.g., "1.2" for v1_2
    ///   variants)
    /// * `explicit_version` - Return exactly this version (no other filtering)
    ///
    /// # Returns
    /// The best compatible release information
    ///
    /// # Errors
    /// Returns an error if the API request fails or no compatible releases are found
    pub async fn get_compatible_release(
        &self,
        current_version: &str,
        policy: &VersionPolicy,
        version_prefix: Option<&str>,
        explicit_version: Option<&str>,
    ) -> anyhow::Result<Release> {
        let releases = self.fetch_all_releases().await?;
        let result = find_best_release(
            releases,
            current_version,
            policy,
            version_prefix,
            explicit_version,
        );
        let Some(target) = explicit_version else {
            return result;
        };
        let Err(err) = result else {
            return result;
        };

        // A tag is often pushed some time before its release is published.
        // Watch sees it earlier (GitHub's `releases.atom` lists bare tags), so
        // the explicit target can be a tag the releases endpoint doesn't know
        // yet. Look it up among the tags before giving up.
        let tags = match self.fetch_tag_releases().await {
            Ok(Some(tags)) => tags,
            Ok(None) => return Err(err),
            // A throttled tag lookup says nothing about the version: report
            // the rate limit, not a missing version (a package failure).
            Err(tag_err)
                if HttpStatusError::find(&tag_err)
                    .is_some_and(HttpStatusError::is_rate_limited) =>
            {
                return Err(tag_err);
            },
            Err(tag_err) => {
                debug!("Tag lookup for explicit version {target} failed: {tag_err:#}");
                return Err(err);
            },
        };
        match find_explicit_release(tags, target, policy.version_regex.as_deref()) {
            Some(release) => {
                info!(
                    "Version {target} has no release yet; using tag {}",
                    release.tag_name
                );
                Ok(release)
            },
            None => Err(err),
        }
    }

    /// Fetch the repository's tags as releases, for platforms whose releases
    /// are a subset of their tags (GitHub, GitLab).
    ///
    /// Returns `None` for upstreams without a separate tags endpoint (their
    /// [`fetch_all_releases`](Self::fetch_all_releases) already lists tags,
    /// or they have no tags at all).
    async fn fetch_tag_releases(&self) -> anyhow::Result<Option<Vec<Release>>> {
        let tags: Vec<String> = match self {
            UpstreamSource::GitHub { owner, repo } => {
                let token = crate::github::auth::read_token().await;
                fetch_github_tags(owner, repo, token.as_deref())
                    .await?
                    .into_iter()
                    .map(|t| t.name)
                    .collect()
            },
            UpstreamSource::GitLab {
                instance,
                owner,
                project,
            } => {
                let token = env::var("GITLAB_TOKEN").ok();
                fetch_gitlab_tags(instance, owner, project, token.as_deref())
                    .await?
                    .into_iter()
                    .map(|t| t.name)
                    .collect()
            },
            UpstreamSource::SourceHut { .. }
            | UpstreamSource::PyPI { .. }
            | UpstreamSource::DirectoryListing { .. }
            | UpstreamSource::Script { .. } => return Ok(None),
        };
        Ok(Some(
            tags.into_iter()
                .map(|tag_name| Release {
                    tag_name,
                    is_prerelease: false,
                })
                .collect(),
        ))
    }

    /// Get a human-readable description of this source
    pub fn description(&self) -> String {
        match self {
            UpstreamSource::GitHub { owner, repo } => format!("GitHub repo: {owner}/{repo}"),
            UpstreamSource::GitLab {
                instance,
                owner,
                project,
            } => {
                format!("GitLab project: {instance}/{owner}/{project}")
            },
            UpstreamSource::SourceHut { owner, repo } => {
                format!("SourceHut repo: {owner}/{repo}")
            },
            UpstreamSource::PyPI { pname } => format!("PyPI package: {pname}"),
            UpstreamSource::DirectoryListing { base_url, pname } => {
                format!("Directory listing: {pname} ({base_url})")
            },
            UpstreamSource::Script { script_path } => {
                format!("Custom script: {script_path}")
            },
        }
    }

    /// Returns a canonical type string for database storage and feed routing.
    pub fn source_type(&self) -> &'static str {
        match self {
            Self::GitHub { .. } => "github",
            Self::GitLab { .. } => "gitlab",
            Self::SourceHut { .. } => "sourcehut",
            Self::PyPI { .. } => "pypi",
            Self::DirectoryListing { .. } => "directory",
            Self::Script { .. } => "script",
        }
    }

    /// The rate-limit domain of the source's API: its type, plus the instance
    /// for GitLab (gitlab.com and gitlab.gnome.org throttle independently).
    pub fn api_platform(&self) -> String {
        match self {
            Self::GitLab { instance, .. } => format!("gitlab:{instance}"),
            other => other.source_type().to_owned(),
        }
    }

    /// Returns a canonical key string for database lookups.
    ///
    /// - GitHub: `"owner/repo"`
    /// - GitLab: `"owner/project"`
    /// - SourceHut: `"~owner/repo"`
    /// - PyPI: `"pname"`
    /// - DirectoryListing: the `base_url`
    pub fn source_key(&self) -> String {
        match self {
            Self::GitHub { owner, repo } => format!("{owner}/{repo}"),
            Self::GitLab { owner, project, .. } => format!("{owner}/{project}"),
            // `owner` keeps the `~` of the URL (`parse_sourcehut_url`).
            Self::SourceHut { owner, repo } => {
                format!("~{}/{repo}", owner.trim_start_matches('~'))
            },
            Self::PyPI { pname } => pname.clone(),
            Self::DirectoryListing { base_url, .. } => base_url.clone(),
            Self::Script { script_path } => script_path.clone(),
        }
    }

    /// Returns the hosting instance, if applicable.
    ///
    /// Only meaningful for GitLab (e.g. `"gitlab.freedesktop.org"`).
    /// Returns `None` for all other source types.
    pub fn instance(&self) -> Option<&str> {
        match self {
            Self::GitLab { instance, .. } => Some(instance),
            Self::GitHub { .. }
            | Self::SourceHut { .. }
            | Self::PyPI { .. }
            | Self::DirectoryListing { .. }
            | Self::Script { .. } => None,
        }
    }

    /// RSS/Atom feed URLs the platform provides natively, in the order they
    /// should be tried (the first one with entries wins).
    ///
    /// - GitHub: `releases.atom`, then `tags.atom` — mirroring the API path,
    ///   which falls back to tags for projects that don't publish releases.
    ///   Without the tags feed, every tags-only project would hit the REST API
    ///   on every poll and exhaust the rate limit.
    /// - PyPI: `https://pypi.org/rss/project/{pname}/releases.xml`
    /// - Others: empty (use API polling instead)
    pub fn feed_urls(&self) -> Vec<String> {
        match self {
            Self::GitHub { owner, repo } => vec![
                format!("https://github.com/{owner}/{repo}/releases.atom"),
                format!("https://github.com/{owner}/{repo}/tags.atom"),
            ],
            Self::PyPI { pname } => {
                vec![format!("https://pypi.org/rss/project/{pname}/releases.xml")]
            },
            Self::GitLab { .. }
            | Self::SourceHut { .. }
            | Self::DirectoryListing { .. }
            | Self::Script { .. } => Vec::new(),
        }
    }
}

/// The releases a releases endpoint returned, or the project's tags when it
/// failed or listed none (projects that only push tags). Shared by GitHub and
/// GitLab, so a tags-only project is never reported as having no releases.
pub(crate) async fn releases_or_tags<F, Fut>(
    releases: anyhow::Result<Vec<Release>>,
    tags: F,
) -> anyhow::Result<Vec<Release>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Vec<Release>>>,
{
    match releases {
        Ok(releases) if !releases.is_empty() => Ok(releases),
        Ok(_) => {
            debug!("Releases endpoint listed nothing, falling back to tags");
            tags().await
        },
        Err(_) => tags().await,
    }
}

/// Find the release whose tag name or resolved version is `target_version`.
///
/// A tag `version_regex` doesn't match (e.g. an unrelated `vscode-v0.2.0` tag
/// next to the project's own) is not a match. The version is read as for a
/// package at `target_version` ([`Release::resolved_version`]), so a
/// target selected that way (`3.12.0` from `libnl3_12_0`) is found.
pub fn find_explicit_release(
    releases: Vec<Release>,
    target_version: &str,
    version_regex: Option<&str>,
) -> Option<Release> {
    releases.into_iter().find(|release| {
        release.tag_name == target_version
            || release
                .resolved_version(version_regex, target_version)
                .is_ok_and(|version| version == target_version)
    })
}

/// Find the best compatible release from a list based on a version policy
///
/// Filters releases by (see [`Release::matches`]):
/// 1. Excluding prereleases (unless the policy includes them)
/// 2. Excluding versions with a suffix the policy does not allow
/// 3. Filtering by version prefix if provided (e.g., only "1.2.*" releases)
/// 4. Checking version compatibility with the policy's strategy
/// 5. Returns the newest compatible version
///
/// # Arguments
/// * `releases` - List of releases to filter
/// * `current_version` - Current version to compare against
/// * `policy` - Version policy to apply
/// * `version_prefix` - Optional version prefix to filter releases (e.g., "1.2" for v1_2 variants)
/// * `explicit_version` - Return exactly this version; the policy's filters are not applied
///
/// # Returns
/// The best matching release
///
/// # Errors
/// Returns an error if no compatible releases are found
pub fn find_best_release(
    releases: Vec<Release>,
    current_version: &str,
    policy: &VersionPolicy,
    version_prefix: Option<&str>,
    explicit_version: Option<&str>,
) -> anyhow::Result<Release> {
    // If explicit version is specified, find and return that exact version.
    // We consume the vector so the matched release is moved out instead of cloned.
    if let Some(target_version) = explicit_version {
        return find_explicit_release(releases, target_version, policy.version_regex.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Explicit version '{target_version}' not found in available releases"
                )
            });
    }

    // Sort all releases by version descending (newest first) so we can
    // short-circuit as soon as we find the first compatible release.
    // The sort key is the version the filters see: with a `version_regex`,
    // the captured version (tags it doesn't match sort by their prefix-stripped
    // version; they are rejected by the filter anyway).
    let sort_key = |r: &Release| {
        r.resolved_version(policy.version_regex.as_deref(), current_version)
            .unwrap_or_else(|_| r.version_like(current_version).into_owned())
    };
    let mut releases: Vec<(String, Release)> =
        releases.into_iter().map(|r| (sort_key(&r), r)).collect();
    releases.sort_by(|(a, _), (b, _)| version_cmp_desc(a, b));

    // Return the first (newest) release that passes all filters.
    releases
        .into_iter()
        .map(|(_, r)| r)
        .find(|r| r.matches(current_version, policy, version_prefix))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No compatible releases found for version {current_version} with strategy {}",
                policy.strategy
            )
        })
}

/// Compare two version strings descendingly (newest first), using
/// [`compare_version_components`] (a total order, as `sort_by` requires).
fn version_cmp_desc(a: &str, b: &str) -> std::cmp::Ordering {
    compare_version_components(b, a)
}

/// Extract version from tag name by pruning leading non-numerical characters
/// and truncating '-unstable' suffixes
///
/// Drops the name in front of the version (see [`version_start`]),
/// and truncates everything from '-unstable' onwards if present.
/// This handles various tag naming conventions like "v1.0.0", "release-1.0.0", "version-2.3.4",
/// etc., as well as unstable versions like "1.2.3-unstable-2024-01-01".
///
/// # Arguments
/// * `tag` - The tag name to extract version from
///
/// # Returns
/// The version string with leading non-numerical characters removed and '-unstable' suffix
/// truncated
///
/// # Example
/// ```
/// use ekapkgs_update::vcs_sources::extract_version_from_tag;
///
/// assert_eq!(extract_version_from_tag("v1.0.0"), "1.0.0");
/// assert_eq!(extract_version_from_tag("release-2.3.4"), "2.3.4");
/// assert_eq!(extract_version_from_tag("version-1.2.3"), "1.2.3");
/// assert_eq!(extract_version_from_tag("1.0.0"), "1.0.0");
/// assert_eq!(extract_version_from_tag("lz4-1.9.4"), "1.9.4");
/// assert_eq!(extract_version_from_tag("e2fsprogs-v1.47.0"), "1.47.0");
/// assert_eq!(extract_version_from_tag("python3.12-3.12.1"), "3.12.1");
/// assert_eq!(extract_version_from_tag("1.2.3-unstable"), "1.2.3");
/// assert_eq!(
///     extract_version_from_tag("v2.0.0-unstable-2024-01-01"),
///     "2.0.0"
/// );
/// ```
pub fn extract_version_from_tag(tag: &str) -> &str {
    let version = version_start(tag).map_or(tag, |pos| &tag[pos..]);
    truncate_unstable(version)
}

/// Truncate a '-unstable' suffix if present.
fn truncate_unstable(version: &str) -> &str {
    version
        .find("-unstable")
        .map_or(version, |unstable_pos| &version[..unstable_pos])
}

/// [`extract_version_from_tag`] for a package at `current_version`.
///
/// An underscore-separated tag whose name ends in digits (`libnl3_12_0`,
/// `gtk2_24_33`, `SDL2_2_30_0`) is ambiguous: the digits glued to the name
/// may be the name's (`SDL2`, `hdf5`) or the version's major (libnl's tags
/// spell `3.12.0` as `libnl3_12_0`). Without context they are the name's
/// (`12_0`). When the package's version has as many numbers as the version
/// including them, and not as many as the one without, they are the
/// version's:
///
/// ```
/// use ekapkgs_update::vcs_sources::extract_version_from_tag_like;
///
/// assert_eq!(extract_version_from_tag_like("libnl3_12_0", "3.11.0"), "3_12_0");
/// assert_eq!(extract_version_from_tag_like("gtk2_24_33", "2.24.32"), "2_24_33");
/// assert_eq!(extract_version_from_tag_like("SDL2_2_30_0", "2.28.5"), "2_30_0");
/// assert_eq!(extract_version_from_tag_like("lz4-1.9.4", "1.9.3"), "1.9.4");
/// ```
///
/// Only tags whose version (after the name's digits) is digits and
/// underscores alone qualify, so dotted (`hdf5_1.14.6`) and suffixed
/// (`hdf5_1_10_9-base`) versions are read as [`extract_version_from_tag`]
/// reads them.
pub fn extract_version_from_tag_like<'a>(tag: &'a str, current_version: &str) -> &'a str {
    let version = extract_version_from_tag(tag);
    let Some(glued) = glued_version_start(tag) else {
        return version;
    };
    let glued_version = truncate_unstable(&tag[glued..]);
    let wanted = number_count(current_version);
    if number_count(glued_version) == wanted && number_count(version) != wanted {
        glued_version
    } else {
        version
    }
}

/// Number of digit runs in `version` (`3.11.0` and `3_12_0`: 3).
fn number_count(version: &str) -> usize {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|run| !run.is_empty())
        .count()
}

/// Where the version would start if the digits glued to the end of the name
/// in front of it belonged to it: `libnl3_12_0` → `3_12_0`. Only for a
/// version of digits and underscores alone (see
/// [`extract_version_from_tag_like`]) behind `_`, after digits that follow a
/// letter.
fn glued_version_start(tag: &str) -> Option<usize> {
    let pos = version_start(tag)?;
    let bytes = tag.as_bytes();
    let version = &bytes[pos..];
    if pos < 2
        || bytes[pos - 1] != b'_'
        || !version.first().is_some_and(u8::is_ascii_digit)
        || !version.iter().all(|b| b.is_ascii_digit() || *b == b'_')
    {
        return None;
    }
    let digits = bytes[..pos - 1]
        .iter()
        .rev()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let start = pos - 1 - digits;
    (digits > 0 && start > 0 && bytes[start - 1].is_ascii_alphabetic()).then_some(start)
}

/// Where the version starts in `tag`.
///
/// A version starts a token: at the start of the tag, after a separator
/// (`-`, `_`, `/`, space), or after a `v`/`r` prefix that itself starts a
/// token (`v1.2`, `release/v1.2`, `x264-r3108`). Digits inside a name
/// (`e2fsprogs`, `lz4`, `python3.12`) never start one. When the first
/// candidate is a bare number directly followed by a longer dotted version
/// (`v8-12.0.1`), that one is the version.
///
/// Without any candidate, the first digit (`foo1.2`).
fn version_start(tag: &str) -> Option<usize> {
    let bytes = tag.as_bytes();
    let separator = |i: usize| i == 0 || matches!(bytes[i - 1], b'-' | b'_' | b'/' | b' ');
    let candidates: Vec<usize> = (0..bytes.len())
        .filter(|&i| bytes[i].is_ascii_digit())
        .filter(|&i| {
            separator(i) || (matches!(bytes[i - 1], b'v' | b'V' | b'r' | b'R') && separator(i - 1))
        })
        .collect();
    let Some(&first) = candidates.first() else {
        return tag.find(|c: char| c.is_ascii_digit());
    };

    // Leading run of digits and dots, and its number of components.
    let run = |i: usize| {
        let len = bytes[i..]
            .iter()
            .take_while(|b| b.is_ascii_digit() || **b == b'.')
            .count();
        (
            len,
            tag[i..i + len].split('.').filter(|c| !c.is_empty()).count(),
        )
    };
    let mut pos = first;
    for &next in &candidates[1..] {
        let (len, parts) = run(pos);
        let follows = pos + len + 1 == next || pos + len + 2 == next;
        if !follows || !matches!(bytes[pos + len], b'-' | b'_') {
            break;
        }
        let (_, next_parts) = run(next);
        if parts == 1 && next_parts > 1 {
            pos = next;
        } else {
            break;
        }
    }
    Some(pos)
}

/// A version separated by underscores only (`2_6_0`, `1_1_1w`, from tags like
/// `R_2_6_0`, `OpenSSL_1_1_1w`, `curl-8_5_0`) with its underscores between
/// digits turned into dots, the way packages write it. Versions with a dot
/// are returned as they are.
pub fn underscores_as_dots(version: &str) -> Cow<'_, str> {
    let bytes = version.as_bytes();
    let between_digits = |i: usize| {
        i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
    };
    if version.contains('.') || !(0..bytes.len()).any(|i| bytes[i] == b'_' && between_digits(i)) {
        return Cow::Borrowed(version);
    }
    let dotted: String = version
        .char_indices()
        .map(|(i, c)| {
            if c == '_' && between_digits(i) {
                '.'
            } else {
                c
            }
        })
        .collect();
    Cow::Owned(dotted)
}

/// Extract version from tag name using a custom regex pattern
///
/// Uses a provided regular expression to extract the version from a tag name.
/// The regex should contain one capture group that captures the version, or
/// alternatives that each capture it (`^(?:NSS_([0-9_]+)_RTM|v([0-9.]+))$`).
///
/// # Arguments
/// * `tag` - The tag name to extract version from
/// * `regex_pattern` - The regex pattern with a capture group for the version
///
/// # Returns
/// The extracted version string from the first capture group that matched
///
/// # Errors
/// Returns an error if the regex pattern is invalid or doesn't match the tag
///
/// # Example
/// ```
/// # use ekapkgs_update::vcs_sources::extract_version_with_regex;
/// # fn main() -> anyhow::Result<()> {
/// assert_eq!(extract_version_with_regex("jq-1.6", r"jq-(.*)")?, "1.6");
/// assert_eq!(
///     extract_version_with_regex("release/v2.3.4", r"release/v(.*)")?,
///     "2.3.4"
/// );
/// # Ok(())
/// # }
/// ```
pub fn extract_version_with_regex(tag: &str, regex_pattern: &str) -> anyhow::Result<String> {
    use regex::Regex;

    let re = Regex::new(regex_pattern)
        .with_context(|| format!("Invalid version regex pattern: {regex_pattern}"))?;

    let captures = re
        .captures(tag)
        .with_context(|| format!("Version regex '{regex_pattern}' did not match tag '{tag}'"))?;

    // The first capture group that matched: one group, or alternatives each
    // capturing the version (`^(?:NSS_([0-9_]+)_RTM|v([0-9.]+))$`)
    let version = captures
        .iter()
        .skip(1)
        .flatten()
        .next()
        .with_context(|| format!("Version regex '{regex_pattern}' must have a capture group"))?
        .as_str()
        .to_owned();

    Ok(version)
}

/// Check whether a version string contains common prerelease indicators
/// (alpha, beta, rc, dev, pre) that the upstream API may not have flagged.
pub fn version_looks_prerelease(version: &str) -> bool {
    version_order::is_prerelease(version)
}

/// A version without its common prefix: `v1.2`, `version-1.2` and
/// revision numbers `r123` (an `r` directly followed by a digit).
fn strip_version_prefix(version: &str) -> &str {
    let version = version
        .trim_start_matches('v')
        .trim_start_matches("version-");
    version
        .strip_prefix('r')
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(version)
}

/// Check if a new version is acceptable based on the semver strategy
///
/// # Arguments
/// * `current` - Current version string
/// * `new` - New version string
/// * `strategy` - The semver update strategy to apply
///
/// # Returns
/// `true` if the new version satisfies the strategy constraints, `false` otherwise.
///
/// Versions are compared with [`compare_version_components`], so prereleases
/// (`1.0.0rc1`) rank below their release and 4-component or date versions
/// compare numerically. `Minor`/`Patch` require the first one/two
/// dot-separated numbers to match (`2024.01.15 -> 2024.02.01` is a minor
/// update). Dot-less versions (`137`, `20240115`, `2024-01-15`) are accepted
/// under `Latest`/`Major` only, and never across schemes: a dotted version
/// against a dot-less one, or a dot-less date against a dot-less counter.
///
/// # Examples
/// ```
/// use ekapkgs_update::vcs_sources::{SemverStrategy, is_version_acceptable};
///
/// // Latest strategy accepts any newer version
/// assert!(is_version_acceptable(
///     "1.0.0",
///     "2.0.0",
///     SemverStrategy::Latest
/// ));
/// assert!(is_version_acceptable(
///     "1.0.0",
///     "1.1.0",
///     SemverStrategy::Latest
/// ));
///
/// // Minor strategy only accepts same major version
/// assert!(is_version_acceptable(
///     "1.0.0",
///     "1.1.0",
///     SemverStrategy::Minor
/// ));
/// assert!(!is_version_acceptable(
///     "1.0.0",
///     "2.0.0",
///     SemverStrategy::Minor
/// ));
///
/// // Patch strategy only accepts same major.minor version
/// assert!(is_version_acceptable(
///     "1.0.0",
///     "1.0.1",
///     SemverStrategy::Patch
/// ));
/// assert!(!is_version_acceptable(
///     "1.0.0",
///     "1.1.0",
///     SemverStrategy::Patch
/// ));
/// ```
pub fn is_version_acceptable(current: &str, new: &str, strategy: SemverStrategy) -> bool {
    use std::cmp::Ordering;

    let clean_current = strip_version_prefix(current);
    let clean_new = strip_version_prefix(new);

    let starts_with_digit = |v: &str| v.starts_with(|c: char| c.is_ascii_digit());
    if !starts_with_digit(clean_current) || !starts_with_digit(clean_new) {
        debug!(
            "Rejecting non-numeric version (current: {}, new: {})",
            clean_current, clean_new
        );
        return false;
    }

    // A dotted version (`1.2`) and a dot-less one (`137`, `20240115`,
    // `2024-01-15`) are different schemes: `1.13.1 -> 120715` is a stray tag,
    // not an update. Likewise a dot-less date and a dot-less counter.
    let dotted = |v: &str| v.split('-').next().unwrap_or(v).contains('.');
    let single = !dotted(clean_current);
    if single != !dotted(clean_new)
        || (single && is_date_like(clean_current) != is_date_like(clean_new))
    {
        debug!(
            "Rejecting version scheme change (current: {}, new: {})",
            clean_current, clean_new
        );
        return false;
    }

    match compare_version_components(clean_new, clean_current) {
        Ordering::Greater => {},
        Ordering::Equal => {
            debug!("Rejecting same version: {} -> {} (no change)", current, new);
            return false;
        },
        Ordering::Less => {
            debug!(
                "Rejecting downgrade: {} -> {} (current version is newer)",
                current, new
            );
            return false;
        },
    }

    // How many leading components must match.
    let fixed = match strategy {
        SemverStrategy::Latest | SemverStrategy::Major => return true,
        SemverStrategy::Minor => 1,
        SemverStrategy::Patch => 2,
    };
    if single {
        debug!(
            "Version '{}' has no minor component, cannot apply {} strategy. Skipping update.",
            clean_current, strategy
        );
        return false;
    }
    match (
        leading_components(clean_current, fixed),
        leading_components(clean_new, fixed),
    ) {
        (Some(c), Some(n)) => c == n,
        _ => {
            debug!(
                "Version '{}' or '{}' has non-numeric leading components, cannot apply {} \
                 strategy",
                clean_current, clean_new, strategy
            );
            false
        },
    }
}

/// The first `count` dot-separated components of `version` (before any
/// `-` suffix) as numbers, missing ones as `0` (`1.9` → `[1, 9]`,
/// `2024.01.15` → `[2024, 1]`, `4.7.0rc1` → `[4, 7]`). `None` when one of
/// them doesn't start with a number.
fn leading_components(version: &str, count: usize) -> Option<Vec<u64>> {
    let base = version.split('-').next().unwrap_or(version);
    let mut parts = base.split('.');
    (0..count)
        .map(|_| match parts.next() {
            None => Some(0),
            Some(part) => {
                let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            },
        })
        .collect()
}

/// Whether a version starts with a date: a year (`2024`, `2024-01-15`,
/// `2024.01`) or `YYYYMMDD` (`20240115`).
fn is_date_like(version: &str) -> bool {
    let digits: String = version.chars().take_while(char::is_ascii_digit).collect();
    let year_like = |y: &str| y.parse::<u32>().is_ok_and(|y| (1970..2100).contains(&y));
    match digits.len() {
        4 => year_like(&digits),
        8 => year_like(&digits[..4]),
        _ => false,
    }
}

/// Fetch release versions by running a custom script.
///
/// Executes the script at `script_path` and parses stdout as one version per
/// line. Empty lines are skipped. The script is expected to exit 0 on success.
///
/// # Errors
/// Returns an error if the script fails to execute or exits with a non-zero
/// status code.
async fn fetch_script_releases(script_path: &str) -> anyhow::Result<Vec<Release>> {
    info!("Running update-script: {}", script_path);

    let output = Command::new(script_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .with_context(|| format!("Failed to execute update-script: {script_path}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "update-script exited with status {}: {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let releases: Vec<Release> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|version| Release {
            tag_name: version.to_owned(),
            is_prerelease: version_looks_prerelease(version),
        })
        .collect();

    debug!(
        "update-script produced {} releases from {}",
        releases.len(),
        script_path
    );

    Ok(releases)
}

/// Fetch release versions from an HTTP directory listing.
///
/// Scrapes an HTML directory listing page for tarball filenames matching
/// `<pname>-<version>.tar.*` and returns them as `Release` objects.
async fn fetch_directory_listing_releases(
    base_url: &str,
    pname: &str,
) -> anyhow::Result<Vec<Release>> {
    use regex::Regex;

    let client = crate::http::client();
    let response = client
        .get(base_url)
        .header("User-Agent", "ekapkgs-update")
        .send()
        .await
        .with_context(|| format!("GET {base_url}"))?;

    if !response.status().is_success() {
        return Err(HttpStatusError::from_response("Directory listing request", &response).into());
    }

    let body = response.text().await?;

    // Match tarball filenames: <pname>-<version>.tar.{gz,xz,bz2,lz,zst}
    let pattern = format!(
        r"(?i){}-([0-9][0-9a-zA-Z._-]*)\.tar\.(?:gz|xz|bz2|lz|zst)",
        regex::escape(pname)
    );
    let re = Regex::new(&pattern)?;

    let mut seen = std::collections::HashSet::new();
    let mut releases = Vec::new();

    for caps in re.captures_iter(&body) {
        let version = caps.get(1).unwrap().as_str().to_owned();
        if seen.insert(version.clone()) {
            releases.push(Release {
                tag_name: version,
                is_prerelease: false,
            });
        }
    }

    debug!(
        "Found {} releases for {} from {}",
        releases.len(),
        pname,
        base_url
    );

    Ok(releases)
}

#[cfg(test)]
mod tests;
