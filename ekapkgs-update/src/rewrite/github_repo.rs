//! Point a package at the new location of a GitHub repository that moved
//! (renamed or transferred; watch records these as `moved` sources).

use regex::Regex;
use rnix::{SyntaxKind, SyntaxNode};

use super::error::{Result, RewriteError};

/// A GitHub repository, `owner/repo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubRepo<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
}

impl<'a> GithubRepo<'a> {
    /// Parse `owner/repo` (exactly one `/`, neither part empty).
    pub fn parse(key: &'a str) -> Option<Self> {
        let (owner, repo) = key.split_once('/')?;
        (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
            .then_some(Self { owner, repo })
    }
}

impl std::fmt::Display for GithubRepo<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.repo)
    }
}

/// One kind of reference that was rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelocationChange {
    /// `owner = "…";` of the fetcher set binding the old owner and repo.
    FetcherOwner,
    /// `repo = "…";` of that fetcher set.
    FetcherRepo,
    /// `github-repo = "owner/repo";` (`passthru.ekapkgs-update`).
    GithubRepoAttr,
    /// Literal `https://github.com/owner/repo` URLs (count).
    Urls(usize),
}

impl std::fmt::Display for RelocationChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FetcherOwner => write!(f, "fetcher owner"),
            Self::FetcherRepo => write!(f, "fetcher repo"),
            Self::GithubRepoAttr => write!(f, "github-repo"),
            Self::Urls(1) => write!(f, "1 URL"),
            Self::Urls(n) => write!(f, "{n} URLs"),
        }
    }
}

/// Result of [`relocate_github_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocation {
    pub content: String,
    pub changes: Vec<RelocationChange>,
}

