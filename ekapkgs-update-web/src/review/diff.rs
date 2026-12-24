//! Unified diff patches (GitHub's per-file `patch`) as numbered lines for
//! the "Files changed" view.

use serde::Serialize;

/// Lines shown per file at most; the rest is left to GitHub.
pub const MAX_FILE_LINES: usize = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    /// `@@ -a,b +c,d @@ heading`
    Hunk,
    Context,
    Add,
    Del,
    /// `\ No newline at end of file`
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Line number in the old file (context and deletions).
    pub old: Option<u32>,
    /// Line number in the new file (context and additions).
    pub new: Option<u32>,
    /// The line without its `+`/`-`/` ` marker (hunk headers and notes whole).
    pub text: String,
}

/// The start line of each side in a hunk header (`@@ -12,7 +12,8 @@`).
fn hunk_starts(header: &str) -> Option<(u32, u32)> {
    let ranges = header.strip_prefix("@@ ")?.split(" @@").next()?;
    let mut parts = ranges.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let start = |range: &str| range.split(',').next()?.parse::<u32>().ok();
    Some((start(old)?, start(new)?))
}

/// The lines of `patch`, at most `max` (and whether some were left out).
pub fn parse_patch(patch: &str, max: usize) -> (Vec<DiffLine>, bool) {
    let mut lines = Vec::new();
    let (mut old, mut new) = (0u32, 0u32);
    for raw in patch.lines() {
        if lines.len() >= max {
            return (lines, true);
        }
        let line = if raw.starts_with("@@") {
            if let Some((o, n)) = hunk_starts(raw) {
                old = o;
                new = n;
            }
            DiffLine {
                kind: LineKind::Hunk,
                old: None,
                new: None,
                text: raw.to_owned(),
            }
        } else if let Some(rest) = raw.strip_prefix('+') {
            new += 1;
            DiffLine {
                kind: LineKind::Add,
                old: None,
                new: Some(new - 1),
                text: rest.to_owned(),
            }
        } else if let Some(rest) = raw.strip_prefix('-') {
            old += 1;
            DiffLine {
                kind: LineKind::Del,
                old: Some(old - 1),
                new: None,
                text: rest.to_owned(),
            }
        } else if raw.starts_with('\\') {
            DiffLine {
                kind: LineKind::Note,
                old: None,
                new: None,
                text: raw.to_owned(),
            }
        } else {
            // Context: `" text"`, or an empty line some tools strip the
            // space from.
            old += 1;
            new += 1;
            DiffLine {
                kind: LineKind::Context,
                old: Some(old - 1),
                new: Some(new - 1),
                text: raw.strip_prefix(' ').unwrap_or(raw).to_owned(),
            }
        };
        lines.push(line);
    }
    (lines, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: LineKind, old: Option<u32>, new: Option<u32>, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old,
            new,
            text: text.to_owned(),
        }
    }

    #[test]
    fn numbers_both_sides() {
        let patch = "@@ -10,4 +10,4 @@ stdenv.mkDerivation (finalAttrs: {\n   pname = \"hello\";\n-  version = \"2.12\";\n+  version = \"2.13\";\n \n@@ -20 +20,2 @@\n-  hash = \"a\";\n+  hash = \"b\";\n+  x = 1;\n\\ No newline at end of file";
        let (lines, truncated) = parse_patch(patch, MAX_FILE_LINES);
        assert!(!truncated);
        assert_eq!(
            lines,
            vec![
                line(
                    LineKind::Hunk,
                    None,
                    None,
                    "@@ -10,4 +10,4 @@ stdenv.mkDerivation (finalAttrs: {"
                ),
                line(
                    LineKind::Context,
                    Some(10),
                    Some(10),
                    "  pname = \"hello\";"
                ),
                line(LineKind::Del, Some(11), None, "  version = \"2.12\";"),
                line(LineKind::Add, None, Some(11), "  version = \"2.13\";"),
                line(LineKind::Context, Some(12), Some(12), ""),
                line(LineKind::Hunk, None, None, "@@ -20 +20,2 @@"),
                line(LineKind::Del, Some(20), None, "  hash = \"a\";"),
                line(LineKind::Add, None, Some(20), "  hash = \"b\";"),
                line(LineKind::Add, None, Some(21), "  x = 1;"),
                line(LineKind::Note, None, None, "\\ No newline at end of file"),
            ]
        );
    }

    #[test]
    fn hunk_headers() {
        for (header, expected) in [
            ("@@ -1,3 +1,4 @@", Some((1, 1))),
            ("@@ -0,0 +1 @@", Some((0, 1))),
            ("@@ -12 +15,2 @@ fn x() {", Some((12, 15))),
            ("@@ garbage @@", None),
        ] {
            assert_eq!(hunk_starts(header), expected, "{header}");
        }
    }

    #[test]
    fn new_files_and_limits() {
        let (lines, _) = parse_patch("@@ -0,0 +1,2 @@\n+a\n+b", MAX_FILE_LINES);
        assert_eq!(lines[2], line(LineKind::Add, None, Some(2), "b"));

        let (lines, truncated) = parse_patch("@@ -1,3 +1,3 @@\n a\n b\n c", 2);
        assert!(truncated);
        assert_eq!(lines.len(), 2);
        assert_eq!(parse_patch("", 10), (Vec::new(), false));
    }
}
