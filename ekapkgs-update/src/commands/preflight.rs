//! Pre-flight checks: can updates of a repository actually be proposed?
//!
//! A built update is only useful once its branch is pushed to the fork and
//! a PR opened on the upstream. When the credentials cannot do that, every
//! update builds and then fails at the push (Dec 2026: 74 updates failed with
//! `Permission to ekapkgs-update/ekapkgs.git denied` over a day and a half,
//! each recorded as a failure of its package). These checks find that up
//! front, without side effects:
//!
//! 1. **credentials**: a token for the upstream resolves (GitHub App
//!    installation token, else `$GITHUB_TOKEN`).
//! 2. **fork**: the push remote exists, the API can see it, and it is the
//!    upstream itself or a fork of it (else PRs from it cannot target it).
//! 3. **push**: `git push --dry-run` of `HEAD` to a scratch branch of the
//!    fork, with the same credentials a real push uses. Git has to pass
//!    GitHub's push authorization to list the refs it would update, so a
//!    missing permission fails here exactly as a real push would; nothing is
//!    pushed.
//! 4. **pr_permission**: a GitHub App's installation on the upstream may
//!    write pull requests; a classic token has the `repo` / `public_repo`
//!    scope. Fine-grained tokens cannot be checked without opening a PR
//!    (skipped). A missing `workflow` permission is a warning: branches that
//!    change `.github/workflows/` cannot be pushed.
//!
//! The dry-run push passes GitHub's authorization, but no pack is sent, so
//! GitHub's rejection of a branch that changes `.github/workflows/` without
//! the `workflow` scope (`Attempt::hold_rejected_push`) is not exercised;
//! the **workflows** warning is what covers it.
//!
//! Watch runs them at startup and before poll cycles, and dispatches no
//! updates for a repo whose check failed (`commands/watch/listener.rs`);
//! `ekapkgs-update preflight` runs them on demand, optionally with a
//! candidate token (`--token-file`, which replaces a GitHub App and
//! `$GITHUB_TOKEN` for the API calls and the push).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use serde::Serialize;
use tracing::{info, warn};

use crate::database::{Database, PreflightStatus};
use crate::git::PrConfig;
use crate::github::{GithubRepo, RepoInfo, parse_github_url};

/// Longest a dry-run push may take (it only exchanges refs).
const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
/// The branch the dry-run push names; never created.
const SCRATCH_REF: &str = "refs/heads/ekapkgs-update/preflight";

/// A repository to check.
#[derive(Debug, Clone)]
pub struct PreflightTarget {
    /// `watched_repos.name` (`''` for `run` / single-repo watch).
    pub name: String,
    pub repo_dir: PathBuf,
    /// The remote update branches are pushed to.
    pub fork: String,
    /// Where PRs are opened; `None` when the upstream is not on GitHub.
    pub pr_config: Option<PrConfig>,
}

impl PreflightTarget {
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            "default"
        } else {
            &self.name
        }
    }
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    /// Not checked (an earlier check failed, or it cannot be verified).
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
        }
    }
}

/// Every check of one repository, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PreflightReport {
    pub checks: Vec<Check>,
}

impl PreflightReport {
    /// A report of a single failed check (a push refused during an update).
    pub fn failed(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            checks: vec![Check::new(name, CheckStatus::Fail, detail)],
        }
    }

    pub fn status(&self) -> PreflightStatus {
        let has = |status| self.checks.iter().any(|c| c.status == status);
        if has(CheckStatus::Fail) {
            PreflightStatus::Failed
        } else if has(CheckStatus::Warn) {
            PreflightStatus::Warn
        } else {
            PreflightStatus::Ok
        }
    }

    /// Failures, then warnings: `<check>: <detail>; …` (`None` when clean).
    pub fn summary(&self) -> Option<String> {
        let lines: Vec<String> = [CheckStatus::Fail, CheckStatus::Warn]
            .into_iter()
            .flat_map(|status| self.checks.iter().filter(move |c| c.status == status))
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect();
        (!lines.is_empty()).then(|| lines.join("; "))
    }

    /// Store the result in `watched_repos` (a repo without a row is left
    /// alone).
    pub async fn record(&self, db: &Database, name: &str) -> anyhow::Result<()> {
        let report = serde_json::to_string(self)?;
        db.record_repo_preflight(
            name,
            Some(self.status()),
            self.summary().as_deref(),
            Some(&report),
        )
        .await
    }
}

