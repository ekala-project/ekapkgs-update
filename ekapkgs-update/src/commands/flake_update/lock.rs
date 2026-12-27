//! `flake.lock` as data: the locked inputs by path, what changed between two
//! lock files, and how to show a locked reference. Pure (no I/O), so it is
//! table-tested.
//!
//! A lock file is a graph: `nodes.<root>.inputs` maps each input name to a
//! node key (a locked input) or to a list (`follows`: the input is another
//! node reached by that path). Inputs are named by their path from the root
//! (`corepkgs`, `corepkgs/nix-lib`); `follows` edges are not walked, since
//! the node they point at is reached (and reported) under its own path.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::github::parse_github_url;

/// Deepest input path walked (guards against malformed, cyclic graphs).
const MAX_DEPTH: usize = 8;

/// A root input of a flake: locked by a node, or following another input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootInput {
    Node,
    /// `follows` path, joined with `/`.
    Follows(String),
}

/// The flake's own inputs (`nodes.<root>.inputs`), by name.
pub fn root_inputs(lock: &Value) -> BTreeMap<String, RootInput> {
    let Some(root) = root_node(lock) else {
        return BTreeMap::new();
    };
    root.get("inputs")
        .and_then(Value::as_object)
        .map(|inputs| {
            inputs
                .iter()
                .map(|(name, target)| {
                    let input = match target {
                        Value::Array(path) => RootInput::Follows(join_path(path)),
                        _ => RootInput::Node,
                    };
                    (name.clone(), input)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Why `requested` inputs cannot be updated on their own, according to the
/// lock file: names that are no input of the flake, and inputs that follow
/// another one (updating those changes nothing; their target must be
/// updated). `Ok` without a lock file (nothing to check against).
pub fn check_requested(lock: Option<&Value>, requested: &[String]) -> Result<(), String> {
    let Some(lock) = lock else {
        return Ok(());
    };
    let inputs = root_inputs(lock);
    let mut problems = Vec::new();
    for name in requested {
        match inputs.get(name) {
            None => problems.push(format!("'{name}' is not an input of the flake")),
            Some(RootInput::Follows(target)) => problems.push(format!(
                "'{name}' follows '{target}'; update '{}' instead",
                target.split('/').next().unwrap_or(target)
            )),
            Some(RootInput::Node) => {},
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let known: Vec<&str> = inputs
        .iter()
        .filter(|(_, i)| **i == RootInput::Node)
        .map(|(n, _)| n.as_str())
        .collect();
    Err(format!(
        "{} (inputs: {})",
        problems.join("; "),
        if known.is_empty() {
            "none".to_owned()
        } else {
            known.join(", ")
        }
    ))
}

/// Every locked input reachable from the root without `follows`, by path,
/// with its `locked` attributes.
pub fn locked_inputs(lock: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(root) = root_node(lock) {
        walk(lock, root, "", 0, &mut out);
    }
    out
}

fn walk(lock: &Value, node: &Value, prefix: &str, depth: usize, out: &mut BTreeMap<String, Value>) {
    if depth >= MAX_DEPTH {
        return;
    }
    let Some(inputs) = node.get("inputs").and_then(Value::as_object) else {
        return;
    };
    for (name, target) in inputs {
        let Some(key) = target.as_str() else {
            continue; // follows
        };
        let Some(child) = lock.get("nodes").and_then(|n| n.get(key)) else {
            continue;
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if let Some(locked) = child.get("locked") {
            out.insert(path.clone(), locked.clone());
        }
        walk(lock, child, &path, depth + 1, out);
    }
}

fn root_node(lock: &Value) -> Option<&Value> {
    let root = lock.get("root").and_then(Value::as_str).unwrap_or("root");
    lock.get("nodes")?.get(root)
}

fn join_path(path: &[Value]) -> String {
    path.iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("/")
}

/// One input whose locked reference differs between two lock files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputChange {
    /// Path from the root (`corepkgs`, `corepkgs/nix-lib`).
    pub path: String,
    /// `None`: added.
    pub old: Option<Locked>,
    /// `None`: removed.
    pub new: Option<Locked>,
}

impl InputChange {
    /// Link to the changes between the two revisions, when both live in the
    /// same repository of a forge with compare views.
    pub fn compare_url(&self) -> Option<String> {
        let (old, new) = (self.old.as_ref()?, self.new.as_ref()?);
        let (old_repo, new_repo) = (old.web_repo()?, new.web_repo()?);
        if old_repo != new_repo {
            return None;
        }
        let (old_rev, new_rev) = (old.rev.as_deref()?, new.rev.as_deref()?);
        match old_repo.forge {
            Forge::GitHub => Some(format!(
                "{}/compare/{}...{}",
                old_repo.url,
                short_rev(old_rev),
                short_rev(new_rev)
            )),
            Forge::GitLab => Some(format!(
                "{}/-/compare/{}...{}",
                old_repo.url,
                short_rev(old_rev),
                short_rev(new_rev)
            )),
            Forge::SourceHut => None,
        }
    }
}

/// What changed from `old` (absent: a new lock file) to `new`: direct
/// inputs first, then by path.
pub fn diff(old: Option<&Value>, new: &Value) -> Vec<InputChange> {
    let before = old.map(locked_inputs).unwrap_or_default();
    let after = locked_inputs(new);
    let mut paths: Vec<&String> = before.keys().chain(after.keys()).collect();
    paths.sort_by(|a, b| (a.contains('/'), a.as_str()).cmp(&(b.contains('/'), b.as_str())));
    paths.dedup();
    paths
        .into_iter()
        .filter(|p| before.get(*p) != after.get(*p))
        .map(|p| InputChange {
            path: p.clone(),
            old: before.get(p).map(Locked::from_json),
            new: after.get(p).map(Locked::from_json),
        })
        .collect()
}

/// The `locked` attributes of an input that matter for showing it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Locked {
    /// `github`, `gitlab`, `sourcehut`, `git`, `tarball`, `path`, …
    pub kind: String,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub host: Option<String>,
    pub url: Option<String>,
    pub path: Option<String>,
    pub rev: Option<String>,
    pub git_ref: Option<String>,
    /// Unix seconds of the locked revision.
    pub last_modified: Option<i64>,
    pub nar_hash: Option<String>,
}

impl Locked {
    pub fn from_json(locked: &Value) -> Self {
        let text = |key: &str| locked.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            kind: text("type").unwrap_or_default(),
            owner: text("owner"),
            repo: text("repo"),
            host: text("host"),
            url: text("url"),
            path: text("path"),
            rev: text("rev"),
            git_ref: text("ref"),
            last_modified: locked.get("lastModified").and_then(Value::as_i64),
            nar_hash: text("narHash"),
        }
    }

    /// The reference as nix writes it in its own lock-file summaries
    /// (without the `narHash`): `github:owner/repo/<rev>`,
    /// `git+https://…?ref=main&rev=<rev>`, `https://…/x.tar.gz`.
    pub fn reference(&self) -> String {
        let rev = self.rev.as_deref().unwrap_or("");
        let owner = self.owner.as_deref().unwrap_or("?");
        let repo = self.repo.as_deref().unwrap_or("?");
        let with_host = |default: &str| match self.host.as_deref() {
            Some(host) if host != default => format!("?host={host}"),
            _ => String::new(),
        };
        match self.kind.as_str() {
            "github" | "gitlab" | "sourcehut" => {
                let default_host = match self.kind.as_str() {
                    "github" => "github.com",
                    "gitlab" => "gitlab.com",
                    _ => "git.sr.ht",
                };
                let mut out = format!("{}:{owner}/{repo}", self.kind);
                if !rev.is_empty() {
                    out.push('/');
                    out.push_str(rev);
                }
                out + &with_host(default_host)
            },
            "git" | "hg" => {
                let url = self.url.as_deref().unwrap_or("?");
                let mut query = Vec::new();
                if let Some(r) = &self.git_ref {
                    query.push(format!("ref={r}"));
                }
                if !rev.is_empty() {
                    query.push(format!("rev={rev}"));
                }
                let sep = if url.contains('?') { '&' } else { '?' };
                if query.is_empty() {
                    format!("{}+{url}", self.kind)
                } else {
                    format!("{}+{url}{sep}{}", self.kind, query.join("&"))
                }
            },
            "path" => format!("path:{}", self.path.as_deref().unwrap_or("?")),
            _ => match (&self.url, &self.nar_hash) {
                (Some(url), _) => url.clone(),
                (None, Some(hash)) => format!("{}:{hash}", self.kind),
                (None, None) => self.kind.clone(),
            },
        }
    }

    /// `YYYY-MM-DD` of the locked revision.
    pub fn date(&self) -> Option<String> {
        let dt = chrono::DateTime::from_timestamp(self.last_modified?, 0)?;
        Some(dt.format("%Y-%m-%d").to_string())
    }

    /// Short human label: the short revision, else the date, else the
    /// narHash's start.
    pub fn short(&self) -> String {
        if let Some(rev) = &self.rev {
            return short_rev(rev).to_owned();
        }
        if let Some(date) = self.date() {
            return date;
        }
        self.nar_hash
            .as_deref()
            .map_or_else(|| "?".to_owned(), |h| h.chars().take(19).collect())
    }

    /// Web page of the locked revision.
    pub fn commit_url(&self) -> Option<String> {
        let repo = self.web_repo()?;
        let rev = self.rev.as_deref()?;
        Some(match repo.forge {
            Forge::GitHub | Forge::SourceHut => format!("{}/commit/{rev}", repo.url),
            Forge::GitLab => format!("{}/-/commit/{rev}", repo.url),
        })
    }

    /// The repository's web page, for forges whose commit and compare URLs
    /// are known. `git+https://github.com/…` counts as GitHub.
    fn web_repo(&self) -> Option<WebRepo> {
        let host = |default: &str| self.host.clone().unwrap_or_else(|| default.to_owned());
        let (owner, repo) = (self.owner.as_deref(), self.repo.as_deref());
        match self.kind.as_str() {
            "github" => Some(WebRepo {
                forge: Forge::GitHub,
                url: format!("https://{}/{}/{}", host("github.com"), owner?, repo?),
            }),
            "gitlab" => Some(WebRepo {
                forge: Forge::GitLab,
                url: format!(
                    "https://{}/{}/{}",
                    host("gitlab.com"),
                    owner?.replace("%2F", "/"),
                    repo?
                ),
            }),
            "sourcehut" => Some(WebRepo {
                forge: Forge::SourceHut,
                url: format!("https://{}/{}/{}", host("git.sr.ht"), owner?, repo?),
            }),
            "git" => {
                let url = self.url.as_deref()?;
                let url = url.split('?').next().unwrap_or(url);
                let gh = parse_github_url(url)?;
                Some(WebRepo {
                    forge: Forge::GitHub,
                    url: format!("https://github.com/{}/{}", gh.owner, gh.repo),
                })
            },
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forge {
    GitHub,
    GitLab,
    SourceHut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WebRepo {
    forge: Forge,
    url: String,
}

/// First 7 characters of a revision.
pub fn short_rev(rev: &str) -> &str {
    rev.get(..7).unwrap_or(rev)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn github(owner: &str, repo: &str, rev: &str, modified: i64) -> Value {
        json!({
            "lastModified": modified,
            "narHash": format!("sha256-{rev}"),
            "owner": owner,
            "repo": repo,
            "rev": rev,
            "type": "github",
        })
    }

    /// The shape of ekapkgs' lock: `corepkgs` with inputs of its own, and
    /// root inputs following them.
    fn lock(corepkgs_rev: &str, nix_lib_rev: &str, python_rev: &str) -> Value {
        json!({
            "nodes": {
                "corepkgs": {
                    "inputs": { "nix-lib": "nix-lib", "systems": "systems" },
                    "locked": github("ekala-project", "corepkgs", corepkgs_rev, 1_766_000_000),
                    "original": { "owner": "ekala-project", "repo": "corepkgs", "type": "github" },
                },
                "nix-lib": {
                    "locked": github("ekala-project", "nix-lib", nix_lib_rev, 1_765_000_000),
                },
                "systems": {
                    "locked": github("nix-systems", "default", "da67096a3b9bf56a91d16901293e51ba5b49a27e", 1_681_028_828),
                },
                "python": {
                    "flake": false,
                    "locked": github("ekala-project", "python-packages", python_rev, 1_766_500_000),
                },
                "root": {
                    "inputs": {
                        "corepkgs": "corepkgs",
                        "nix-lib": ["corepkgs", "nix-lib"],
                        "python": "python",
                    }
                }
            },
            "root": "root",
            "version": 7
        })
    }

    #[test]
    fn inputs_by_path_without_follows() {
        let lock = lock("aaaaaaaa", "bbbbbbbb", "cccccccc");
        let paths: Vec<String> = locked_inputs(&lock).into_keys().collect();
        assert_eq!(
            paths,
            ["corepkgs", "corepkgs/nix-lib", "corepkgs/systems", "python"]
        );
        assert_eq!(
            root_inputs(&lock).get("nix-lib"),
            Some(&RootInput::Follows("corepkgs/nix-lib".to_owned()))
        );
    }

    #[test]
    fn requested_inputs_are_checked_against_the_lock() {
        let lock = lock("a", "b", "c");
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            check_requested(Some(&lock), &names(&["corepkgs", "python"])),
            Ok(())
        );
        assert_eq!(check_requested(Some(&lock), &[]), Ok(()));
        assert_eq!(check_requested(None, &names(&["anything"])), Ok(()));
        let err = check_requested(Some(&lock), &names(&["nixpkgs"])).unwrap_err();
        assert_eq!(
            err,
            "'nixpkgs' is not an input of the flake (inputs: corepkgs, python)"
        );
        let err = check_requested(Some(&lock), &names(&["nix-lib"])).unwrap_err();
        assert!(
            err.starts_with("'nix-lib' follows 'corepkgs/nix-lib'; update 'corepkgs' instead"),
            "{err}"
        );
    }

    #[test]
    fn diff_reports_changed_inputs_direct_first() {
        let old = lock("aaaaaaaaaa", "bbbbbbbbbb", "cccccccccc");
        let new = lock("dddddddddd", "eeeeeeeeee", "cccccccccc");
        let changes = diff(Some(&old), &new);
        let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["corepkgs", "corepkgs/nix-lib"]);
        assert_eq!(
            changes[0].compare_url().as_deref(),
            Some("https://github.com/ekala-project/corepkgs/compare/aaaaaaa...ddddddd")
        );
        assert!(diff(Some(&old), &old).is_empty());
        // A new lock file: everything is added.
        let added = diff(None, &new);
        assert_eq!(added.len(), 4);
        assert!(added.iter().all(|c| c.old.is_none()));
    }

    #[test]
    fn references_and_links() {
        let cases: Vec<(Value, &str, Option<&str>)> = vec![
            (
                github("NixOS", "nixpkgs", "0123456789abcdef", 0),
                "github:NixOS/nixpkgs/0123456789abcdef",
                Some("https://github.com/NixOS/nixpkgs/commit/0123456789abcdef"),
            ),
            (
                json!({"type": "gitlab", "owner": "group%2Fsub", "repo": "proj", "rev": "abc", "host": "gitlab.gnome.org"}),
                "gitlab:group%2Fsub/proj/abc?host=gitlab.gnome.org",
                Some("https://gitlab.gnome.org/group/sub/proj/-/commit/abc"),
            ),
            (
                json!({"type": "sourcehut", "owner": "~user", "repo": "r", "rev": "abc"}),
                "sourcehut:~user/r/abc",
                Some("https://git.sr.ht/~user/r/commit/abc"),
            ),
            (
                json!({"type": "git", "url": "https://github.com/o/r.git", "ref": "main", "rev": "abc"}),
                "git+https://github.com/o/r.git?ref=main&rev=abc",
                Some("https://github.com/o/r/commit/abc"),
            ),
            (
                json!({"type": "git", "url": "https://example.org/r.git", "rev": "abc"}),
                "git+https://example.org/r.git?rev=abc",
                None,
            ),
            (
                json!({"type": "tarball", "url": "https://example.org/x.tar.gz", "narHash": "sha256-x"}),
                "https://example.org/x.tar.gz",
                None,
            ),
            (
                json!({"type": "path", "path": "/srv/x"}),
                "path:/srv/x",
                None,
            ),
        ];
        for (json, reference, commit) in cases {
            let locked = Locked::from_json(&json);
            assert_eq!(locked.reference(), reference);
            assert_eq!(locked.commit_url().as_deref(), commit, "{reference}");
        }
    }

    #[test]
    fn dates_and_short_labels() {
        let locked = Locked::from_json(&github("o", "r", "0123456789", 1_766_793_600));
        assert_eq!(locked.date().as_deref(), Some("2025-12-27"));
        assert_eq!(locked.short(), "0123456");
        let tarball = Locked::from_json(&json!({"type": "tarball", "url": "u", "lastModified": 0}));
        assert_eq!(tarball.short(), "1970-01-01");
    }

    #[test]
    fn compare_only_within_one_repository() {
        let change = |old: Value, new: Value| InputChange {
            path: "x".to_owned(),
            old: Some(Locked::from_json(&old)),
            new: Some(Locked::from_json(&new)),
        };
        assert_eq!(
            change(
                github("o", "r", "1111111aaa", 0),
                github("o", "fork", "2222222bbb", 0)
            )
            .compare_url(),
            None
        );
        assert_eq!(
            change(
                json!({"type": "gitlab", "owner": "o", "repo": "r", "rev": "1111111aaa"}),
                json!({"type": "gitlab", "owner": "o", "repo": "r", "rev": "2222222bbb"})
            )
            .compare_url()
            .as_deref(),
            Some("https://gitlab.com/o/r/-/compare/1111111...2222222")
        );
    }
}