/// Rewrite the references to GitHub repository `old` in a package file so
/// they name `new`. Owner and repo names compare case-insensitively, as on
/// GitHub. Handled shapes:
///
/// - a fetcher set (`fetchFromGitHub { owner = "o"; repo = "r"; … }`) binding
///   both `owner` and `repo` to string literals equal to `old`: the parts
///   that changed are rewritten. Exactly one such set may exist. A set
///   binding one of them to the old literal and the other to an expression
///   (`repo = pname;`) cannot be verified and is refused when no exact set
///   exists.
/// - `github-repo = "o/r";` (`passthru.ekapkgs-update.github-repo`), bound
///   exactly once to the old value.
/// - literal URLs `https://github.com/o/r` (also `www.`, `http:`, followed
///   by `/…`, `.git`, a quote, `#`, `?`, whitespace or the end), every
///   occurrence: they unambiguously name the old repository.
///
/// # Errors
/// - [`RewriteError::Parse`]: the file has invalid Nix syntax
/// - [`RewriteError::NotFound`]: nothing references `old`
/// - [`RewriteError::Structural`]: an ambiguous reference (several matching
///   fetcher sets or `github-repo` bindings, or only unverifiable sets)
/// - [`RewriteError::InvalidResult`]: the result would not parse
pub fn relocate_github_repo(
    content: &str,
    old: GithubRepo<'_>,
    new: GithubRepo<'_>,
) -> Result<Relocation> {
    let parse = rnix::Root::parse(content);
    if !parse.errors().is_empty() {
        let errors: Vec<String> = parse
            .errors()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        return Err(RewriteError::Parse(errors.join(", ")));
    }

    // Byte ranges to replace, with their replacement.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut changes = Vec::new();

    // 1. Fetcher sets.
    let mut exact = Vec::new();
    let mut unverifiable = 0usize;
    for set in parse
        .syntax()
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::NODE_ATTR_SET)
    {
        let (Some(owner), Some(repo)) = (binding(&set, "owner"), binding(&set, "repo")) else {
            continue;
        };
        let owner_lit = string_literal(&owner);
        let repo_lit = string_literal(&repo);
        let owner_old = owner_lit.as_deref().is_some_and(|o| eq(o, old.owner));
        let repo_old = repo_lit.as_deref().is_some_and(|r| eq(r, old.repo));
        match (owner_old, repo_old) {
            (true, true) => exact.push((owner, repo)),
            (true, false) if repo_lit.is_none() => unverifiable += 1,
            (false, true) if owner_lit.is_none() => unverifiable += 1,
            _ => {},
        }
    }
    match exact.len() {
        0 if unverifiable > 0 => {
            return Err(RewriteError::Structural(format!(
                "a fetcher binds owner/repo of {old} through an expression; \
                 cannot tell whether it is {old}"
            )));
        },
        0 => {},
        1 => {
            let (owner, repo) = &exact[0];
            // Rewritten unless already identical (a case-only rename is
            // still applied).
            if string_literal(owner).as_deref() != Some(new.owner) {
                edits.push(literal_edit(owner, new.owner));
                changes.push(RelocationChange::FetcherOwner);
            }
            if string_literal(repo).as_deref() != Some(new.repo) {
                edits.push(literal_edit(repo, new.repo));
                changes.push(RelocationChange::FetcherRepo);
            }
        },
        n => {
            return Err(RewriteError::Structural(format!(
                "{n} fetchers bind owner/repo {old}"
            )));
        },
    }

    // 2. `github-repo = "owner/repo";`
    let attr_re = Regex::new(&format!(
        r#"(?mi)(?:^|[\s{{;.])github-repo\s*=\s*"({}/{})"\s*;"#,
        regex::escape(old.owner),
        regex::escape(old.repo)
    ))?;
    let attr_matches: Vec<_> = attr_re
        .captures_iter(content)
        .filter_map(|c| c.get(1))
        .collect();
    match attr_matches.len() {
        0 => {},
        1 => {
            let m = attr_matches[0];
            if m.as_str() != new.to_string() {
                edits.push((m.start(), m.end(), new.to_string()));
                changes.push(RelocationChange::GithubRepoAttr);
            }
        },
        n => {
            return Err(RewriteError::Structural(format!(
                "github-repo = \"{old}\" is bound {n} times"
            )));
        },
    }

    // 3. Literal URLs.
    let url_re = Regex::new(&format!(
        r"(?i)(https?://(?:www\.)?github\.com/)({}/{})(\.git)?(?:[/\x22'#?\s]|$)",
        regex::escape(old.owner),
        regex::escape(old.repo)
    ))?;
    let mut urls = 0usize;
    for caps in url_re.captures_iter(content) {
        let path = caps.get(2).expect("group 2 always participates");
        // A URL inside an edited fetcher literal can't happen (owner/repo
        // literals hold no slash), and a `github-repo` value has no scheme.
        if path.as_str() != new.to_string() {
            edits.push((path.start(), path.end(), new.to_string()));
            urls += 1;
        }
    }
    if urls > 0 {
        changes.push(RelocationChange::Urls(urls));
    }

    if edits.is_empty() {
        return Err(RewriteError::NotFound {
            what: "Reference to GitHub repository",
            name: old.to_string(),
            context: None,
        });
    }

    edits.sort_by_key(|(start, _, _)| *start);
    let mut result = String::with_capacity(content.len());
    let mut at = 0;
    for (start, end, text) in &edits {
        result.push_str(&content[at..*start]);
        result.push_str(text);
        at = *end;
    }
    result.push_str(&content[at..]);

    if !rnix::Root::parse(&result).errors().is_empty() {
        return Err(RewriteError::InvalidResult {
            operation: "Replacement",
        });
    }
    Ok(Relocation {
        content: result,
        changes,
    })
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The value of `name = …;` bound directly in `set` (a single-key path).
fn binding(set: &SyntaxNode, name: &str) -> Option<SyntaxNode> {
    set.children()
        .filter(|c| c.kind() == SyntaxKind::NODE_ATTRPATH_VALUE)
        .find(|entry| {
            entry
                .children()
                .find(|c| c.kind() == SyntaxKind::NODE_ATTRPATH)
                .is_some_and(|path| path.text() == name)
        })
        .and_then(|entry| {
            entry
                .children()
                .filter(|c| c.kind() != SyntaxKind::NODE_ATTRPATH)
                .last()
        })
}

/// The contents of a plain `"…"` string literal (no interpolation, no
/// escapes); `None` for anything else.
fn string_literal(value: &SyntaxNode) -> Option<String> {
    if value.kind() != SyntaxKind::NODE_STRING {
        return None;
    }
    let text = value.text().to_string();
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains(['$', '\\', '"'])).then(|| inner.to_owned())
}

fn literal_edit(value: &SyntaxNode, text: &str) -> (usize, usize, String) {
    let range = value.text_range();
    (
        usize::from(range.start()),
        usize::from(range.end()),
        format!("\"{text}\""),
    )
}
