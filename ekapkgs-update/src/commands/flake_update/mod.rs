//! `flake-update`: bump flake inputs (`nix flake update`) and propose the new
//! `flake.lock` as a PR on the upstream repository.
//!
//! Meant to run on a schedule (the NixOS module's `flakeUpdates.<name>`
//! gives each job a systemd timer). One run:
//!
//! 1. resolves the repository: a `[[repos]]` entry (`--repo`, its managed
//!    checkout, cloned and forked like watch does), a GitHub repository
//!    (`--upstream owner/repo`, cloned into `--path` when missing) or an
//!    existing checkout (`--path`, PR target from `--upstream <remote>` or
//!    the branch's upstream);
//! 2. looks up the open PR from the bump's stable branch
//!    (`update/flake/<key>`, [`message::Scope::key`]). A PR with commits
//!    beyond the bump is left alone: someone is working on it;
//! 3. fetches the upstream base branch (and that PR's head) into private
//!    refs and creates a detached worktree at the base, so the bump never
//!    depends on the checkout's state and never moves its `HEAD` (watch may
//!    be syncing it);
//! 4. runs `nix flake update [inputs…]` there (GitHub access token through
//!    `NIX_CONFIG`, never argv) and diffs the lock files
//!    ([`lock::diff`]). Nothing changed: done;
//! 5. optionally verifies it (`--build`, `--flake-check`); a failure
//!    proposes nothing and fails the run;
//! 6. commits the lock file (as the GitHub App's bot when configured). When
//!    the open PR already proposes this lock file on a base whose lock file
//!    has not changed, nothing is pushed (a daily schedule would otherwise
//!    re-run CI every day for the same bump);
//! 7. force-pushes the branch to the fork remote and refreshes the open PR's
//!    title and body, or opens a new PR, adding `--label`s.

pub mod lock;
pub mod message;

use std::path::{Path, PathBuf};

use anyhow::Context;
use tracing::{debug, info, warn};

use crate::config::RepoConfig;
use crate::git::{PrConfig, name_component};
use crate::github::GithubRepo;
use message::{Scope, Verification};

/// Options of one `flake-update` run.
#[derive(Debug, Clone)]
pub struct FlakeUpdateOptions {
    /// Inputs to update; empty: all.
    pub inputs: Vec<String>,
    /// A `[[repos]]` entry.
    pub repo: Option<String>,
    /// `[[repos]]` of the config file.
    pub repos: Vec<RepoConfig>,
    /// Checkout (without `--repo`); default: the current directory.
    pub path: Option<PathBuf>,
    /// Where PRs go (without `--repo`): a GitHub repository (`owner/repo`
    /// or URL) or a git remote of the checkout.
    pub upstream: Option<String>,
    /// Remote the branch is pushed to (without `--repo`).
    pub fork: String,
    /// PR base branch; default: the upstream's default branch.
    pub base: Option<String>,
    /// Directory of `flake.nix`, relative to the repository root.
    pub flake_dir: String,
    /// Installables to build before proposing.
    pub build: Vec<String>,
    /// Run `nix flake check` before proposing.
    pub flake_check: bool,
    /// Labels added to the PR.
    pub labels: Vec<String>,
    /// Show what would be proposed; push nothing.
    pub dry_run: bool,
}

/// Where a bump is made and proposed.
#[derive(Debug)]
struct Target {
    /// For log lines.
    label: String,
    /// A checkout of the repository (object store and remotes).
    repo_dir: PathBuf,
    upstream: GithubRepo,
    base_branch: String,
    /// Remote the branch is pushed to.
    fork: String,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// `nix flake update` changed nothing.
    UpToDate,
    /// The open PR already proposes this lock file.
    AlreadyProposed(String),
    /// The open PR has commits beyond the bump; left alone.
    PrHasOtherCommits(String),
    DryRun,
    Proposed {
        url: String,
        refreshed: bool,
    },
}

