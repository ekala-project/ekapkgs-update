//! Git operations for managing worktrees, branches, and pull requests.
//!
//! This module provides high-level git operations used during the update workflow:
//!
//! - **Worktree management**: [`create_worktree`] and [`cleanup_worktree`] isolate update work in
//!   separate working directories.
//! - **Branch operations**: [`create_and_push_branch`] creates update branches with standardized
//!   naming (`update/<attr>/<version>`) and pushes them to a remote.
//! - **PR configuration**: [`PrConfig`] encapsulates the owner/repo/base-branch tuple needed to
//!   create pull requests via the GitHub API.
//!
//! ## Error Handling
//!
//! All public functions return `anyhow::Result`. Any git command failure (non-zero
//! exit status, I/O error, or UTF-8 decode failure) propagates as an error with
//! contextual information about which command failed.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, LazyLock, PoisonError};

use anyhow::Context;
use tokio::process::Command;
use tracing::{debug, warn};

use crate::github::parse_github_url;

/// Branches tried (in order) when a remote does not advertise a symbolic HEAD
/// and `ls-remote --symref` cannot determine the default branch.
const DEFAULT_BRANCH_FALLBACKS: &[&str] = &["master", "main"];

/// The lock serializing everything that moves or reads a checkout's `HEAD`
/// and working tree: fast-forward syncs, index builds, creating update
/// worktrees (from `HEAD`) and branch-mode updates (which edit the tree in
/// place). Keyed by the canonical repository directory, so every caller
/// naming the same checkout shares one lock. Not reentrant: take it once.
pub fn checkout_lock(repo_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    type Locks = std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);
    let key = std::fs::canonicalize(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    Arc::clone(
        LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_default(),
    )
}

/// Run a `git` subcommand and capture both args and cwd in any error context.
///
/// Returns the raw `Output` (caller must check `status.success()`).
async fn run_git<I, S>(cwd: Option<&Path>, args: I) -> anyhow::Result<Output>
where
    I: IntoIterator<Item = S> + Clone,
    S: AsRef<OsStr>,
{
    run_git_env(cwd, args, &[]).await
}

/// [`run_git`] with extra environment variables (see [`github_git_env`]).
async fn run_git_env<I, S>(
    cwd: Option<&Path>,
    args: I,
    env: &[(String, String)],
) -> anyhow::Result<Output>
where
    I: IntoIterator<Item = S> + Clone,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    cmd.args(args.clone())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd.output().await.with_context(|| {
        let rendered = args
            .into_iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        match cwd {
            Some(d) => format!("git {} (cwd={})", rendered, d.display()),
            None => format!("git {rendered}"),
        }
    })
}

/// Decode `git` stdout as UTF-8, attaching command context to any error.
fn decode_git_stdout(output: Output, what: &str) -> anyhow::Result<String> {
    String::from_utf8(output.stdout)
        .with_context(|| format!("git produced non-UTF-8 output ({what})"))
}

