//! Names and texts of a flake input bump: the branch key, the commit (in
//! the format of nix's own `--commit-lock-file` summary) and the PR. Pure.

use super::lock::{InputChange, Locked};

/// What a bump updates: some inputs (or all) of one lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// Sorted, deduplicated; empty means every input.
    pub inputs: Vec<String>,
    /// Directory of `flake.nix` relative to the repository root (`.` for
    /// the root), without trailing `/`.
    pub flake_dir: String,
}

impl Scope {
    pub fn new(mut inputs: Vec<String>, flake_dir: &str) -> Self {
        inputs.sort();
        inputs.dedup();
        let dir = flake_dir
            .trim()
            .trim_start_matches("./")
            .trim_end_matches('/');
        let flake_dir = if dir.is_empty() {
            ".".to_owned()
        } else {
            dir.to_owned()
        };
        Self { inputs, flake_dir }
    }

    /// The lock file, relative to the repository root.
    pub fn lock_path(&self) -> String {
        if self.flake_dir == "." {
            "flake.lock".to_owned()
        } else {
            format!("{}/flake.lock", self.flake_dir)
        }
    }

    /// Identifies the bump across runs (branch, worktree and ref names): the
    /// inputs joined by `+` (`all` for every input), prefixed with the
    /// lock file's directory when it is not the root.
    pub fn key(&self) -> String {
        let inputs = if self.inputs.is_empty() {
            "all".to_owned()
        } else {
            self.inputs.join("+")
        };
        if self.flake_dir == "." {
            inputs
        } else {
            format!("{}:{inputs}", self.flake_dir)
        }
    }

    /// Commit subject and PR title: `flake.lock: update corepkgs, python`,
    /// `flake.lock: update` for every input. Stable across runs, so a
    /// refreshed PR keeps its title.
    pub fn title(&self) -> String {
        if self.inputs.is_empty() {
            format!("{}: update", self.lock_path())
        } else {
            format!("{}: update {}", self.lock_path(), self.inputs.join(", "))
        }
    }
}

/// `'github:o/r/<rev>' (2026-12-27)`
fn quoted(locked: &Locked) -> String {
    match locked.date() {
        Some(date) => format!("'{}' ({date})", locked.reference()),
        None => format!("'{}'", locked.reference()),
    }
}

/// Commit body, as nix's `--commit-lock-file` writes it.
pub fn commit_body(changes: &[InputChange]) -> String {
    let mut out = String::from("Flake lock file updates:\n");
    for change in changes {
        out.push('\n');
        match (&change.old, &change.new) {
            (Some(old), Some(new)) => out.push_str(&format!(
                "• Updated input '{}':\n    {}\n  → {}\n",
                change.path,
                quoted(old),
                quoted(new)
            )),
            (None, Some(new)) => out.push_str(&format!(
                "• Added input '{}':\n    {}\n",
                change.path,
                quoted(new)
            )),
            (Some(old), None) => out.push_str(&format!(
                "• Removed input '{}':\n    {}\n",
                change.path,
                quoted(old)
            )),
            (None, None) => {},
        }
    }
    out
}

/// A revision cell: the short revision linked to its commit, and its date.
fn cell(locked: Option<&Locked>) -> String {
    let Some(locked) = locked else {
        return "—".to_owned();
    };
    let label = match locked.commit_url() {
        Some(url) => format!("[`{}`]({url})", locked.short()),
        None => format!("`{}`", locked.short()),
    };
    match (locked.date(), locked.rev.is_some()) {
        (Some(date), true) => format!("{label} ({date})"),
        _ => label,
    }
}

/// What the bump was checked with before it was proposed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verification {
    /// Installables built (`--build`).
    pub built: Vec<String>,
    /// `nix flake check` passed (`--flake-check`).
    pub flake_check: bool,
}

