//! `run --attr`: limit a run to named attribute paths.
//!
//! Instead of enumerating the whole package set, the run's `iets eval-jobs`
//! gets a `--select` function ([`AttrSelection::select_expr`]) that picks
//! exactly the named attr paths out of the evaluation root (after the user's
//! own `--select`, when there is one). The picked values are returned in a
//! nested attribute set with `recurseForDerivations = true` on every scope,
//! so iets reports them under the same attr paths a full run would
//! (`python3Packages.foo`, `389-ds-base`), and nothing else is evaluated.
//!
//! A named attr the set doesn't have evaluates to a `throw` carrying
//! [`NOT_FOUND_MARKER`], which iets reports as an evaluation error for that
//! attr; [`AttrSelection::missing`] lists the named attrs that produced no
//! derivation at the end of the run.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, bail};

use crate::nix::nix_eval_jobs::render_attr_path;

/// Prefix of the error a named attr that doesn't exist evaluates to.
pub const NOT_FOUND_MARKER: &str = "ekapkgs-update: attribute not found:";

/// Parse an attr path as written on the command line (`python3Packages.foo`,
/// `"389-ds-base"`, `python3Packages."foo.bar"`) into its components.
/// Quotes are optional around segments that are not Nix identifiers.
pub fn parse_attr_path(attr: &str) -> anyhow::Result<Vec<String>> {
    let attr = attr.trim();
    if attr.is_empty() {
        bail!("empty attribute path");
    }
    crate::groups::split_attr_path(attr)
        .into_iter()
        .map(|segment| {
            let name =
                unquote(segment).with_context(|| format!("invalid attribute path '{attr}'"))?;
            if name.is_empty() {
                bail!("invalid attribute path '{attr}': empty segment");
            }
            Ok(name)
        })
        .collect()
}

/// Strip the quotes of a `"quoted"` segment (unescaping `\"`, `\\`, `\$`).
fn unquote(segment: &str) -> anyhow::Result<String> {
    let Some(inner) = segment
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .filter(|_| segment.len() >= 2)
    else {
        if segment.contains('"') {
            bail!("unbalanced quotes in '{segment}'");
        }
        return Ok(segment.to_owned());
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(escaped) => out.push(escaped),
                None => bail!("dangling escape in '{segment}'"),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// A Nix string literal for `s`.
fn nix_string(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{escaped}\"")
}

/// The attr paths a run is limited to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttrSelection {
    /// Named by the user: must exist.
    required: Vec<Vec<String>>,
    /// Added by the run (stored update-group members of a named attr):
    /// skipped silently when the set doesn't have them any more.
    optional: Vec<Vec<String>>,
}

/// A node of the selected tree: a picked value or a scope.
enum Node {
    Leaf { path: Vec<String>, required: bool },
    Scope(BTreeMap<String, Node>),
}

impl AttrSelection {
    /// Parse the attr paths given on the command line.
    ///
    /// # Errors
    /// When one is not a valid attr path.
    pub fn parse(attrs: &[String]) -> anyhow::Result<Self> {
        let mut selection = Self::default();
        for attr in attrs {
            let path = parse_attr_path(attr)?;
            if !selection.required.contains(&path) {
                selection.required.push(path);
            }
        }
        Ok(selection)
    }

