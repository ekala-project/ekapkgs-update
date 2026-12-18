use std::sync::OnceLock;

use regex::Regex;

use super::error::{Result, RewriteError};
use super::rev_update::{extract_rev_value, is_likely_commit_sha};
use crate::commands::migrate::{has_final_attrs_pattern, has_rec_pattern};

/// Split a tag name around the version: `"hdf5_1.14.6"` with `"1.14.6"` yields
/// `Some(("hdf5_", ""))`, `"v2.0-stable"` with `"2.0"` yields `Some(("v",
/// "-stable"))`. Returns `None` if the version does not appear in the tag name.
pub fn split_tag<'a>(tag_name: &'a str, version: &str) -> Option<(&'a str, &'a str)> {
    let idx = tag_name.find(version)?;
    Some((&tag_name[..idx], &tag_name[idx + version.len()..]))
}

/// Number of git ref bindings (`rev = …;` or `tag = …;`) in the file.
pub(crate) fn git_ref_count(content: &str) -> usize {
    static REF: OnceLock<Regex> = OnceLock::new();
    REF.get_or_init(|| Regex::new(r"(?m)^[ \t]*(?:rev|tag)\s*=").expect("valid regex"))
        .find_iter(content)
        .count()
}

/// Whether the file fetches exactly one git ref (`rev` or `tag`) and binds
/// `repo = "<repo>";` (case-insensitive).
///
/// Release tags only describe the upstream repository's own source. A file
/// with several refs (e.g. pinned third-party data repositories next to the
/// main source), or whose fetcher names another repository, is ambiguous, and
/// its refs are left alone.
pub fn is_single_ref_from(content: &str, repo: &str) -> bool {
    if git_ref_count(content) != 1 {
        return false;
    }
    let Ok(repo_re) = Regex::new(&format!(
        r#"(?mi)^[ \t]*repo\s*=\s*"{}"\s*;"#,
        regex::escape(repo)
    )) else {
        return false;
    };
    repo_re.is_match(content)
}

/// Check whether the file content needs `finalAttrs` conversion to allow
/// `rev` to reference `version`.
///
/// Returns `true` when the builder call uses neither `rec {` nor `(finalAttrs:`.
pub fn needs_final_attrs_conversion(content: &str) -> bool {
    !has_rec_pattern(content) && !has_final_attrs_pattern(content)
}