/// Run every check against `target`.
pub async fn check_repo(target: &PreflightTarget) -> PreflightReport {
    let mut checks = Vec::new();
    let Some(upstream) = &target.pr_config else {
        checks.push(Check::new(
            "credentials",
            CheckStatus::Fail,
            "the upstream is not a GitHub repository; updates cannot be proposed",
        ));
        return PreflightReport { checks };
    };

    let credentials = match crate::github::auth::token_for(&upstream.owner, &upstream.repo).await {
        Ok(token) => {
            let source = crate::github::auth::token_source();
            checks.push(Check::new(
                "credentials",
                CheckStatus::Ok,
                format!("{source} for {}/{}", upstream.owner, upstream.repo),
            ));
            Some(token)
        },
        Err(e) => {
            checks.push(Check::new(
                "credentials",
                CheckStatus::Fail,
                format!("{e:#}"),
            ));
            None
        },
    };

    // The fork, as the API sees it; also yields a classic token's scopes
    // (`Some(None)`: read, but no scopes reported; `None`: not read).
    let mut scopes: Option<Option<Vec<String>>> = None;
    let fork_url = match crate::git::get_remote_url(Some(&target.repo_dir), &target.fork).await {
        Ok(url) => Some(url),
        Err(e) => {
            checks.push(Check::new(
                "fork",
                CheckStatus::Fail,
                format!("remote '{}' is not configured: {e:#}", target.fork),
            ));
            None
        },
    };
    let fork_repo = fork_url.as_deref().and_then(parse_github_url);
    match (&fork_url, &fork_repo) {
        (None, _) => {},
        (Some(url), None) => checks.push(Check::new(
            "fork",
            CheckStatus::Fail,
            format!(
                "remote '{}' ({url}) is not a GitHub repository",
                target.fork
            ),
        )),
        (Some(_), Some(fork)) => {
            match crate::github::auth::token_for(&fork.owner, &fork.repo).await {
                Err(e) => checks.push(Check::new(
                    "fork",
                    CheckStatus::Fail,
                    format!("no credentials for {}/{}: {e:#}", fork.owner, fork.repo),
                )),
                Ok(token) => {
                    match crate::github::get_repo_info(&fork.owner, &fork.repo, &token).await {
                        Ok((info, s)) => {
                            scopes = Some(s);
                            checks.push(fork_check(fork, upstream, &info));
                        },
                        Err(e) => checks.push(Check::new(
                            "fork",
                            CheckStatus::Fail,
                            format!("cannot read {}/{}: {e:#}", fork.owner, fork.repo),
                        )),
                    }
                },
            }
        },
    }

    checks.push(if let Some(url) = &fork_url {
        let mut check = check_push(&target.repo_dir, &target.fork).await;
        if is_ssh_url(url) {
            // Only HTTPS pushes use the token (credential helper).
            check
                .detail
                .push_str(" (over SSH: this tests the SSH key, not the GitHub token)");
        }
        check
    } else {
        Check::new("push", CheckStatus::Skipped, "no push remote")
    });

    checks.extend(if credentials.is_none() {
        vec![Check::new(
            "pr_permission",
            CheckStatus::Skipped,
            "no credentials",
        )]
    } else if let Some(app) = crate::github::auth::app() {
        match app
            .installation_permissions(&upstream.owner, &upstream.repo)
            .await
        {
            Ok(permissions) => app_permission_checks(&permissions),
            Err(e) => vec![Check::new(
                "pr_permission",
                CheckStatus::Fail,
                format!("{e:#}"),
            )],
        }
    } else if let Some(scopes) = &scopes {
        token_scope_checks(scopes.as_deref())
    } else {
        vec![Check::new(
            "pr_permission",
            CheckStatus::Skipped,
            "not checked: the fork could not be read with the token",
        )]
    });

    PreflightReport { checks }
}

/// `git@github.com:o/r.git`, `ssh://…`: pushes use SSH keys, not tokens.
fn is_ssh_url(url: &str) -> bool {
    url.starts_with("ssh://") || (!url.contains("://") && url.contains('@') && url.contains(':'))
}