/// PR body: the changed inputs as a table (direct inputs, then the inputs
/// of inputs), compare links and how it was verified.
pub fn pr_body(scope: &Scope, changes: &[InputChange], verification: &Verification) -> String {
    let what = if scope.inputs.is_empty() {
        "all inputs".to_owned()
    } else {
        let names: Vec<String> = scope.inputs.iter().map(|i| format!("`{i}`")).collect();
        format!(
            "the input{} {}",
            if names.len() == 1 { "" } else { "s" },
            names.join(", ")
        )
    };
    let mut body = format!(
        "## Summary\n\nThis PR updates {what} of `{}` (`nix flake update`).\n\n| Input | From | To \
         |\n| --- | --- | --- |\n",
        scope.lock_path()
    );
    for change in changes {
        body.push_str(&format!(
            "| `{}` | {} | {} |\n",
            change.path,
            cell(change.old.as_ref()),
            cell(change.new.as_ref())
        ));
    }

    let compares: Vec<String> = changes
        .iter()
        .filter_map(|c| {
            c.compare_url()
                .map(|url| format!("- [`{}`]({url})", c.path))
        })
        .collect();
    if !compares.is_empty() {
        body.push_str(&format!("\n### Changes\n\n{}\n", compares.join("\n")));
    }

    let mut checks = Vec::new();
    if verification.flake_check {
        checks.push("`nix flake check` passed".to_owned());
    }
    if !verification.built.is_empty() {
        let built: Vec<String> = verification
            .built
            .iter()
            .map(|i| format!("`{i}`"))
            .collect();
        checks.push(format!("Built: {}", built.join(", ")));
    }
    if !checks.is_empty() {
        body.push_str(&format!(
            "\n### Verification\n\n{}\n",
            checks
                .iter()
                .map(|c| format!("- {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }

    body.push_str(
        "\n---\n\nThis branch is regenerated from the base branch (and force-pushed) on each \
         scheduled run while the PR is open, unless commits were added to it.\n\n🤖 Generated \
         with ekapkgs-update",
    );
    body
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn locked(rev: &str, modified: i64) -> Locked {
        Locked::from_json(&json!({
            "type": "github",
            "owner": "ekala-project",
            "repo": "corepkgs",
            "rev": rev,
            "lastModified": modified,
        }))
    }

    fn change(path: &str, old: Option<Locked>, new: Option<Locked>) -> InputChange {
        InputChange {
            path: path.to_owned(),
            old,
            new,
        }
    }

    #[test]
    fn scopes() {
        let cases = [
            (vec![], ".", "all", "flake.lock", "flake.lock: update"),
            (
                vec!["python", "corepkgs", "python"],
                "./",
                "corepkgs+python",
                "flake.lock",
                "flake.lock: update corepkgs, python",
            ),
            (
                vec!["nixpkgs"],
                "./dev/",
                "dev:nixpkgs",
                "dev/flake.lock",
                "dev/flake.lock: update nixpkgs",
            ),
            (vec![], "", "all", "flake.lock", "flake.lock: update"),
        ];
        for (inputs, dir, key, lock, title) in cases {
            let scope = Scope::new(inputs.into_iter().map(str::to_owned).collect(), dir);
            assert_eq!(scope.key(), key);
            assert_eq!(scope.lock_path(), lock);
            assert_eq!(scope.title(), title);
        }
    }

    #[test]
    fn commit_body_follows_nix() {
        let changes = [
            change(
                "corepkgs",
                Some(locked("1111111111", 1_766_793_600)),
                Some(locked("2222222222", 1_766_880_000)),
            ),
            change("extra", None, Some(locked("3333333333", 1_766_880_000))),
        ];
        assert_eq!(
            commit_body(&changes),
            "Flake lock file updates:\n\n• Updated input 'corepkgs':\n    \
             'github:ekala-project/corepkgs/1111111111' (2025-12-27)\n  → \
             'github:ekala-project/corepkgs/2222222222' (2025-12-28)\n\n• Added input \
             'extra':\n    'github:ekala-project/corepkgs/3333333333' (2025-12-28)\n"
        );
    }

    #[test]
    fn pr_body_lists_changes_and_verification() {
        let scope = Scope::new(vec!["corepkgs".to_owned()], ".");
        let changes = [change(
            "corepkgs",
            Some(locked("1111111111", 1_766_793_600)),
            Some(locked("2222222222", 1_766_880_000)),
        )];
        let body = pr_body(
            &scope,
            &changes,
            &Verification {
                built: vec![".#default".to_owned()],
                flake_check: true,
            },
        );
        assert!(
            body.contains("updates the input `corepkgs` of `flake.lock`"),
            "{body}"
        );
        assert!(body.contains(
            "| `corepkgs` | [`1111111`](https://github.com/ekala-project/corepkgs/commit/1111111111) \
             (2025-12-27) | [`2222222`](https://github.com/ekala-project/corepkgs/commit/2222222222) \
             (2025-12-28) |"
        ), "{body}");
        assert!(body.contains(
            "- [`corepkgs`](https://github.com/ekala-project/corepkgs/compare/1111111...2222222)"
        ));
        assert!(body.contains("- `nix flake check` passed\n- Built: `.#default`"));

        let plain = pr_body(&Scope::new(vec![], "."), &changes, &Verification::default());
        assert!(plain.contains("updates all inputs of `flake.lock`"));
        assert!(!plain.contains("### Verification"));
    }
}
