use regex::Regex;

use super::error::{Result, RewriteError};

/// Check if the patches array is empty
///
/// # Arguments
/// * `content` - The Nix file content as a string
///
/// # Returns
/// true if patches attribute exists and is an empty array (or only contains comments), false
/// otherwise
pub fn is_patches_array_empty(content: &str) -> bool {
    // Use regex to detect empty patches array, ignoring comments
    // Matches: patches = [ ]; or patches = [ # comment ]; or patches = [ /* comment */ ];
    // Pattern explanation:
    // - (?ms)^ - start of line (multiline and dotall modes)
    // - \s*patches\s*=\s*\[ - matches "patches = ["
    // - (?:\s|#[^\n]*|/\*.*?\*/)* - matches any number of:
    //   - whitespace
    //   - single-line comments (# ...)
    //   - multiline comments (/* ... */)
    // - \]\s*; - matches "];"
    let empty_pattern =
        Regex::new(r"(?ms)^\s*patches\s*=\s*\[(?:\s|#[^\n]*|/\*.*?\*/)*\]\s*;").ok();

    if let Some(regex) = empty_pattern {
        regex.is_match(content)
    } else {
        false
    }
}

/// Remove the patches attribute from a Nix file
///
/// # Arguments
/// * `content` - The Nix file content as a string
///
/// # Returns
/// The updated content with the patches attribute removed.
///
/// # Errors
/// Returns a [`RewriteError`] if:
/// - [`RewriteError::Parse`] - the file has invalid Nix syntax
/// - [`RewriteError::NotFound`] - no empty `patches = [];` attribute is present
/// - [`RewriteError::InvalidResult`] - removal would create invalid syntax
/// - [`RewriteError::Regex`] - the internal regex failed to compile
pub fn remove_patches_attribute(content: &str) -> Result<String> {
    // First, validate that the file parses correctly
    let parse = rnix::Root::parse(content);
    if !parse.errors().is_empty() {
        let errors: Vec<String> = parse
            .errors()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        return Err(RewriteError::Parse(errors.join(", ")));
    }

    // Pattern to match the entire patches attribute (including comments)
    // Matches: patches = [ ]; or patches = [ # comment ]; or patches = [ /* comment */ ];
    // Only removes the line itself and its immediate newline, preserving following whitespace
    // Handles both # single-line and /* */ multiline comments
    let pattern = r"\n?(?ms)^\s*patches\s*=\s*\[(?:\s|#[^\n]*|/\*.*?\*/)*\]\s*;";
    let regex = Regex::new(pattern)?;

    if !regex.is_match(content) {
        return Err(RewriteError::empty_patches_not_found());
    }

    let result = regex.replace(content, "");

    // Validate the result parses correctly
    let result_parse = rnix::Root::parse(&result);
    if !result_parse.errors().is_empty() {
        return Err(RewriteError::InvalidResult {
            operation: "Removal",
        });
    }

    Ok(result.into_owned())
}

/// A patch removed by [`remove_patch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedPatch {
    /// The file content without the patch.
    pub content: String,
    /// The path literal of a local patch as written (`./patches/fix.patch`),
    /// relative to the file; `None` for a fetched patch.
    pub local_path: Option<String>,
}