/// The push remote is the upstream itself, or a fork of it.
fn fork_check(fork: &GithubRepo, upstream: &PrConfig, info: &RepoInfo) -> Check {
    let upstream_name = format!("{}/{}", upstream.owner, upstream.repo);
    if info.full_name.eq_ignore_ascii_case(&upstream_name) {
        return Check::new(
            "fork",
            CheckStatus::Ok,
            format!("pushes go to {upstream_name} itself"),
        );
    }
    match &info.parent {
        Some(parent) if info.fork && parent.full_name.eq_ignore_ascii_case(&upstream_name) => {
            Check::new(
                "fork",
                CheckStatus::Ok,
                format!("{} is a fork of {upstream_name}", info.full_name),
            )
        },
        Some(parent) if info.fork => Check::new(
            "fork",
            CheckStatus::Fail,
            format!(
                "{} is a fork of {}, not {upstream_name}; PRs from it cannot target {upstream_name}",
                info.full_name, parent.full_name
            ),
        ),
        _ => Check::new(
            "fork",
            CheckStatus::Fail,
            format!(
                "{}/{} is not a fork of {upstream_name}; PRs from it cannot target \
                 {upstream_name}",
                fork.owner, fork.repo
            ),
        ),
    }
}

/// A dry-run push of `HEAD` to a scratch branch of `remote`, with the
/// credentials a real push uses ([`crate::git::github_git_env`]); prompting
/// is off, so missing credentials fail instead of hanging.
pub async fn check_push(repo_dir: &Path, remote: &str) -> Check {
    let mut env = match crate::git::github_git_env(Some(repo_dir), remote).await {
        Ok(env) => env,
        Err(e) => {
            return Check::new(
                "push",
                CheckStatus::Fail,
                format!("no push credentials: {e:#}"),
            );
        },
    };
    env.push(("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()));
    let target = format!("+HEAD:{SCRATCH_REF}");
    let push = tokio::process::Command::new("git")
        .args(["push", "--dry-run", "--no-verify", remote, &target])
        .current_dir(repo_dir)
        .envs(env)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PUSH_TIMEOUT, push).await {
        Err(_) => Check::new(
            "push",
            CheckStatus::Fail,
            format!("dry-run push to '{remote}' timed out after {PUSH_TIMEOUT:?}"),
        ),
        Ok(Err(e)) => Check::new(
            "push",
            CheckStatus::Fail,
            format!("cannot run git push: {e}"),
        ),
        Ok(Ok(output)) if output.status.success() => {
            Check::new("push", CheckStatus::Ok, format!("can push to '{remote}'"))
        },
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Check::new(
                "push",
                CheckStatus::Fail,
                format!(
                    "push to '{remote}' refused: {}",
                    crate::text::tail(stderr.trim(), 400)
                ),
            )
        },
    }
}

/// A GitHub App installation's permissions on the upstream.
fn app_permission_checks(permissions: &std::collections::HashMap<String, String>) -> Vec<Check> {
    let can_write = |name: &str| permissions.get(name).is_some_and(|p| p == "write");
    let mut checks = vec![if can_write("pull_requests") {
        Check::new(
            "pr_permission",
            CheckStatus::Ok,
            "the GitHub App may write pull requests",
        )
    } else {
        Check::new(
            "pr_permission",
            CheckStatus::Fail,
            "the GitHub App's installation lacks the Pull requests (write) permission",
        )
    }];
    if !can_write("workflows") {
        checks.push(Check::new(
            "workflows",
            CheckStatus::Warn,
            "no Workflows permission: branches that change .github/workflows/ cannot be pushed",
        ));
    }
    checks
}

/// A token's classic OAuth scopes (`None`: not a classic token).
fn token_scope_checks(scopes: Option<&[String]>) -> Vec<Check> {
    let Some(scopes) = scopes else {
        return vec![Check::new(
            "pr_permission",
            CheckStatus::Skipped,
            "fine-grained token: permission to open PRs cannot be verified without opening one",
        )];
    };
    let has = |scope: &str| scopes.iter().any(|s| s == scope);
    let mut checks = vec![if has("repo") || has("public_repo") {
        Check::new(
            "pr_permission",
            CheckStatus::Ok,
            "the token has the repo scope",
        )
    } else {
        Check::new(
            "pr_permission",
            CheckStatus::Fail,
            format!(
                "the token lacks the repo / public_repo scope (has: {})",
                if scopes.is_empty() {
                    "none".to_owned()
                } else {
                    scopes.join(", ")
                }
            ),
        )
    }];
    if !has("workflow") {
        checks.push(Check::new(
            "workflows",
            CheckStatus::Warn,
            "no workflow scope: branches that change .github/workflows/ cannot be pushed",
        ));
    }
    checks
}

