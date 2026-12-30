//! PR review command: checkout, merge base, build changed packages, optionally
//! run tests and a best-practices agent, then merge if everything passes.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::commands::update::build_nix_expr;
use crate::git::{cleanup_worktree, create_worktree};
use crate::github;
use crate::nix::has_passthru_tests;

/// Parsed repository coordinates.
#[derive(Debug, Clone)]
pub struct RepoCoords {
    pub owner: String,
    pub repo: String,
}

/// Configuration for the review command.
#[derive(Debug)]
pub struct ReviewConfig {
    pub repo: RepoCoords,
    pub pr_number: u64,
    pub file: String,
    pub run_tests: bool,
    pub best_practices: bool,
    pub best_practices_agent: String,
    pub best_practices_max_turns: u32,
    pub best_practices_timeout: u64,
    pub merge_method: String,
    pub no_merge: bool,
    /// Review (and merge) even when some changed files belong to no package
    /// that is built.
    pub allow_unmapped_files: bool,
    pub interactive: bool,
    /// Limit for each `nix-build` (package or its `passthru.tests`); `None`
    /// waits indefinitely.
    pub build_timeout: Option<std::time::Duration>,
    /// Also build the packages that consume the PR's packages directly.
    pub direct_referrers: bool,
    /// Entry point enumerating every package, for `direct_referrers`
    /// (default: `file`).
    pub referrers_file: Option<String>,
    /// `iets eval-jobs --select` function applied to `referrers_file`.
    pub referrers_select: Option<String>,
    /// Referrer builds run at once.
    pub referrer_jobs: usize,
}

/// Parse a `--repo` value into owner/repo.
///
/// Accepts:
///   - `github.com/owner/repo`
///   - `https://github.com/owner/repo`
///   - `owner/repo`  (assumes github.com)
pub fn parse_repo_arg(input: &str) -> anyhow::Result<RepoCoords> {
    // Try full URL first
    if let Some(gh) = github::parse_github_url(input) {
        return Ok(RepoCoords {
            owner: gh.owner,
            repo: gh.repo,
        });
    }

    // Try owner/repo shorthand
    let parts: Vec<&str> = input.splitn(2, '/').collect();
    if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        return Ok(RepoCoords {
            owner: parts[0].to_owned(),
            repo: parts[1].to_owned(),
        });
    }

    anyhow::bail!(
        "Invalid --repo value '{input}': expected 'owner/repo' or 'github.com/owner/repo'"
    )
}

/// Determine the nix attr paths affected by a PR based on the changed `.nix` files.
///
/// Heuristic: for each changed `.nix` file, derive a candidate attr path from
/// the directory structure. For example `pkgs/by-name/he/hello/package.nix`
/// yields `hello`, and `pkgs/tools/misc/foo/default.nix` yields `foo`.
///
/// We then verify each candidate actually evaluates by running `nix-instantiate --eval`.
fn attr_paths_from_changed_files(
    changed_files: &[github::GithubPrFile],
    eval_entry_point: &str,
) -> Vec<String> {
    let mut attr_paths: Vec<String> = Vec::new();
    for file in changed_files {
        if let Some(attr) = file_attr_candidate(&file.filename, eval_entry_point) {
            if !attr_paths.contains(&attr) {
                attr_paths.push(attr);
            }
        }
    }
    attr_paths
}

/// The candidate attr path a changed file belongs to, from its directory:
/// `pkgs/by-name/<shard>/<pname>/…` → `<pname>`, otherwise the name of the
/// directory containing it (`pkgs/tools/misc/hello/default.nix` and
/// `…/hello/fix.patch` → `hello`). `None` for files at the top level or
/// directly under `pkgs/`, which belong to no single package.
fn file_attr_candidate(filename: &str, eval_entry_point: &str) -> Option<String> {
    let path = Path::new(filename);
    let components: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();

    // By-name convention: pkgs/by-name/<shard>/<pname>/package.nix
    if components.len() >= 5 && components[0] == "pkgs" && components[1] == "by-name" {
        return Some(components[3].to_owned());
    }

    // Generic: the parent directory name, e.g. pkgs/tools/misc/hello/default.nix → hello
    let dir_name = path.parent()?.file_name()?.to_str()?;
    // Filter out the entry point's own name (often "default")
    let ep_stem = Path::new(eval_entry_point)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    (dir_name != "pkgs" && dir_name != "." && dir_name != ep_stem).then(|| dir_name.to_owned())
}

/// Changed files the review does not cover: those that map to no candidate
/// attr, or whose candidate did not resolve to a package that is built.
fn unmapped_files(
    changed_files: &[github::GithubPrFile],
    eval_entry_point: &str,
    resolved_candidates: &[String],
) -> Vec<String> {
    changed_files
        .iter()
        .filter(|file| {
            file_attr_candidate(&file.filename, eval_entry_point)
                .is_none_or(|attr| !resolved_candidates.contains(&attr))
        })
        .map(|file| file.filename.clone())
        .collect()
}

/// Validate that an attr path actually exists in the entry point.
async fn validate_attr_path(worktree_entry_point: &str, attr_path: &str) -> bool {
    let expr = format!(
        "let pkgs = import {} {{}}; in pkgs ? {}",
        worktree_entry_point, attr_path
    );

    match Command::new("nix-instantiate")
        .arg("--eval")
        .arg("--json")
        .arg("-E")
        .arg(&expr)
        .output()
        .await
    {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout.trim() == "true"
        },
        _ => false,
    }
}

/// Generate candidate scoped attr paths for a package name based on a scope
/// directory hint.
///
/// For example, scope dir `postgresql` and name `citus` generates:
/// `["postgresql.pkgs.citus", "postgresqlPackages.citus", "postgresql.citus"]`.
///
/// For `python` and name `numpy`:
/// `["python.pkgs.numpy", "pythonPackages.numpy", "python3Packages.numpy", "python.numpy"]`.
fn scope_candidates(scope_dir: &str, name: &str) -> Vec<String> {
    let mut candidates = Vec::new();

    // ekapkgs convention: a package set's members under `<dir>.pkgs`
    // (e.g. `linux.pkgs`, which `linuxPackages` is only an alias of)
    candidates.push(format!("{scope_dir}.pkgs.{name}"));

    // Common convention: <dir>Packages (e.g. postgresqlPackages, perlPackages)
    candidates.push(format!("{scope_dir}Packages.{name}"));

    // Python is special: python/pkgs → python3Packages (the default)
    if scope_dir == "python" {
        candidates.push(format!("python3Packages.{name}"));
    }

    // Also try <dir>.<name> (e.g. haskell.pkgs or writers scope)
    candidates.push(format!("{scope_dir}.{name}"));

    candidates
}

/// The scope directories hinted at by changed files under `<dir>/pkgs/<name>/`,
/// at the repository root (`postgresql/pkgs/citus/…`) or nested
/// (`pkgs/linux/pkgs/tt-kmd/…`).
fn scope_dirs_for(name: &str, changed_files: &[github::GithubPrFile]) -> Vec<String> {
    let mut scope_dirs: Vec<String> = Vec::new();
    for file in changed_files {
        let components: Vec<&str> = Path::new(&file.filename)
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();

        for window in components.windows(3) {
            if let [dir, "pkgs", n] = window {
                if *n == name && *dir != "pkgs" && !scope_dirs.iter().any(|d| d == dir) {
                    scope_dirs.push((*dir).to_owned());
                }
            }
        }
    }
    scope_dirs
}

/// Try to find a scoped attr path for `name` by checking candidate scope
/// attrs derived from the file path's directory structure.
///
/// For example, if `citus` is under `postgresql/pkgs/citus/`, we try
/// `postgresql.pkgs.citus`, `postgresqlPackages.citus`, etc. via `nix-instantiate`.
async fn find_scoped_attr_path(
    worktree_entry_point: &str,
    name: &str,
    changed_files: &[github::GithubPrFile],
) -> Option<String> {
    let scope_dirs = scope_dirs_for(name, changed_files);

    // Generate and validate candidate scoped attr paths
    for dir in &scope_dirs {
        for candidate in scope_candidates(dir, name) {
            if validate_attr_path(worktree_entry_point, &candidate).await {
                return Some(candidate);
            }
        }
    }

    None
}