/// Run one flake input bump.
pub async fn flake_update(options: FlakeUpdateOptions) -> anyhow::Result<()> {
    let scope = Scope::new(options.inputs.clone(), &options.flake_dir);
    if scope.flake_dir.split('/').any(|c| c == "..") || Path::new(&scope.flake_dir).is_absolute() {
        anyhow::bail!(
            "--flake-dir must be a directory inside the repository, got {}",
            options.flake_dir
        );
    }
    let target = resolve_target(&options, &scope).await?;
    info!(
        "[{}] {} (PR to {}/{}@{}, push to '{}')",
        target.label,
        scope.title(),
        target.upstream.owner,
        target.upstream.repo,
        target.base_branch,
        target.fork
    );
    match run(&options, &scope, &target).await? {
        Outcome::UpToDate => println!("{}: inputs are up to date", scope.lock_path()),
        Outcome::AlreadyProposed(url) => println!("Already proposed: {url}"),
        Outcome::PrHasOtherCommits(url) => println!(
            "{url} has commits beyond the lock file update; not replacing them (merge or close \
             it to resume updates)"
        ),
        Outcome::DryRun => {},
        Outcome::Proposed { url, refreshed } => {
            println!(
                "{} PR: {url}",
                if refreshed { "Refreshed" } else { "Opened" }
            );
        },
    }
    Ok(())
}

/// The repository to update (see the module docs).
async fn resolve_target(options: &FlakeUpdateOptions, scope: &Scope) -> anyhow::Result<Target> {
    if let Some(name) = &options.repo {
        let config = options
            .repos
            .iter()
            .find(|r| &r.name == name)
            .with_context(|| format!("no [[repos]] entry named '{name}' in the config file"))?;
        let resolved = crate::commands::watch::provision_repo(config).await?;
        let pr = resolved
            .pr_config
            .with_context(|| format!("repos.{name}: upstream is not a GitHub repository"))?;
        return Ok(Target {
            label: name.clone(),
            repo_dir: resolved.repo_dir,
            upstream: GithubRepo {
                owner: pr.owner,
                repo: pr.repo,
            },
            base_branch: options.base.clone().unwrap_or(pr.base_branch),
            fork: resolved.fork,
        });
    }

    let dir = match &options.path {
        Some(p) => std::path::absolute(shellexpand::tilde(&p.to_string_lossy()).as_ref())?,
        None => std::env::current_dir().context("determine current directory")?,
    };

    // A GitHub repository: provisioned like a `[[repos]]` entry (cloned when
    // missing, fork remote added), with the flake as its entry point.
    if let Some(gh) = options
        .upstream
        .as_deref()
        .filter(|u| u.contains('/'))
        .and_then(crate::commands::watch::parse_upstream)
    {
        let config = RepoConfig {
            name: format!("{}/{}", gh.owner, gh.repo),
            upstream: format!("github.com/{}/{}", gh.owner, gh.repo),
            entrypoint: Path::new(&scope.flake_dir)
                .join("flake.nix")
                .to_string_lossy()
                .into_owned(),
            select: None,
            eval_entrypoint: None,
            fork: options.fork.clone(),
            path: Some(dir.to_string_lossy().into_owned()),
        };
        let resolved = crate::commands::watch::provision_repo(&config).await?;
        let base = match &options.base {
            Some(b) => b.clone(),
            None => resolved
                .pr_config
                .map(|c| c.base_branch)
                .unwrap_or_else(|| "master".to_owned()),
        };
        return Ok(Target {
            label: config.name,
            repo_dir: resolved.repo_dir,
            upstream: gh,
            base_branch: base,
            fork: options.fork.clone(),
        });
    }

    // An existing checkout and its remotes.
    let repo_dir = crate::git::repo_toplevel(&dir).await?;
    let pr = match &options.upstream {
        Some(remote) => PrConfig::from_remote_in(Some(&repo_dir), remote).await,
        None => PrConfig::from_git_upstream_in(Some(&repo_dir)).await,
    }
    .context("cannot determine the GitHub repository to propose to (use --upstream)")?;
    Ok(Target {
        label: format!("{}/{}", pr.owner, pr.repo),
        repo_dir,
        upstream: GithubRepo {
            owner: pr.owner,
            repo: pr.repo,
        },
        base_branch: options.base.clone().unwrap_or(pr.base_branch),
        fork: options.fork.clone(),
    })
}

/// Private refs the base branch and the open PR's head are fetched into.
fn private_refs(target: &Target, scope: &Scope) -> (String, String) {
    let prefix = format!(
        "refs/ekapkgs-flake/{}/{}/{}",
        name_component(&target.upstream.owner),
        name_component(&target.upstream.repo),
        name_component(&scope.key())
    );
    (format!("{prefix}/base"), format!("{prefix}/pr"))
}