/// Return the top-level directory of the git repository containing `dir`.
///
/// Entry points often live in a subdirectory (`ci/packages.nix`), so the repo
/// root cannot be derived from the entry point's parent directory.
///
/// # Errors
///
/// Returns an error if `dir` is not inside a git repository.
pub async fn repo_toplevel(dir: &Path) -> anyhow::Result<PathBuf> {
    let output = run_git(Some(dir), ["rev-parse", "--show-toplevel"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("{} is not inside a git repository: {stderr}", dir.display());
    }
    Ok(PathBuf::from(
        decode_git_stdout(output, "rev-parse --show-toplevel")?.trim(),
    ))
}

/// GitHub owner of `remote` as configured in the repository at `repo_dir`.
///
/// Used to address PRs from a fork (`<fork-owner>:<branch>`).
///
/// # Errors
///
/// Returns an error if the remote does not exist or does not point at GitHub.
pub async fn remote_github_owner(repo_dir: &Path, remote: &str) -> anyhow::Result<String> {
    Ok(remote_github_repo(repo_dir, remote).await?.owner)
}

/// GitHub repository (`owner/repo`) of `remote` as configured in the
/// repository at `repo_dir`.
///
/// # Errors
///
/// Returns an error if the remote does not exist or does not point at GitHub.
pub async fn remote_github_repo(
    repo_dir: &Path,
    remote: &str,
) -> anyhow::Result<crate::github::GithubRepo> {
    let output = run_git(Some(repo_dir), ["remote", "get-url", remote]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to get URL for remote '{remote}': {stderr}");
    }
    let url = decode_git_stdout(output, "remote get-url")?;
    parse_github_url(url.trim())
        .ok_or_else(|| anyhow::anyhow!("Remote '{remote}' is not a GitHub URL: {}", url.trim()))
}

/// The `head` value for a GitHub pull request.
///
/// A branch pushed to the base repository itself is addressed by name; one
/// pushed to a fork must be qualified with the fork owner, or GitHub rejects
/// the PR with "head invalid".
pub fn pr_head(base_owner: &str, push_owner: Option<&str>, branch: &str) -> String {
    match push_owner {
        Some(owner) if !owner.eq_ignore_ascii_case(base_owner) => format!("{owner}:{branch}"),
        _ => branch.to_owned(),
    }
}

/// Create a git worktree for an isolated update
///
/// # Arguments
///
/// * `repo_dir` - The repository directory where the worktree should be created from
/// * `attr_path` - The attribute path being updated (used for naming the worktree)
///
/// # Errors
///
/// Returns an error if the worktree directory cannot be created, if the `git worktree add`
/// command fails, or if any I/O operation on the filesystem fails.
pub async fn create_worktree(repo_dir: &Path, attr_path: &str) -> anyhow::Result<PathBuf> {
    let name = format!("update-{}", name_component(attr_path));
    // `HEAD` must not move underneath (a concurrent sync of the checkout).
    let lock = checkout_lock(repo_dir);
    let _checkout = lock.lock().await;
    create_named_worktree(repo_dir, &name, "HEAD", attr_path).await
}

/// Create a worktree named `name` in the shared worktrees directory,
/// detached at `commit` (a sha or ref; not `HEAD`, so the checkout lock is
/// not needed). Replaces a leftover worktree of that name unless another
/// live process owns it, like [`create_worktree`].
///
/// # Errors
///
/// Returns an error if the worktree is owned by another live process or
/// `git worktree add` fails.
pub async fn create_worktree_at(
    repo_dir: &Path,
    name: &str,
    commit: &str,
) -> anyhow::Result<PathBuf> {
    create_named_worktree(repo_dir, name, commit, name).await
}

async fn create_named_worktree(
    repo_dir: &Path,
    name: &str,
    commit: &str,
    label: &str,
) -> anyhow::Result<PathBuf> {
    let worktree_path = crate::paths::worktrees_dir()?
        .join(name)
        .into_std_path_buf();

    // Remove a worktree left behind by an earlier attempt, unless another
    // live process (a concurrent `run`, legacy watch) is updating the same
    // attribute in it right now.
    if worktree_path.exists() {
        if let Some(owner) = live_foreign_owner(&worktree_path).await {
            anyhow::bail!(
                "worktree {} is in use by process {owner}",
                worktree_path.display()
            );
        }
        debug!(
            "{}: Removing existing worktree at {:?}",
            label, worktree_path
        );
        cleanup_worktree(repo_dir, &worktree_path).await?;
    }

    // Create parent directory
    if let Some(parent) = worktree_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create worktree parent directory {}", parent.display()))?;
    }

    debug!(
        "{}: Creating worktree at {:?} from repository {:?} ({})",
        label, worktree_path, repo_dir, commit
    );
    add_worktree_at(repo_dir, &worktree_path, commit).await?;

    // Claim it, next to (not inside) the worktree, where nothing commits it.
    let owner = format!(
        "{} {}",
        crate::host::current_host().unwrap_or_default(),
        std::process::id()
    );
    if let Err(e) = tokio::fs::write(owner_marker(&worktree_path), owner).await {
        debug!("{label}: could not record the worktree's owner: {e}");
    }

    debug!("{}: Worktree created successfully", label);
    Ok(worktree_path)
}