/// Execute the review command.
pub async fn execute(config: ReviewConfig) -> anyhow::Result<()> {
    let RepoCoords { owner, repo } = &config.repo;
    let token = crate::github::auth::token_for(owner, repo).await?;

    // 1. Fetch PR details
    info!("Fetching PR #{} from {}/{}", config.pr_number, owner, repo);
    let pr = github::get_pull_request(owner, repo, config.pr_number, Some(&token)).await?;

    if pr.state != "open" {
        anyhow::bail!("PR #{} is not open (state: {})", config.pr_number, pr.state);
    }

    let own_pr = match pr.user.as_ref() {
        Some(user) => github::existing_prs::is_token_identity(&user.login, &token).await,
        None => false,
    };
    if own_pr {
        info!(
            "PR #{} was opened by the reviewing identity; GitHub does not allow approving or \
             requesting changes on your own PR, so the review is posted as a comment",
            config.pr_number
        );
    }

    info!(
        "PR #{}: \"{}\" ({} → {})",
        pr.number, pr.title, pr.head.ref_name, pr.base.ref_name
    );

    // 2. Fetch changed files to determine which packages are affected
    let changed_files =
        github::get_pull_request_files(owner, repo, config.pr_number, Some(&token)).await?;
    info!("PR changes {} file(s)", changed_files.len());

    // 3. Clone/prepare the repo in a worktree, checkout PR branch, merge base
    let cwd = std::env::current_dir().context("get cwd")?;
    let repo_dir = crate::git::repo_toplevel(&cwd)
        .await
        .context("the review command must be run inside a checkout of the repository")?;
    let entry_relative = entry_point_in_repo(Path::new(&config.file), &cwd, &repo_dir)?;
    let referrers_relative = match &config.referrers_file {
        Some(file) => entry_point_in_repo(Path::new(file), &cwd, &repo_dir)?,
        None => entry_relative.clone(),
    };
    // Repo-scoped: reviews of two repositories run concurrently and their PR
    // numbers overlap, but worktrees share one directory.
    let worktree_label = format!("review-{owner}-{repo}-pr-{}", config.pr_number);
    let worktree_path = create_worktree(&repo_dir, &worktree_label).await?;

    // Ensure cleanup on early return
    let cleanup_guard = WorktreeCleanupGuard {
        repo_dir: repo_dir.clone(),
        worktree_path: worktree_path.clone(),
    };

    // A signal must not skip the cleanup below and leave the worktree,
    // branch and refs behind. In --interactive mode Ctrl-C belongs to the
    // review shell, so only SIGTERM stops the review there.
    let result = tokio::select! {
        result = execute_in_worktree(
            &config,
            &token,
            &pr,
            own_pr,
            &changed_files,
            &worktree_path,
            &entry_relative,
            &referrers_relative,
        ) => result,
        signal = shutdown_signal(!config.interactive) => {
            warn!("Received {signal}, cleaning up and stopping the review");
            Err(anyhow::anyhow!("review of PR #{} interrupted by {signal}", config.pr_number))
        },
    };

    // Clean up worktree regardless of outcome
    drop(cleanup_guard);
    cleanup_worktree(&repo_dir, &base_worktree_path(&worktree_path))
        .await
        .ok();
    cleanup_worktree(&repo_dir, &worktree_path).await.ok();
    delete_review_refs(&repo_dir, config.pr_number).await;

    result
}

/// The local branch a review checks the PR out on. Never the PR's own branch
/// name: that may be a branch of the user's (even the one checked out).
fn review_branch(pr_number: u64) -> String {
    format!("review/pr-{pr_number}")
}

/// Private refs the PR head and base are fetched into. Concurrent reviews
/// would race on a shared ref like `refs/remotes/origin/master` ("cannot lock
/// ref"), and `FETCH_HEAD` is overwritten by every fetch.
fn review_refs(pr_number: u64) -> (String, String) {
    let prefix = format!("refs/ekapkgs-review/pr-{pr_number}");
    (format!("{prefix}/head"), format!("{prefix}/base"))
}

/// Delete the review's branch and private refs (best effort; the worktree
/// must be removed first, or the branch is still checked out).
async fn delete_review_refs(repo_dir: &Path, pr_number: u64) {
    let (head_ref, base_ref) = review_refs(pr_number);
    let branch = format!("refs/heads/{}", review_branch(pr_number));
    for git_ref in [head_ref, base_ref, branch] {
        if let Err(e) = run_git_checked(repo_dir, &["update-ref", "-d", &git_ref]).await {
            debug!("Could not delete {git_ref}: {e:#}");
        }
    }
}

/// Resolves on SIGTERM, or SIGINT when `sigint` is set, with the signal's
/// name.
async fn shutdown_signal(sigint: bool) -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = match signal(SignalKind::terminate()) {
        Ok(term) => term,
        Err(e) => {
            warn!("Cannot listen for SIGTERM: {e}");
            return std::future::pending().await;
        },
    };
    let interrupt = async {
        if sigint && tokio::signal::ctrl_c().await.is_ok() {
            return;
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        _ = term.recv() => "SIGTERM",
        () = interrupt => "SIGINT",
    }
}

/// The entry point (`--file`) relative to the repository root, so it can be
/// resolved inside the review worktree. A file that exists is resolved from
/// the working directory and must lie inside the repository: joining an
/// absolute path onto the worktree would silently evaluate the main checkout
/// instead of the PR. A relative path that does not exist here is taken as
/// repo-relative.
fn entry_point_in_repo(file: &Path, cwd: &Path, repo_dir: &Path) -> anyhow::Result<PathBuf> {
    let resolved = cwd.join(file);
    if let Ok(canonical) = std::fs::canonicalize(&resolved) {
        return crate::commands::run::updater::relative_to_repo(&canonical, repo_dir).ok_or_else(
            || {
                anyhow::anyhow!(
                    "entry point {} is outside the repository {}; run review from a checkout \
                     of the repository that contains it",
                    canonical.display(),
                    repo_dir.display()
                )
            },
        );
    }
    if file.is_absolute() {
        anyhow::bail!("entry point {} does not exist", file.display());
    }
    Ok(file.to_path_buf())
}

/// RAII guard that attempts worktree cleanup on drop (best-effort).
struct WorktreeCleanupGuard {
    repo_dir: PathBuf,
    worktree_path: PathBuf,
}

impl Drop for WorktreeCleanupGuard {
    fn drop(&mut self) {
        // Best-effort synchronous cleanup — the async cleanup in execute() is
        // the primary path, this is a safety net.
        let _ = std::process::Command::new("git")
            .args([
                "-C",
                &self.repo_dir.to_string_lossy(),
                "worktree",
                "remove",
                "--force",
                &self.worktree_path.to_string_lossy(),
            ])
            .output();
    }
}

