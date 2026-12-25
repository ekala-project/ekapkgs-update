//! The tag shape of a package's release line, read from its own source URL.
//!
//! Repositories often tag several release lines: biome tags its CLI
//! `@biomejs/biome@2.6.12` next to `@biomejs/js-api@6.1.0`, libmongocrypt
//! tags `pymongocrypt-1.21.4` next to `node-v6.0.1`, nss tags
//! `NSS_3_135_RTM` next to a 2003 `nss377_20030613`, and mcpp tags `2.7.2.3`
//! next to Debian's `debian/2.7-3`. Stripping the prefix in front of the
//! version reads all of them as candidates, and the highest wins, whatever
//! line it belongs to.
//!
//! The package's source names the tag it was built from
//! (`…/archive/refs/tags/@biomejs/biome@2.5.6.tar.gz` at version `2.5.6`),
//! and the expression builds that tag from the version, so what surrounds
//! the version in it is the shape of the tags the package can follow. That
//! shape, as a `version-regex`, keeps the selection on the package's line.
//!
//! Plain tags (`v1.2.3`, `1.2.3`) are accepted besides the shape: a project
//! that moves from prefixed tags to plain ones (hdf5's `hdf5_2.1.0`, then
//! `2.3.1`) is still followed, while tags of other lines, which carry a
//! name of their own, are not.

/// File extensions of the source archives a forge serves for a ref.
const ARCHIVE_EXTENSIONS: [&str; 6] = [".tar.gz", ".tar.bz2", ".tar.xz", ".tgz", ".tar", ".zip"];

/// A `version-regex` matching the tags shaped like the one `src_url` was
/// fetched from at `version`, capturing the version.
///
/// `src_url` is a forge archive or release download URL
/// (`https://github.com/o/r/archive/refs/tags/v1.2.3.tar.gz`,
/// `…/archive/NSS_3_130_RTM.tar.gz`, `…/releases/download/v1.2.3/x.tar.gz`,
/// `https://gitlab.com/o/r/-/archive/v1.2.3/r-v1.2.3.tar.gz`). The version
/// must occur in the ref exactly once, as written or with underscores for
/// dots (`3.130` in `NSS_3_130_RTM`); the text around it becomes the regex.
///
/// Plain tags (`v1.2.3`, or the bare `1.2.3`) are accepted besides that
/// shape, in a second capture group (the version is the group that
/// matched, see [`super::extract_version_with_regex`]); a ref that is
/// itself plain gives just `^[vV]?([0-9][^/]*?)$`.
///
/// `None` when there is no shape to keep: the URL names no ref (a plain
/// download), the ref is a commit, the version is not in it (or more than
/// once), or the text around it holds a version of its own
/// (`1.2/v1.2.3`, which the next series would change).
///
/// ```
/// use ekapkgs_update::vcs_sources::infer_tag_regex;
///
/// let url = "https://github.com/biomejs/biome/archive/refs/tags/@biomejs/biome@2.5.6.tar.gz";
/// assert_eq!(
///     infer_tag_regex(url, "2.5.6").as_deref(),
///     Some("^(?:@biomejs/biome@([0-9][^/]*?)|[vV]?([0-9][^/]*?))$")
/// );
/// let url = "https://github.com/mozilla/nss/archive/NSS_3_130_RTM.tar.gz";
/// assert_eq!(
///     infer_tag_regex(url, "3.130").as_deref(),
///     Some("^(?:NSS_([0-9][^/]*?)_RTM|[vV]?([0-9][^/]*?))$")
/// );
/// let url = "https://github.com/BurntSushi/ripgrep/archive/refs/tags/15.1.0.tar.gz";
/// assert_eq!(
///     infer_tag_regex(url, "15.1.0").as_deref(),
///     Some("^[vV]?([0-9][^/]*?)$")
/// );
/// ```
pub fn infer_tag_regex(src_url: &str, version: &str) -> Option<String> {
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let tag = archive_ref(src_url)?;
    let tag = tag.as_str();
    if is_commit(tag) {
        return None;
    }
    let underscored = version.replace('.', "_");
    let (start, len) = [version, underscored.as_str()]
        .into_iter()
        .find_map(|spelling| only_occurrence(tag, spelling).map(|i| (i, spelling.len())))?;
    let (prefix, suffix) = (&tag[..start], &tag[start + len..]);
    if holds_version(prefix) || holds_version(suffix) {
        return None;
    }
    Some(shape_regex(prefix, suffix))
}

/// The version of a plain tag (`v1.2.3`, `1.2.3`).
const PLAIN: &str = "[vV]?([0-9][^/]*?)";

/// The regex of tags `<prefix><version><suffix>`, or plain.
fn shape_regex(prefix: &str, suffix: &str) -> String {
    if suffix.is_empty() && matches!(prefix, "" | "v" | "V") {
        format!("^{PLAIN}$")
    } else {
        let (prefix, suffix) = (regex::escape(prefix), regex::escape(suffix));
        format!("^(?:{prefix}([0-9][^/]*?){suffix}|{PLAIN})$")
    }
}