/// Attempt to rewrite a stale commit-SHA `rev` to reference the version
/// via the tag format discovered upstream.
///
/// This function:
/// 1. Verifies `rev` is currently a commit SHA
/// 2. Infers the tag prefix from `tag_name` (e.g. `"v"` from `"v5.1.0"`)
/// 3. Constructs the new `rev` using `${version}` or `${finalAttrs.version}`
///    depending on whether `rec` or `finalAttrs` is present
///
/// Callers should convert to `finalAttrs` *before* calling this function
/// if [`needs_final_attrs_conversion`] returns `true`.
pub fn try_fixup_stale_rev(content: &str, tag_name: &str, new_version: &str) -> Result<String> {
    // Skip unstable packages — they intentionally use commit SHAs
    if new_version.contains("unstable") {
        return Err(RewriteError::attr_not_found(
            "rev fixup (unstable version, skipped)",
        ));
    }

    // With several refs, the first `rev` may belong to an unrelated fetcher.
    if git_ref_count(content) != 1 {
        return Err(RewriteError::attr_not_found(
            "rev fixup (file has several rev/tag attributes)",
        ));
    }

    let current_rev = extract_rev_value(content)?;

    if !is_likely_commit_sha(&current_rev) {
        return Err(RewriteError::attr_not_found("rev fixup (not a commit SHA)"));
    }

    let (tag_prefix, tag_suffix) = split_tag(tag_name, new_version)
        .ok_or_else(|| RewriteError::attr_not_found("rev fixup (version not found in tag name)"))?;
    if !is_plain_tag_text(tag_prefix) || !is_plain_tag_text(tag_suffix) {
        return Err(RewriteError::attr_not_found(
            "rev fixup (tag needs escaping in a Nix string)",
        ));
    }

    // Determine which version reference to use
    let version_ref = if has_final_attrs_pattern(content) {
        "finalAttrs.version"
    } else if has_rec_pattern(content) {
        "version"
    } else {
        return Err(RewriteError::attr_not_found(
            "rev fixup (no rec or finalAttrs pattern — convert first)",
        ));
    };

    // Build the new rev value as a Nix string interpolation
    let new_rev_nix = format!("{tag_prefix}${{{version_ref}}}{tag_suffix}");

    // Replace rev = "<40-hex-sha>" with rev = "<new_rev_nix>"
    // We use replacen on the raw string to avoid regex capture group conflicts
    // with Nix's ${...} interpolation syntax.
    let pattern = Regex::new(r#"(?m)((?:^|[\s{;])rev\s*=\s*)"[0-9a-fA-F]{40}"(\s*;)"#)?;
    let caps = pattern.captures(content).ok_or_else(|| {
        RewriteError::attr_not_found("rev fixup (could not locate commit SHA rev in file)")
    })?;
    let full_match = caps.get(0).unwrap();
    let prefix = &caps[1];
    let suffix = &caps[2];
    let replacement = format!(r#"{prefix}"{new_rev_nix}"{suffix}"#);
    let result = format!(
        "{}{}{}",
        &content[..full_match.start()],
        replacement,
        &content[full_match.end()..]
    );

    // Validate the result parses as valid Nix
    let parse = rnix::Root::parse(&result);
    if !parse.errors().is_empty() {
        return Err(RewriteError::attr_not_found(
            "rev fixup (produced invalid Nix syntax)",
        ));
    }

    Ok(result)
}

/// Whether text can be placed in a Nix string literal as is.
fn is_plain_tag_text(text: &str) -> bool {
    !text.contains(['"', '\\', '$'])
}

/// Rewrite the file's only git ref so it names the release's actual tag.
///
/// Projects sometimes change their tag scheme between releases (HDF5:
/// `hdf5_1.14.6` → `2.2.0`), so a ref built from the old scheme points at a tag
/// that doesn't exist. The literal text around the version is replaced and the
/// version reference is kept:
///
/// - `rev = "hdf5_${version}";` → `rev = "${version}";`
/// - `tag = "v${finalAttrs.version}";` → `tag = "release-${finalAttrs.version}";`
/// - `tag = version;` → `tag = "v${version}";`
/// - `rev = "v2.2.0";` → `rev = "2.2.0";`
/// - `rev = "GRIG-${lib.replaceStrings [ "." ] [ "_" ] finalAttrs.version}";`
///   with tag `0.10.0` → `rev = "${finalAttrs.version}";` (the version
///   written with other separators: `replaceStrings [ "." ] [ "<sep>" ]` of
///   `version`/`finalAttrs.version`; its own separator is tried first, then
///   `.`, `_` and `-`)
/// - `tag = "v0.1.44-20260424091429";` (a literal still naming
///   `old_version`) → `tag = "v0.1.46.1794744340";`
///
/// A ref that already evaluates to the tag (also as `refs/tags/<tag>`) is
/// returned unchanged. Call this after the version has been bumped, and only
/// for files where [`is_single_ref_from`] holds.
///
/// # Errors
/// [`RewriteError::NotFound`] when the file doesn't have exactly one ref, the
/// ref doesn't derive from the version (commit SHAs, other interpolations), or
/// the version isn't part of the tag name.
pub fn align_ref_with_tag(
    content: &str,
    tag_name: &str,
    old_version: &str,
    new_version: &str,
) -> Result<String> {
    static BINDING: OnceLock<Regex> = OnceLock::new();
    // A string may interpolate expressions containing strings of their own
    // (`"GRIG-${lib.replaceStrings [ "." ] [ "_" ] version}"`).
    let binding = BINDING.get_or_init(|| {
        Regex::new(
            r#"(?m)^([ \t]*(?:rev|tag)\s*=\s*)("(?:[^"\\$]|\\.|\$\{[^}]*\}|\$)*"|[A-Za-z_][\w.]*)(\s*;)"#,
        )
        .expect("valid regex")
    });

    if git_ref_count(content) != 1 {
        return Err(RewriteError::attr_not_found(
            "ref alignment (file has several rev/tag attributes)",
        ));
    }
    let caps = binding
        .captures(content)
        .ok_or_else(|| RewriteError::attr_not_found("ref alignment (rev/tag value)"))?;
    let value = caps.get(2).expect("group").as_str();

    // A literal that still names the old version is stale whatever its text
    // around the version looks like, so it is replaced by the tag outright.
    let mut stale_literal = false;
    // (literal prefix, version expression if interpolated, literal suffix)
    let (prefix, version_expr, suffix) = match value.strip_prefix('"') {
        None if is_version_ref(value) => ("", Some(VersionExpr::plain(value)), ""),
        None => {
            return Err(RewriteError::attr_not_found(
                "ref alignment (not derived from the version)",
            ));
        },
        Some(quoted) => {
            let inner = quoted.strip_suffix('"').unwrap_or(quoted);
            if let Some((before, rest)) = inner.split_once("${") {
                let (reference, after) = rest.split_once('}').ok_or_else(|| {
                    RewriteError::attr_not_found("ref alignment (unterminated interpolation)")
                })?;
                let expr = VersionExpr::parse(reference.trim())
                    .filter(|_| !after.contains("${"))
                    .ok_or_else(|| {
                        RewriteError::attr_not_found("ref alignment (not derived from the version)")
                    })?;
                (before, Some(expr), after)
            } else if is_likely_commit_sha(inner) {
                return Err(RewriteError::attr_not_found("ref alignment (commit SHA)"));
            } else {
                let split = split_tag(inner, new_version).or_else(|| {
                    stale_literal = old_version != new_version && !old_version.is_empty();
                    split_tag(inner, old_version).filter(|_| stale_literal)
                });
                split.map_or_else(
                    || {
                        Err(RewriteError::attr_not_found(
                            "ref alignment (version not in rev)",
                        ))
                    },
                    |(before, after)| Ok((before, None, after)),
                )?
            }
        },
    };

    let rendered = version_expr
        .as_ref()
        .map_or_else(|| new_version.to_owned(), |expr| expr.render(new_version));
    let current = format!("{prefix}{rendered}{suffix}");
    if !stale_literal
        && (current == tag_name || current.strip_prefix("refs/tags/") == Some(tag_name))
    {
        return Ok(content.to_owned());
    }

    // The separators the version may be written with in the tag: the ref's
    // own first (a prefix change keeps its expression), then plain dots.
    let separators = version_expr
        .as_ref()
        .map_or_else(|| vec!["."], VersionExpr::separators);
    let (sep, tag_prefix, tag_suffix) = separators
        .into_iter()
        .find_map(|sep| {
            split_tag(tag_name, &new_version.replace('.', sep)).map(|(p, s)| (sep, p, s))
        })
        .ok_or_else(|| RewriteError::attr_not_found("ref alignment (version not in tag)"))?;
    if !is_plain_tag_text(tag_prefix) || !is_plain_tag_text(tag_suffix) {
        return Err(RewriteError::attr_not_found(
            "ref alignment (tag needs escaping in a Nix string)",
        ));
    }
    let refs = if prefix.starts_with("refs/tags/") {
        "refs/tags/"
    } else {
        ""
    };
    let new_value = match version_expr {
        Some(expr) => format!(
            "\"{refs}{tag_prefix}${{{}}}{tag_suffix}\"",
            expr.with_separator(sep)
        ),
        None => format!("\"{refs}{tag_name}\""),
    };

    let whole = caps.get(0).expect("match");
    let result = format!(
        "{}{}{new_value}{}{}",
        &content[..whole.start()],
        &caps[1],
        &caps[3],
        &content[whole.end()..]
    );
    if !rnix::Root::parse(&result).errors().is_empty() {
        return Err(RewriteError::InvalidResult {
            operation: "ref alignment",
        });
    }
    Ok(result)
}

fn is_version_ref(expr: &str) -> bool {
    matches!(expr, "version" | "finalAttrs.version")
}

/// The expression a ref interpolates the version with: the version itself
/// (`version`, `finalAttrs.version`), or the version with its dots replaced
/// (`lib.replaceStrings [ "." ] [ "_" ] finalAttrs.version`, also
/// `builtins.replaceStrings` or a bare `replaceStrings`).
struct VersionExpr<'a> {
    /// The expression as written in the file.
    text: &'a str,
    /// `version` or `finalAttrs.version`.
    reference: &'a str,
    /// The `replaceStrings` function as written and the separator it puts in
    /// place of `.`.
    replace: Option<(&'a str, &'a str)>,
}

impl<'a> VersionExpr<'a> {
    fn plain(reference: &'a str) -> Self {
        Self {
            text: reference,
            reference,
            replace: None,
        }
    }

    fn parse(expr: &'a str) -> Option<Self> {
        static REPLACE: OnceLock<Regex> = OnceLock::new();
        let replace = REPLACE.get_or_init(|| {
            Regex::new(
                r#"^((?:lib\.|builtins\.)?replaceStrings)\s*\[\s*"\."\s*\]\s*\[\s*"([^"\\$]*)"\s*\]\s*(?:(version|finalAttrs\.version)|\(\s*(version|finalAttrs\.version)\s*\))$"#,
            )
            .expect("valid regex")
        });
        if is_version_ref(expr) {
            return Some(Self::plain(expr));
        }
        let caps = replace.captures(expr)?;
        let reference = caps.get(3).or_else(|| caps.get(4))?.as_str();
        Some(Self {
            text: expr,
            reference,
            replace: Some((caps.get(1)?.as_str(), caps.get(2)?.as_str())),
        })
    }

    /// What the expression evaluates to for `version`.
    fn render(&self, version: &str) -> String {
        match self.replace {
            Some((_, sep)) => version.replace('.', sep),
            None => version.to_owned(),
        }
    }

    /// Separators the expression can be rewritten to, its own first.
    fn separators(&self) -> Vec<&'a str> {
        match self.replace {
            Some((_, own)) => {
                let mut seps = vec![own];
                for sep in [".", "_", "-"] {
                    if !seps.contains(&sep) {
                        seps.push(sep);
                    }
                }
                seps
            },
            None => vec!["."],
        }
    }

    /// The expression writing the version with `sep` in place of `.`.
    fn with_separator(&self, sep: &str) -> String {
        match self.replace {
            Some((_, own)) if own == sep => self.text.to_owned(),
            Some((function, _)) if sep != "." => {
                format!("{function} [ \".\" ] [ \"{sep}\" ] {}", self.reference)
            },
            _ => self.reference.to_owned(),
        }
    }
}