/// Core review logic that runs inside the worktree.
async fn execute_in_worktree(
    config: &ReviewConfig,
    token: &str,
    pr: &github::GithubPullRequestDetail,
    own_pr: bool,
    changed_files: &[github::GithubPrFile],
    worktree_path: &Path,
    entry_relative: &Path,
    referrers_relative: &Path,
) -> anyhow::Result<()> {
    let RepoCoords { owner, repo } = &config.repo;

    // Fetch the PR via GitHub's pull ref (works for forks too) and the base
    // branch in one go, into refs private to this review.
    let pr_ref = format!("refs/pull/{}/head", config.pr_number);
    let (head_ref, base_ref) = review_refs(config.pr_number);
    info!(
        "Fetching PR #{} via {} (branch: '{}') and base '{}'",
        config.pr_number, pr_ref, pr.head.ref_name, pr.base.ref_name
    );
    // Fetch from the reviewed repository itself, not the checkout's `origin`
    // (which may be a fork or another repository with its own PR #N).
    let remote = format!("https://github.com/{owner}/{repo}.git");
    let git_env = crate::github::auth::git_env(owner, repo).await?;
    git_fetch(
        worktree_path,
        &git_env,
        &remote,
        &[
            &format!("+{pr_ref}:{head_ref}"),
            &format!("+refs/heads/{}:{base_ref}", pr.base.ref_name),
        ],
    )
    .await?;

    // The changed files (and the commit merged at the end) are the API's view
    // of the PR head; refuse to review anything else.
    let fetched = git_stdout(worktree_path, &["rev-parse", &head_ref]).await?;
    if fetched != pr.head.sha {
        anyhow::bail!(
            "PR #{} moved while preparing the review (API head {}, fetched {}); run the review \
             again",
            config.pr_number,
            pr.head.sha,
            fetched
        );
    }

    // Check out on a review branch; the PR's branch name may be a local
    // branch of the user's, which must not be touched.
    let branch = review_branch(config.pr_number);
    run_git_checked(worktree_path, &["checkout", "-B", &branch, &head_ref]).await?;

    // Merge the latest base branch (must succeed)
    info!(
        "Merging latest base branch '{}' into PR branch",
        pr.base.ref_name
    );
    let base_sha = git_stdout(worktree_path, &["rev-parse", &base_ref]).await?;

    let merge_output = Command::new("git")
        .args([
            "-C",
            &worktree_path.to_string_lossy(),
            "merge",
            &base_ref,
            "--no-edit",
        ])
        .output()
        .await
        .context("run git merge")?;

    if !merge_output.status.success() {
        // Conflicts are reported on stdout, other errors on stderr.
        let stdout = String::from_utf8_lossy(&merge_output.stdout);
        let stderr = String::from_utf8_lossy(&merge_output.stderr);
        // Abort the failed merge so the worktree is clean for cleanup
        let _ = Command::new("git")
            .args(["-C", &worktree_path.to_string_lossy(), "merge", "--abort"])
            .output()
            .await;
        anyhow::bail!(
            "Failed to merge base branch '{}' into PR branch — merge conflicts must be \
             resolved before review.\n{}{}",
            pr.base.ref_name,
            stdout.trim_end(),
            stderr.trim_end()
        );
    }
    info!("Base branch merged successfully");

    // Determine the eval entry point inside the worktree
    let worktree_entry_point = worktree_path.join(entry_relative);
    let worktree_entry_str = worktree_entry_point.to_string_lossy().to_string();

    if !worktree_entry_point.exists() {
        anyhow::bail!(
            "Eval entry point '{}' not found in worktree",
            worktree_entry_str
        );
    }

    // 4. Determine affected attr paths
    let candidate_attrs = attr_paths_from_changed_files(changed_files, &config.file);
    info!(
        "Candidate attr paths from changed files: {:?}",
        candidate_attrs
    );

    let mut attr_paths = Vec::new();
    let mut resolved_candidates = Vec::new();
    for attr in &candidate_attrs {
        if validate_attr_path(&worktree_entry_str, attr).await {
            attr_paths.push(attr.clone());
            resolved_candidates.push(attr.clone());
        } else if let Some(scoped) =
            find_scoped_attr_path(&worktree_entry_str, attr, changed_files).await
        {
            info!("Attr '{}' resolved to scoped path '{}'", attr, scoped);
            resolved_candidates.push(attr.clone());
            if !attr_paths.contains(&scoped) {
                attr_paths.push(scoped);
            }
        } else {
            debug!(
                "Attr path '{}' does not exist in entry point, skipping",
                attr
            );
        }
    }

    if attr_paths.is_empty() {
        anyhow::bail!(
            "Could not determine any valid package attr paths from the PR's changed files.\n\
             Changed files: {:?}\n\
             Candidates tried: {:?}",
            changed_files
                .iter()
                .map(|f| &f.filename)
                .collect::<Vec<_>>(),
            candidate_attrs,
        );
    }

    // Files that no built package covers (CI workflows, the top-level package
    // set, library code, …) are not verified by this review, so it must not
    // approve and merge them.
    let unmapped = unmapped_files(changed_files, &config.file, &resolved_candidates);
    if !unmapped.is_empty() {
        if config.allow_unmapped_files {
            warn!(
                "Changed files not covered by any built package (--allow-unmapped-files): {:?}",
                unmapped
            );
        } else {
            anyhow::bail!(
                "The PR changes files that belong to no package this review builds, so it \
                 cannot be verified automatically (pass --allow-unmapped-files to review it \
                 anyway):\n  {}",
                unmapped.join("\n  ")
            );
        }
    }

    info!(
        "Will build {} package(s): {:?}",
        attr_paths.len(),
        attr_paths
    );

    // 5. Build each package
    let mut build_failures: Vec<(String, String)> = Vec::new();
    let mut test_failures: Vec<(String, String)> = Vec::new();
    let mut successful_builds: Vec<String> = Vec::new();
    let mut built_store_paths: Vec<String> = Vec::new();
    // Builds that hit --build-timeout: not the PR's fault (usually a hung
    // remote builder), so they are never reported as a failed review.
    let mut timed_out: Vec<String> = Vec::new();

    for attr in &attr_paths {
        info!("Building {}", attr);
        match build_with_timeout(&worktree_entry_str, attr, None, config.build_timeout).await {
            Err(BuildError::TimedOut(limit)) => {
                warn!("  ✗ {} build timed out after {}", attr, format_limit(limit));
                timed_out.push(attr.clone());
            },
            Ok((true, stdout, _stderr)) => {
                info!("  ✓ {} built successfully", attr);
                successful_builds.push(attr.clone());
                // Collect store paths (nix-build prints one per line)
                for line in stdout.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("/nix/store/") {
                        built_store_paths.push(trimmed.to_owned());
                    }
                }
            },
            Ok((false, _stdout, stderr)) => {
                warn!("  ✗ {} build failed", attr);
                build_failures.push((attr.clone(), stderr));
            },
            Err(BuildError::Failed(e)) => {
                warn!("  ✗ {} build error: {}", attr, e);
                build_failures.push((attr.clone(), format!("{e:#}")));
            },
        }
    }

    // 6. Run passthru.tests for successfully built packages (if --tests)
    // Packages whose passthru.tests were built (passed, failed or timed out).
    let mut tested: Vec<String> = Vec::new();
    let mut tests_timed_out = 0;
    if config.run_tests {
        for attr in &successful_builds {
            // An evaluation error is a failure, not "no tests": a broken
            // `passthru.tests` must not be reported as passing.
            let has_tests = match has_passthru_tests(&worktree_entry_str, attr).await {
                Ok(has_tests) => has_tests,
                Err(e) => {
                    warn!("  ✗ {}: could not evaluate passthru.tests: {:#}", attr, e);
                    test_failures.push((
                        attr.clone(),
                        format!("could not evaluate passthru.tests: {e:#}"),
                    ));
                    continue;
                },
            };

            if !has_tests {
                info!("  - {}: no passthru.tests, skipping", attr);
                continue;
            }

            info!("  Testing {}.passthru.tests", attr);
            tested.push(attr.clone());
            match build_with_timeout(
                &worktree_entry_str,
                attr,
                Some("passthru.tests"),
                config.build_timeout,
            )
            .await
            {
                Err(BuildError::TimedOut(limit)) => {
                    warn!(
                        "  ✗ {}: tests timed out after {}",
                        attr,
                        format_limit(limit)
                    );
                    timed_out.push(format!("{attr}.passthru.tests"));
                    tests_timed_out += 1;
                },
                Ok((true, _stdout, _stderr)) => {
                    info!("  ✓ {}: tests passed", attr);
                },
                Ok((false, _stdout, stderr)) => {
                    warn!("  ✗ {}: tests failed", attr);
                    test_failures.push((attr.clone(), stderr));
                },
                Err(BuildError::Failed(e)) => {
                    warn!("  ✗ {}: test error: {}", attr, e);
                    test_failures.push((attr.clone(), format!("{e:#}")));
                },
            }
        }
    }

    // 6b. Build the packages that consume the PR's packages directly (if
    // --direct-referrers). Pointless when the PR's own packages failed.
    let mut referrers = ReferrersOutcome::default();
    if config.direct_referrers {
        if build_failures.is_empty() {
            referrers = review_direct_referrers(
                config,
                worktree_path,
                &worktree_path.join(referrers_relative),
                &attr_paths,
                &base_sha,
            )
            .await?;
            timed_out.extend(referrers.timed_out.iter().cloned());
        } else {
            info!("Not building direct referrers: the PR's own packages failed to build");
        }
    }

    // 7. Run best-practices agent review (if --best-practices)
    let mut agent_findings: Vec<BestPracticesFinding> = Vec::new();
    if config.best_practices {
        info!(
            "Running best-practices review (agent: {})",
            config.best_practices_agent
        );

        let nix_files_in_pr: Vec<&str> = changed_files
            .iter()
            .filter(|f| f.filename.ends_with(".nix"))
            .map(|f| f.filename.as_str())
            .collect();

        match run_best_practices_review(
            worktree_path,
            &base_sha,
            &nix_files_in_pr,
            &attr_paths,
            &config.best_practices_agent,
            config.best_practices_max_turns,
            config.best_practices_timeout,
        )
        .await
        {
            Ok(BestPracticesResult::Pass) => {
                info!("  ✓ Best-practices review passed");
            },
            Ok(BestPracticesResult::Fail { findings }) => {
                warn!("  ✗ Best-practices review found issues");
                agent_findings = findings;
            },
            Ok(BestPracticesResult::AgentNotAvailable) => {
                anyhow::bail!(
                    "Best-practices agent '{}' is not available on PATH",
                    config.best_practices_agent
                );
            },
            Err(e) => {
                warn!("  ✗ Best-practices review error: {}", e);
                agent_findings.push(BestPracticesFinding {
                    message: format!("Agent error: {e:#}"),
                    file: None,
                    line: None,
                });
            },
        }
    }

    // 8. Report results
    println!();
    println!("═══ Review Results for PR #{} ═══", pr.number);
    println!();

    // Build results
    for attr in &successful_builds {
        println!("  ✓ {attr}: build passed");
    }
    for (attr, err) in &build_failures {
        println!("  ✗ {attr}: build failed");
        let tail: String = err
            .lines()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        println!("    {tail}");
    }

    // Test results
    if config.run_tests {
        if let Some(line) = tests_summary(&tested, test_failures.len() + tests_timed_out) {
            println!("  {line}");
        }
        for (attr, _) in &test_failures {
            println!("  ✗ {attr}: passthru.tests failed");
        }
    }

    // Direct referrer results
    if config.direct_referrers && build_failures.is_empty() {
        println!(
            "  {} direct referrer(s): {} built",
            referrers.selected,
            referrers.built.len()
        );
        for attr in &referrers.broken_on_base {
            println!("  - {attr}: fails on the base branch too (not caused by this PR)");
        }
        for (attr, _) in &referrers.regressions {
            println!("  ✗ {attr}: referrer build failed (builds on the base branch)");
        }
    }

    // Agent review results
    if config.best_practices {
        if agent_findings.is_empty() {
            println!("  ✓ Best-practices review passed");
        } else {
            println!("  ✗ Best-practices review found issues:");
            for finding in &agent_findings {
                match (&finding.file, finding.line) {
                    (Some(f), Some(l)) => println!("    - {f}:{l}: {}", finding.message),
                    (Some(f), None) => println!("    - {f}: {}", finding.message),
                    _ => println!("    - {}", finding.message),
                }
            }
        }
    }

    println!();

    // 8b. Interactive shell (if --interactive)
    if config.interactive && !built_store_paths.is_empty() {
        launch_review_shell(
            worktree_path,
            &built_store_paths,
            &successful_builds,
            pr.number,
        )
        .await?;
    }

    if !timed_out.is_empty() {
        for attr in &timed_out {
            println!("  ✗ {attr}: timed out");
        }
        anyhow::bail!(
            "Review incomplete: {} build(s) hit --build-timeout ({}): {}. No review was posted; \
             check the builders and re-run",
            timed_out.len(),
            config.build_timeout.map_or_else(String::new, format_limit),
            timed_out.join(", ")
        );
    }

    // 9. Post review and merge (or request changes)
    if !build_failures.is_empty() {
        // Build failures are posted immediately as REQUEST_CHANGES — no prompt
        let review_body = format_build_failure_review(&build_failures);

        info!(
            "Posting {} review on PR #{}",
            review_event("REQUEST_CHANGES", own_pr),
            pr.number
        );
        github::create_pull_request_review(
            owner,
            repo,
            config.pr_number,
            &review_body,
            review_event("REQUEST_CHANGES", own_pr),
            token,
        )
        .await?;

        anyhow::bail!("Review failed: {} build failure(s)", build_failures.len(),);
    }

    if !referrers.regressions.is_empty() {
        let review_body = format_referrer_failure_review(&referrers.regressions);
        info!(
            "Posting {} review on PR #{}",
            review_event("REQUEST_CHANGES", own_pr),
            pr.number
        );
        github::create_pull_request_review(
            owner,
            repo,
            config.pr_number,
            &review_body,
            review_event("REQUEST_CHANGES", own_pr),
            token,
        )
        .await?;

        anyhow::bail!(
            "Review failed: {} direct referrer(s) no longer build: {}",
            referrers.regressions.len(),
            referrers
                .regressions
                .iter()
                .map(|(attr, _)| attr.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if !agent_findings.is_empty() {
        // Best-practices failures are posted immediately with inline comments
        let review_body = format_best_practices_review(&agent_findings);
        let inline_comments = findings_to_review_comments(&agent_findings);

        info!(
            "Posting REQUEST_CHANGES review on PR #{} ({} inline comment(s))",
            pr.number,
            inline_comments.len()
        );
        github::create_pull_request_review_with_comments(
            owner,
            repo,
            config.pr_number,
            &review_body,
            review_event("REQUEST_CHANGES", own_pr),
            &inline_comments,
            token,
        )
        .await?;

        anyhow::bail!(
            "Review failed: {} best-practices issue(s)",
            agent_findings.len(),
        );
    }

    if !test_failures.is_empty() {
        let review_body = format_failure_review(&test_failures);

        // Prompt user: post as-is, edit, or skip. Without a terminal (batch
        // runs, services) there is nobody to ask: post it, like build
        // failures, instead of reading an empty answer as "skip".
        let final_body = if std::io::stdin().is_terminal() {
            prompt_failure_review(&review_body)?
        } else {
            info!("stdin is not a terminal; posting the test failure review without prompting");
            Some(review_body)
        };

        if let Some(body) = final_body {
            info!(
                "Posting {} review on PR #{}",
                review_event("REQUEST_CHANGES", own_pr),
                pr.number
            );
            github::create_pull_request_review(
                owner,
                repo,
                config.pr_number,
                &body,
                review_event("REQUEST_CHANGES", own_pr),
                token,
            )
            .await?;
        } else {
            info!("Skipping review post");
        }

        anyhow::bail!("Review failed: {} test failure(s)", test_failures.len(),);
    }

    // All checks passed — approve and merge
    let approve_body = format!(
        "All checks passed.\n\n\
         - {} package(s) built successfully: {}\n\
         {}\
         {}\
         {}\
         \n🤖 Reviewed by ekapkgs-update",
        successful_builds.len(),
        successful_builds.join(", "),
        if config.direct_referrers {
            referrers.approval_lines()
        } else {
            String::new()
        },
        if config.run_tests {
            if tested.is_empty() {
                "- passthru.tests: none\n".to_owned()
            } else {
                format!("- passthru.tests passed: {}\n", tested.join(", "))
            }
        } else {
            String::new()
        },
        if config.best_practices {
            "- best-practices review: passed\n"
        } else {
            ""
        },
    );

    info!(
        "Posting {} review on PR #{}",
        review_event("APPROVE", own_pr),
        pr.number
    );
    github::create_pull_request_review(
        owner,
        repo,
        config.pr_number,
        &approve_body,
        review_event("APPROVE", own_pr),
        token,
    )
    .await?;

    if config.no_merge {
        println!("✓ PR #{} review passed (--no-merge)", pr.number);
    } else if pr.draft {
        println!(
            "✓ PR #{} review passed (draft PR — skipping merge)",
            pr.number
        );
    } else {
        info!(
            "Merging PR #{} (method: {})",
            pr.number, config.merge_method
        );
        github::merge_pull_request(
            owner,
            repo,
            config.pr_number,
            &config.merge_method,
            &pr.head.sha,
            token,
        )
        .await?;
        println!("✓ PR #{} merged successfully", pr.number);
    }

    Ok(())
}

/// What building the PR's direct referrers found.
#[derive(Debug, Default)]
struct ReferrersOutcome {
    /// Number of direct referrers selected.
    selected: usize,
    /// Referrers that built.
    built: Vec<String>,
    /// Referrers that fail with the PR but build on the base branch, with the
    /// build's stderr.
    regressions: Vec<(String, String)>,
    /// Referrers that fail on the base branch too: not the PR's fault.
    broken_on_base: Vec<String>,
    /// Referrer builds that hit `--build-timeout`.
    timed_out: Vec<String>,
}

impl ReferrersOutcome {
    /// The approval's referrer lines.
    fn approval_lines(&self) -> String {
        let mut lines = if self.selected == 0 {
            "- direct referrers: none\n".to_owned()
        } else {
            format!(
                "- {} direct referrer(s) built: {}\n",
                self.built.len(),
                self.built.join(", ")
            )
        };
        if !self.broken_on_base.is_empty() {
            lines.push_str(&format!(
                "- direct referrers failing on the base branch too (not caused by this PR): {}\n",
                self.broken_on_base.join(", ")
            ));
        }
        lines
    }
}

/// The detached worktree a review checks the base commit out in, to tell a
/// referrer the PR broke from one that was already broken.
fn base_worktree_path(worktree_path: &Path) -> PathBuf {
    let mut path = worktree_path.as_os_str().to_owned();
    path.push(".base");
    PathBuf::from(path)
}

/// Realise a derivation (`nix-build <drv>`), limited to `limit`.
async fn build_drv_with_timeout(
    drv_path: &str,
    limit: Option<std::time::Duration>,
) -> Result<(bool, String), BuildError> {
    let mut cmd = Command::new("nix-build");
    cmd.arg(drv_path)
        .arg("--no-out-link")
        .args(crate::commands::update::get_extra_nix_build_args())
        .kill_on_drop(true);
    let build = cmd.output();
    let output = match limit {
        Some(limit) => tokio::time::timeout(limit, build)
            .await
            .map_err(|_| BuildError::TimedOut(limit))?,
        None => build.await,
    }
    .context("run nix-build")
    .map_err(BuildError::Failed)?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

/// Build the direct referrers of `attr_paths` (see
/// [`crate::commands::review_referrers`]). A referrer that fails is built
/// again from the base commit's jobset: only one that builds there counts
/// against the PR.
async fn review_direct_referrers(
    config: &ReviewConfig,
    worktree_path: &Path,
    referrers_entry: &Path,
    attr_paths: &[String],
    base_sha: &str,
) -> anyhow::Result<ReferrersOutcome> {
    use futures::StreamExt;

    use crate::commands::review_referrers::{evaluate_jobs, select_direct_referrers};

    let entry = referrers_entry.to_string_lossy().into_owned();
    info!("Evaluating {} to find direct referrers", entry);
    let jobs = evaluate_jobs(&entry, config.referrers_select.clone())
        .await
        .context("evaluate the package set for direct referrers")?;

    let mut selection = select_direct_referrers(&jobs, attr_paths, &[]);
    if !selection.missing_seeds.is_empty() {
        // Not enumerated (e.g. outside the CI selection): take the derivation
        // from the review's entry point instead.
        let eval_entry = worktree_path.join(&config.file);
        let mut extra = Vec::new();
        for attr in &selection.missing_seeds {
            match crate::nix::instantiate_attr(&eval_entry.to_string_lossy(), attr).await {
                Ok(drv) => extra.push(drv),
                Err(e) => warn!(
                    "Cannot find the derivation of {attr}; its referrers are not built: {e:#}"
                ),
            }
        }
        selection = select_direct_referrers(&jobs, attr_paths, &extra);
    }

    let mut outcome = ReferrersOutcome {
        selected: selection.referrers.len(),
        ..ReferrersOutcome::default()
    };
    info!(
        "Building {} direct referrer(s): {:?}",
        selection.referrers.len(),
        selection
            .referrers
            .iter()
            .map(|r| r.attr.as_str())
            .collect::<Vec<_>>()
    );

    let limit = config.build_timeout;
    let mut results = futures::stream::iter(selection.referrers)
        .map(|referrer| async move {
            let result = build_drv_with_timeout(&referrer.drv_path, limit).await;
            (referrer, result)
        })
        .buffer_unordered(config.referrer_jobs.max(1));

    let mut failed: Vec<(String, String)> = Vec::new();
    while let Some((referrer, result)) = results.next().await {
        match result {
            Ok((true, _)) => {
                info!("  ✓ {} (referrer) built successfully", referrer.attr);
                outcome.built.push(referrer.attr);
            },
            Ok((false, stderr)) => {
                warn!("  ✗ {} (referrer) build failed", referrer.attr);
                failed.push((referrer.attr, stderr));
            },
            Err(BuildError::TimedOut(limit)) => {
                warn!(
                    "  ✗ {} (referrer) build timed out after {}",
                    referrer.attr,
                    format_limit(limit)
                );
                outcome.timed_out.push(referrer.attr);
            },
            Err(BuildError::Failed(e)) => {
                warn!("  ✗ {} (referrer) build error: {:#}", referrer.attr, e);
                failed.push((referrer.attr, format!("{e:#}")));
            },
        }
    }
    outcome.built.sort();
    failed.sort();

    if !failed.is_empty() {
        classify_referrer_failures(
            config,
            worktree_path,
            referrers_entry,
            base_sha,
            failed,
            &mut outcome,
        )
        .await?;
    }
    Ok(outcome)
}

/// Sort failed referrers into regressions and ones already broken on the base
/// commit, by building the base commit's derivation of each.
async fn classify_referrer_failures(
    config: &ReviewConfig,
    worktree_path: &Path,
    referrers_entry: &Path,
    base_sha: &str,
    failed: Vec<(String, String)>,
    outcome: &mut ReferrersOutcome,
) -> anyhow::Result<()> {
    let base_path = base_worktree_path(worktree_path);
    let relative = referrers_entry
        .strip_prefix(worktree_path)
        .context("referrers entry point outside the review worktree")?;
    info!(
        "{} referrer(s) failed; checking them on the base commit {}",
        failed.len(),
        base_sha
    );
    cleanup_worktree(worktree_path, &base_path).await.ok();
    run_git_checked(
        worktree_path,
        &[
            "worktree",
            "add",
            "--force",
            "--detach",
            &base_path.to_string_lossy(),
            base_sha,
        ],
    )
    .await
    .context("create the base worktree")?;

    let result = async {
        let base_entry = base_path.join(relative).to_string_lossy().into_owned();
        let base_jobs = crate::commands::review_referrers::evaluate_jobs(
            &base_entry,
            config.referrers_select.clone(),
        )
        .await
        .context("evaluate the base commit's package set")?;
        let base_drvs: std::collections::HashMap<&str, &str> = base_jobs
            .iter()
            .map(|job| (job.attr.as_str(), job.drv_path.as_str()))
            .collect();
        for (attr, stderr) in failed {
            let Some(drv) = base_drvs.get(attr.as_str()) else {
                info!("  {attr} is not in the base commit's package set: counted as a regression");
                outcome.regressions.push((attr, stderr));
                continue;
            };
            match build_drv_with_timeout(drv, config.build_timeout).await {
                Ok((true, _)) => {
                    warn!("  ✗ {attr} builds on the base commit: regression");
                    outcome.regressions.push((attr, stderr));
                },
                Ok((false, _)) => {
                    info!("  - {attr} fails on the base commit too");
                    outcome.broken_on_base.push(attr);
                },
                Err(BuildError::TimedOut(_)) => {
                    outcome.timed_out.push(format!("{attr} (base commit)"));
                },
                Err(BuildError::Failed(e)) => {
                    return Err(e.context(format!("build {attr} on the base commit")));
                },
            }
        }
        anyhow::Ok(())
    }
    .await;
    cleanup_worktree(worktree_path, &base_path).await.ok();
    result
}

/// Build a review body for direct referrers the PR breaks.
fn format_referrer_failure_review(failures: &[(String, String)]) -> String {
    let mut body = String::from(
        "## ekapkgs-update review: direct referrers fail to build\n\n\
         These packages consume a package this PR changes. They build on the base branch \
         but fail with this PR:\n\n",
    );
    for (attr, stderr) in failures {
        body.push_str(&format!("**{attr}**:\n```\n"));
        body.push_str(&last_n_lines(stderr, 20));
        body.push_str("\n```\n\n");
    }
    body.push_str("---\n🤖 Reviewed by ekapkgs-update\n");
    body
}

/// The review event to post. GitHub rejects `APPROVE` and `REQUEST_CHANGES`
/// on your own PR (422), so those become `COMMENT` there; the outcome (merge
/// or failure) is unchanged.
fn review_event(event: &'static str, own_pr: bool) -> &'static str {
    if own_pr { "COMMENT" } else { event }
}

/// The tests line of the results and of the approval, so a review never claims
/// tests passed that did not exist. `None` when some did not pass
/// (`not_passed`: failed or timed out); those are listed on their own.
fn tests_summary(tested: &[String], not_passed: usize) -> Option<String> {
    if tested.is_empty() {
        return Some("- no passthru.tests to run".to_owned());
    }
    (not_passed == 0).then(|| format!("✓ passthru.tests passed: {}", tested.join(", ")))
}

/// Why a review build produced no result.
enum BuildError {
    /// The build hit the configured limit (nix-build is killed).
    TimedOut(std::time::Duration),
    /// nix-build could not be run.
    Failed(anyhow::Error),
}

/// [`build_nix_expr`] limited to `limit`.
async fn build_with_timeout(
    entry_point: &str,
    attr: &str,
    suffix: Option<&str>,
    limit: Option<std::time::Duration>,
) -> Result<(bool, String, String), BuildError> {
    let build = build_nix_expr(entry_point, attr, suffix);
    let result = match limit {
        Some(limit) => tokio::time::timeout(limit, build)
            .await
            .map_err(|_| BuildError::TimedOut(limit))?,
        None => build.await,
    };
    result.map_err(BuildError::Failed)
}

/// `90` minutes → `"90m"`.
fn format_limit(limit: std::time::Duration) -> String {
    format!("{}m", limit.as_secs() / 60)
}

/// The `--build-timeout` value (minutes, `0` = no limit) as a duration.
#[must_use]
pub fn build_timeout_from_minutes(minutes: u64) -> Option<std::time::Duration> {
    (minutes > 0).then(|| std::time::Duration::from_secs(minutes * 60))
}

/// Build a review body for build failures (last 20 lines per package).
fn format_build_failure_review(build_failures: &[(String, String)]) -> String {
    let mut body = String::from("## ekapkgs-update review: build failed\n\n");

    for (attr, stderr) in build_failures {
        body.push_str(&format!("**{attr}**:\n```\n"));
        let tail: String = last_n_lines(stderr, 20);
        body.push_str(&tail);
        body.push_str("\n```\n\n");
    }

    body.push_str("---\n🤖 Reviewed by ekapkgs-update\n");
    body
}

/// Build a review body for test failures.
fn format_failure_review(test_failures: &[(String, String)]) -> String {
    let mut body = String::from("## ekapkgs-update review: test failures\n\n");

    for (attr, stderr) in test_failures {
        body.push_str(&format!("**{attr}**:\n```\n"));
        body.push_str(&last_n_lines(stderr, 20));
        body.push_str("\n```\n\n");
    }

    body.push_str("---\n🤖 Reviewed by ekapkgs-update\n");
    body
}

/// Build a review body summarizing best-practices findings.
fn format_best_practices_review(findings: &[BestPracticesFinding]) -> String {
    let mut body = String::from("## ekapkgs-update review: best-practices issues\n\n");

    for finding in findings {
        match (&finding.file, finding.line) {
            (Some(f), Some(l)) => body.push_str(&format!("- `{f}:{l}`: {}\n", finding.message)),
            (Some(f), None) => body.push_str(&format!("- `{f}`: {}\n", finding.message)),
            _ => body.push_str(&format!("- {}\n", finding.message)),
        }
    }

    body.push_str("\n---\n🤖 Reviewed by ekapkgs-update\n");
    body
}

/// Convert best-practices findings into GitHub inline review comments.
///
/// Only findings that have both a file path and line number become inline
/// comments. The rest are captured in the review body only.
fn findings_to_review_comments(findings: &[BestPracticesFinding]) -> Vec<github::ReviewComment> {
    findings
        .iter()
        .filter_map(|f| {
            Some(github::ReviewComment {
                path: f.file.clone()?,
                line: f.line?,
                body: f.message.clone(),
            })
        })
        .collect()
}

/// Prompt the user to post, edit, or skip the failure review.
///
/// Returns `Some(body)` if the review should be posted (possibly edited),
/// or `None` if the user chose to skip.
fn prompt_failure_review(review_body: &str) -> anyhow::Result<Option<String>> {
    use std::io::{self, Write};

    println!("--- Proposed PR review ---");
    println!("{review_body}");
    println!("--------------------------");
    println!();
    println!("  [p]ost   - Post this review as REQUEST_CHANGES");
    println!("  [e]dit   - Edit the review message before posting");
    println!("  [s]kip   - Skip posting, just exit with failure");
    println!();
    print!("Action [p/e/s]: ");
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;

    match response.trim().to_lowercase().as_str() {
        "p" | "post" => Ok(Some(review_body.to_owned())),
        "e" | "edit" => {
            let edited = open_in_editor(review_body)?;
            if edited.trim().is_empty() {
                println!("Empty message — skipping review post.");
                Ok(None)
            } else {
                Ok(Some(edited))
            }
        },
        "s" | "skip" | "" => Ok(None),
        other => {
            println!("Unknown option '{other}', skipping review post.");
            Ok(None)
        },
    }
}

/// Open `content` in the user's `$EDITOR` (falling back to `vi`) and return
/// the edited text.
fn open_in_editor(content: &str) -> anyhow::Result<String> {
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_owned());

    // Write content to a temporary file
    let tmp_dir = std::env::temp_dir();
    let tmp_path = tmp_dir.join("ekapkgs-update-review.md");
    std::fs::write(&tmp_path, content)
        .with_context(|| format!("write temp file {}", tmp_path.display()))?;

    // Open editor (blocking — this is intentionally synchronous)
    let status = std::process::Command::new(&editor)
        .arg(&tmp_path)
        .status()
        .with_context(|| format!("launch editor '{editor}'"))?;

    if !status.success() {
        anyhow::bail!("Editor exited with status {status}");
    }

    let edited = std::fs::read_to_string(&tmp_path)
        .with_context(|| format!("read edited file {}", tmp_path.display()))?;

    // Clean up
    let _ = std::fs::remove_file(&tmp_path);

    Ok(edited)
}

// ── Best-practices agent ────────────────────────────────────────────────

/// A single best-practices finding, optionally tied to a file and line.
#[derive(Debug, Clone)]
struct BestPracticesFinding {
    /// The issue description.
    message: String,
    /// File path relative to the repo root (if the agent provided one).
    file: Option<String>,
    /// Line number in the file (if the agent provided one).
    line: Option<u64>,
}

enum BestPracticesResult {
    Pass,
    Fail { findings: Vec<BestPracticesFinding> },
    AgentNotAvailable,
}

/// Invoke an agent CLI (default: `claude`) to perform a best-practices review
/// of the Nix files touched in the PR.
async fn run_best_practices_review(
    worktree_path: &Path,
    base_sha: &str,
    nix_files: &[&str],
    attr_paths: &[String],
    agent_cmd: &str,
    max_turns: u32,
    timeout_secs: u64,
) -> anyhow::Result<BestPracticesResult> {
    // Check agent availability
    match Command::new(agent_cmd).arg("--version").output().await {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            debug!("Best-practices agent found: {}", version.trim());
        },
        _ => return Ok(BestPracticesResult::AgentNotAvailable),
    }

    let prompt = build_best_practices_prompt(worktree_path, base_sha, nix_files, attr_paths).await;

    // The agent reads attacker-controlled PR content, so it gets read-only
    // tools and no permission bypass (in --print mode anything else is
    // denied), and none of our credentials.
    let max_turns_str = max_turns.to_string();
    let mut command = Command::new(agent_cmd);
    command
        .args([
            "--print",
            "--max-turns",
            &max_turns_str,
            "--allowedTools",
            "Read,Grep,Glob",
        ])
        .current_dir(worktree_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    for var in AGENT_SECRET_ENV {
        command.env_remove(var);
    }
    let mut child = command.spawn().context("spawn best-practices agent")?;
    // Kill the agent's process group if this task is aborted mid-run.
    let mut group_guard = crate::commands::run::claude_fix::ProcessGroupGuard::new(&child);

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(prompt.as_bytes())
            .await
            .context("write prompt to agent stdin")?;
        drop(stdin);
    }

    let mut stdout_pipe = child.stdout.take().context("agent stdout")?;
    let mut stderr_pipe = child.stderr.take().context("agent stderr")?;
    let read_output = async {
        use tokio::io::AsyncReadExt;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (r1, r2) = tokio::join!(
            stdout_pipe.read_to_end(&mut out),
            stderr_pipe.read_to_end(&mut err)
        );
        r1.and(r2).map(|_| out)
    };
    let timeout = std::time::Duration::from_secs(timeout_secs);
    let stdout = match tokio::time::timeout(timeout, read_output).await {
        Ok(Ok(out)) => {
            let _ = child.wait().await;
            group_guard.disarm();
            String::from_utf8_lossy(&out).to_string()
        },
        Ok(Err(e)) => {
            crate::commands::run::claude_fix::kill_process_group(&mut child).await;
            group_guard.disarm();
            anyhow::bail!("agent process error: {e}")
        },
        Err(_) => {
            // The agent's own subprocesses share its process group.
            crate::commands::run::claude_fix::kill_process_group(&mut child).await;
            group_guard.disarm();
            anyhow::bail!("best-practices agent timed out after {timeout_secs}s")
        },
    };

    // Parse the agent's output for PASS/FAIL verdict.
    // Convention: the agent should end with a line starting with "VERDICT: PASS"
    // or "VERDICT: FAIL" followed by bullet-point suggestions.
    Ok(parse_best_practices_output(&stdout))
}

/// Credentials removed from the best-practices agent's environment.
const AGENT_SECRET_ENV: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "SOURCEHUT_TOKEN",
    "CACHIX_AUTH_TOKEN",
    "EKAPKGS_GIT_TOKEN",
];

/// Build the prompt for the best-practices review agent.
async fn build_best_practices_prompt(
    worktree_path: &Path,
    base_sha: &str,
    nix_files: &[&str],
    attr_paths: &[String],
) -> String {
    let mut prompt = String::with_capacity(8_000);
    prompt.push_str("# Task: Nix Package Best-Practices Review\n\n");
    prompt.push_str(
        "You are reviewing Nix package files for best-practices compliance. \
         Check each file for common issues and output a verdict.\n\n",
    );

    // Include the project-specific best-practices skill if it exists, taken
    // from the base branch: the PR's own copy is untrusted and could tell the
    // agent to pass anything.
    let skill_spec = format!("{base_sha}:.agents/skills/best-practices/SKILL.md");
    if let Ok(skill_content) = git_stdout(worktree_path, &["show", &skill_spec]).await {
        prompt.push_str("## Project best-practices guidelines\n\n");
        prompt.push_str(
            "The following project-specific guidelines take precedence over \
             the general checks below.\n\n",
        );
        prompt.push_str(&skill_content);
        prompt.push_str("\n\n");
    }

    prompt.push_str("## Packages under review\n\n");
    for attr in attr_paths {
        prompt.push_str(&format!("- `{attr}`\n"));
    }
    prompt.push('\n');

    prompt.push_str("## Changed Nix files\n\n");
    for file in nix_files {
        prompt.push_str(&format!("- `{file}`\n"));

        // Include file content so the agent has full context
        let full_path = worktree_path.join(file);
        if let Ok(content) = tokio::fs::read_to_string(&full_path).await {
            prompt.push_str(&format!("\n```nix\n// {file}\n{content}\n```\n\n"));
        }
    }

    prompt.push_str("## Checks to perform\n\n");
    prompt.push_str(
        "1. **Correct use of build inputs**: Are dependencies in the right list \
                      (`nativeBuildInputs` for build-time, `buildInputs` for runtime)?\n",
    );
    prompt.push_str(
        "2. **License and metadata**: Is `meta.license`, `meta.description`, \
                      and `meta.homepage` set?\n",
    );
    prompt.push_str(
        "3. **No maintainers/teams**: `meta.maintainers` and `meta.teams` must NOT be set. \
                      Flag any package that includes either attribute.\n",
    );
    prompt.push_str("4. **Hash format**: Are hashes in SRI format (`sha256-...`)?\n");
    prompt.push_str(
        "5. **Deprecated patterns**: Does it use deprecated Nix patterns \
                      (e.g., `stdenv.lib` instead of `lib`, `with pkgs;` at top level)?\n",
    );
    prompt
        .push_str("6. **Patch hygiene**: Are patches well-documented with upstream references?\n");
    prompt.push_str(
        "7. **Phase overrides**: Are `postPatch`, `postInstall`, etc. clean and \
                      necessary?\n",
    );
    prompt.push_str(
        "8. **Version string consistency**: Does the version in the expression \
                      match the source URL/tag?\n\n",
    );

    prompt.push_str("## Output format\n\n");
    prompt.push_str(
        "After your analysis, you MUST end your response with exactly one of:\n\n\
         ```\n\
         VERDICT: PASS\n\
         ```\n\n\
         or:\n\n\
         ```\n\
         VERDICT: FAIL\n\
         - file.nix:42: Issue description for a specific line\n\
         - file.nix: Issue description for the whole file\n\
         - Issue description without a file reference\n\
         ```\n\n\
         Each issue on its own line, prefixed with `- `.\n\
         When possible, include `filename:line:` at the start of each issue \
         so the feedback can be attached as an inline comment on the PR.\n\
         Only fail for genuine problems, not stylistic preferences.\n",
    );

    prompt
}

/// Parse the agent's stdout for the VERDICT line.
fn parse_best_practices_output(output: &str) -> BestPracticesResult {
    // Search for the VERDICT line from the end
    let lines: Vec<&str> = output.lines().collect();

    let mut verdict_idx = None;
    for (i, line) in lines.iter().enumerate().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with("VERDICT:") {
            verdict_idx = Some(i);
            break;
        }
    }

    let Some(idx) = verdict_idx else {
        return BestPracticesResult::Fail {
            findings: vec![BestPracticesFinding {
                message: format!(
                    "Agent did not produce a VERDICT line. Raw output (last 500 chars): {}",
                    crate::text::tail(output, 500)
                ),
                file: None,
                line: None,
            }],
        };
    };

    // Only an exact `VERDICT: PASS` passes; `VERDICT: FAIL – would PASS once …`
    // or anything else unrecognized fails.
    let verdict_line = lines[idx].trim();
    if verdict_line == "VERDICT: PASS" {
        return BestPracticesResult::Pass;
    }

    let mut findings: Vec<BestPracticesFinding> = Vec::new();
    if !verdict_line.starts_with("VERDICT: FAIL") {
        findings.push(BestPracticesFinding {
            message: format!("Unrecognized verdict line: {verdict_line}"),
            file: None,
            line: None,
        });
    }

    // First check if there are items on the same line as VERDICT
    if let Some(after_fail) = verdict_line.strip_prefix("VERDICT: FAIL") {
        let trimmed = after_fail.trim();
        if !trimmed.is_empty() {
            findings.push(parse_finding_line(trimmed.trim_start_matches("- ")));
        }
    }
    // Then collect subsequent lines that start with "- "
    for line in &lines[idx + 1..] {
        let trimmed = line.trim();
        if let Some(item) = trimmed.strip_prefix("- ") {
            findings.push(parse_finding_line(item));
        } else if trimmed.starts_with("```") {
            break;
        } else if !trimmed.is_empty() {
            findings.push(parse_finding_line(trimmed));
        }
    }

    if findings.is_empty() {
        findings.push(BestPracticesFinding {
            message: "Best-practices review failed (no specific issues listed)".to_owned(),
            file: None,
            line: None,
        });
    }

    BestPracticesResult::Fail { findings }
}