/// `git worktree add --detach <worktree_path> <commit>`, robust against what
/// a killed process leaves behind.
///
/// A worktree directory removed without `git worktree remove` (a crash, the
/// `remove_dir_all` fallback of [`cleanup_worktree`], a cleaned cache) stays
/// registered in `.git/worktrees/`, and `git worktree add` then refuses the
/// path ("is a missing but already registered worktree") on every later
/// attempt at that attribute. Stale registrations are pruned first, and
/// `--force` covers one whose directory vanished after the prune.
async fn add_worktree_at(
    repo_dir: &Path,
    worktree_path: &Path,
    commit: &str,
) -> anyhow::Result<()> {
    prune_worktrees(repo_dir).await;
    let output = run_git(
        Some(repo_dir),
        [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--force"),
            OsStr::new("--detach"),
            worktree_path.as_os_str(),
            OsStr::new(commit),
        ],
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to create worktree: {}", stderr.trim());
    }
    Ok(())
}

/// [`add_worktree_at`] `HEAD`.
#[cfg(test)]
async fn add_worktree(repo_dir: &Path, worktree_path: &Path) -> anyhow::Result<()> {
    add_worktree_at(repo_dir, worktree_path, "HEAD").await
}

/// `git worktree prune`: forget worktrees whose directory is gone. Best
/// effort; a failure only means stale entries stay registered.
async fn prune_worktrees(repo_dir: &Path) {
    match run_git(Some(repo_dir), ["worktree", "prune"]).await {
        Ok(o) if o.status.success() => {},
        Ok(o) => debug!(
            "git worktree prune failed in {}: {}",
            repo_dir.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => debug!("git worktree prune failed: {e:#}"),
    }
}

/// `name` as one path component or ref segment: bytes outside
/// `[A-Za-z0-9._+-]` (and a leading `.`) percent-encoded, so distinct attr
/// paths never share a worktree or branch (`foo.bar` and `foo-bar` used to
/// both become `foo-bar`).
#[must_use]
pub fn name_component(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, byte) in name.bytes().enumerate() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'+' | b'-')
            || (byte == b'.' && i > 0);
        if keep {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The file recording which process created a worktree (`<host> <pid>`).
fn owner_marker(worktree_path: &Path) -> PathBuf {
    let mut name = worktree_path.file_name().unwrap_or_default().to_os_string();
    name.push(".owner");
    worktree_path.with_file_name(name)
}

/// The PID of another live process on this host that owns the worktree, if
/// any. Our own PID, a gone process, another host's record and an
/// unreadable or missing marker don't count.
async fn live_foreign_owner(worktree_path: &Path) -> Option<i64> {
    let marker = tokio::fs::read_to_string(owner_marker(worktree_path))
        .await
        .ok()?;
    let (host, pid) = marker.trim().rsplit_once(' ')?;
    let pid: i64 = pid.parse().ok()?;
    let ours = i64::from(std::process::id());
    let same_host = crate::host::current_host().is_some_and(|h| h == host);
    (same_host && pid != ours && crate::host::pid_alive(pid) == Some(true)).then_some(pid)
}

/// The commit checked out in `dir`.
///
/// # Errors
///
/// Returns an error if `git rev-parse HEAD` fails.
pub async fn head_commit(dir: &Path) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .await
        .context("run git rev-parse HEAD")?;
    anyhow::ensure!(
        output.status.success(),
        "git rev-parse HEAD in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Clean up a git worktree
///
/// # Arguments
///
/// * `repo_dir` - The repository directory containing the worktree
/// * `worktree_path` - Path to the worktree to remove
///
/// # Errors
///
/// Returns an error if the `git worktree remove` command fails and fallback
/// directory removal also fails.
pub async fn cleanup_worktree(repo_dir: &Path, worktree_path: &Path) -> anyhow::Result<()> {
    let _ = tokio::fs::remove_file(owner_marker(worktree_path)).await;
    if !worktree_path.exists() {
        return Ok(());
    }

    debug!("Cleaning up worktree at {:?}", worktree_path);

    // The update branch checked out in the worktree (if any) is deleted with
    // it, so a retry of the same version can create it again.
    let branch = run_git(
        Some(worktree_path),
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .await
    .ok()
    .filter(|o| o.status.success())
    .and_then(|o| String::from_utf8(o.stdout).ok())
    .map(|b| b.trim().to_owned())
    .filter(|b| is_update_branch(b));

    // Remove the worktree using git worktree remove
    let output = run_git(
        Some(repo_dir),
        [
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--force"),
            worktree_path.as_os_str(),
        ],
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!("Failed to remove worktree with git: {}", stderr);

        // Fall back to manual removal if git command fails, then drop the
        // registration it leaves behind (see `add_worktree`).
        if worktree_path.exists() {
            tokio::fs::remove_dir_all(worktree_path)
                .await
                .with_context(|| {
                    format!("remove worktree directory {}", worktree_path.display())
                })?;
        }
        prune_worktrees(repo_dir).await;
    }

    if let Some(branch) = branch {
        match run_git(Some(repo_dir), ["branch", "-D", &branch]).await {
            Ok(o) if o.status.success() => debug!("Deleted local branch '{}'", branch),
            Ok(o) => debug!(
                "Failed to delete local branch '{}': {}",
                branch,
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => debug!("Failed to delete local branch '{}': {e:#}", branch),
        }
    }

    debug!("Worktree cleaned up successfully");
    Ok(())
}

/// Whether `branch` is one of the tool's update branches
/// ([`update_branch_name`], [`group_branch_name`]).
fn is_update_branch(branch: &str) -> bool {
    branch.starts_with("update/")
}

/// Branch name of a single-package update, e.g. `update/python3Packages.foo/1.1`
/// (the attr path as a [`name_component`]).
#[must_use]
pub fn update_branch_name(attr_path: &str, new_version: &str) -> String {
    format!("update/{}/{new_version}", name_component(attr_path))
}

/// Title of an update: the commit subject and PR title, e.g. `python3Packages.foo: 1.0 -> 1.1`.
#[must_use]
pub fn update_title(attr_path: &str, old_version: &str, new_version: &str) -> String {
    format!("{attr_path}: {old_version} -> {new_version}")
}

/// Create a git branch, commit changes, and push to remote
/// Returns the branch name
///
/// The branch is created with `checkout -B` and force-pushed: a retry of a
/// version whose earlier push or PR failed replaces that attempt's branch
/// (locally and on the remote) instead of failing on "already exists". The
/// caller checks for an open PR from the branch first and reuses it rather
/// than pushing over it.
///
/// `remote_branch` pushes the commit to another branch of the remote: the
/// branch of an older PR of ours that now carries the new version
/// ([`crate::github::existing_prs::reusable_pr`]).
///
/// # Errors
///
/// Returns an error if any git command (`checkout -B`, `add -A`, `commit`, or `push`)
/// fails with a non-zero exit status.
pub async fn create_and_push_branch(
    worktree_path: &Path,
    attr_path: &str,
    old_version: &str,
    new_version: &str,
    remote_repo: &str,
    remote_branch: Option<&str>,
) -> anyhow::Result<String> {
    let branch_name = update_branch_name(attr_path, new_version);

    debug!(
        "{}: Creating branch '{}' in worktree {:?}",
        attr_path, branch_name, worktree_path
    );

    // Create (or reset) the branch
    let output = run_git(Some(worktree_path), ["checkout", "-B", &branch_name]).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to create branch '{branch_name}': {stderr}");
    }

    // Add all changes
    let output = run_git(Some(worktree_path), ["add", "-A"]).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to stage changes: {stderr}");
    }

    let commit_message = commit_message(&update_title(attr_path, old_version, new_version));

    // With a GitHub App: commit as its bot and push with its token.
    let env = github_git_env(Some(worktree_path), remote_repo).await?;

    // Commit changes
    let output = run_git_env(Some(worktree_path), ["commit", "-m", &commit_message], &env).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to commit changes: {stderr}");
    }

    debug!(
        "{}: Committed changes to branch '{}'",
        attr_path, branch_name
    );

    // Force-push to remote (replacing an earlier attempt's branch)
    let target = remote_branch.unwrap_or(&branch_name);
    let push_target = format!("+{branch_name}:refs/heads/{target}");
    let output = run_git_env(
        Some(worktree_path),
        ["push", remote_repo, &push_target],
        &env,
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to push branch '{target}' to remote '{remote_repo}': {stderr}");
    }

    debug!(
        "{}: Pushed '{}' to branch '{}' of remote '{}'",
        attr_path, branch_name, target, remote_repo
    );

    Ok(target.to_owned())
}

/// Commit message for a tool-generated commit with the given title.
pub fn commit_message(title: &str) -> String {
    commit_message_with_body(title, "")
}

/// [`commit_message`] with a body between the title and the trailer.
pub fn commit_message_with_body(title: &str, body: &str) -> String {
    let body = body.trim();
    let body = if body.is_empty() {
        String::new()
    } else {
        format!("{body}\n\n")
    };
    format!(
        "{title}\n\n{body}🤖 Generated with ekapkgs-update\n\nCo-Authored-By: ekapkgs-update \
         <noreply@ekapkgs.org>"
    )
}

/// Stage every change in `worktree_path` and commit it as `title`; with a
/// GitHub App, as its bot (the identity of `remote`'s installation, like
/// [`create_and_push_branch`]).
///
/// Returns `false` (without committing) when there is nothing to commit.
pub async fn commit_all(worktree_path: &Path, title: &str, remote: &str) -> anyhow::Result<bool> {
    let output = run_git(Some(worktree_path), ["add", "-A"]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to stage changes: {stderr}");
    }
    let output = run_git(
        Some(worktree_path),
        ["diff", "--cached", "--quiet", "--exit-code"],
    )
    .await?;
    if output.status.success() {
        return Ok(false);
    }
    let env = github_git_env(Some(worktree_path), remote).await?;
    let output = run_git_env(
        Some(worktree_path),
        ["commit", "-m", &commit_message(title)],
        &env,
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to commit changes: {stderr}");
    }
    Ok(true)
}

/// Stable branch name of an update group's PR.
pub fn group_branch_name(root: &str) -> String {
    format!("update/group/{}", root.replace(['.', '/', '"'], "-"))
}

/// Stable branch name of a flake input bump's PR: `update/flake/<key>`,
/// the key naming the inputs (and lock file) it updates.
pub fn flake_branch_name(key: &str) -> String {
    format!("update/flake/{}", name_component(key))
}

/// Point `branch_name` at the worktree's `HEAD` and force-push it to
/// `remote_repo`, replacing whatever the branch held before (a group PR is
/// regenerated from the current base on every update).
pub async fn force_push_branch(
    worktree_path: &Path,
    branch_name: &str,
    remote_repo: &str,
) -> anyhow::Result<()> {
    let output = run_git(Some(worktree_path), ["checkout", "-B", branch_name]).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to create branch '{branch_name}': {stderr}");
    }
    // With a GitHub App: push with its installation token.
    let env = github_git_env(Some(worktree_path), remote_repo).await?;
    let push_target = format!("+{branch_name}:{branch_name}");
    let output = run_git_env(
        Some(worktree_path),
        ["push", "-u", remote_repo, &push_target],
        &env,
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to push branch '{branch_name}' to remote '{remote_repo}': {stderr}");
    }
    debug!("Force-pushed branch '{}' to '{}'", branch_name, remote_repo);
    Ok(())
}