/// Check `target`, store the result and log a change of health. Returns the
/// report.
pub async fn check_and_record(db: &Database, target: &PreflightTarget) -> PreflightReport {
    let previous = db.repo_preflight(&target.name).await.ok().flatten();
    let report = check_repo(target).await;
    if let Err(e) = report.record(db, &target.name).await {
        warn!(
            "[{}] Failed to record pre-flight check: {:#}",
            target.label(),
            e
        );
    }
    let was_failed = previous.is_some_and(|p| p.status == PreflightStatus::Failed);
    match (report.status(), report.summary()) {
        (PreflightStatus::Failed, summary) => warn!(
            "[{}] Pre-flight check failed; no updates are dispatched for it until it passes: {}",
            target.label(),
            summary.unwrap_or_default()
        ),
        (status, summary) => {
            if was_failed {
                info!(
                    "[{}] Pre-flight check passed; dispatching updates again",
                    target.label()
                );
            } else {
                info!("[{}] Pre-flight check passed", target.label());
            }
            if status == PreflightStatus::Warn {
                warn!(
                    "[{}] Pre-flight warnings: {}",
                    target.label(),
                    summary.unwrap_or_default()
                );
            }
        },
    }
    report
}

/// `ekapkgs-update preflight` options.
#[derive(Debug, Clone)]
pub struct PreflightOptions {
    pub database: String,
    /// `--repo` label (`default` = the `''` repo).
    pub repo: Option<String>,
    /// Entry point of the `''` repo (its checkout is the git repository
    /// containing it); used without `[[repos]]`.
    pub file: String,
    /// Upstream remote of the `''` repo (inferred when unset).
    pub upstream: Option<String>,
    /// Push remote of the `''` repo.
    pub fork: String,
    /// `[[repos]]` of the config file.
    pub repos: Vec<crate::config::RepoConfig>,
    /// `--token-file`: check with this token instead of the configured
    /// credentials.
    pub token_file: Option<PathBuf>,
    /// `--format json`: one JSON object per repository
    /// (`{"repo", "status", "checks"}`, one per line).
    pub json: bool,
    /// `--record`: store the results in `watched_repos` (watch and the
    /// dashboard read them).
    pub record: bool,
}