/// Parse a finding line that may start with `file.nix:line:` or `file.nix:`.
///
/// Accepted formats:
///   - `pkgs/foo/default.nix:42: description` → file + line + message
///   - `pkgs/foo/default.nix: description`     → file + message (no line)
///   - `description`                           → message only
fn parse_finding_line(line: &str) -> BestPracticesFinding {
    // Try "file.nix:line: message"
    if let Some(colon1) = line.find(':') {
        let candidate_file = &line[..colon1];
        if candidate_file.ends_with(".nix") {
            let rest = &line[colon1 + 1..];
            // Try to parse a line number after the first colon
            if let Some(colon2) = rest.find(':') {
                let maybe_line = rest[..colon2].trim();
                if let Ok(line_num) = maybe_line.parse::<u64>() {
                    let message = rest[colon2 + 1..].trim().to_owned();
                    return BestPracticesFinding {
                        message,
                        file: Some(candidate_file.to_owned()),
                        line: Some(line_num),
                    };
                }
            }
            // No line number — just "file.nix: message"
            let message = rest.trim().to_owned();
            return BestPracticesFinding {
                message,
                file: Some(candidate_file.to_owned()),
                line: None,
            };
        }
    }

    BestPracticesFinding {
        message: line.to_owned(),
        file: None,
        line: None,
    }
}