/// PR configuration for creating pull requests
#[derive(Debug, Clone)]
pub struct PrConfig {
    pub owner: String,
    pub repo: String,
    pub base_branch: String,
}

impl PrConfig {
    /// Build a [`PrConfig`] by inspecting a specific git remote.
    ///
    /// Reads the remote URL with `git remote get-url`, parses owner/repo via
    /// [`parse_github_url`], and queries the remote's default branch with
    /// `git remote show`. Errors when the remote URL does not point at GitHub
    /// or when any underlying git invocation fails.
    pub async fn from_remote(remote: &str) -> anyhow::Result<Self> {
        Self::from_remote_in(None, remote).await
    }

    /// Like [`PrConfig::from_remote`], but inspects the repository at `cwd`
    /// (the process working directory when `None`).
    pub async fn from_remote_in(cwd: Option<&Path>, remote: &str) -> anyhow::Result<Self> {
        debug!("Getting PR configuration from remote: {}", remote);

        // Get remote URL
        let remote_url = get_remote_url(cwd, remote).await?;
        debug!("Remote URL: {}", remote_url);

        // Parse GitHub owner/repo from URL
        let github_repo = parse_github_url(&remote_url).ok_or_else(|| {
            anyhow::anyhow!("Remote URL is not a GitHub repository: {remote_url}")
        })?;

        // Get default/base branch
        let base_branch = get_default_branch(cwd, remote).await?;
        debug!("Base branch: {}", base_branch);

        Ok(Self {
            owner: github_repo.owner,
            repo: github_repo.repo,
            base_branch,
        })
    }

