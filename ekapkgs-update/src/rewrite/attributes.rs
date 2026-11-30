use regex::Regex;

use super::error::{Result, RewriteError};

/// Find and update an attribute value in a Nix file using regex with rnix validation
///
/// # Arguments
/// * `content` - The Nix file content as a string
/// * `attr_name` - The attribute name to find (e.g., "version", "hash")
/// * `new_value` - The new value to set (without quotes)
/// * `old_value` - Optional old value to match (for safety)
///
/// # Returns
/// The updated content if successful.
///
/// # Errors
/// Returns a [`RewriteError`] if:
/// - [`RewriteError::Parse`] - the file has invalid Nix syntax
/// - [`RewriteError::NotFound`] - the attribute is not found (or the old value doesn't match the
///   matched site)
/// - [`RewriteError::Structural`] - the attribute is bound (to the old value) more than once
/// - [`RewriteError::InvalidResult`] - the replacement would produce invalid Nix syntax
/// - [`RewriteError::Regex`] - the internal regex failed to compile
pub fn find_and_update_attr(
    content: &str,
    attr_name: &str,
    new_value: &str,
    old_value: Option<&str>,
) -> Result<String> {
    update_attr(content, attr_name, new_value, old_value, false)
}

/// As [`find_and_update_attr`], but every binding matching `old_value` is
/// replaced. For refs, which [`super::rev_update::try_update_rev_attr`]
/// only rewrites when every ref of the file is that same rev.
pub(super) fn find_and_update_attr_all(
    content: &str,
    attr_name: &str,
    new_value: &str,
    old_value: &str,
) -> Result<String> {
    update_attr(content, attr_name, new_value, Some(old_value), true)
}

fn update_attr(
    content: &str,
    attr_name: &str,
    new_value: &str,
    old_value: Option<&str>,
    all: bool,
) -> Result<String> {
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

    // Build regex pattern to match: attr_name = "value";
    // This handles various whitespace patterns. The name must start a binding
    // (line start, whitespace, `{` or `;` before it), so `version` matches
    // neither `node_version`/`minversion` nor the dotted `src.version`.
    let pattern = if let Some(old) = old_value {
        // Match specific old value
        format!(
            r#"(?m)((?:^|[\s{{;]){}\s*=\s*"){}("\s*;)"#,
            regex::escape(attr_name),
            regex::escape(old)
        )
    } else {
        // Match any value
        format!(
            r#"(?m)((?:^|[\s{{;]){}\s*=\s*")([^"]*)("\s*;)"#,
            regex::escape(attr_name)
        )
    };

    let re = Regex::new(&pattern)?;

    // The attribute must be bound exactly once: a second `version = "1.2";`
    // (a vendored helper pinned to the same string) is not ours to change,
    // and which one is the package's can't be told from the text.
    match re.find_iter(content).count() {
        0 => return Err(RewriteError::attr_not_found(attr_name)),
        1 => {},
        _ if all => {},
        n => {
            return Err(RewriteError::Structural(format!(
                "attribute '{attr_name}' is bound {n} times{}",
                old_value
                    .map(|old| format!(" to \"{old}\""))
                    .unwrap_or_default()
            )));
        },
    }

    let replacement =
        |caps: &regex::Captures<'_>| format!("{}{}{}", &caps[1], new_value, &caps[caps.len() - 1]);
    let result = if all {
        re.replace_all(content, replacement)
    } else {
        re.replace(content, replacement)
    };

    // Validate the result parses correctly
    let result_parse = rnix::Root::parse(&result);
    if !result_parse.errors().is_empty() {
        return Err(RewriteError::InvalidResult {
            operation: "Replacement",
        });
    }

    Ok(result.into_owned())
}