// ── Interactive shell ───────────────────────────────────────────────────

/// Launch an interactive shell with built packages on PATH.
///
/// The shell's `PATH` is prepended with `<store-path>/bin` for each
/// successfully built output, and the working directory is set to the
/// worktree so the user can inspect the source.
async fn launch_review_shell(
    worktree_path: &Path,
    store_paths: &[String],
    built_attrs: &[String],
    pr_number: i64,
) -> anyhow::Result<()> {
    // Build a PATH prefix from store paths that have a bin/ directory
    let mut extra_path_entries: Vec<String> = Vec::new();
    for sp in store_paths {
        let bin_dir = Path::new(sp).join("bin");
        if bin_dir.is_dir() {
            extra_path_entries.push(bin_dir.to_string_lossy().to_string());
        }
    }

    let current_path = std::env::var("PATH").unwrap_or_default();
    let new_path = if extra_path_entries.is_empty() {
        current_path
    } else {
        format!("{}:{current_path}", extra_path_entries.join(":"))
    };

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "bash".to_owned());

    println!("Entering review shell for PR #{pr_number}");
    println!("  Packages: {}", built_attrs.join(", "));
    println!("  Worktree: {}", worktree_path.display());
    if !extra_path_entries.is_empty() {
        println!(
            "  PATH prepended with {} store bin dir(s)",
            extra_path_entries.len()
        );
    }
    println!("  Exit the shell to continue the review; exit non-zero (e.g. `exit 1`) to abort");
    println!("  it without posting a review or merging.");
    println!();

    let status = Command::new(&shell)
        .current_dir(worktree_path)
        .env("PATH", &new_path)
        .env("IN_EKAPKGS_REVIEW", format!("PR-{pr_number}"))
        .env("PS1", format!("(review PR#{pr_number}) \\u@\\h:\\w\\$ "))
        .status()
        .await
        .with_context(|| format!("launch shell '{shell}'"))?;

    if !status.success() {
        anyhow::bail!(
            "Review shell exited with {status}; review aborted (no review posted, not merged)"
        );
    }

    println!();
    println!("Review shell exited, continuing...");
    Ok(())
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// Return the last `n` lines of `text`, preserving original order.
fn last_n_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