    /// Auto-detect a [`PrConfig`] by walking the current branch's upstream
    /// tracking ref back to the configured remote, then deferring to
    /// [`PrConfig::from_remote`].
    pub async fn from_git_upstream() -> anyhow::Result<Self> {
        Self::from_git_upstream_in(None).await
    }

    /// Like [`PrConfig::from_git_upstream`], but inspects the repository at
    /// `cwd` (the process working directory when `None`).
    pub async fn from_git_upstream_in(cwd: Option<&Path>) -> anyhow::Result<Self> {
        debug!("Auto-detecting PR configuration from git upstream");

        // Get current branch
        let current_branch = get_current_branch(cwd).await?;
        debug!("Current branch: {}", current_branch);

        // Get upstream remote name
        let remote = get_upstream_remote(cwd, &current_branch).await?;
        debug!("Upstream remote: {}", remote);

        Self::from_remote_in(cwd, &remote).await
    }
}

impl fmt::Display for PrConfig {
    /// Render `PrConfig` as `owner/repo@base_branch`, suitable for log lines
    /// and PR-body footers.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}@{}", self.owner, self.repo, self.base_branch)
    }
}

/// Get PR configuration from a specific remote
///
/// Thin wrapper around [`PrConfig::from_remote`] kept for call-site stability.
///
/// # Errors
///
/// Returns an error if the remote URL cannot be retrieved, if the URL does not point
/// to a GitHub repository, or if the default branch cannot be determined.
pub async fn get_pr_config_from_remote(remote: &str) -> anyhow::Result<PrConfig> {
    PrConfig::from_remote(remote).await
}