/// The ref a forge URL serves an archive or release asset of, decoded
/// (`release%2F1.79.2` is `release/1.79.2`) and without `refs/tags/`.
fn archive_ref(url: &str) -> Option<String> {
    let (path, query) = url.split('#').next()?.split_once('?').unwrap_or((url, ""));
    let raw = if path.contains("/repository/archive") {
        // GitLab API: `/api/v4/projects/<p>/repository/archive.<ext>?sha=<ref>`.
        query
            .split('&')
            .find_map(|param| param.strip_prefix("sha="))?
    } else if let Some((_, rest)) = path.split_once("/-/archive/") {
        // GitLab: `/-/archive/<ref>/<name>.<ext>`.
        rest.split_once('/')?.0
    } else if let Some((_, rest)) = path.split_once("/releases/download/") {
        // GitHub, Codeberg: `/releases/download/<tag>/<file>`.
        rest.split_once('/')?.0
    } else {
        // GitHub, Codeberg, SourceHut: `/archive/[refs/tags/]<ref>.<ext>`; a
        // GitHub tag may contain slashes (`@biomejs/biome@2.5.6`).
        let (_, rest) = path.split_once("/archive/")?;
        ARCHIVE_EXTENSIONS
            .iter()
            .find_map(|ext| rest.strip_suffix(ext))?
    };
    let decoded = percent_decode(raw)?;
    let r = decoded.strip_prefix("refs/tags/").unwrap_or(&decoded);
    (!r.is_empty()).then(|| r.to_owned())
}

/// `text` with its `%XX` escapes decoded; `None` when that is not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            },
            (b, _) => {
                out.push(b);
                i += 1;
            },
        }
    }
    String::from_utf8(out).ok()
}