async fn run_git_checked(cwd: &Path, args: &[&str]) -> anyhow::Result<()> {
    git_stdout(cwd, args).await.map(|_| ())
}

/// `git fetch <remote> <refspecs>…` (into the refspecs' destinations; never
/// `FETCH_HEAD`, which concurrent fetches overwrite) with `env` (GitHub App
/// credentials, when configured).
async fn git_fetch(
    cwd: &Path,
    env: &[(String, String)],
    remote: &str,
    refspecs: &[&str],
) -> anyhow::Result<()> {
    let refspec_list = refspecs.join(" ");
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd.as_os_str())
        .args(["fetch", "--no-write-fetch-head", remote])
        .args(refspecs)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .await
        .with_context(|| format!("git fetch {remote} {refspec_list}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git fetch {remote} {refspec_list} failed: {stderr}");
    }
    Ok(())
}

/// Run a git command, failing on non-zero exit; returns trimmed stdout.
async fn git_stdout(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd.as_os_str())
        .args(args)
        .output()
        .await
        .with_context(|| format!("git {}", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git {} failed: {}", args.join(" "), stderr);
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_point_in_repo_maps_absolute_paths_into_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("default.nix"), "{}").unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("default.nix"), "{}").unwrap();

        // Absolute path inside the repository → repo-relative.
        assert_eq!(
            entry_point_in_repo(&repo.join("default.nix"), &repo, &repo).unwrap(),
            PathBuf::from("default.nix")
        );
        // Relative to a subdirectory cwd.
        assert_eq!(
            entry_point_in_repo(Path::new("../default.nix"), &repo.join("sub"), &repo).unwrap(),
            PathBuf::from("default.nix")
        );
        // Missing relative path → taken as repo-relative.
        assert_eq!(
            entry_point_in_repo(Path::new("pkgs/top.nix"), &repo, &repo).unwrap(),
            PathBuf::from("pkgs/top.nix")
        );
        // Outside the repository, or absolute and missing → error.
        assert!(entry_point_in_repo(&outside.path().join("default.nix"), &repo, &repo).is_err());
        assert!(entry_point_in_repo(Path::new("/nonexistent/default.nix"), &repo, &repo).is_err());
    }

    #[test]
    fn test_review_event_own_pr_is_comment() {
        for (event, own_pr, expected) in [
            ("APPROVE", false, "APPROVE"),
            ("REQUEST_CHANGES", false, "REQUEST_CHANGES"),
            ("APPROVE", true, "COMMENT"),
            ("REQUEST_CHANGES", true, "COMMENT"),
        ] {
            assert_eq!(
                review_event(event, own_pr),
                expected,
                "{event} own={own_pr}"
            );
        }
    }

    #[test]
    fn test_tests_summary() {
        let foo = ["foo".to_owned()];
        for (tested, failures, expected) in [
            (&[][..], 0, Some("- no passthru.tests to run")),
            (&foo[..], 0, Some("✓ passthru.tests passed: foo")),
            (&foo[..], 1, None),
        ] {
            assert_eq!(
                tests_summary(tested, failures).as_deref(),
                expected,
                "{tested:?} {failures}"
            );
        }
    }

    #[test]
    fn test_review_branch_and_refs_are_private() {
        assert_eq!(review_branch(295), "review/pr-295");
        assert_eq!(
            review_refs(295),
            (
                "refs/ekapkgs-review/pr-295/head".to_owned(),
                "refs/ekapkgs-review/pr-295/base".to_owned()
            )
        );
    }

    #[test]
    fn test_build_timeout_from_minutes() {
        assert_eq!(build_timeout_from_minutes(0), None);
        assert_eq!(
            build_timeout_from_minutes(90),
            Some(std::time::Duration::from_secs(5400))
        );
        assert_eq!(format_limit(std::time::Duration::from_secs(5400)), "90m");
    }

    #[tokio::test]
    async fn test_build_with_timeout_times_out() {
        // A zero limit expires before nix-build can finish.
        let result = build_with_timeout(
            "/nonexistent.nix",
            "x",
            None,
            Some(std::time::Duration::ZERO),
        )
        .await;
        assert!(matches!(result, Err(BuildError::TimedOut(_))));
    }

    #[test]
    fn test_parse_repo_arg_owner_repo() {
        let coords = parse_repo_arg("ekala-project/ekapkgs").unwrap();
        assert_eq!(coords.owner, "ekala-project");
        assert_eq!(coords.repo, "ekapkgs");
    }

    #[test]
    fn test_parse_repo_arg_full_url() {
        let coords = parse_repo_arg("https://github.com/ekala-project/ekapkgs").unwrap();
        assert_eq!(coords.owner, "ekala-project");
        assert_eq!(coords.repo, "ekapkgs");
    }

    #[test]
    fn test_parse_repo_arg_github_url_no_scheme() {
        let coords = parse_repo_arg("github.com/ekala-project/ekapkgs").unwrap();
        assert_eq!(coords.owner, "ekala-project");
        assert_eq!(coords.repo, "ekapkgs");
    }

    #[test]
    fn test_parse_repo_arg_invalid() {
        assert!(parse_repo_arg("just-one-word").is_err());
        assert!(parse_repo_arg("").is_err());
    }

    #[test]
    fn test_attr_paths_from_changed_files_by_name() {
        let files = vec![github::GithubPrFile {
            filename: "pkgs/by-name/he/hello/package.nix".to_owned(),
            status: "modified".to_owned(),
        }];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert_eq!(result, vec!["hello"]);
    }

    #[test]
    fn test_attr_paths_from_changed_files_generic() {
        let files = vec![github::GithubPrFile {
            filename: "pkgs/tools/misc/ripgrep/default.nix".to_owned(),
            status: "modified".to_owned(),
        }];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert_eq!(result, vec!["ripgrep"]);
    }

    #[test]
    fn test_attr_paths_skips_non_nix() {
        let files = vec![github::GithubPrFile {
            filename: "README.md".to_owned(),
            status: "modified".to_owned(),
        }];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert!(result.is_empty());
    }

    #[test]
    fn test_attr_paths_deduplicates() {
        let files = vec![
            github::GithubPrFile {
                filename: "pkgs/tools/misc/hello/default.nix".to_owned(),
                status: "modified".to_owned(),
            },
            github::GithubPrFile {
                filename: "pkgs/tools/misc/hello/update.nix".to_owned(),
                status: "modified".to_owned(),
            },
        ];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert_eq!(result, vec!["hello"]);
    }

    #[test]
    fn test_attr_paths_scoped_dir_produces_bare_name() {
        // Files under <scope>/pkgs/<name>/ produce the bare <name> as a
        // candidate. The scoped resolution (e.g. postgresqlPackages.citus)
        // happens at validation time via find_scoped_attr_path.
        let files = vec![github::GithubPrFile {
            filename: "postgresql/pkgs/citus/default.nix".to_owned(),
            status: "added".to_owned(),
        }];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert_eq!(result, vec!["citus"]);
    }

    #[test]
    fn test_attr_paths_python_dir_produces_bare_name() {
        let files = vec![github::GithubPrFile {
            filename: "python/pkgs/some-lib/default.nix".to_owned(),
            status: "added".to_owned(),
        }];
        let result = attr_paths_from_changed_files(&files, "default.nix");
        assert_eq!(result, vec!["some-lib"]);
    }

    #[test]
    fn scope_dirs_for_root_and_nested_scopes() {
        let files: Vec<github::GithubPrFile> = [
            "postgresql/pkgs/citus/default.nix",
            "pkgs/linux/pkgs/tt-kmd/default.nix",
            "pkgs/linux/pkgs/tt-kmd/fix.patch",
            "pkgs/linux/pkgs/xone/default.nix",
        ]
        .into_iter()
        .map(|f| github::GithubPrFile {
            filename: f.to_owned(),
            status: "modified".to_owned(),
        })
        .collect();
        assert_eq!(scope_dirs_for("citus", &files), vec!["postgresql"]);
        assert_eq!(scope_dirs_for("tt-kmd", &files), vec!["linux"]);
        assert!(scope_dirs_for("hello", &files).is_empty());
    }

    #[test]
    fn scope_candidates_try_dot_pkgs_first() {
        assert_eq!(
            scope_candidates("linux", "tt-kmd"),
            vec!["linux.pkgs.tt-kmd", "linuxPackages.tt-kmd", "linux.tt-kmd"]
        );
        assert_eq!(
            scope_candidates("python", "numpy"),
            vec![
                "python.pkgs.numpy",
                "pythonPackages.numpy",
                "python3Packages.numpy",
                "python.numpy"
            ]
        );
    }

    #[test]
    fn unmapped_files_lists_files_no_built_package_covers() {
        let files: Vec<github::GithubPrFile> = [
            "pkgs/tools/misc/hello/default.nix",
            "pkgs/tools/misc/hello/fix.patch",
            "pkgs/by-name/ri/ripgrep/package.nix",
            ".github/workflows/ci.yml",
            "pkgs/top-level/all-packages.nix",
            "flake.nix",
            "lib/strings.nix",
        ]
        .into_iter()
        .map(|f| github::GithubPrFile {
            filename: f.to_owned(),
            status: "modified".to_owned(),
        })
        .collect();
        // `top-level`, `lib` and `workflows` are candidates that don't resolve.
        let resolved = vec!["hello".to_owned(), "ripgrep".to_owned()];
        assert_eq!(
            unmapped_files(&files, "default.nix", &resolved),
            vec![
                ".github/workflows/ci.yml",
                "pkgs/top-level/all-packages.nix",
                "flake.nix",
                "lib/strings.nix",
            ]
        );
    }

    #[test]
    fn best_practices_verdict_must_be_exact() {
        for (output, pass) in [
            ("ok\nVERDICT: PASS\n", true),
            ("ok\n  VERDICT: PASS  \n", true),
            (
                "VERDICT: FAIL - would PASS once the license is set\n",
                false,
            ),
            ("VERDICT: PASSED?\n", false),
            ("VERDICT: probably PASS\n", false),
        ] {
            let result = parse_best_practices_output(output);
            assert_eq!(
                matches!(result, BestPracticesResult::Pass),
                pass,
                "{output:?}"
            );
        }
    }

    #[test]
    fn test_parse_best_practices_pass() {
        let output = "Looks good!\n\nVERDICT: PASS\n";
        let result = parse_best_practices_output(output);
        assert!(matches!(result, BestPracticesResult::Pass));
    }

    #[test]
    fn test_parse_best_practices_fail() {
        let output = "Issues found.\n\nVERDICT: FAIL\n- Missing meta.license\n- Deprecated stdenv.lib usage\n";
        let result = parse_best_practices_output(output);
        match result {
            BestPracticesResult::Fail { findings } => {
                assert_eq!(findings.len(), 2);
                assert!(findings[0].message.contains("meta.license"));
                assert!(findings[1].message.contains("stdenv.lib"));
            },
            _ => panic!("Expected Fail"),
        }
    }

    #[test]
    fn test_parse_best_practices_fail_with_file_line() {
        let output = "VERDICT: FAIL\n- pkgs/foo/default.nix:42: Missing license\n- pkgs/bar/default.nix: No description\n- General issue\n";
        let result = parse_best_practices_output(output);
        match result {
            BestPracticesResult::Fail { findings } => {
                assert_eq!(findings.len(), 3);
                assert_eq!(findings[0].file.as_deref(), Some("pkgs/foo/default.nix"));
                assert_eq!(findings[0].line, Some(42));
                assert_eq!(findings[0].message, "Missing license");
                assert_eq!(findings[1].file.as_deref(), Some("pkgs/bar/default.nix"));
                assert_eq!(findings[1].line, None);
                assert_eq!(findings[1].message, "No description");
                assert!(findings[2].file.is_none());
                assert!(findings[2].line.is_none());
            },
            _ => panic!("Expected Fail"),
        }
    }

    #[test]
    fn test_parse_best_practices_no_verdict() {
        let output = "Some random agent output with no verdict line";
        let result = parse_best_practices_output(output);
        assert!(matches!(result, BestPracticesResult::Fail { .. }));
    }
}