/// Automatically detect PR configuration from git upstream
///
/// Thin wrapper around [`PrConfig::from_git_upstream`] kept for call-site
/// stability.
///
/// # Errors
///
/// Returns an error if the current branch cannot be determined, if the upstream
/// remote is not configured, if the remote URL is not a GitHub URL, or if the
/// default branch cannot be determined.
pub async fn get_pr_config_from_git() -> anyhow::Result<PrConfig> {
    PrConfig::from_git_upstream().await
}

/// Get the current git branch name
async fn get_current_branch(cwd: Option<&Path>) -> anyhow::Result<String> {
    let output = run_git(cwd, ["rev-parse", "--abbrev-ref", "HEAD"]).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to get current branch: {stderr}");
    }

    let raw = decode_git_stdout(output, "rev-parse --abbrev-ref HEAD")?;
    let branch = raw.trim();

    if branch.is_empty() {
        anyhow::bail!("git rev-parse --abbrev-ref HEAD returned empty branch name");
    }
    if branch == "HEAD" {
        anyhow::bail!("Currently in detached HEAD state");
    }

    Ok(branch.to_owned())
}

/// Get the upstream remote name for a branch
async fn get_upstream_remote(cwd: Option<&Path>, branch: &str) -> anyhow::Result<String> {
    let key = format!("branch.{branch}.remote");
    let output = run_git(cwd, ["config", &key]).await?;

    if output.status.success() {
        let remote = decode_git_stdout(output, "config branch.<name>.remote")?
            .trim()
            .to_owned();
        if !remote.is_empty() {
            return Ok(remote);
        }
    }

    // Fallback to "origin"
    debug!(
        "No upstream remote configured for branch '{}', using 'origin'",
        branch
    );
    Ok("origin".to_owned())
}

/// Get the URL for a git remote
pub async fn get_remote_url(cwd: Option<&Path>, remote: &str) -> anyhow::Result<String> {
    let output = run_git(cwd, ["remote", "get-url", remote]).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to get URL for remote '{remote}': {stderr}");
    }

    Ok(decode_git_stdout(output, "remote get-url")?
        .trim()
        .to_owned())
}

/// Environment for committing to and pushing to `remote` as the configured
/// GitHub App ([`crate::github::auth::git_env`]). Empty without an app or
/// when `remote` is not on GitHub.
///
/// # Errors
///
/// Returns an error if an app is configured but no installation token could
/// be obtained for the remote's repository.
pub async fn github_git_env(
    cwd: Option<&Path>,
    remote: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    if !crate::github::auth::manages_git_credentials() {
        return Ok(Vec::new());
    }
    let url = get_remote_url(cwd, remote).await?;
    let Some(gh) = parse_github_url(&url) else {
        return Ok(Vec::new());
    };
    crate::github::auth::git_env(&gh.owner, &gh.repo).await
}