    /// The named attr paths, rendered.
    pub fn required(&self) -> impl Iterator<Item = String> + '_ {
        self.required.iter().map(|p| render_attr_path(p))
    }

    /// The named attr paths' components.
    pub fn required_paths(&self) -> &[Vec<String>] {
        &self.required
    }

    /// Also evaluate `attr` (a stored attr path), if the set still has it.
    /// Returns whether it was added (not already selected).
    pub fn add_optional(&mut self, attr: &str) -> bool {
        let Ok(path) = parse_attr_path(attr) else {
            return false;
        };
        if self.required.contains(&path) || self.optional.contains(&path) {
            return false;
        }
        self.optional.push(path);
        true
    }

    /// The selected paths as a tree. A path under another selected path is
    /// covered by it (iets recurses into a picked scope itself).
    fn tree(&self) -> BTreeMap<String, Node> {
        let mut paths: Vec<(&Vec<String>, bool)> = self
            .required
            .iter()
            .map(|p| (p, true))
            .chain(self.optional.iter().map(|p| (p, false)))
            .collect();
        // Shorter paths first, so a prefix is a leaf before its extensions.
        paths.sort_by_key(|(p, _)| p.len());

        let mut root: BTreeMap<String, Node> = BTreeMap::new();
        for (path, required) in paths {
            insert(&mut root, path, 0, required);
        }
        root
    }

    /// The `iets eval-jobs --select` function picking exactly the selected
    /// attr paths, applied after `user_select` when given.
    ///
    /// Each path is looked up as a flat dotted key first (`"cmake.v4"`, as
    /// in corepkgs' `buildable`), then as nested attributes.
    pub fn select_expr(&self, user_select: Option<&str>) -> String {
        let set = match user_select {
            Some(select) => format!("({select}) root"),
            None => "root".to_owned(),
        };
        let mut out = String::new();
        out.push_str("root:\nlet\n");
        out.push_str(&format!("  set = {set};\n"));
        out.push_str(
            "  step = acc: name:\n    if acc != null && builtins.isAttrs acc.value && acc.value ? \
             ${name}\n    then { value = acc.value.${name}; }\n    else null;\n",
        );
        out.push_str(
            "  lookup = path:\n    let flat = builtins.concatStringsSep \".\" path; in\n    if \
             builtins.isAttrs set && set ? ${flat}\n    then { value = set.${flat}; }\n    else \
             builtins.foldl' step { value = set; } path;\n",
        );
        out.push_str(&format!(
            "  need = attr: path:\n    let found = lookup path; in\n    if found == null then \
             throw \"{NOT_FOUND_MARKER} ${{attr}}\" else found.value;\n"
        ));
        out.push_str(
            "  want = path:\n    let found = lookup path; in\n    if found == null then null \
             else found.value;\n",
        );
        out.push_str("in\n");
        emit_scope(&self.tree(), 0, false, &mut out);
        out
    }

    /// The named attr paths none of `evaluated` (attr paths iets reported
    /// derivations for) is or is under, rendered.
    pub fn missing(&self, evaluated: &HashSet<String>) -> Vec<String> {
        let evaluated: Vec<Vec<String>> = evaluated
            .iter()
            .filter_map(|attr| parse_attr_path(attr).ok())
            .collect();
        self.required
            .iter()
            .filter(|named| !evaluated.iter().any(|e| e.starts_with(named)))
            .map(|p| render_attr_path(p))
            .collect()
    }
}

/// Insert `path` (from component `depth` on) into `scope`. Paths arrive
/// shortest first, so a path under a leaf is covered by it: a required path
/// under an optional leaf makes that leaf required (it is what evaluates it).
fn insert(scope: &mut BTreeMap<String, Node>, path: &[String], depth: usize, required: bool) {
    let name = &path[depth];
    if depth + 1 == path.len() {
        match scope.get_mut(name) {
            Some(Node::Leaf {
                required: existing, ..
            }) => *existing |= required,
            // Only paths up to this length were inserted before, so no
            // scope can exist at this name yet.
            Some(Node::Scope(_)) => {},
            None => {
                scope.insert(
                    name.clone(),
                    Node::Leaf {
                        path: path.to_vec(),
                        required,
                    },
                );
            },
        }
        return;
    }
    match scope
        .entry(name.clone())
        .or_insert_with(|| Node::Scope(BTreeMap::new()))
    {
        Node::Scope(children) => insert(children, path, depth + 1, required),
        Node::Leaf {
            required: covering, ..
        } => *covering |= required,
    }
}