/// Remove the patch whose store name is `patch_name` from a patch list.
///
/// `patch_name` is the store path's name as printed by `applying patch
/// /nix/store/<hash>-<name>`. The patch is looked for among the elements of
/// every list bound to a `patches` attribute, including lists inside
/// `lib.optionals …`, `++` and `if … then … else`. An element matches when it
/// is a path literal whose file name is `patch_name` (`./fix.patch`,
/// `./patches/fix.patch`), or an expression naming the file in a string,
/// such as `(fetchpatch2 { url = ".../fix.patch"; … })` or `name =
/// "fix.patch";`.
///
/// # Errors
/// Returns a [`RewriteError`] if:
/// - [`RewriteError::Parse`] - the file has invalid Nix syntax
/// - [`RewriteError::NotFound`] - no patch list element matches
/// - [`RewriteError::Structural`] - several elements match
/// - [`RewriteError::InvalidResult`] - removal would create invalid syntax
pub fn remove_patch(content: &str, patch_name: &str) -> Result<RemovedPatch> {
    use rnix::SyntaxKind;

    let parse = rnix::Root::parse(content);
    if !parse.errors().is_empty() {
        let errors: Vec<String> = parse
            .errors()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        return Err(RewriteError::Parse(errors.join(", ")));
    }

    let named = Regex::new(&format!(
        r#"(?:^|["/])({})(?:["?#]|$)"#,
        regex::escape(patch_name)
    ))?;

    let mut matches = Vec::new();
    for list in parse
        .syntax()
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::NODE_LIST && is_patch_list(node))
    {
        for item in list.children() {
            let text = item.text().to_string();
            let local_path = (item.kind() == SyntaxKind::NODE_PATH).then(|| text.clone());
            let is_match = match &local_path {
                Some(path) => path.rsplit('/').next() == Some(patch_name),
                None => named.is_match(&text),
            };
            if is_match {
                matches.push((item.text_range(), local_path));
            }
        }
    }

    let (range, local_path) = match matches.len() {
        0 => return Err(RewriteError::patch_not_found(patch_name)),
        1 => matches.remove(0),
        n => {
            return Err(RewriteError::Structural(format!(
                "patch '{patch_name}' matches {n} patch list elements"
            )));
        },
    };

    let (start, end) = removal_span(
        content,
        usize::from(range.start()),
        usize::from(range.end()),
    );
    let result = format!("{}{}", &content[..start], &content[end..]);

    if !rnix::Root::parse(&result).errors().is_empty() {
        return Err(RewriteError::InvalidResult {
            operation: "Removal",
        });
    }

    Ok(RemovedPatch {
        content: result,
        local_path,
    })
}

/// Whether a list is (part of) the value of a `patches` binding: walking up
/// through applications (`lib.optionals c [ … ]`), operators (`++`),
/// parentheses and conditionals reaches `patches = …;`.
fn is_patch_list(list: &rnix::SyntaxNode) -> bool {
    use rnix::SyntaxKind;

    let mut node = list.clone();
    while let Some(parent) = node.parent() {
        match parent.kind() {
            SyntaxKind::NODE_APPLY
            | SyntaxKind::NODE_BIN_OP
            | SyntaxKind::NODE_PAREN
            | SyntaxKind::NODE_IF_ELSE
            | SyntaxKind::NODE_WITH
            | SyntaxKind::NODE_ASSERT => node = parent,
            SyntaxKind::NODE_ATTRPATH_VALUE => {
                return parent
                    .children()
                    .find(|child| child.kind() == SyntaxKind::NODE_ATTRPATH)
                    .and_then(|path| path.children().last())
                    .is_some_and(|key| key.text() == "patches");
            },
            _ => return false,
        }
    }
    false
}

/// The byte span to delete for an element at `start..end`: its whole line
/// when nothing else is on it, else the element and the spaces after it (or
/// before it, at the end of a line).
fn removal_span(content: &str, start: usize, end: usize) -> (usize, usize) {
    let line_start = content[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = content[end..].find('\n').map_or(content.len(), |i| end + i);
    let blank = |s: &str| s.chars().all(|c| c == ' ' || c == '\t' || c == '\r');
    if blank(&content[line_start..start]) && blank(&content[end..line_end]) {
        return (line_start, (line_end + 1).min(content.len()));
    }
    let after = content[end..line_end].len() - content[end..line_end].trim_start().len();
    if after > 0 {
        return (start, end + after);
    }
    let before = content[line_start..start].len() - content[line_start..start].trim_end().len();
    (start - before, end)
}