/// Whether `r` is a commit id rather than a tag.
fn is_commit(r: &str) -> bool {
    r.len() >= 12 && r.len() <= 64 && r.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The position of the only occurrence of `version` in `tag` that is not
/// part of a longer number (`1.2` in `11.2.3` or `1.2.3` is not one).
fn only_occurrence(tag: &str, version: &str) -> Option<usize> {
    let bytes = tag.as_bytes();
    let mut found = tag.match_indices(version).map(|(i, _)| i).filter(|&i| {
        let end = i + version.len();
        let before = i.checked_sub(1).map(|j| bytes[j]);
        let after = bytes.get(end).copied();
        !before.is_some_and(|b| b.is_ascii_digit() || b == b'.')
            && !after.is_some_and(|b| b.is_ascii_digit())
            && !(after == Some(b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit))
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Whether `text` holds a dotted or underscored number (`1.2`, `3_1`),
/// which would be a version of its own.
fn holds_version(text: &str) -> bool {
    text.as_bytes()
        .windows(3)
        .any(|w| w[0].is_ascii_digit() && matches!(w[1], b'.' | b'_') && w[2].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs_sources::Release;

    #[test]
    fn regex_from_source_url() {
        let gh = |r: &str| format!("https://github.com/o/r/archive/{r}.tar.gz");
        // (source URL, version, inferred regex)
        let cases = [
            (
                gh("refs/tags/v3.1.760"),
                "3.1.760",
                Some(format!("^{PLAIN}$")),
            ),
            (
                gh("refs/tags/2.7.2.3"),
                "2.7.2.3",
                Some(format!("^{PLAIN}$")),
            ),
            (
                gh("refs/tags/@biomejs/biome@2.5.6"),
                "2.5.6",
                Some(format!("^(?:@biomejs/biome@([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                gh("refs/tags/pymongocrypt-1.21.4"),
                "1.21.4",
                Some(format!("^(?:pymongocrypt\\-([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                gh("NSS_3_130_RTM"),
                "3.130",
                Some(format!("^(?:NSS_([0-9][^/]*?)_RTM|{PLAIN})$")),
            ),
            (
                gh("refs/tags/v1.2.3-release"),
                "1.2.3",
                Some(format!("^(?:v([0-9][^/]*?)\\-release|{PLAIN})$")),
            ),
            (
                gh("refs/tags/SDL2-2.30.0"),
                "2.30.0",
                Some(format!("^(?:SDL2\\-([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                gh("refs/tags/libnl3_11_0"),
                "3.11.0",
                Some(format!("^(?:libnl([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                "https://github.com/lcn2/calc/releases/download/v2.17.0.0/calc-2.17.0.0.tar.bz2"
                    .to_owned(),
                "2.17.0.0",
                Some(format!("^{PLAIN}$")),
            ),
            (
                "https://gitlab.com/o/r/-/archive/release-1.2/r-release-1.2.tar.gz".to_owned(),
                "1.2",
                Some(format!("^(?:release\\-([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                "https://git.sr.ht/~o/r/archive/v0.9.tar.gz".to_owned(),
                "0.9",
                Some(format!("^{PLAIN}$")),
            ),
            // Encoded refs are decoded.
            (
                "https://github.com/docbook/xslt10-stylesheets/releases/download/release%2F1.79.2/docbook-xsl-1.79.2.tar.bz2"
                    .to_owned(),
                "1.79.2",
                Some(format!("^(?:release/([0-9][^/]*?)|{PLAIN})$")),
            ),
            // GitLab API archives name the ref in the query.
            (
                "https://gitlab.freedesktop.org/api/v4/projects/xorg%2Ffont%2Futil/repository/archive.tar.gz?sha=refs%2Ftags%2Ffont-util-1.4.2"
                    .to_owned(),
                "1.4.2",
                Some(format!("^(?:font\\-util\\-([0-9][^/]*?)|{PLAIN})$")),
            ),
            (
                "https://salsa.debian.org/api/v4/projects/o%2Fr/repository/archive.tar.gz?sha=1.242"
                    .to_owned(),
                "1.242",
                Some(format!("^{PLAIN}$")),
            ),
            // A commit: no tag shape.
            (
                gh("0123456789abcdef0123456789abcdef01234567"),
                "1.2.3",
                None,
            ),
            // The version is not in the ref, or is part of a longer one.
            (gh("refs/tags/v1.2.30"), "1.2.3", None),
            (gh("refs/tags/v11.2.3"), "1.2.3", None),
            // The version occurs twice.
            (gh("refs/tags/1.2-1.2"), "1.2", None),
            // The prefix holds a version of its own.
            (gh("refs/tags/1.2/v1.2.3"), "1.2.3", None),
            // Not a numeric version (an unstable snapshot).
            (gh("refs/tags/v1.2.3"), "unstable-2024-01-01", None),
            // Not a forge archive.
            (
                "https://ftp.gnu.org/gnu/hello/hello-2.12.tar.gz".to_owned(),
                "2.12",
                None,
            ),
            (
                "https://pypi.org/packages/source/r/requests/requests-2.0.tar.gz".to_owned(),
                "2.0",
                None,
            ),
        ];
        for (url, version, expected) in cases {
            assert_eq!(
                infer_tag_regex(&url, version),
                expected,
                "{url} @ {version}"
            );
        }
    }

    /// The tags that sent the packages of one watch session to another
    /// release line are rejected by the shape of their own tag.
    #[test]
    fn inferred_regex_keeps_the_release_line() {
        let gh = |r: &str| format!("https://github.com/o/r/archive/{r}.tar.gz");
        // (source URL, version, tags, version selected)
        let cases = [
            (
                gh("refs/tags/@biomejs/biome@2.5.6"),
                "2.5.6",
                &[
                    "@biomejs/biome@2.5.6",
                    "@biomejs/biome@2.6.12",
                    "@biomejs/js-api@6.1.0",
                ][..],
                "2.6.12",
            ),
            (
                gh("refs/tags/pymongocrypt-1.21.4"),
                "1.21.4",
                &[
                    "pymongocrypt-1.21.4",
                    "pymongocrypt-1.22.0.dev0",
                    "node-v6.0.1",
                    "1.21.3",
                ][..],
                "1.21.4",
            ),
            (
                gh("NSS_3_130_RTM"),
                "3.130",
                &[
                    "NSS_3_130_RTM",
                    "NSS_3_135_RTM",
                    "NSS_3_136_BETA1",
                    "nss377_20030613",
                ][..],
                "3.135",
            ),
            (
                gh("refs/tags/2.7.2.3"),
                "2.7.2.3",
                &["2.7.2.3", "debian/2.7-3"][..],
                "2.7.2.3",
            ),
            // A project that moves to plain tags is still followed.
            (
                gh("refs/tags/hdf5_1.14.6"),
                "1.14.6",
                &["hdf5_1.14.6", "hdf5_2.1.0", "2.3.1"][..],
                "2.3.1",
            ),
            // A project that drops the `v` is still followed.
            (
                gh("refs/tags/v1.0.0"),
                "1.0.0",
                &["v1.0.0", "1.1.0"][..],
                "1.1.0",
            ),
        ];
        for (url, current, tags, expected) in cases {
            let policy = crate::vcs_sources::VersionPolicy {
                version_regex: infer_tag_regex(&url, current),
                ..Default::default()
            };
            let releases = tags
                .iter()
                .map(|t| Release {
                    tag_name: (*t).to_owned(),
                    is_prerelease: false,
                })
                .collect();
            let selected = policy
                .best_release(releases, current)
                .map_or_else(|| current.to_owned(), |(_, v)| v);
            assert_eq!(selected, expected, "{url}");
        }
    }
}
