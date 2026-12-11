use super::github_repo::*;

const OLD: GithubRepo<'static> = GithubRepo {
    owner: "old-org",
    repo: "tool",
};

fn repo(key: &'static str) -> GithubRepo<'static> {
    GithubRepo::parse(key).unwrap()
}

#[test]
fn test_parse_github_repo() {
    let cases = [
        ("o/r", Some(("o", "r"))),
        ("owner/repo.nvim", Some(("owner", "repo.nvim"))),
        ("o", None),
        ("o/", None),
        ("/r", None),
        ("o/r/x", None),
    ];
    for (key, expected) in cases {
        assert_eq!(
            GithubRepo::parse(key).map(|r| (r.owner, r.repo)),
            expected,
            "{key}"
        );
    }
}

/// Successful rewrites: (name, input, new repo, expected output, changes).
#[test]
fn test_relocate_github_repo() {
    use RelocationChange::{FetcherOwner, FetcherRepo, GithubRepoAttr, Urls};
    let cases: &[(&str, &str, &str, &str, &[RelocationChange])] = &[
        (
            "transfer: owner only",
            r#"{ fetchFromGitHub }:
mkDerivation rec {
  src = fetchFromGitHub {
    owner = "old-org";
    repo = "tool";
    rev = "v${version}";
    hash = "sha256-x";
  };
  meta.homepage = "https://github.com/old-org/tool";
}
"#,
            "new-org/tool",
            r#"{ fetchFromGitHub }:
mkDerivation rec {
  src = fetchFromGitHub {
    owner = "new-org";
    repo = "tool";
    rev = "v${version}";
    hash = "sha256-x";
  };
  meta.homepage = "https://github.com/new-org/tool";
}
"#,
            &[FetcherOwner, Urls(1)],
        ),
        (
            "rename: owner and repo, case-insensitive match",
            r#"{
  src = fetchFromGitHub {
    owner = "Old-Org";
    repo = "Tool";
    tag = "v1";
  };
}
"#,
            "NewOrg/tool-rs",
            r#"{
  src = fetchFromGitHub {
    owner = "NewOrg";
    repo = "tool-rs";
    tag = "v1";
  };
}
"#,
            &[FetcherOwner, FetcherRepo],
        ),
        (
            "github-repo passthru (nested and dotted)",
            r#"{
  src = fetchurl { url = "mirror://foo/tool-1.0.tar.gz"; };
  passthru.ekapkgs-update.github-repo = "old-org/tool";
}
"#,
            "new-org/tool",
            r#"{
  src = fetchurl { url = "mirror://foo/tool-1.0.tar.gz"; };
  passthru.ekapkgs-update.github-repo = "new-org/tool";
}
"#,
            &[GithubRepoAttr],
        ),
        (
            "release URLs, .git suffix and changelog",
            r#"{
  src = fetchurl {
    url = "https://github.com/old-org/tool/releases/download/v${version}/tool.tar.gz";
  };
  git = "https://github.com/old-org/tool.git";
  meta.changelog = "https://www.github.com/old-org/tool#changes";
}
"#,
            "new-org/tool",
            r#"{
  src = fetchurl {
    url = "https://github.com/new-org/tool/releases/download/v${version}/tool.tar.gz";
  };
  git = "https://github.com/new-org/tool.git";
  meta.changelog = "https://www.github.com/new-org/tool#changes";
}
"#,
            &[Urls(3)],
        ),
        (
            "other repositories are left alone",
            r#"{
  src = fetchFromGitHub { owner = "old-org"; repo = "tool"; };
  extra = fetchFromGitHub { owner = "old-org"; repo = "tool-data"; };
  data = fetchFromGitHub { owner = "someone"; repo = "tool"; };
  meta.homepage = "https://github.com/old-org/tool-data";
}
"#,
            "new-org/tool",
            r#"{
  src = fetchFromGitHub { owner = "new-org"; repo = "tool"; };
  extra = fetchFromGitHub { owner = "old-org"; repo = "tool-data"; };
  data = fetchFromGitHub { owner = "someone"; repo = "tool"; };
  meta.homepage = "https://github.com/old-org/tool-data";
}
"#,
            &[FetcherOwner],
        ),
        (
            "unverifiable set is ignored next to an exact one",
            r#"{
  src = fetchFromGitHub { owner = "old-org"; repo = "tool"; };
  docs = fetchFromGitHub { owner = "old-org"; repo = docsRepo; };
}
"#,
            "new-org/tool",
            r#"{
  src = fetchFromGitHub { owner = "new-org"; repo = "tool"; };
  docs = fetchFromGitHub { owner = "old-org"; repo = docsRepo; };
}
"#,
            &[FetcherOwner],
        ),
    ];
    for (name, input, new, expected, changes) in cases {
        let result = relocate_github_repo(input, OLD, repo(new))
            .unwrap_or_else(|e| panic!("{name}: unexpected error {e}"));
        assert_eq!(result.content, *expected, "{name}");
        assert_eq!(result.changes, *changes, "{name}");
    }
}

/// Refused rewrites: (name, input, expect not-found).
#[test]
fn test_relocate_github_repo_refused() {
    let cases: &[(&str, &str, bool)] = &[
        (
            "no reference",
            r#"{ src = fetchFromGitHub { owner = "x"; repo = "y"; }; }"#,
            true,
        ),
        (
            "only an interpolated URL",
            r#"{ meta.homepage = "https://github.com/${owner}/tool"; }"#,
            true,
        ),
        (
            "longer repo name in URL",
            r#"{ meta.homepage = "https://github.com/old-org/tool2"; }"#,
            true,
        ),
        (
            "two fetchers of the old repo",
            r#"{
  a = fetchFromGitHub { owner = "old-org"; repo = "tool"; rev = "a"; };
  b = fetchFromGitHub { owner = "old-org"; repo = "tool"; rev = "b"; };
}"#,
            false,
        ),
        (
            "repo bound through an expression",
            r#"{ src = fetchFromGitHub { owner = "old-org"; repo = pname; }; }"#,
            false,
        ),
        (
            "owner interpolated",
            r#"{ src = fetchFromGitHub { owner = "${o}"; repo = "tool"; }; }"#,
            false,
        ),
        (
            "github-repo bound twice",
            r#"{
  a.github-repo = "old-org/tool";
  b.github-repo = "old-org/tool";
}"#,
            false,
        ),
        ("invalid nix", "{ src = ", false),
    ];
    for (name, input, not_found) in cases {
        match relocate_github_repo(input, OLD, repo("new-org/tool")) {
            Ok(r) => panic!("{name}: expected an error, got {r:?}"),
            Err(e) => assert_eq!(e.is_not_found(), *not_found, "{name}: {e}"),
        }
    }
}