/// Check every configured repository (or `--repo`), print the results,
/// record them for watch and the dashboard, and fail when any check failed.
pub async fn preflight(options: PreflightOptions) -> anyhow::Result<()> {
    if let Some(path) = &options.token_file {
        let token = std::fs::read_to_string(path)
            .with_context(|| format!("read token file {}", path.display()))?;
        crate::github::auth::override_token(&token)
            .with_context(|| format!("token file {}", path.display()))?;
    }
    let db = if options.record {
        Some(Database::new(&shellexpand::tilde(&options.database)).await?)
    } else {
        None
    };
    let mut failed = Vec::new();
    for target in preflight_targets(&options).await? {
        let (label, report) = match target {
            Ok(target) => {
                let report = check_repo(&target).await;
                if let Some(db) = &db {
                    if let Err(e) = report.record(db, &target.name).await {
                        warn!(
                            "[{}] Failed to record pre-flight check: {:#}",
                            target.label(),
                            e
                        );
                    }
                }
                (target.label().to_owned(), report)
            },
            Err(failed) => failed,
        };
        if options.json {
            println!(
                "{}",
                serde_json::json!({
                    "repo": label,
                    "status": report.status().as_str(),
                    "checks": report,
                })
            );
        } else {
            print!("{}", format_report(&label, &report));
        }
        if report.status() == PreflightStatus::Failed {
            failed.push(label);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("pre-flight check failed: {}", failed.join(", "))
    }
}

/// The repositories to check: `[[repos]]` (their checkouts must exist; a
/// missing one is reported as failed), else the `''` repo of `--file`.
async fn preflight_targets(
    options: &PreflightOptions,
) -> anyhow::Result<Vec<Result<PreflightTarget, (String, PreflightReport)>>> {
    if options.repos.is_empty() {
        if options.repo.as_deref().is_some_and(|r| r != "default") {
            anyhow::bail!("no [[repos]] are configured; only `--repo default` exists");
        }
        let file = std::path::absolute(shellexpand::tilde(&options.file).as_ref())?;
        let dir = file.parent().unwrap_or_else(|| Path::new("."));
        let repo_dir = crate::git::repo_toplevel(dir).await?;
        let pr_config = match &options.upstream {
            Some(remote) => crate::git::get_pr_config_from_remote(remote).await.ok(),
            None => crate::git::get_pr_config_from_git().await.ok(),
        };
        return Ok(vec![Ok(PreflightTarget {
            name: String::new(),
            repo_dir,
            fork: options.fork.clone(),
            pr_config,
        })]);
    }
    let selected: Vec<_> = options
        .repos
        .iter()
        .filter(|r| options.repo.as_deref().is_none_or(|name| r.name == name))
        .collect();
    if selected.is_empty() {
        anyhow::bail!(
            "no [[repos]] entry named '{}'",
            options.repo.as_deref().unwrap_or_default()
        );
    }
    let mut targets = Vec::new();
    for config in selected {
        let Some(path) = config.path.as_deref() else {
            targets.push(Err((
                config.name.clone(),
                PreflightReport::failed("checkout", "no `path` configured"),
            )));
            continue;
        };
        let repo_dir = PathBuf::from(shellexpand::tilde(path).as_ref());
        if !repo_dir.join(".git").exists() {
            targets.push(Err((
                config.name.clone(),
                PreflightReport::failed(
                    "checkout",
                    format!(
                        "no checkout at {} (watch clones it at startup)",
                        repo_dir.display()
                    ),
                ),
            )));
            continue;
        }
        let pr_config =
            crate::commands::watch::parse_upstream(&config.upstream).map(|gh| PrConfig {
                owner: gh.owner,
                repo: gh.repo,
                base_branch: String::new(),
            });
        let pr_config = match pr_config {
            Some(mut c) => {
                c.base_branch = crate::commands::watch::get_default_branch_local(&repo_dir)
                    .await
                    .unwrap_or_else(|_| "master".to_owned());
                Some(c)
            },
            None => None,
        };
        targets.push(Ok(PreflightTarget {
            name: config.name.clone(),
            repo_dir,
            fork: config.fork.clone(),
            pr_config,
        }));
    }
    Ok(targets)
}

/// Terminal rendering of one repository's checks.
fn format_report(label: &str, report: &PreflightReport) -> String {
    use std::fmt::Write;
    let mut out = format!("[{label}] {}\n", report.status().as_str());
    let width = report
        .checks
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    for check in &report.checks {
        let mark = match check.status {
            CheckStatus::Ok => "✓",
            CheckStatus::Warn => "!",
            CheckStatus::Fail => "✗",
            CheckStatus::Skipped => "-",
        };
        let _ = writeln!(out, "  {mark} {:width$}  {}", check.name, check.detail);
    }
    if report
        .checks
        .iter()
        .any(|c| c.name == "workflows" && c.status == CheckStatus::Warn)
    {
        out.push_str(
            "  (the dry-run push sends no files, so a workflow change refused by GitHub is only \
             predicted by the workflows check)\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::github::RepoParent;

    fn upstream() -> PrConfig {
        PrConfig {
            owner: "ekala-project".into(),
            repo: "corepkgs".into(),
            base_branch: "master".into(),
        }
    }

    fn info(full_name: &str, parent: Option<&str>) -> RepoInfo {
        RepoInfo {
            full_name: full_name.into(),
            fork: parent.is_some(),
            parent: parent.map(|p| RepoParent {
                full_name: p.into(),
            }),
        }
    }

    #[test]
    fn fork_relationship() {
        let fork = GithubRepo {
            owner: "bot".into(),
            repo: "corepkgs".into(),
        };
        for (info, expected) in [
            (info("ekala-project/corepkgs", None), CheckStatus::Ok),
            (info("Ekala-Project/CorePkgs", None), CheckStatus::Ok),
            (
                info("bot/corepkgs", Some("ekala-project/corepkgs")),
                CheckStatus::Ok,
            ),
            (
                info("bot/corepkgs", Some("someone/corepkgs")),
                CheckStatus::Fail,
            ),
            (info("bot/corepkgs", None), CheckStatus::Fail),
        ] {
            let check = fork_check(&fork, &upstream(), &info);
            assert_eq!(check.status, expected, "{info:?}: {}", check.detail);
        }
    }

    #[test]
    fn ssh_remotes() {
        for (url, ssh) in [
            ("git@github.com:o/r.git", true),
            ("ssh://git@github.com/o/r.git", true),
            ("https://github.com/o/r.git", false),
            ("https://x-access-token@github.com/o/r.git", false),
            ("/srv/remote.git", false),
        ] {
            assert_eq!(is_ssh_url(url), ssh, "{url}");
        }
    }

    #[test]
    fn classic_token_scopes() {
        let statuses = |scopes: Option<&[&str]>| -> Vec<(&'static str, CheckStatus)> {
            let scopes: Option<Vec<String>> =
                scopes.map(|s| s.iter().map(|s| (*s).to_owned()).collect());
            token_scope_checks(scopes.as_deref())
                .into_iter()
                .map(|c| (c.name, c.status))
                .collect()
        };
        assert_eq!(
            statuses(Some(&["repo", "workflow"])),
            [("pr_permission", CheckStatus::Ok)]
        );
        assert_eq!(
            statuses(Some(&["public_repo"])),
            [
                ("pr_permission", CheckStatus::Ok),
                ("workflows", CheckStatus::Warn)
            ]
        );
        assert_eq!(
            statuses(Some(&["read:org"])),
            [
                ("pr_permission", CheckStatus::Fail),
                ("workflows", CheckStatus::Warn)
            ]
        );
        assert_eq!(statuses(None), [("pr_permission", CheckStatus::Skipped)]);
    }

    #[test]
    fn app_permissions() {
        let perms = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let statuses = |p: &HashMap<String, String>| -> Vec<CheckStatus> {
            app_permission_checks(p).iter().map(|c| c.status).collect()
        };
        assert_eq!(
            statuses(&perms(&[
                ("pull_requests", "write"),
                ("workflows", "write")
            ])),
            [CheckStatus::Ok]
        );
        assert_eq!(
            statuses(&perms(&[("pull_requests", "read"), ("contents", "write")])),
            [CheckStatus::Fail, CheckStatus::Warn]
        );
    }

    #[test]
    fn terminal_report() {
        let report = PreflightReport {
            checks: vec![
                Check::new("credentials", CheckStatus::Ok, "GITHUB_TOKEN"),
                Check::new("push", CheckStatus::Fail, "403"),
                Check::new("pr_permission", CheckStatus::Skipped, "fine-grained"),
            ],
        };
        assert_eq!(
            format_report("corepkgs", &report),
            "[corepkgs] failed\n  ✓ credentials    GITHUB_TOKEN\n  ✗ push           403\n  \
             - pr_permission  fine-grained\n"
        );
    }

    #[test]
    fn report_status_and_summary() {
        let report = PreflightReport {
            checks: vec![
                Check::new("credentials", CheckStatus::Ok, "GITHUB_TOKEN"),
                Check::new("workflows", CheckStatus::Warn, "no workflow scope"),
                Check::new("push", CheckStatus::Fail, "403"),
            ],
        };
        assert_eq!(report.status(), PreflightStatus::Failed);
        assert_eq!(
            report.summary().as_deref(),
            Some("push: 403; workflows: no workflow scope")
        );
        let warn = PreflightReport {
            checks: report.checks[..2].to_vec(),
        };
        assert_eq!(warn.status(), PreflightStatus::Warn);
        let ok = PreflightReport {
            checks: report.checks[..1].to_vec(),
        };
        assert_eq!((ok.status(), ok.summary()), (PreflightStatus::Ok, None));
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            r#"[{"name":"credentials","status":"ok","detail":"GITHUB_TOKEN"}]"#
        );
    }

    async fn git(dir: &Path, args: &[&str]) {
        let output = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "false")
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    /// The dry-run push passes for a remote that accepts pushes, fails for
    /// one that does not, and creates nothing.
    #[tokio::test]
    async fn dry_run_push_checks_without_pushing() {
        let tmp = tempfile::tempdir().unwrap();
        let (work, remote) = (tmp.path().join("work"), tmp.path().join("remote.git"));
        std::fs::create_dir_all(&work).unwrap();
        git(
            tmp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        )
        .await;
        git(&work, &["init", "-q"]).await;
        git(&work, &["commit", "-q", "--allow-empty", "-m", "init"]).await;
        git(&work, &["remote", "add", "fork", remote.to_str().unwrap()]).await;
        git(&work, &["remote", "add", "gone", "/nonexistent/remote.git"]).await;

        let ok = check_push(&work, "fork").await;
        assert_eq!(ok.status, CheckStatus::Ok, "{}", ok.detail);
        let refs = tokio::process::Command::new("git")
            .args(["for-each-ref"])
            .current_dir(&remote)
            .output()
            .await
            .unwrap();
        assert!(refs.stdout.is_empty(), "nothing was pushed");

        let refused = check_push(&work, "gone").await;
        assert_eq!(refused.status, CheckStatus::Fail, "{}", refused.detail);
        assert!(refused.detail.contains("refused"), "{}", refused.detail);
    }
}