/// Get the default branch for a remote
async fn get_default_branch(cwd: Option<&Path>, remote: &str) -> anyhow::Result<String> {
    // First try: local cached symbolic ref (fast, no network)
    let symref_path = format!("refs/remotes/{remote}/HEAD");
    let output = run_git(cwd, ["symbolic-ref", &symref_path]).await?;

    if output.status.success() {
        let full_ref = decode_git_stdout(output, "symbolic-ref refs/remotes/<remote>/HEAD")?
            .trim()
            .to_owned();

        // Extract branch name from "refs/remotes/origin/master"
        let prefix = format!("refs/remotes/{remote}/");
        if let Some(branch) = full_ref.strip_prefix(&prefix) {
            debug!("Found default branch from local symbolic ref: {}", branch);
            return Ok(branch.to_owned());
        }
    }

    debug!("Local symbolic ref not found, querying remote");

    // Second try: query remote directly (requires network)
    let output = run_git(cwd, ["ls-remote", "--symref", remote, "HEAD"]).await?;

    if output.status.success() {
        let stdout = decode_git_stdout(output, "ls-remote --symref")?;

        // Parse output like: "ref: refs/heads/master	HEAD"
        for line in stdout.lines() {
            if line.starts_with("ref:") {
                if let Some(ref_part) = line.split_whitespace().nth(1) {
                    if let Some(branch) = ref_part.strip_prefix("refs/heads/") {
                        debug!("Found default branch from remote: {}", branch);
                        return Ok(branch.to_owned());
                    }
                }
            }
        }
    }

    // Final fallback: try common branch names
    debug!("Could not determine default branch from remote, trying fallbacks");

    for candidate in DEFAULT_BRANCH_FALLBACKS {
        let output = run_git(cwd, ["ls-remote", "--heads", remote, candidate]).await?;

        if output.status.success() && !output.stdout.is_empty() {
            debug!("Using fallback branch: {}", candidate);
            return Ok((*candidate).to_owned());
        }
    }

    anyhow::bail!("Could not determine default branch for remote '{remote}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A worktree directory deleted behind git's back stays registered; a
    /// new worktree at the same path must still be created, detached at the
    /// checkout's `HEAD`.
    #[tokio::test]
    async fn worktree_recreated_after_its_directory_vanished() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "master"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let worktree = tmp.path().join("update-foo");

        add_worktree(&repo, &worktree).await.unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();
        // git itself refuses the path now.
        let refused = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(!refused.status.success());

        add_worktree(&repo, &worktree).await.unwrap();
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD"]),
            git(&repo, &["rev-parse", "HEAD"])
        );
        cleanup_worktree(&repo, &worktree).await.unwrap();
        assert!(!worktree.exists());
        assert!(!git(&repo, &["worktree", "list"]).contains("update-foo"));
    }

    #[tokio::test]
    async fn worktree_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("update-foo");
        let host = crate::host::current_host().unwrap_or_default();
        let owned_by = |pid: u32| {
            std::fs::write(owner_marker(&worktree), format!("{host} {pid}")).unwrap();
        };

        assert_eq!(live_foreign_owner(&worktree).await, None, "no marker");
        owned_by(std::process::id());
        assert_eq!(live_foreign_owner(&worktree).await, None, "our own");
        owned_by(u32::MAX - 1);
        assert_eq!(live_foreign_owner(&worktree).await, None, "gone");
        if crate::host::current_host().is_some() && crate::host::pid_alive(1) == Some(true) {
            owned_by(1);
            assert_eq!(live_foreign_owner(&worktree).await, Some(1), "live");
            std::fs::write(owner_marker(&worktree), "elsewhere 1").unwrap();
            assert_eq!(live_foreign_owner(&worktree).await, None, "other host");
        }
    }

    #[test]
    fn update_branch_names() {
        assert_eq!(
            update_branch_name("python3Packages.foo", "1.1"),
            "update/python3Packages.foo/1.1"
        );
        // Distinct attr paths get distinct branches.
        assert_ne!(
            update_branch_name("foo.bar", "1"),
            update_branch_name("foo-bar", "1")
        );
        assert_eq!(
            update_branch_name("\"389-ds-base\"", "1"),
            "update/%22389-ds-base%22/1"
        );
        assert!(is_update_branch(&update_branch_name("foo", "1")));
        assert!(is_update_branch(&group_branch_name("aws-crt-cpp")));
        assert!(is_update_branch(&flake_branch_name("corepkgs+python")));
        assert_eq!(
            flake_branch_name("corepkgs+python"),
            "update/flake/corepkgs+python"
        );
        assert_eq!(
            flake_branch_name("ci/flake.lock:all"),
            "update/flake/ci%2Fflake.lock%3Aall"
        );
        assert!(!is_update_branch("master"));
    }

    /// A retry of the same version (after a failed PR step) recreates the
    /// branch and replaces the remote one, instead of failing on "already
    /// exists" or a non-fast-forward push.
    #[tokio::test]
    async fn retrying_an_update_branch_replaces_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let remote = root.join("remote.git");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("pkg.nix"), "v1").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        let remote_str = remote.to_str().unwrap();

        for (attempt, content) in ["v2-first", "v2-second"].iter().enumerate() {
            let worktree = root.join(format!("wt{attempt}"));
            git(
                &repo,
                &["worktree", "add", "-q", worktree.to_str().unwrap(), "HEAD"],
            );
            std::fs::write(worktree.join("pkg.nix"), content).unwrap();
            let branch = create_and_push_branch(&worktree, "foo", "1", "2", remote_str, None)
                .await
                .unwrap();
            assert_eq!(branch, "update/foo/2");
            cleanup_worktree(&repo, &worktree).await.unwrap();
            assert!(!worktree.exists());
            // The local branch went with the worktree.
            assert!(git(&repo, &["branch", "--list", "update/foo/2"]).is_empty());
        }

        let pushed = git(&remote, &["show", "update/foo/2:pkg.nix"]);
        assert_eq!(pushed, "v2-second");
    }

    /// A newer version can be pushed onto an older PR's branch, replacing it.
    #[tokio::test]
    async fn an_update_can_replace_an_older_prs_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let remote = root.join("remote.git");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("pkg.nix"), "v1").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        let remote_str = remote.to_str().unwrap();

        for (attempt, (version, target)) in [("2", None), ("3", Some("update/foo/2"))]
            .into_iter()
            .enumerate()
        {
            let worktree = root.join(format!("wt{attempt}"));
            git(
                &repo,
                &["worktree", "add", "-q", worktree.to_str().unwrap(), "HEAD"],
            );
            std::fs::write(worktree.join("pkg.nix"), format!("v{version}")).unwrap();
            let branch = create_and_push_branch(&worktree, "foo", "1", version, remote_str, target)
                .await
                .unwrap();
            assert_eq!(branch, "update/foo/2");
            cleanup_worktree(&repo, &worktree).await.unwrap();
        }

        assert_eq!(git(&remote, &["show", "update/foo/2:pkg.nix"]), "v3");
        assert_eq!(
            git(&remote, &["log", "--format=%s", "update/foo/2"])
                .lines()
                .next(),
            Some("foo: 1 -> 3")
        );
        assert!(git(&remote, &["branch", "--list", "update/foo/3"]).is_empty());
    }

    #[test]
    fn update_title_uses_attr_path_arrow_format() {
        assert_eq!(
            update_title("python3Packages.requests", "2.31.0", "2.32.0"),
            "python3Packages.requests: 2.31.0 -> 2.32.0"
        );
    }

    #[test]
    fn pr_head_qualifies_fork_branches() {
        let branch = "update/zlib/1.3.2";
        // Pushed to the base repository itself.
        assert_eq!(pr_head("ekala-project", None, branch), branch);
        assert_eq!(
            pr_head("ekala-project", Some("ekala-project"), branch),
            branch
        );
        assert_eq!(
            pr_head("ekala-project", Some("Ekala-Project"), branch),
            branch
        );
        // Pushed to a fork.
        assert_eq!(
            pr_head("ekala-project", Some("jonringer"), branch),
            "jonringer:update/zlib/1.3.2"
        );
    }

    #[tokio::test]
    async fn repo_toplevel_from_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let sub = root.join("ci");
        std::fs::create_dir_all(&sub).unwrap();
        let init = run_git(Some(&root), ["init", "-q"]).await.unwrap();
        assert!(init.status.success());

        let top = repo_toplevel(&sub).await.unwrap();
        assert_eq!(
            std::fs::canonicalize(top).unwrap(),
            std::fs::canonicalize(&root).unwrap()
        );
        assert!(repo_toplevel(tmp.path()).await.is_err());
    }
}