/// The worktree's directory name.
fn worktree_name(target: &Target, scope: &Scope) -> String {
    format!(
        "flake-{}+{}+{}",
        name_component(&target.upstream.owner),
        name_component(&target.upstream.repo),
        name_component(&scope.key())
    )
}

async fn run(
    options: &FlakeUpdateOptions,
    scope: &Scope,
    target: &Target,
) -> anyhow::Result<Outcome> {
    let GithubRepo { owner, repo } = &target.upstream;
    let branch = crate::git::flake_branch_name(&scope.key());

    // The open PR from our branch, if any. A dry run works without a token.
    let token = match crate::github::auth::token_for(owner, repo).await {
        Ok(token) => Some(token),
        Err(e) if options.dry_run => {
            warn!("No GitHub token ({e:#}); not looking for an open PR");
            None
        },
        Err(e) => return Err(e),
    };
    let push_owner = match crate::git::remote_github_owner(&target.repo_dir, &target.fork).await {
        Ok(owner) => Some(owner),
        Err(e) => {
            debug!("owner of remote '{}' unknown: {e:#}", target.fork);
            None
        },
    };
    let existing = match &token {
        Some(token) => {
            let head = format!("{}:{branch}", push_owner.as_deref().unwrap_or(owner));
            crate::github::find_open_pull_request(owner, repo, &head, token).await?
        },
        None => None,
    };
    if let (Some(pr), Some(token)) = (&existing, &token) {
        let number = u64::try_from(pr.number).context("PR number")?;
        let detail = crate::github::get_pull_request(owner, repo, number, Some(token)).await?;
        if detail.commits.is_some_and(|n| n > 1) {
            return Ok(Outcome::PrHasOtherCommits(pr.html_url.clone()));
        }
    }

    // Base branch (and the PR's head) from the upstream itself.
    let (base_ref, pr_ref) = private_refs(target, scope);
    let url = format!("https://github.com/{owner}/{repo}.git");
    let env = crate::github::auth::git_env(owner, repo).await?;
    let mut refspecs = vec![format!("+refs/heads/{}:{base_ref}", target.base_branch)];
    if let Some(pr) = &existing {
        refspecs.push(format!("+refs/pull/{}/head:{pr_ref}", pr.number));
    }
    let mut fetch = vec!["fetch", "--quiet", "--no-tags", url.as_str()];
    fetch.extend(refspecs.iter().map(String::as_str));
    git(&target.repo_dir, &fetch, &env)
        .await
        .with_context(|| format!("fetch {} from {url}", target.base_branch))?;

    let worktree =
        crate::git::create_worktree_at(&target.repo_dir, &worktree_name(target, scope), &base_ref)
            .await?;
    let result = in_worktree(
        options,
        scope,
        target,
        &worktree,
        &branch,
        token.as_deref(),
        push_owner.as_deref(),
        existing.as_ref(),
        (&base_ref, &pr_ref),
    )
    .await;

    if let Err(e) = crate::git::cleanup_worktree(&target.repo_dir, &worktree).await {
        warn!("Failed to remove worktree {}: {e:#}", worktree.display());
    }
    for r in [&base_ref, &pr_ref] {
        let _ = git(&target.repo_dir, &["update-ref", "-d", r], &[]).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn in_worktree(
    options: &FlakeUpdateOptions,
    scope: &Scope,
    target: &Target,
    worktree: &Path,
    branch: &str,
    token: Option<&str>,
    push_owner: Option<&str>,
    existing: Option<&crate::github::GithubPullRequest>,
    (base_ref, pr_ref): (&str, &str),
) -> anyhow::Result<Outcome> {
    let GithubRepo { owner, repo } = &target.upstream;
    let flake_dir = worktree.join(&scope.flake_dir);
    if !flake_dir.join("flake.nix").exists() {
        anyhow::bail!(
            "no flake.nix in {} of {owner}/{repo}@{}",
            scope.flake_dir,
            target.base_branch
        );
    }
    let lock_file = worktree.join(scope.lock_path());
    let before = read_lock(&lock_file).await?;
    lock::check_requested(before.as_ref(), &scope.inputs).map_err(anyhow::Error::msg)?;

    nix_flake_update(&flake_dir, &scope.inputs).await?;

    let after = read_lock(&lock_file)
        .await?
        .context("nix flake update wrote no flake.lock")?;
    let changes = lock::diff(before.as_ref(), &after);
    if changes.is_empty() {
        return Ok(Outcome::UpToDate);
    }
    for change in &changes {
        info!(
            "[{}] {}: {} -> {}",
            target.label,
            change.path,
            change
                .old
                .as_ref()
                .map_or_else(|| "(new)".to_owned(), lock::Locked::short),
            change
                .new
                .as_ref()
                .map_or_else(|| "(removed)".to_owned(), lock::Locked::short)
        );
    }

    let verification = verify(&flake_dir, options).await?;

    // Commit the lock file alone.
    let lock_path = scope.lock_path();
    let message =
        crate::git::commit_message_with_body(&scope.title(), &message::commit_body(&changes));
    let env = crate::git::github_git_env(Some(worktree), &target.fork).await?;
    git(worktree, &["add", "--", &lock_path], &[]).await?;
    git(
        worktree,
        &["commit", "--quiet", "-m", &message, "--", &lock_path],
        &env,
    )
    .await
    .context("commit flake.lock")?;

    let title = scope.title();
    let body = message::pr_body(scope, &changes, &verification);

    if let Some(pr) = existing {
        let blob = |rev: String| async move {
            git(worktree, &["rev-parse", "--verify", "--quiet", &rev], &[])
                .await
                .ok()
        };
        let current = already_proposed(
            blob(format!("HEAD:{lock_path}")).await,
            blob(format!("{pr_ref}:{lock_path}")).await,
            blob(format!("{pr_ref}^:{lock_path}")).await,
            blob(format!("{base_ref}:{lock_path}")).await,
        );
        if current {
            return Ok(Outcome::AlreadyProposed(pr.html_url.clone()));
        }
    }

    if options.dry_run {
        println!("Would push branch '{branch}' to '{}'", target.fork);
        match existing {
            Some(pr) => println!("Would refresh {}", pr.html_url),
            None => println!("Would open a PR on {owner}/{repo}@{}", target.base_branch),
        }
        println!("\n{title}\n\n{body}");
        return Ok(Outcome::DryRun);
    }
    let token = token.context("no GitHub token")?;

    crate::git::force_push_branch(worktree, branch, &target.fork).await?;
    let (pr, refreshed) = match existing {
        Some(existing) => (
            crate::github::update_pull_request(owner, repo, existing.number, &title, &body, token)
                .await?,
            true,
        ),
        None => {
            let head = crate::git::pr_head(owner, push_owner, branch);
            let pr = crate::github::create_pull_request_with_options(
                owner,
                repo,
                &title,
                &body,
                &head,
                &target.base_branch,
                token,
                false,
            )
            .await?;
            (pr, false)
        },
    };
    if !options.labels.is_empty() {
        let labels: Vec<&str> = options.labels.iter().map(String::as_str).collect();
        if let Err(e) = crate::github::add_labels(owner, repo, pr.number, &labels, token).await {
            warn!("Failed to label PR #{}: {e:#}", pr.number);
        }
    }
    Ok(Outcome::Proposed {
        url: pr.html_url,
        refreshed,
    })
}

/// Whether the open PR already proposes our lock file (blob ids): same lock
/// file, and the base's lock file is still the one the PR started from (so
/// the PR merges as is). Any id unknown: not proposed.
fn already_proposed(
    ours: Option<String>,
    pr: Option<String>,
    pr_parent: Option<String>,
    base: Option<String>,
) -> bool {
    matches!((ours, pr), (Some(a), Some(b)) if a == b)
        && match (pr_parent, base) {
            (Some(a), Some(b)) => a == b,
            // Neither has a lock file: the PR added it.
            (None, None) => true,
            _ => false,
        }
}

/// The lock file's JSON, `None` when there is none yet.
async fn read_lock(path: &Path) -> anyhow::Result<Option<serde_json::Value>> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// A `nix` command with flakes enabled, run in `dir`, with a GitHub access
/// token (for private inputs and API rate limits) in `NIX_CONFIG`.
async fn nix_command(dir: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("nix");
    cmd.args(["--extra-experimental-features", "nix-command flakes"])
        .args(args)
        .current_dir(dir);
    if let Some(token) = crate::github::auth::read_token().await {
        cmd.env(
            "NIX_CONFIG",
            nix_config_with_token(std::env::var("NIX_CONFIG").ok().as_deref(), &token),
        );
    }
    cmd
}

/// `NIX_CONFIG` plus `access-tokens = github.com=<token>` (an existing
/// `access-tokens` setting is kept: the later line would replace it).
fn nix_config_with_token(existing: Option<&str>, token: &str) -> String {
    match existing {
        Some(c) if c.contains("access-tokens") => c.to_owned(),
        Some(c) if !c.trim().is_empty() => format!("{c}\naccess-tokens = github.com={token}"),
        _ => format!("access-tokens = github.com={token}"),
    }
}

async fn nix_flake_update(flake_dir: &Path, inputs: &[String]) -> anyhow::Result<()> {
    let mut args = vec!["flake", "update"];
    args.extend(inputs.iter().map(String::as_str));
    let mut cmd = nix_command(flake_dir, &args).await;
    let output = crate::nix::command::nix_output(&mut cmd, "nix flake update").await?;
    if !output.status.success() {
        anyhow::bail!(
            "nix flake update failed: {}",
            crate::text::tail(String::from_utf8_lossy(&output.stderr).trim(), 4000)
        );
    }
    Ok(())
}

/// `--flake-check` and `--build`, with the configured builders/jobs. A
/// failure fails the run.
async fn verify(flake_dir: &Path, options: &FlakeUpdateOptions) -> anyhow::Result<Verification> {
    let extra = crate::commands::update::get_extra_nix_build_args();
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    if options.flake_check {
        info!("Running nix flake check");
        let mut args = vec!["flake", "check"];
        args.extend(&extra);
        let mut cmd = nix_command(flake_dir, &args).await;
        let output = crate::nix::command::nix_output(&mut cmd, "nix flake check").await?;
        if !output.status.success() {
            anyhow::bail!(
                "nix flake check failed with the updated inputs; nothing proposed:\n{}",
                crate::text::tail(String::from_utf8_lossy(&output.stderr).trim(), 4000)
            );
        }
    }
    for installable in &options.build {
        info!("Building {installable}");
        let mut args = vec!["build", "--no-link", installable.as_str()];
        args.extend(&extra);
        let mut cmd = nix_command(flake_dir, &args).await;
        let output = crate::nix::command::nix_output(&mut cmd, "nix build").await?;
        if !output.status.success() {
            anyhow::bail!(
                "{installable} failed to build with the updated inputs; nothing proposed:\n{}",
                crate::text::tail(String::from_utf8_lossy(&output.stderr).trim(), 4000)
            );
        }
    }
    Ok(Verification {
        built: options.build.clone(),
        flake_check: options.flake_check,
    })
}

/// Run git in `dir` with `env`; its trimmed stdout, or an error with stderr.
async fn git(dir: &Path, args: &[&str], env: &[(String, String)]) -> anyhow::Result<String> {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("run git {}", args.first().unwrap_or(&"")))?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed in {}: {}",
            args.first().unwrap_or(&""),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_proposed_needs_same_lock_on_same_base_lock() {
        let s = |v: &str| Some(v.to_owned());
        let cases = [
            ((s("a"), s("a"), s("b"), s("b")), true),
            // The PR proposes another lock file.
            ((s("a"), s("c"), s("b"), s("b")), false),
            // The base's lock file moved since the PR was made.
            ((s("a"), s("a"), s("b"), s("d")), false),
            // The PR added the lock file, and the base still has none.
            ((s("a"), s("a"), None, None), true),
            ((s("a"), None, s("b"), s("b")), false),
            ((None, None, None, None), false),
        ];
        for ((ours, pr, parent, base), expected) in cases {
            assert_eq!(
                already_proposed(ours.clone(), pr.clone(), parent.clone(), base.clone()),
                expected,
                "{ours:?} {pr:?} {parent:?} {base:?}"
            );
        }
    }

    #[test]
    fn nix_config_gets_the_token() {
        assert_eq!(
            nix_config_with_token(None, "t"),
            "access-tokens = github.com=t"
        );
        assert_eq!(
            nix_config_with_token(Some("max-jobs = 2"), "t"),
            "max-jobs = 2\naccess-tokens = github.com=t"
        );
        assert_eq!(
            nix_config_with_token(Some("access-tokens = github.com=mine"), "t"),
            "access-tokens = github.com=mine"
        );
    }

    /// The whole bump against a local "upstream": a worktree at the fetched
    /// base, `nix flake update` of a path input, the diff, the commit of
    /// the lock file alone, and the cleanup. Skipped when nix cannot lock
    /// flakes here (no nix, the build sandbox).
    #[tokio::test]
    async fn bumps_a_path_input_in_a_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let sh = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        // The input: a git repository with two commits.
        let dep = root.join("dep");
        std::fs::create_dir(&dep).unwrap();
        sh(&dep, &["init", "-q", "-b", "main"]);
        std::fs::write(dep.join("flake.nix"), "{ outputs = _: { v = 1; }; }").unwrap();
        sh(&dep, &["add", "-A"]);
        sh(&dep, &["commit", "-q", "-m", "one"]);
        // The flake.
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(
            repo.join("flake.nix"),
            format!(
                "{{ inputs.dep.url = \"git+file://{}\"; outputs = _: {{ }}; }}",
                dep.display()
            ),
        )
        .unwrap();
        sh(&repo, &["add", "-A"]);
        sh(&repo, &["commit", "-q", "-m", "init"]);
        let lock_ok = std::process::Command::new("nix")
            .args([
                "--extra-experimental-features",
                "nix-command flakes",
                "flake",
                "lock",
            ])
            .current_dir(&repo)
            .output()
            .is_ok_and(|o| o.status.success());
        if !lock_ok {
            eprintln!("nix cannot lock flakes here; skipping");
            return;
        }
        sh(&repo, &["add", "-A"]);
        sh(&repo, &["commit", "-q", "-m", "lock"]);
        std::fs::write(dep.join("flake.nix"), "{ outputs = _: { v = 2; }; }").unwrap();
        sh(&dep, &["commit", "-q", "-am", "two"]);
        let new_dep = sh(&dep, &["rev-parse", "HEAD"]);

        let scope = Scope::new(vec!["dep".to_owned()], ".");
        let base = sh(&repo, &["rev-parse", "HEAD"]);
        let worktree = crate::git::create_worktree_at(
            &repo,
            &format!("flake-test-{}", std::process::id()),
            &base,
        )
        .await
        .unwrap();
        let lock_file = worktree.join(scope.lock_path());
        let before = read_lock(&lock_file).await.unwrap();
        assert!(lock::check_requested(before.as_ref(), &scope.inputs).is_ok());
        nix_flake_update(&worktree, &scope.inputs).await.unwrap();
        let after = read_lock(&lock_file).await.unwrap().unwrap();
        let changes = lock::diff(before.as_ref(), &after);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "dep");
        assert_eq!(
            changes[0].new.as_ref().unwrap().rev.as_deref(),
            Some(new_dep.as_str())
        );

        git(&worktree, &["add", "--", "flake.lock"], &[])
            .await
            .unwrap();
        let env = [
            ("GIT_AUTHOR_NAME".to_owned(), "t".to_owned()),
            ("GIT_AUTHOR_EMAIL".to_owned(), "t@t".to_owned()),
            ("GIT_COMMITTER_NAME".to_owned(), "t".to_owned()),
            ("GIT_COMMITTER_EMAIL".to_owned(), "t@t".to_owned()),
        ];
        let message =
            crate::git::commit_message_with_body(&scope.title(), &message::commit_body(&changes));
        git(
            &worktree,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                &message,
                "--",
                "flake.lock",
            ],
            &env,
        )
        .await
        .unwrap();
        assert_eq!(
            sh(&worktree, &["diff", "--name-only", "HEAD^", "HEAD"]),
            "flake.lock"
        );
        assert!(sh(&worktree, &["log", "-1", "--format=%B"]).starts_with(
            "flake.lock: update dep\n\nFlake lock file updates:\n\n• Updated input 'dep':"
        ));
        // The checkout itself was not touched.
        assert_eq!(sh(&repo, &["rev-parse", "HEAD"]), base);
        crate::git::cleanup_worktree(&repo, &worktree)
            .await
            .unwrap();
        assert!(!worktree.exists());
    }
}
