//! Release assets that are not downloadable yet.
//!
//! Upstreams often push a tag, then create the GitHub release and upload its
//! assets minutes to hours later (pkl 0.33.2: tag and draft at 18:49, assets
//! at 19:19, published at 19:58). An update started in between fails to
//! fetch `https://github.com/<o>/<r>/releases/download/<tag>/<file>` with a
//! 404. That is not the package's fault, so the first such failure at a
//! version holds the version back for [`ASSETS_RETRY_HOURS`] (a skipped
//! update, [`crate::database::Database::record_skipped_update_until`])
//! instead of the 2-day failure backoff. A second one at the same version is
//! a real failure: the tag may be gone for good (opencode 2.6.2 was pushed,
//! then deleted) or the asset renamed, and only the failure path backs off
//! for longer and lets a Claude fix try.

use std::sync::OnceLock;

use regex::Regex;

use crate::vcs_sources::{extract_version_from_tag, underscores_as_dots};

/// How long a version whose release assets were missing is held back before
/// it is tried again.
pub(super) const ASSETS_RETRY_HOURS: i64 = 4;

/// `skipped_reason` prefix of a version held back by [`hold_decision`].
pub(super) const ASSETS_REASON: &str = "release assets not published yet";

/// The GitHub release asset of `version` that a fetch in `log` could not
/// find (404), as its URL. Only `releases/download/<tag>/` URLs whose tag
/// names `version` count: a missing asset of another release (a pinned
/// component) is an ordinary failure.
pub(super) fn missing_release_asset<'a>(log: &'a str, version: &str) -> Option<&'a str> {
    static URL: OnceLock<Regex> = OnceLock::new();
    let url = URL.get_or_init(|| {
        Regex::new(
            r#"https://github\.com/[^/\s'"]+/[^/\s'"]+/releases/download/([^/\s'"]+)/[^\s'"]+"#,
        )
        .expect("hard-coded release asset regex must compile")
    });
    if !is_not_found(log) {
        return None;
    }
    url.captures_iter(log).find_map(|caps| {
        let tag = caps.get(1)?.as_str();
        names_version(tag, version).then(|| caps.get(0).map_or("", |m| m.as_str()))
    })
}

/// Whether a fetch in `log` was answered 404: curl (`fetchurl`: `The
/// requested URL returned error: 404`), Nix's own downloads (`HTTP error
/// 404`, `nix store prefetch-file`) or a status line (`404 Not Found`).
fn is_not_found(log: &str) -> bool {
    ["returned error: 404", "HTTP error 404", "404 Not Found"]
        .iter()
        .any(|marker| log.contains(marker))
}

/// Whether release tag `tag` is the release of `version` (`v2.6.3`,
/// `0.33.2`, `cli-v1.2.0`, `R_2_6_0`).
fn names_version(tag: &str, version: &str) -> bool {
    tag == version || underscores_as_dots(extract_version_from_tag(tag)) == version
}

/// What to do with a failed update whose release assets were missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssetsDecision {
    /// Not a missing release asset of the target: an ordinary failure.
    NotApplicable,
    /// First time at this version: hold it back for [`ASSETS_RETRY_HOURS`].
    Hold,
    /// Already held back once at this version: an ordinary failure (the tag
    /// may never get its assets).
    Fail,
}

/// Decide how to record a failed update to `version` with `log`.
/// `previous_hold` is the row's current skipped version and reason.
pub(super) fn hold_decision(
    log: &str,
    version: &str,
    previous_hold: Option<(&str, &str)>,
) -> AssetsDecision {
    if missing_release_asset(log, version).is_none() {
        return AssetsDecision::NotApplicable;
    }
    match previous_hold {
        Some((held, reason)) if held == version && reason.starts_with(ASSETS_REASON) => {
            AssetsDecision::Fail
        },
        _ => AssetsDecision::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURL_404: &str = "\
error: cannot download opencode-linux-x64.tar.gz from any mirror
       > trying https://github.com/anomalyco/opencode/releases/download/v2.6.3/opencode-linux-x64.tar.gz
       > curl: (22) The requested URL returned error: 404
";

    const PREFETCH_404: &str = "error: unable to download \
        'https://github.com/apple/pkl/releases/download/0.33.2/pkl-linux-aarch64': HTTP error 404";

    #[test]
    fn missing_release_asset_cases() {
        for (log, version, expected) in [
            (
                CURL_404,
                "2.6.3",
                Some(
                    "https://github.com/anomalyco/opencode/releases/download/v2.6.3/\
                     opencode-linux-x64.tar.gz",
                ),
            ),
            (
                PREFETCH_404,
                "0.33.2",
                Some("https://github.com/apple/pkl/releases/download/0.33.2/pkl-linux-aarch64"),
            ),
            // Another release's asset (a pinned component): not the target.
            (CURL_404, "2.6.4", None),
            (CURL_404, "2.6", None),
            // Not a 404 (a hash mismatch, a 500).
            (
                "trying https://github.com/o/r/releases/download/v1.0/x.tar.gz\n\
                 curl: (22) The requested URL returned error: 500",
                "1.0",
                None,
            ),
            // A 404 of a source archive, not a release asset.
            (
                "trying https://github.com/o/r/archive/v1.0.tar.gz\n\
                 curl: (22) The requested URL returned error: 404",
                "1.0",
                None,
            ),
            // Monorepo and underscore tags.
            (
                "'https://github.com/o/r/releases/download/cli-v1.2.0/cli.zip': HTTP error 404",
                "1.2.0",
                Some("https://github.com/o/r/releases/download/cli-v1.2.0/cli.zip"),
            ),
            (
                "https://github.com/o/r/releases/download/R_2_6_0/r.tgz 404 Not Found",
                "2.6.0",
                Some("https://github.com/o/r/releases/download/R_2_6_0/r.tgz"),
            ),
        ] {
            assert_eq!(
                missing_release_asset(log, version),
                expected,
                "{version}: {log}"
            );
        }
    }

    #[test]
    fn hold_decision_cases() {
        let reason = format!("{ASSETS_REASON}: https://github.com/o/r/releases/download/v1/x");
        for (log, version, previous, expected) in [
            (CURL_404, "2.6.3", None, AssetsDecision::Hold),
            // Held back for an older version, or for another reason: hold.
            (
                CURL_404,
                "2.6.3",
                Some(("2.6.2", reason.as_str())),
                AssetsDecision::Hold,
            ),
            (
                CURL_404,
                "2.6.3",
                Some(("2.6.3", "built 2.6.3, PR declined")),
                AssetsDecision::Hold,
            ),
            // Held back once already at this version: a real failure.
            (
                CURL_404,
                "2.6.3",
                Some(("2.6.3", reason.as_str())),
                AssetsDecision::Fail,
            ),
            (
                "error: hash mismatch",
                "2.6.3",
                None,
                AssetsDecision::NotApplicable,
            ),
            (
                "error: hash mismatch",
                "2.6.3",
                Some(("2.6.3", reason.as_str())),
                AssetsDecision::NotApplicable,
            ),
        ] {
            assert_eq!(
                hold_decision(log, version, previous),
                expected,
                "{version} {previous:?}"
            );
        }
    }
}