/// Emit a scope as a Nix attribute set.
fn emit_scope(scope: &BTreeMap<String, Node>, depth: usize, recurse: bool, out: &mut String) {
    let indent = "  ".repeat(depth + 1);
    out.push_str("{\n");
    if recurse {
        out.push_str(&format!("{indent}recurseForDerivations = true;\n"));
    }
    for (name, node) in scope {
        out.push_str(&format!("{indent}{} = ", nix_string(name)));
        match node {
            Node::Leaf { path, required } => {
                let list = path
                    .iter()
                    .map(|c| nix_string(c))
                    .collect::<Vec<_>>()
                    .join(" ");
                if *required {
                    out.push_str(&format!(
                        "need {} [ {list} ]",
                        nix_string(&render_attr_path(path))
                    ));
                } else {
                    out.push_str(&format!("want [ {list} ]"));
                }
            },
            Node::Scope(children) => emit_scope(children, depth + 1, true, out),
        }
        out.push_str(";\n");
    }
    out.push_str(&"  ".repeat(depth));
    out.push('}');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_attr_paths() {
        let cases: &[(&str, Option<&[&str]>)] = &[
            ("hello", Some(&["hello"])),
            ("python3Packages.foo", Some(&["python3Packages", "foo"])),
            ("\"389-ds-base\"", Some(&["389-ds-base"])),
            ("389-ds-base", Some(&["389-ds-base"])),
            (
                "python3Packages.\"foo.bar\"",
                Some(&["python3Packages", "foo.bar"]),
            ),
            ("\"a\\\"b\"", Some(&["a\"b"])),
            ("  cmake.v4 ", Some(&["cmake", "v4"])),
            ("", None),
            ("a..b", None),
            ("a.", None),
            ("\"unterminated", None),
            ("a\"b", None),
        ];
        for (input, expected) in cases {
            let parsed = parse_attr_path(input).ok();
            assert_eq!(parsed, expected.map(strings), "parse_attr_path({input:?})");
        }
    }

    fn selection(required: &[&str], optional: &[&str]) -> AttrSelection {
        let mut selection = AttrSelection::parse(&strings(required)).unwrap();
        for attr in optional {
            selection.add_optional(attr);
        }
        selection
    }

    /// The generated set, without the helper preamble.
    fn picked(selection: &AttrSelection, user_select: Option<&str>) -> String {
        let expr = selection.select_expr(user_select);
        expr.split_once("\nin\n").unwrap().1.to_owned()
    }

    #[test]
    fn select_expr_picks_exactly_the_named_paths() {
        let cases: &[(&[&str], &[&str], &str)] = &[
            (
                &["hello"],
                &[],
                "{\n  \"hello\" = need \"hello\" [ \"hello\" ];\n}",
            ),
            (
                &["\"389-ds-base\""],
                &[],
                "{\n  \"389-ds-base\" = need \"\\\"389-ds-base\\\"\" [ \"389-ds-base\" ];\n}",
            ),
            (
                &["python3Packages.foo", "python3Packages.bar", "hello"],
                &[],
                "{\n  \"hello\" = need \"hello\" [ \"hello\" ];\n  \"python3Packages\" = {\n    \
                 recurseForDerivations = true;\n    \"bar\" = need \"python3Packages.bar\" [ \
                 \"python3Packages\" \"bar\" ];\n    \"foo\" = need \"python3Packages.foo\" [ \
                 \"python3Packages\" \"foo\" ];\n  };\n}",
            ),
            // A named scope covers the paths under it.
            (
                &["python3Packages.foo", "python3Packages"],
                &[],
                "{\n  \"python3Packages\" = need \"python3Packages\" [ \"python3Packages\" ];\n}",
            ),
            // Group members are optional; a named one stays required.
            (
                &["aws-c-io"],
                &["aws-crt-cpp", "aws-c-io"],
                "{\n  \"aws-c-io\" = need \"aws-c-io\" [ \"aws-c-io\" ];\n  \"aws-crt-cpp\" = \
                 want [ \"aws-crt-cpp\" ];\n}",
            ),
            // A required path under an optional scope makes it required.
            (&["a.b"], &["a"], "{\n  \"a\" = need \"a\" [ \"a\" ];\n}"),
            // Interpolation in names is escaped.
            (
                &["\"x${y}\""],
                &[],
                // (The message is the rendered path `"x\${y}"`.)
                "{\n  \"x\\${y}\" = need \"\\\"x\\\\\\${y}\\\"\" [ \"x\\${y}\" ];\n}",
            ),
        ];
        for (required, optional, expected) in cases {
            assert_eq!(
                picked(&selection(required, optional), None),
                *expected,
                "{required:?} {optional:?}"
            );
        }
    }

    #[test]
    fn select_expr_composes_with_the_user_select() {
        let selection = selection(&["cmake.v4"], &[]);
        let expr = selection.select_expr(Some("x: x.buildable"));
        assert!(expr.starts_with("root:\nlet\n  set = (x: x.buildable) root;\n"));
        assert!(selection.select_expr(None).contains("  set = root;\n"));
        assert!(expr.contains(&format!("throw \"{NOT_FOUND_MARKER} ${{attr}}\"")));
    }

    #[test]
    fn duplicates_are_selected_once() {
        let selection = AttrSelection::parse(&strings(&["\"hello\"", "hello"])).unwrap();
        assert_eq!(selection.required().collect::<Vec<_>>(), ["hello"]);
        let mut selection = selection;
        assert!(!selection.add_optional("hello"));
        assert!(selection.add_optional("world"));
        assert!(!selection.add_optional("world"));
    }

    #[test]
    fn missing_lists_named_paths_without_a_derivation() {
        let selection = selection(
            &["hello", "\"389-ds-base\"", "python3Packages", "gone.away"],
            &["optional-gone"],
        );
        let evaluated: HashSet<String> = ["hello", "389-ds-base", "python3Packages.foo"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(selection.missing(&evaluated), ["gone.away"]);
        // iets quotes non-identifiers when a select is flattened.
        let evaluated: HashSet<String> =
            ["\"389-ds-base\""].into_iter().map(str::to_owned).collect();
        assert_eq!(
            selection.missing(&evaluated),
            ["hello", "python3Packages", "gone.away"]
        );
    }

    /// Run the generated select through `iets eval-jobs` on a small set of
    /// bare derivations (instantiated only). Passes with a notice when iets
    /// can't evaluate there (not on `PATH`, or the sandbox without a store).
    #[tokio::test]
    async fn iets_reports_the_full_runs_attr_paths() {
        use futures::StreamExt;

        use crate::nix::nix_eval_jobs::NixEvalItem;
        use crate::nix::run_eval::{EvalJobsOptions, run_eval_jobs_with_options};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("default.nix");
        std::fs::write(
            &file,
            r#"{ }:
let
  mk = name: derivation {
    inherit name;
    system = builtins.currentSystem;
    builder = "/bin/sh";
  };
in
{
  hello = mk "hello";
  other = mk "other";
  "389-ds-base" = mk "ds";
  python3Packages = {
    recurseForDerivations = true;
    foo = mk "foo";
    bar = mk "bar";
  };
  buildable = {
    "python3Packages.foo" = mk "foo";
    hello = mk "hello";
  };
}
"#,
        )
        .unwrap();
        let file = file.to_string_lossy().into_owned();

        let run = |user_select: Option<&'static str>, attrs: &[&str]| {
            let selection = selection(attrs, &["gone-member"]);
            let options = EvalJobsOptions {
                select: Some(selection.select_expr(user_select)),
                preserve_attr_paths: user_select.is_none(),
                ..EvalJobsOptions::default()
            };
            let file = file.clone();
            async move {
                let mut drvs = Vec::new();
                let mut errors = Vec::new();
                let stream = run_eval_jobs_with_options(file, options);
                futures::pin_mut!(stream);
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(NixEvalItem::Drv(d)) => drvs.push(d.attr),
                        Ok(NixEvalItem::Error(e)) => errors.push((e.attr, e.error)),
                        Err(e) => return Err(e),
                    }
                }
                drvs.sort();
                Ok((drvs, errors))
            }
        };

        let full = match run(
            None,
            &["hello", "389-ds-base", "python3Packages.foo", "nope"],
        )
        .await
        {
            Ok((drvs, _)) if drvs.is_empty() => {
                eprintln!("notice: iets cannot evaluate here; skipping");
                return;
            },
            Ok(result) => result,
            Err(e) => {
                eprintln!("notice: iets unavailable ({e:#}); skipping");
                return;
            },
        };
        assert_eq!(full.0, ["389-ds-base", "hello", "python3Packages.foo"]);
        assert_eq!(full.1.len(), 1, "{:?}", full.1);
        assert_eq!(full.1[0].0, "nope");
        assert!(full.1[0].1.contains(NOT_FOUND_MARKER));

        // Through a flat `buildable` set, as corepkgs' CI entry point.
        let (drvs, errors) = run(Some("x: x.buildable"), &["python3Packages.foo"])
            .await
            .unwrap();
        assert_eq!(drvs, ["python3Packages.foo"]);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
