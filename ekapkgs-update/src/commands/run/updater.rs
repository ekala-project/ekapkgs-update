use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use super::claude_fix::{ClaudeFixConfig, ClaudeFixResult};
use super::preservation::preserve_failure;
use super::types::{UpdateRequest, UpdateResult};
use crate::commands::pr_enhancements::PrEnhancementsConfig;
use crate::commands::update::errors::UpdateError;
use crate::commands::update::instrumentation::{PhaseHandle, PhaseTracker};
use crate::commands::update::types::UpdatePhase;
use crate::commands::update::{AlreadyAtVersion, UpdateOutcome};
use crate::database::{Database, FailedUpdate};
use crate::git::{PrConfig, cleanup_worktree, create_worktree};
use crate::nix::{eval_nix_expr, normalize_entry_point};
use crate::package::PackageMetadata;
use crate::vcs_sources::{RateLimited, SemverStrategy};

/// Derive the repository root from the Nix evaluation entry point.
///
/// Uses `git rev-parse --show-toplevel` so entry points in a subdirectory
/// (`/repo/ci/packages.nix`) resolve to `/repo`, falling back to the entry
/// point's directory when it is not inside a git repository. The result is
/// canonical.
pub(crate) async fn get_repo_dir_from_entry_point(
    eval_entry_point: &str,
) -> anyhow::Result<PathBuf> {
    let path = std::fs::canonicalize(eval_entry_point)
        .with_context(|| format!("Cannot resolve entry point path: {eval_entry_point}"))?;
    let parent = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot determine repository directory from entry point: {}",
            path.display()
        )
    })?;
    let root = match crate::git::repo_toplevel(parent).await {
        Ok(root) => root,
        Err(e) => {
            debug!("{}: {e:#}; using its directory", path.display());
            parent.to_path_buf()
        },
    };
    Ok(std::fs::canonicalize(&root).unwrap_or(root))
}

/// Express `path` (inside the main checkout) relative to the canonical
/// repository root `repo_dir`, so it can be joined onto a worktree.
///
/// Returns `None` when `path` is not inside the repository, e.g. a package
/// whose `meta.position` points into the Nix store. Joining an absolute path
/// onto the worktree would silently yield the original path and edit files
/// outside the worktree, so callers must not proceed.
pub(crate) fn relative_to_repo(path: &Path, repo_dir: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(repo_dir) {
        return Some(relative.to_path_buf());
    }
    // Paths from Nix evaluation are not canonical when the checkout path
    // contains symlinks; repo_dir always is.
    let canonical = std::fs::canonicalize(path).ok()?;
    canonical.strip_prefix(repo_dir).ok().map(Path::to_path_buf)
}

/// Why an update could not be set up, before the update workflow ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SetupFailure {
    /// The package or configuration is at fault and stays so (its file or
    /// the entry point is outside the repository, its file cannot be
    /// located): recorded as a failed update (`failed`, failure backoff), so
    /// `watch` does not re-dispatch it on every poll.
    Lasting {
        component: &'static str,
        message: String,
    },
    /// The repository is (briefly) unusable: its root cannot be determined
    /// or a worktree cannot be created. Nothing was attempted and the package
    /// is not at fault, so it is reported as [`UpdateResult::Skipped`] and
    /// its `updates` row is left untouched (the next poll / run retries).
    Transient(String),
}

/// The package file `file_location`, relative to the repository root.
pub(super) fn package_file_in_repo(
    file_location: &str,
    repo_dir: &Path,
) -> Result<PathBuf, SetupFailure> {
    relative_to_repo(Path::new(file_location), repo_dir).ok_or_else(|| SetupFailure::Lasting {
        component: "meta.position",
        message: format!(
            "Package file {file_location} is outside repository {}",
            repo_dir.display()
        ),
    })
}

/// The entry point `eval_entry_point`, relative to the repository root.
pub(super) fn entry_point_in_repo(
    eval_entry_point: &str,
    repo_dir: &Path,
) -> Result<PathBuf, SetupFailure> {
    relative_to_repo(Path::new(eval_entry_point), repo_dir).ok_or_else(|| SetupFailure::Lasting {
        component: "entry_point",
        message: format!(
            "Entry point {eval_entry_point} is outside repository {}",
            repo_dir.display()
        ),
    })
}

/// An update that built but rebuilds more than `--max-rebuilds` packages.
/// It is recorded as a failure at its version (failure backoff), not
/// skipped: a skip leaves the package `outdated`, and `watch` would build
/// it again on every poll only to reject it again.
pub(super) fn rebuild_limit_error(rebuild_count: usize, threshold: usize) -> UpdateError {
    UpdateError::InfrastructureError {
        phase: UpdatePhase::PrCreation,
        component: "max-rebuilds".to_owned(),
        details: format!("Rebuild count {rebuild_count} exceeds threshold {threshold}"),
    }
}

/// Database bookkeeping for one update attempt, shared by worktree and
/// branch mode: workflow phase rows (via [`PhaseTracker`]), the package's
/// `updates` row and its failure log.
pub(super) struct Attempt<'a> {
    db: &'a Database,
    session_id: &'a str,
    pub(super) req: &'a UpdateRequest,
    pub(super) tracker: PhaseTracker,
}

impl<'a> Attempt<'a> {
    pub(super) fn new(db: &'a Database, session_id: &'a str, req: &'a UpdateRequest) -> Self {
        let tracker = PhaseTracker::new(db.clone(), session_id, req.repo(), &req.attr_path);
        Self {
            db,
            session_id,
            req,
            tracker,
        }
    }

    /// Build an [`crate::commands::update::UpdateConfig`] for running the
    /// update workflow in place (no commit / PR; handled by the caller).
    pub(super) fn update_config(
        &self,
        run_passthru_tests: bool,
    ) -> crate::commands::update::UpdateConfig {
        crate::commands::update::UpdateConfig {
            commit: false,             // Don't auto-commit in run mode
            create_pr: false,          // PRs / commits are handled by the caller
            upstream: None,            // upstream - not needed in run mode
            fork: "origin".to_owned(), // fork - not used since create_pr is false
            run_passthru_tests,
            src_only: false, // Update all dependencies (not src-only)
            format: false,   // No formatting in run mode (worktree cleanup would lose it)
            // Directory diff is handled separately in run mode using the worktree-aware method.
            pr_enhancements: PrEnhancementsConfig::default(),
            tracker: self.tracker.clone(),
        }
    }

    /// The structured error of the phase that failed, falling back to a
    /// generic infrastructure error when the failure was not tracked.
    pub(super) fn failure(&self, error_message: &str) -> UpdateError {
        self.tracker
            .last_failure()
            .unwrap_or_else(|| UpdateError::InfrastructureError {
                phase: UpdatePhase::Build,
                component: "update".to_owned(),
                details: error_message.to_owned(),
            })
    }

    /// Record a successful update (status `proposed`, backoff reset).
    pub(super) async fn record_success(&self, rebuild_count: Option<usize>) {
        self.record_success_at(rebuild_count, &self.req.new_version)
            .await;
    }

    /// [`Self::record_success`], proposing `version` (an open PR reused for
    /// a newer version than requested proposes that one).
    async fn record_success_at(&self, rebuild_count: Option<usize>, version: &str) {
        if let Err(e) = self
            .db
            .record_successful_update(
                self.req.repo(),
                &self.req.attr_path,
                &self.req.current_version,
                version,
                rebuild_count,
                Some(self.session_id),
            )
            .await
        {
            warn!(
                "{}: Failed to record successful update: {}",
                self.req.attr_path, e
            );
        }
    }

    /// Record an update that built but is not proposed (`reason`: no PR
    /// configuration, PR declined) so the version is held back for a while
    /// instead of being rebuilt on every run or poll, and return the
    /// [`UpdateResult::Skipped`] to report.
    pub(super) async fn record_skipped(&self, reason: String) -> UpdateResult {
        record_skipped(self.db, self.session_id, self.req, &reason).await;
        UpdateResult::Skipped(reason)
    }

    /// A failed update whose target's GitHub release assets were not found
    /// (404 on `releases/download/<tag>/`): the first time at this version it
    /// is held back for a few hours as a skipped update instead of failing
    /// with the 2-day backoff ([`super::release_assets`]). Returns the
    /// [`UpdateResult::Skipped`] to report, or `None` for an ordinary
    /// failure (including a second miss at the same version).
    pub(super) async fn hold_unpublished_assets(&self, error_log: &str) -> Option<UpdateResult> {
        use super::release_assets::{
            ASSETS_REASON, ASSETS_RETRY_HOURS, AssetsDecision, hold_decision, missing_release_asset,
        };
        let (repo, attr_path, version) =
            (self.req.repo(), &self.req.attr_path, &self.req.new_version);
        let url = missing_release_asset(error_log, version)?;
        let previous = self
            .db
            .skipped_hold(repo, attr_path)
            .await
            .unwrap_or_else(|e| {
                warn!("{attr_path}: failed to read skipped update: {e:#}");
                None
            });
        let previous = previous.as_ref().map(|(v, r)| (v.as_str(), r.as_str()));
        if hold_decision(error_log, version, previous) != AssetsDecision::Hold {
            return None;
        }
        let reason = format!("{ASSETS_REASON}: {url}");
        info!(
            "{attr_path}: {reason}; retrying {version} in {ASSETS_RETRY_HOURS}h instead of failing"
        );
        if let Err(e) = self
            .db
            .record_skipped_update_until(
                repo,
                attr_path,
                version,
                &reason,
                Some(self.session_id),
                chrono::Duration::hours(ASSETS_RETRY_HOURS),
            )
            .await
        {
            warn!("{attr_path}: Failed to record skipped update: {e:#}");
        }
        Some(UpdateResult::Skipped(reason))
    }

    /// Record a failed attempt (failure log, `failed` status, backoff) and
    /// return the result to report.
    pub(super) async fn record_failure(
        &self,
        error: &UpdateError,
        error_log: &str,
    ) -> UpdateResult {
        let record = FailedUpdate {
            repo_name: self.req.repo(),
            attr_path: &self.req.attr_path,
            drv_path: self.req.drv_path.as_deref(),
            session_id: Some(self.session_id),
            old_version: Some(&self.req.current_version),
            new_version: Some(&self.req.new_version),
            error_log,
            phase: Some(error.phase().as_str()),
            error_type: Some(error.error_type_name()),
        };
        if let Err(e) = self.db.record_failed_update(&record).await {
            warn!(
                "{}: Failed to record update failure: {}",
                self.req.attr_path, e
            );
        }
        UpdateResult::Failed(error.summary())
    }

    /// Record the outcome of the `pr_creation` phase of a built update.
    ///
    /// A PR is only `proposed` once it exists: on success the update is
    /// recorded together with its PR details. A failed push / PR is recorded
    /// as a failed update (failure backoff, `failed_version`) so the version
    /// is retried instead of staying `proposed` without a PR. Returns the
    /// PR on success, or the [`UpdateResult::Failed`] to report.
    pub(super) async fn record_pr_outcome(
        &self,
        rebuild_count: Option<usize>,
        pr: anyhow::Result<ProposedPr>,
    ) -> Result<ProposedPr, UpdateResult> {
        let attr_path = &self.req.attr_path;
        match pr {
            Ok(pr) => {
                let version = pr.version.as_deref().unwrap_or(&self.req.new_version);
                self.record_success_at(rebuild_count, version).await;
                if let Err(e) = self
                    .db
                    .record_pr_info(self.req.repo(), attr_path, &pr.url, pr.number)
                    .await
                {
                    warn!("{}: Failed to record PR info: {}", attr_path, e);
                }
                Ok(pr)
            },
            Err(e) => {
                let message = format!("{e:#}");
                if is_workflow_scope_rejection(&message) {
                    return Err(self.hold_rejected_push(&message).await);
                }
                if is_push_permission_denial(&message) {
                    return Err(self.hold_denied_push(&message).await);
                }
                warn!("{}: Failed to create PR: {}", attr_path, message);
                let error = self
                    .tracker
                    .last_failure()
                    .filter(|f| f.phase() == UpdatePhase::PrCreation)
                    .unwrap_or_else(|| UpdateError::InfrastructureError {
                        phase: UpdatePhase::PrCreation,
                        component: "pr".to_owned(),
                        details: message.clone(),
                    });
                Err(self.record_failure(&error, &message).await)
            },
        }
    }

    /// A push GitHub refused because the branch would add workflow changes
    /// to the fork ([`is_workflow_scope_rejection`]): the fork's default
    /// branch is behind a base that changed `.github/workflows/`, and the
    /// token may not write workflows. Every update fails the same way until
    /// the fork is synced or the token is granted the `workflow` scope (a
    /// GitHub App: the Workflows permission), so it is a configuration
    /// problem, not the package's: the version is held back for
    /// [`PUSH_REJECTED_RETRY_HOURS`] as a skipped update instead of failing
    /// with the failure backoff. Returns the [`UpdateResult::Skipped`].
    async fn hold_rejected_push(&self, message: &str) -> UpdateResult {
        let (attr_path, version) = (&self.req.attr_path, &self.req.new_version);
        error!(
            "{attr_path}: {PUSH_REJECTED_REASON}; sync the fork's default branch with its \
             upstream, or grant the token the `workflow` scope (GitHub App: Workflows \
             permission). Retrying {version} in {PUSH_REJECTED_RETRY_HOURS}h: {message}"
        );
        if let Err(e) = self
            .db
            .record_skipped_update_until(
                self.req.repo(),
                attr_path,
                version,
                PUSH_REJECTED_REASON,
                Some(self.session_id),
                chrono::Duration::hours(PUSH_REJECTED_RETRY_HOURS),
            )
            .await
        {
            warn!("{attr_path}: Failed to record skipped update: {e:#}");
        }
        UpdateResult::Skipped(PUSH_REJECTED_REASON.to_owned())
    }

    /// A push GitHub refused because the credentials may not push to the
    /// fork at all ([`is_push_permission_denial`]): every update of the repo
    /// fails the same way until the credentials are fixed, so it is not the
    /// package's failure. The version is held back for
    /// [`PUSH_DENIED_RETRY_HOURS`] as a skipped update, and the repo's
    /// pre-flight check is recorded as failed, so watch dispatches no more of
    /// its updates until a check passes again. Returns the
    /// [`UpdateResult::Skipped`].
    async fn hold_denied_push(&self, message: &str) -> UpdateResult {
        let (attr_path, version) = (&self.req.attr_path, &self.req.new_version);
        error!(
            "{attr_path}: {PUSH_DENIED_REASON}; check the push credentials (`ekapkgs-update \
             preflight`). Retrying {version} in {PUSH_DENIED_RETRY_HOURS}h: {message}"
        );
        if let Err(e) = self
            .db
            .record_skipped_update_until(
                self.req.repo(),
                attr_path,
                version,
                PUSH_DENIED_REASON,
                Some(self.session_id),
                chrono::Duration::hours(PUSH_DENIED_RETRY_HOURS),
            )
            .await
        {
            warn!("{attr_path}: Failed to record skipped update: {e:#}");
        }
        let report = crate::commands::preflight::PreflightReport::failed(
            "push",
            format!(
                "push refused while proposing {attr_path} {version}: {}",
                crate::text::head(message, 400)
            ),
        );
        if let Err(e) = report.record(self.db, self.req.repo()).await {
            warn!("{attr_path}: Failed to record the repo's failed push: {e:#}");
        }
        UpdateResult::Skipped(PUSH_DENIED_REASON.to_owned())
    }

    /// The tree already has the requested version (or newer): another
    /// attribute built from the same file was updated first, or the change
    /// landed some other way. Record the package as observed at that version,
    /// which reconciles it to `up_to_date` instead of a failure.
    pub(super) async fn already_at_version(&self, already: &AlreadyAtVersion) -> UpdateResult {
        info!(
            "{}: Already at {} (requested {}), nothing to update",
            self.req.attr_path, already.current, already.target
        );
        if let Err(e) = self
            .db
            .record_no_update(
                self.req.repo(),
                &self.req.attr_path,
                &already.current,
                Some(&already.target),
                None,
            )
            .await
        {
            warn!(
                "{}: Failed to record up-to-date package: {}",
                self.req.attr_path, e
            );
        }
        UpdateResult::Skipped(format!("already at version {}", already.current))
    }

    /// `Skipped` when the workflow was stopped by an upstream API rate limit
    /// ([`RateLimited`]): not the package's fault, so nothing is recorded (no
    /// failure, no backoff, the `updates` row untouched) and the next poll or
    /// run retries it. `None` for any other error.
    pub(super) fn skip_if_rate_limited(&self, error: &anyhow::Error) -> Option<UpdateResult> {
        let platform = RateLimited::platform(error)?;
        warn!(
            "{}: {platform} API rate limited, skipping the update to {} (retried later): {error:#}",
            self.req.attr_path, self.req.new_version
        );
        Some(UpdateResult::Skipped(format!(
            "{platform} API rate limited"
        )))
    }

    /// Fail the attempt before the update workflow ran (e.g. the package's
    /// file could not be located).
    pub(super) async fn fail_setup(
        &self,
        phase: UpdatePhase,
        component: &str,
        error: &anyhow::Error,
    ) -> UpdateResult {
        let message = format!("{error:#}");
        let update_error = UpdateError::InfrastructureError {
            phase,
            component: component.to_owned(),
            details: message.clone(),
        };
        self.tracker.record_failure(update_error.clone()).await;
        self.record_failure(&update_error, &message).await
    }

    /// Report a [`SetupFailure`]: lasting ones are recorded as failed
    /// updates (phase `metadata_extraction`), transient ones are skipped.
    pub(super) async fn setup_failed(&self, failure: &SetupFailure) -> UpdateResult {
        match failure {
            SetupFailure::Lasting { component, message } => {
                warn!("{}: {}", self.req.attr_path, message);
                self.fail_setup(
                    UpdatePhase::MetadataExtraction,
                    component,
                    &anyhow::anyhow!("{message}"),
                )
                .await
            },
            SetupFailure::Transient(reason) => {
                warn!("{}: {}", self.req.attr_path, reason);
                UpdateResult::Skipped(reason.clone())
            },
        }
    }
}

/// Finish an `agent_fix` phase according to the Claude fix outcome.
pub(super) async fn record_agent_fix(handle: PhaseHandle<'_>, result: &ClaudeFixResult) {
    let infra = |details: &str| UpdateError::InfrastructureError {
        phase: UpdatePhase::AgentFix,
        component: "claude".to_owned(),
        details: details.to_owned(),
    };
    match result {
        ClaudeFixResult::Fixed => handle.success().await,
        ClaudeFixResult::StillBroken { stderr } => {
            handle
                .fail(UpdateError::BuildError {
                    phase: UpdatePhase::AgentFix,
                    exit_code: 1,
                    stderr: stderr.clone(),
                    suspected_cause: None,
                })
                .await;
        },
        ClaudeFixResult::ClaudeNotAvailable => handle.skipped().await,
        ClaudeFixResult::TimedOut => handle.fail(infra("fix attempt timed out")).await,
        ClaudeFixResult::InvocationError { message } => handle.fail(infra(message)).await,
    }
}

/// Log a Claude fix outcome that did not fix the build.
pub(super) fn log_unfixed(attr_path: &str, result: &ClaudeFixResult) {
    match result {
        ClaudeFixResult::Fixed => {},
        ClaudeFixResult::StillBroken { stderr } => {
            info!(
                "{}: Claude Code fix did not resolve the build failure, continuing",
                attr_path
            );
            let end = stderr
                .char_indices()
                .nth(500)
                .map_or(stderr.len(), |(i, _)| i);
            debug!("{}: Post-fix build stderr: {}", attr_path, &stderr[..end]);
        },
        ClaudeFixResult::ClaudeNotAvailable => {
            warn!(
                "{}: claude CLI not found on PATH, skipping fix attempt",
                attr_path
            );
        },
        ClaudeFixResult::TimedOut => {
            warn!("{}: Claude Code fix attempt timed out", attr_path);
        },
        ClaudeFixResult::InvocationError { message } => {
            warn!("{}: Claude Code invocation error: {}", attr_path, message);
        },
    }
}

/// Perform a package update in an isolated git worktree.
///
/// Failed attempts are recorded in the database and reported as
/// `Ok(UpdateResult::Failed)`.
pub(super) async fn perform_update(
    db: &Database,
    session_id: &str,
    eval_entry_point: &str,
    req: &UpdateRequest,
    pr_config: Option<&PrConfig>,
    fork: &str,
    run_passthru_tests: bool,
    dry_run: bool,
    pr_enhancements: &PrEnhancementsConfig,
    interactive: bool,
    preserve_failures: bool,
    claude_fix: Option<&ClaudeFixConfig>,
) -> anyhow::Result<UpdateResult> {
    let attr_path = &req.attr_path;
    let current_version = &req.current_version;
    let new_version = &req.new_version;

    // If dry-run mode, report the update without performing it
    if dry_run {
        return Ok(UpdateResult::DryRun {
            current_version: current_version.clone(),
            new_version: new_version.clone(),
        });
    }

    // Derive the repository root from the eval entry point
    let repo_dir = match get_repo_dir_from_entry_point(eval_entry_point).await {
        Ok(dir) => dir,
        Err(e) => {
            let failure =
                SetupFailure::Transient(format!("Repository directory determination failed: {e}"));
            return Ok(Attempt::new(db, session_id, req)
                .setup_failed(&failure)
                .await);
        },
    };

    // Get file location from meta.position (in the main repository)
    let location = match get_package_location(eval_entry_point, attr_path).await {
        Ok(loc) => loc,
        Err(e) => {
            warn!("{}: Failed to get file location: {}", attr_path, e);
            return Ok(Attempt::new(db, session_id, req)
                .fail_setup(UpdatePhase::MetadataExtraction, "meta.position", &e)
                .await);
        },
    };
    let corrected;
    let req = match location.corrected_request(req) {
        Some(c) => {
            corrected = c;
            &corrected
        },
        None => req,
    };
    let current_version = &req.current_version;
    let attempt = Attempt::new(db, session_id, req);
    let file_location = location.file;

    debug!("{}: File location: {}", attr_path, file_location);

    // Both the package file and the entry point are addressed relative to the
    // repository root so they can be found inside the worktree, wherever the
    // entry point lives (e.g. `ci/packages.nix`). A package defined outside
    // the repository is never edited.
    let located = package_file_in_repo(&file_location, &repo_dir).and_then(|file| {
        entry_point_in_repo(eval_entry_point, &repo_dir).map(|entry| (file, entry))
    });
    let (relative_file_location, relative_entry_point) = match located {
        Ok(located) => located,
        Err(failure) => return Ok(attempt.setup_failed(&failure).await),
    };

    // Create a worktree for this update (repo-qualified so the same attr
    // path in two watched repos doesn't share a worktree)
    let worktree_key = super::preservation::repo_scoped_name(req.repo(), attr_path);
    let worktree_path = match create_worktree(&repo_dir, &worktree_key).await {
        Ok(path) => path,
        Err(e) => {
            let failure = SetupFailure::Transient(format!("Worktree creation failed: {e}"));
            return Ok(attempt.setup_failed(&failure).await);
        },
    };

    let worktree_file_path = worktree_path.join(&relative_file_location);
    let worktree_file_str = worktree_file_path.to_string_lossy().to_string();

    // Attempt the update in the worktree.
    // Use the checker's validated new_version as the explicit target so that
    // update_from_file_path does not re-discover with Latest strategy, which
    // could select a version outside the checker's semver constraints.
    let version_config = crate::commands::update::VersionConfig::new(SemverStrategy::Latest)
        .with_explicit_version(Some(new_version.clone()));
    let update_config = attempt.update_config(run_passthru_tests);

    // Resolve the eval entry point inside the worktree so that all nix
    // builds/evaluations use the worktree's (modified) files, not the originals.
    let worktree_entry_point = worktree_path.join(&relative_entry_point);
    let worktree_entry_str = worktree_entry_point.to_string_lossy().to_string();

    let update_result = update_config
        .update_from_file_path(
            worktree_entry_str.clone(),
            attr_path.clone(),
            worktree_file_str,
            version_config,
        )
        .await;

    // Throttled by the upstream API: skipped, not a failure.
    if let Some(skipped) = update_result
        .as_ref()
        .err()
        .and_then(|e| attempt.skip_if_rate_limited(e))
    {
        if let Err(cleanup_err) = cleanup_worktree(&repo_dir, &worktree_path).await {
            warn!(
                "{}: Failed to clean up worktree: {}",
                attr_path, cleanup_err
            );
        }
        return Ok(skipped);
    }

    // A failed update that Claude Code fixes continues like one that built
    // (tests, rebuild limit, interactive confirmation, PR).
    let update_result = 'outcome: {
        match update_result {
            // `AlreadyAtVersion` is not a failure (handled below).
            Err(e) if e.downcast_ref::<AlreadyAtVersion>().is_none() => {
                // Update failed - record the failure log
                let error_message = format!("{e:#}");
                warn!("{}: Update failed: {}", attr_path, error_message);
                if let Some(held) = attempt.hold_unpublished_assets(&error_message).await {
                    if let Err(cleanup_err) = cleanup_worktree(&repo_dir, &worktree_path).await {
                        warn!(
                            "{}: Failed to clean up worktree: {}",
                            attr_path, cleanup_err
                        );
                    }
                    return Ok(held);
                }
                let failure = attempt.failure(&error_message);

                // Attempt Claude Code fix if enabled and error is plausibly fixable
                if let Some(fix_config) = claude_fix {
                    if !super::claude_fix::should_attempt_claude_fix(&error_message) {
                        debug!(
                            "{}: Skipping Claude fix — error is not fixable by editing Nix files",
                            attr_path
                        );
                    } else {
                        // Read the Nix file content for context
                        let nix_file_content = tokio::fs::read_to_string(&worktree_file_path)
                            .await
                            .unwrap_or_default();
                        let relative_path = relative_file_location.to_string_lossy().to_string();

                        let handle = attempt.tracker.start(UpdatePhase::AgentFix).await;
                        let fix_result = super::claude_fix::attempt_claude_fix(
                            &worktree_path,
                            &worktree_entry_str,
                            attr_path,
                            &error_message,
                            Some(&error_message),
                            &relative_path,
                            &nix_file_content,
                            current_version,
                            new_version,
                            fix_config,
                        )
                        .await;
                        record_agent_fix(handle, &fix_result).await;

                        if matches!(fix_result, ClaudeFixResult::Fixed) {
                            info!(
                                "{}: Claude Code fixed the build! Proceeding with update.",
                                attr_path
                            );
                            let test_result = test_after_fix(
                                &attempt,
                                &worktree_entry_str,
                                attr_path,
                                run_passthru_tests,
                            )
                            .await;
                            break 'outcome Ok(UpdateOutcome {
                                removed_patches: Vec::new(),
                                test_result,
                                components: Vec::new(),
                            });
                        }
                        log_unfixed(attr_path, &fix_result);
                    } // else (should_attempt_claude_fix)
                }

                // Preserve failure artifacts if requested
                let artifacts_path = if preserve_failures {
                    let test_output = match &failure {
                        UpdateError::TestError { output, .. } => Some(output.clone()),
                        _ => None,
                    };
                    match preserve_failure(
                        session_id,
                        req.repo(),
                        attr_path,
                        failure.phase(),
                        &repo_dir,
                        &worktree_path,
                        "HEAD",
                        &worktree_entry_point,
                        &failure,
                        Some(error_message.clone()), // Build/update error message
                        test_output,
                    )
                    .await
                    {
                        Ok(artifacts) => {
                            info!("{}: Preserved failure artifacts", attr_path);
                            let path = artifacts.package_dir().to_string_lossy().to_string();
                            if let Err(db_err) = db
                                .set_failed_phase_artifacts(
                                    session_id,
                                    req.repo(),
                                    attr_path,
                                    &path,
                                )
                                .await
                            {
                                warn!(
                                    "{}: Failed to link failure artifacts: {}",
                                    attr_path, db_err
                                );
                            }
                            Some(path)
                        },
                        Err(preserve_err) => {
                            warn!(
                                "{}: Failed to preserve failure artifacts: {}",
                                attr_path, preserve_err
                            );
                            None
                        },
                    }
                } else {
                    None
                };

                // Clean up the worktree unless it was preserved (preservation
                // moves it into the artifacts, or keeps it when only a copy
                // could be made)
                if artifacts_path.is_none() {
                    if let Err(cleanup_err) = cleanup_worktree(&repo_dir, &worktree_path).await {
                        warn!(
                            "{}: Failed to clean up worktree: {}",
                            attr_path, cleanup_err
                        );
                    }
                } else {
                    debug!(
                        "{}: Skipping worktree cleanup (preserved for inspection)",
                        attr_path
                    );
                }

                return Ok(attempt.record_failure(&failure, &error_message).await);
            },
            other => other,
        }
    };

    match update_result {
        Ok(UpdateOutcome {
            removed_patches,
            test_result,
            components,
        }) => {
            // Update succeeded (build passed; tests may or may not have)
            info!("{}: Successfully updated to {}", attr_path, new_version);

            // Log removed patches if any
            if !removed_patches.is_empty() {
                info!(
                    "{}: Removed {} obsolete patch(es): {}",
                    attr_path,
                    removed_patches.len(),
                    removed_patches.join(", ")
                );
            }

            log_components(attr_path, &components);

            let tests_failed = test_result.failed();

            // Analyze rebuild impact if requested
            let rebuild_analysis = if pr_enhancements.analyze_rebuilds {
                match crate::nix::rebuild_count::calculate_rebuild_count(
                    eval_entry_point,
                    &worktree_path,
                )
                .await
                {
                    Ok(analysis) => {
                        info!("{}: {}", attr_path, analysis.summary());

                        // Check if rebuild count exceeds threshold
                        if pr_enhancements.should_skip_for_rebuilds(analysis.rebuild_count) {
                            let threshold = pr_enhancements.max_rebuilds.unwrap_or_default();
                            info!(
                                "{}: Skipping update - rebuild count {} exceeds threshold {}",
                                attr_path, analysis.rebuild_count, threshold
                            );

                            // Clean up the worktree
                            if let Err(e) = cleanup_worktree(&repo_dir, &worktree_path).await {
                                warn!("{}: Failed to clean up worktree: {}", attr_path, e);
                            }

                            let error = rebuild_limit_error(analysis.rebuild_count, threshold);
                            return Ok(attempt.record_failure(&error, &error.details()).await);
                        }

                        Some(analysis)
                    },
                    Err(e) => {
                        warn!("{}: Failed to calculate rebuild count: {}", attr_path, e);
                        None
                    },
                }
            } else {
                None
            };

            let rebuild_count = rebuild_analysis.as_ref().map(|a| a.rebuild_count);

            // Create PR if configured. The update is recorded as successful
            // (`proposed`) only once the PR exists. Without a PR (no PR
            // configuration, or declined interactively) nothing durable is
            // left once the worktree is removed, so the update is reported
            // as skipped and the package stays `outdated`.
            let mut not_proposed = None;
            if let Some(config) = pr_config {
                // In interactive mode, show PR details and prompt for confirmation
                let should_create_pr = if interactive {
                    match prompt_for_pr_confirmation(
                        &worktree_path,
                        attr_path,
                        current_version,
                        new_version,
                        config,
                        fork,
                        rebuild_analysis.as_ref(),
                        pr_enhancements,
                    )
                    .await
                    {
                        Ok(confirmed) => confirmed,
                        Err(e) => {
                            warn!("{}: Failed to prepare PR preview: {}", attr_path, e);
                            false
                        },
                    }
                } else {
                    true
                };

                if should_create_pr {
                    let pr = attempt
                        .tracker
                        .run(
                            UpdatePhase::PrCreation,
                            create_pr_for_update(
                                db,
                                req.repo(),
                                &worktree_path,
                                &worktree_entry_str,
                                attr_path,
                                current_version,
                                new_version,
                                config,
                                fork,
                                rebuild_analysis.as_ref(),
                                pr_enhancements,
                                &test_result,
                                &components,
                            ),
                        )
                        .await;
                    match attempt.record_pr_outcome(rebuild_count, pr).await {
                        Ok(ProposedPr {
                            url: pr_url,
                            number: pr_number,
                            ..
                        }) => {
                            if tests_failed {
                                info!(
                                    "{}: Created draft PR #{} (passthru.tests failed): {}",
                                    attr_path, pr_number, pr_url
                                );
                            } else {
                                info!("{}: Created PR #{}: {}", attr_path, pr_number, pr_url);
                            }
                        },
                        Err(failed) => not_proposed = Some(failed),
                    }
                } else {
                    info!("{}: Skipping PR creation (user declined)", attr_path);
                    not_proposed = Some(
                        attempt
                            .record_skipped(format!("built {new_version}, PR declined"))
                            .await,
                    );
                }
            } else {
                let reason = not_proposed_without_pr_config(attr_path, new_version);
                not_proposed = Some(attempt.record_skipped(reason).await);
            }

            // Clean up the worktree. A PR failure is not preserved: the
            // build succeeded, so there is nothing for a fix to work on.
            if let Err(e) = cleanup_worktree(&repo_dir, &worktree_path).await {
                warn!("{}: Failed to clean up worktree: {}", attr_path, e);
            }

            if let Some(result) = not_proposed {
                return Ok(result);
            }

            Ok(UpdateResult::Updated {
                old_version: current_version.clone(),
                new_version: new_version.clone(),
            })
        },
        Err(e) if e.downcast_ref::<AlreadyAtVersion>().is_some() => {
            if let Err(cleanup_err) = cleanup_worktree(&repo_dir, &worktree_path).await {
                warn!(
                    "{}: Failed to clean up worktree: {}",
                    attr_path, cleanup_err
                );
            }
            let already = e.downcast_ref::<AlreadyAtVersion>().expect("checked");
            Ok(attempt.already_at_version(already).await)
        },
        // Only `AlreadyAtVersion` is left (handled above).
        Err(e) => Err(e),
    }
}

/// `passthru.tests` of an update whose build Claude Code fixed (the update
/// workflow stopped before its own test step). Tracked as the `testing`
/// phase; an evaluation error counts as a failure (a draft PR).
async fn test_after_fix(
    attempt: &Attempt<'_>,
    entry_point: &str,
    attr_path: &str,
    run_passthru_tests: bool,
) -> crate::commands::update::TestResult {
    use crate::commands::update::TestResult;
    if !run_passthru_tests {
        return TestResult::NotRequested;
    }
    let handle = attempt.tracker.start(UpdatePhase::Testing).await;
    let result = crate::commands::update::run_package_tests(entry_point, attr_path, true)
        .await
        .unwrap_or_else(|e| TestResult::Failed(format!("{e:#}")));
    match &result {
        TestResult::Passed => handle.success().await,
        TestResult::Failed(output) => {
            handle
                .fail(UpdateError::TestError {
                    phase: UpdatePhase::Testing,
                    test_name: Some(format!("{attr_path}.passthru.tests")),
                    output: output.clone(),
                    exit_code: 1,
                })
                .await;
        },
        TestResult::NoTests | TestResult::NotRequested => handle.skipped().await,
    }
    result
}

/// Reason of a worktree update that built but cannot be proposed because
/// there is no PR configuration. Not recorded as `proposed`: no PR exists,
/// and the change is gone with the worktree. The package stays `outdated`,
/// and the version is held back ([`record_skipped`]).
pub(super) fn not_proposed_without_pr_config(attr_path: &str, new_version: &str) -> String {
    info!(
        "{}: Built {} but not proposed (no PR configuration)",
        attr_path, new_version
    );
    format!("built {new_version}, not proposed: no PR configuration")
}

/// `skipped_reason` of a version whose push GitHub refused for lack of the
/// `workflow` scope ([`Attempt::hold_rejected_push`]).
const PUSH_REJECTED_REASON: &str = "push rejected: the fork lacks upstream workflow changes and \
                                    the token may not write workflows";

/// How long a version whose push was refused for lack of the `workflow`
/// scope is held back before it is tried again.
const PUSH_REJECTED_RETRY_HOURS: i64 = 6;

/// `skipped_reason` of a version whose push was refused because the
/// credentials may not push to the fork ([`Attempt::hold_denied_push`]).
const PUSH_DENIED_REASON: &str = "push denied: the credentials may not push to the fork";

/// How long a version whose push was denied is held back. Short: watch
/// re-checks the repo before every poll cycle and resumes once the
/// credentials work.
const PUSH_DENIED_RETRY_HOURS: i64 = 1;

/// Whether a failed push / PR `message` is a push refused for lack of
/// permission or credentials (`remote: Permission to o/r.git denied to u.`,
/// `The requested URL returned error: 403`, `Authentication failed`, no
/// credentials at all), as opposed to a push the remote rejected for its
/// content (protected branch, workflow scope).
fn is_push_permission_denial(message: &str) -> bool {
    message.contains("Failed to push branch")
        && [
            "Permission to",
            "The requested URL returned error: 403",
            "The requested URL returned error: 401",
            "Authentication failed",
            "could not read Username",
            "Invalid username or token",
        ]
        .iter()
        .any(|needle| message.contains(needle))
}

/// Whether a failed push / PR `message` is GitHub refusing a branch that
/// creates or updates a workflow file with a token lacking the `workflow`
/// scope (`refusing to allow a Personal Access Token to create or update
/// workflow `.github/workflows/nix.yml` without `workflow` scope`, or an
/// OAuth / GitHub App variant).
fn is_workflow_scope_rejection(message: &str) -> bool {
    message.contains("refusing to allow") && message.contains("to create or update workflow")
}

/// Record that `req` built but was not proposed (`reason`), holding the
/// version back ([`Database::record_skipped_update`]).
pub(super) async fn record_skipped(
    db: &Database,
    session_id: &str,
    req: &UpdateRequest,
    reason: &str,
) {
    if let Err(e) = db
        .record_skipped_update(
            req.repo(),
            &req.attr_path,
            &req.new_version,
            reason,
            Some(session_id),
        )
        .await
    {
        warn!("{}: Failed to record skipped update: {e:#}", req.attr_path);
    }
}

/// Do additional processing depending on the result of the update
pub(super) fn handle_result(result: anyhow::Result<UpdateResult>, attr_path: &str) {
    match result {
        Ok(UpdateResult::Updated {
            old_version,
            new_version,
        }) => {
            info!(
                "{}: Updated from {} to {}",
                attr_path, old_version, new_version
            );
        },
        Ok(UpdateResult::Skipped(reason)) => {
            debug!("{}: Skipped - {}", attr_path, reason);
        },
        Ok(UpdateResult::Failed(reason)) => {
            info!("{}: Failed - {}", attr_path, reason);
        },
        Ok(UpdateResult::DryRun {
            current_version,
            new_version,
        }) => {
            info!(
                "{}: Would update {} -> {}",
                attr_path, current_version, new_version
            );
        },
        Err(e) => {
            warn!("{}: Failed to check for updates: {}", attr_path, e);
        },
    }
}

/// Log the components bumped along with `attr_path`.
fn log_components(attr_path: &str, components: &[crate::commands::update::ComponentUpdate]) {
    for component in components {
        info!("{}: Updated bundled {}", attr_path, component);
    }
}

/// Snapshot the working tree before a branch-mode update.
///
/// A failure here (e.g. `git status` failing while another process holds
/// `index.lock`) is a repository-level setup failure, the branch-mode
/// counterpart of worktree mode's "Worktree creation failed": nothing has
/// been attempted or touched yet and the package is not at fault. So it is
/// reported as [`UpdateResult::Skipped`] (session `skipped` counter, warning
/// logged) without `record_failed_update`: a per-package failure backoff
/// would park the version for 2 days, in watch for every package dispatched
/// while the repository was briefly locked. Leaving the `updates` row as is
/// means watch retries on its next poll and `run` on its next pass, bounded
/// by their own cadence rather than looping. (Previously this was an `Err`,
/// which `run_service` counted as failed without recording anything.)
async fn take_snapshot(
    attr_path: &str,
    pkg_dir: &str,
) -> Result<super::branch_git::DirtySnapshot, UpdateResult> {
    super::branch_git::DirtySnapshot::take(Path::new(pkg_dir))
        .await
        .map_err(|e| {
            warn!("{}: Failed to snapshot working tree: {:#}", attr_path, e);
            UpdateResult::Skipped(format!("Working tree snapshot failed: {e:#}"))
        })
}

/// Stage and commit a branch-mode update. Must be called with the git mutex
/// held. Only the update's own paths are committed, so changes the user had
/// staged before stay staged and out of the commit.
///
/// Nothing to commit is an error, not a no-op. The update workflow reported
/// that it rewrote the package to the new version, so staging nothing means
/// the change was lost (e.g. `git add` failed, or the rewrite landed in an
/// ignored file). Recording that as `proposed` would claim an update that
/// does not exist on the branch, so it is reported as a failed commit.
///
/// If staging or the commit fails (`git add` error, pre-commit hook, missing
/// identity, nothing staged), every path the update dirtied is reverted, index
/// included, so that its edits are not swept into the next update's commit.
async fn commit_or_revert(
    snapshot: &super::branch_git::DirtySnapshot,
    attr_path: &str,
    pkg_dir: &str,
    commit_msg: &str,
) -> anyhow::Result<()> {
    // A partial index must never be committed: without the version bump the
    // commit would claim an update it doesn't contain, and the rest would be
    // left dirty for the next update to ignore.
    let committed = match snapshot.stage(attr_path, pkg_dir).await {
        Ok(paths) => {
            match super::branch_git::commit_paths(snapshot.root(), &paths, commit_msg).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(anyhow::anyhow!(
                    "git commit failed: nothing staged to commit"
                )),
                Err(e) => Err(e.context("git commit failed")),
            }
        },
        Err(e) => Err(e),
    };
    if let Err(e) = committed {
        info!(
            "{}: Reverting {} after failed commit...",
            attr_path, pkg_dir
        );
        snapshot.revert(attr_path, pkg_dir).await;
        return Err(e);
    }
    Ok(())
}

/// Commit a successful branch-mode update under the git mutex and record
/// the outcome: `proposed` on success, a `pr_creation` failure otherwise.
async fn commit_direct_update(
    attempt: &Attempt<'_>,
    snapshot: &super::branch_git::DirtySnapshot,
    git_mutex: &Mutex<()>,
    pkg_dir: &str,
    commit_msg: &str,
    interactive: bool,
) -> UpdateResult {
    let attr_path = &attempt.req.attr_path;
    // `--interactive`: like the PR preview in worktree mode, the commit is
    // shown and confirmed first. Declined, the update is reverted and held
    // back like an unproposed worktree update.
    if interactive {
        let confirmed = match confirm_direct_commit(snapshot, pkg_dir, commit_msg).await {
            Ok(confirmed) => confirmed,
            Err(e) => {
                warn!("{}: Commit confirmation failed: {e:#}", attr_path);
                false
            },
        };
        if !confirmed {
            info!("{}: Not committing (user declined); reverting", attr_path);
            {
                let _lock = git_mutex.lock().await;
                snapshot.revert(attr_path, pkg_dir).await;
            }
            return attempt
                .record_skipped(format!(
                    "built {}, commit declined",
                    attempt.req.new_version
                ))
                .await;
        }
    }
    // Serialize git operations under the mutex to prevent concurrent
    // commits from staging each other's changes
    let committed = {
        let _lock = git_mutex.lock().await;
        attempt
            .tracker
            .run(
                UpdatePhase::PrCreation,
                commit_or_revert(snapshot, attr_path, pkg_dir, commit_msg),
            )
            .await
    };

    match committed {
        Ok(()) => {
            info!("{}: Committed: {}", attr_path, commit_msg);
            attempt.record_success(None).await;
            UpdateResult::Updated {
                old_version: attempt.req.current_version.clone(),
                new_version: attempt.req.new_version.clone(),
            }
        },
        Err(e) => {
            let error_message = format!("{e:#}");
            warn!("{}: {}", attr_path, error_message);
            let failure = attempt.failure(&error_message);
            attempt.record_failure(&failure, &error_message).await
        },
    }
}

/// Show a branch-mode update's commit (message, changed paths, diff stat)
/// and ask whether to make it (`--interactive`).
async fn confirm_direct_commit(
    snapshot: &super::branch_git::DirtySnapshot,
    pkg_dir: &str,
    commit_msg: &str,
) -> anyhow::Result<bool> {
    let mut paths = snapshot.introduced_paths().await?;
    paths.sort();
    let stat = tokio::process::Command::new("git")
        .args(["diff", "--stat", "HEAD", "--"])
        .args(&paths)
        .current_dir(snapshot.root())
        .output()
        .await?;
    println!("\n{}", "=".repeat(80));
    println!("COMMIT PREVIEW (package directory: {pkg_dir})");
    println!("{}", "=".repeat(80));
    println!("\n{commit_msg}");
    println!("\n--- Changed paths ---");
    for path in &paths {
        println!("{path}");
    }
    if stat.status.success() && !stat.stdout.is_empty() {
        println!("\n--- Diff ---");
        println!("{}", String::from_utf8_lossy(&stat.stdout).trim_end());
    }
    println!("{}", "=".repeat(80));
    confirm("Commit this update?")
}

/// Perform a package update directly in the working tree (no worktree isolation).
/// Used in commit mode where changes are committed directly to the repo.
/// On failure, reverts every path the update dirtied (see `branch_git`),
/// after preserving them when `preserve_failures` is set.
pub(super) async fn perform_direct_update(
    db: &Database,
    session_id: &str,
    eval_entry_point: &str,
    req: &UpdateRequest,
    run_passthru_tests: bool,
    git_mutex: Arc<Mutex<()>>,
    claude_fix: Option<&ClaudeFixConfig>,
    preserve_failures: bool,
    interactive: bool,
    pending_undo: &super::branch_git::PendingUndo,
) -> anyhow::Result<UpdateResult> {
    let attr_path = &req.attr_path;
    let new_version = &req.new_version;

    // The update edits the shared working tree in place: nothing may sync
    // or index the checkout until it is committed or reverted.
    let repo_dir = get_repo_dir_from_entry_point(eval_entry_point).await.ok();
    let checkout_lock = repo_dir.as_deref().map(crate::git::checkout_lock);
    let _checkout = match &checkout_lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    // Get file location from meta.position
    let location = match get_package_location(eval_entry_point, attr_path).await {
        Ok(loc) => loc,
        Err(e) => {
            warn!("{}: Failed to get file location: {}", attr_path, e);
            return Ok(Attempt::new(db, session_id, req)
                .fail_setup(UpdatePhase::MetadataExtraction, "meta.position", &e)
                .await);
        },
    };
    let corrected;
    let req = match location.corrected_request(req) {
        Some(c) => {
            corrected = c;
            &corrected
        },
        None => req,
    };
    let current_version = &req.current_version;
    let attempt = Attempt::new(db, session_id, req);
    let file_location = location.file;

    debug!("{}: File location: {}", attr_path, file_location);

    // A package defined outside the repository (`meta.position` in the Nix
    // store, another checkout) is never edited, and that lasts: record it
    // like worktree mode does rather than skip it on every run.
    if let Some(repo_dir) = &repo_dir {
        if let Err(failure) = package_file_in_repo(&file_location, repo_dir) {
            return Ok(attempt.setup_failed(&failure).await);
        }
    }

    // Determine the package directory for git operations
    let pkg_dir = std::path::Path::new(&file_location)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| file_location.clone());

    // Snapshot dirty paths so that edits outside pkg_dir (e.g. new dependency
    // packages created by a Claude fix) are committed or reverted with this update.
    let snapshot = {
        let _lock = git_mutex.lock().await;
        match take_snapshot(attr_path, &pkg_dir).await {
            Ok(snapshot) => snapshot,
            Err(skipped) => return Ok(skipped),
        }
    };
    // Reverted by the caller if this task is aborted before it returns.
    pending_undo.arm_single(&snapshot, attr_path, &pkg_dir);

    // Perform the update directly in the working tree (commit handled separately under mutex).
    // Use the checker's validated new_version as the explicit target so that
    // update_from_file_path does not re-discover with Latest strategy, which
    // could select a version outside the checker's semver constraints.
    let version_config = crate::commands::update::VersionConfig::new(SemverStrategy::Latest)
        .with_explicit_version(Some(new_version.clone()));
    let update_config = attempt.update_config(run_passthru_tests);

    let update_result = update_config
        .update_from_file_path(
            eval_entry_point.to_owned(),
            attr_path.clone(),
            file_location.clone(),
            version_config,
        )
        .await;

    let commit_msg = crate::git::update_title(attr_path, current_version, new_version);

    match update_result {
        Ok(UpdateOutcome {
            removed_patches,
            test_result,
            components,
        }) => {
            // In branch mode, test failures should fail the update so the
            // changes are reverted and recorded for an agent to fix later.
            if let crate::commands::update::TestResult::Failed(ref stderr) = test_result {
                warn!("{}: passthru.tests failed after update", attr_path);

                // Record as a test failure (distinct from build failure)
                let error_message =
                    format!("passthru.tests failed after update to {new_version}:\n{stderr}");
                let failure = attempt.failure(&error_message);

                // Revert changes under the mutex
                {
                    let _lock = git_mutex.lock().await;
                    if preserve_failures {
                        preserve_direct_failure(
                            &attempt,
                            &snapshot,
                            eval_entry_point,
                            &failure,
                            &error_message,
                        )
                        .await;
                    }
                    info!("{}: Reverting {}...", attr_path, pkg_dir);
                    snapshot.revert(attr_path, &pkg_dir).await;
                }

                return Ok(attempt.record_failure(&failure, &error_message).await);
            }

            info!("{}: Successfully updated to {}", attr_path, new_version);

            if !removed_patches.is_empty() {
                info!(
                    "{}: Removed {} obsolete patch(es): {}",
                    attr_path,
                    removed_patches.len(),
                    removed_patches.join(", ")
                );
            }

            log_components(attr_path, &components);
            let commit_msg = format!(
                "{commit_msg}{}",
                crate::commands::update::components_commit_lines(&components)
            );
            Ok(commit_direct_update(
                &attempt,
                &snapshot,
                &git_mutex,
                &pkg_dir,
                &commit_msg,
                interactive,
            )
            .await)
        },
        Err(e) if e.downcast_ref::<AlreadyAtVersion>().is_some() => {
            // Nothing was edited; the snapshot has nothing of ours to revert.
            let already = e.downcast_ref::<AlreadyAtVersion>().expect("checked");
            Ok(attempt.already_at_version(already).await)
        },
        Err(e) if RateLimited::platform(&e).is_some() => {
            // Throttled by the upstream API: skipped, not a failure. Revert
            // whatever the workflow edited before it was stopped.
            {
                let _lock = git_mutex.lock().await;
                snapshot.revert(attr_path, &pkg_dir).await;
            }
            Ok(attempt.skip_if_rate_limited(&e).expect("checked"))
        },
        Err(e) => {
            let error_message = format!("{e:#}");
            warn!("{}: Update failed: {}", attr_path, error_message);
            if let Some(held) = attempt.hold_unpublished_assets(&error_message).await {
                let _lock = git_mutex.lock().await;
                snapshot.revert(attr_path, &pkg_dir).await;
                return Ok(held);
            }
            let failure = attempt.failure(&error_message);

            // Attempt Claude Code fix if enabled (files are still dirty)
            if let Some(fix_config) = claude_fix {
                if !super::claude_fix::should_attempt_claude_fix(&error_message) {
                    debug!(
                        "{}: Skipping Claude fix — error is not fixable by editing Nix files",
                        attr_path
                    );
                } else {
                    let nix_file_content = tokio::fs::read_to_string(&file_location)
                        .await
                        .unwrap_or_default();

                    // In branch mode the checkout is the "worktree": claude
                    // works from its root, like in a worktree, with the
                    // package file relative to it.
                    let package_dir = Path::new(&file_location).parent().unwrap_or(Path::new("."));
                    let claude_dir = repo_dir.as_deref().unwrap_or(package_dir);
                    let relative_file = relative_to_repo(Path::new(&file_location), claude_dir)
                        .map_or_else(
                            || file_location.clone(),
                            |p| p.to_string_lossy().into_owned(),
                        );

                    let handle = attempt.tracker.start(UpdatePhase::AgentFix).await;
                    let fix_result = super::claude_fix::attempt_claude_fix(
                        claude_dir,
                        eval_entry_point,
                        attr_path,
                        &error_message,
                        Some(&error_message),
                        &relative_file,
                        &nix_file_content,
                        current_version,
                        new_version,
                        fix_config,
                    )
                    .await;
                    record_agent_fix(handle, &fix_result).await;

                    if matches!(fix_result, ClaudeFixResult::Fixed) {
                        info!("{}: Claude Code fixed the build!", attr_path);
                        // Branch mode fails an update whose tests fail (see
                        // above), fixed or not.
                        if let crate::commands::update::TestResult::Failed(stderr) = test_after_fix(
                            &attempt,
                            eval_entry_point,
                            attr_path,
                            run_passthru_tests,
                        )
                        .await
                        {
                            let error_message = format!(
                                "passthru.tests failed after the fixed update to \
                                 {new_version}:\n{stderr}"
                            );
                            let failure = attempt.failure(&error_message);
                            {
                                let _lock = git_mutex.lock().await;
                                if preserve_failures {
                                    preserve_direct_failure(
                                        &attempt,
                                        &snapshot,
                                        eval_entry_point,
                                        &failure,
                                        &error_message,
                                    )
                                    .await;
                                }
                                info!("{}: Reverting {}...", attr_path, pkg_dir);
                                snapshot.revert(attr_path, &pkg_dir).await;
                            }
                            return Ok(attempt.record_failure(&failure, &error_message).await);
                        }

                        return Ok(commit_direct_update(
                            &attempt,
                            &snapshot,
                            &git_mutex,
                            &pkg_dir,
                            &commit_msg,
                            interactive,
                        )
                        .await);
                    }

                    log_unfixed(attr_path, &fix_result);
                } // else (should_attempt_claude_fix)
            }

            // Revert everything this update touched under the mutex
            {
                let _lock = git_mutex.lock().await;
                if preserve_failures {
                    preserve_direct_failure(
                        &attempt,
                        &snapshot,
                        eval_entry_point,
                        &failure,
                        &error_message,
                    )
                    .await;
                }
                info!("{}: Reverting {}...", attr_path, pkg_dir);
                snapshot.revert(attr_path, &pkg_dir).await;
            }

            Ok(attempt.record_failure(&failure, &error_message).await)
        },
    }
}

/// Preserve the changes of a failed branch-mode update (`--preserve-failures`)
/// like a worktree-mode failure's, before they are reverted. Must be called
/// with the git mutex held. Failures are only logged.
async fn preserve_direct_failure(
    attempt: &Attempt<'_>,
    snapshot: &super::branch_git::DirtySnapshot,
    eval_entry_point: &str,
    failure: &UpdateError,
    error_message: &str,
) {
    let ctx = super::preservation::FailureContext {
        session_id: attempt.session_id,
        repo_name: attempt.req.repo(),
        attr_path: &attempt.req.attr_path,
        eval_entry_point,
        error: failure,
        error_log: error_message,
    };
    super::preservation::preserve_branch_failure(
        super::preservation::FailureArtifacts::failed_root(),
        attempt.db,
        &ctx,
        super::preservation::BranchChanges::Single(snapshot),
    )
    .await;
}

/// Get the file location for a package from meta.position
pub(super) async fn get_file_location(
    eval_entry_point: &str,
    attr_path: &str,
) -> anyhow::Result<String> {
    Ok(get_package_location(eval_entry_point, attr_path)
        .await?
        .file)
}

/// The package's file (`meta.position`) and the version its tree evaluates to.
async fn get_package_location(
    eval_entry_point: &str,
    attr_path: &str,
) -> anyhow::Result<PackageLocation> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    // One evaluation for both: the package file and the version the tree
    // has now (which may be newer than the indexed one, e.g. after a merge).
    let expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; p = pkgs.{attr_path}; \
         v = builtins.tryEval (toString (p.version or \"\")); \
         in p.meta.position + \"\\n\" + (if v.success then v.value else \"\")"
    );
    PackageLocation::parse(&eval_nix_expr(&expr).await?)
}

/// Where a package is defined and the version its tree evaluates to.
#[derive(Debug, PartialEq, Eq)]
struct PackageLocation {
    /// File from `meta.position` (without the line number).
    file: String,
    /// The evaluated `version`, when it has one.
    version: Option<String>,
}

impl PackageLocation {
    /// Parse `"<file>:<line>\n<version>"`.
    fn parse(output: &str) -> anyhow::Result<Self> {
        let (position, version) = output.split_once('\n').unwrap_or((output, ""));
        let position = position.trim();
        if position.is_empty() {
            anyhow::bail!("Empty position returned from meta.position");
        }
        let (file, _line) = position
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("Unexpected position format: {position}"))?;
        let version = version.trim();
        Ok(Self {
            file: file.to_owned(),
            version: (!version.is_empty()).then(|| version.to_owned()),
        })
    }

    /// The request with its `current_version` replaced by the tree's, when
    /// they differ. Requests carry the version from the index (or checker),
    /// which can be stale: after a proposal was merged, the next update starts
    /// from the merged version, and titles, commits and records must say so.
    fn corrected_request(&self, req: &UpdateRequest) -> Option<UpdateRequest> {
        let version = self.version.as_ref()?;
        if *version == req.current_version {
            return None;
        }
        info!(
            "{}: tree is at {} (requested update from {})",
            req.attr_path, version, req.current_version
        );
        Some(UpdateRequest {
            current_version: version.clone(),
            ..req.clone()
        })
    }
}

/// `## Rebuild Impact` PR body section (with its leading blank lines).
pub(super) fn rebuild_impact_section(
    analysis: &crate::nix::rebuild_count::RebuildAnalysis,
) -> String {
    let mut body = String::new();
    body.push_str("\n\n## Rebuild Impact\n\n");
    body.push_str(&format!(
        "- **Packages affected:** {}\n",
        analysis.rebuild_count
    ));
    body.push_str(&format!(
        "- **Impact:** {:.1}% of {} total packages\n",
        analysis.rebuild_percentage(),
        analysis.total_packages
    ));

    if !analysis.new_packages.is_empty() {
        body.push_str(&format!(
            "- **New packages:** {}\n",
            analysis.new_packages.len()
        ));
    }

    if !analysis.removed_packages.is_empty() {
        body.push_str(&format!(
            "- **Removed packages:** {}\n",
            analysis.removed_packages.len()
        ));
    }

    // List affected packages if the count is reasonable
    if analysis.rebuild_count > 0 && analysis.rebuild_count <= 20 {
        body.push_str("\n### Affected packages:\n");
        for pkg in &analysis.rebuilt_packages {
            body.push_str(&format!("- `{pkg}`\n"));
        }
    } else if analysis.rebuild_count > 20 {
        body.push_str(&format!(
            "\n<details>\n<summary>Show all {} affected packages</summary>\n\n",
            analysis.rebuild_count
        ));
        for pkg in &analysis.rebuilt_packages {
            body.push_str(&format!("- `{pkg}`\n"));
        }
        body.push_str("\n</details>\n");
    }
    body
}

/// `## Tests` PR body section (empty when tests were not run) and whether
/// the PR should be a draft (tests failed).
pub(super) fn test_section(test_result: &crate::commands::update::TestResult) -> (String, bool) {
    let mut body = String::new();
    let draft = match test_result {
        crate::commands::update::TestResult::Passed => {
            body.push_str("\n\n## Tests\n\n✅ `passthru.tests` passed");
            false
        },
        crate::commands::update::TestResult::Failed(stderr) => {
            body.push_str("\n\n## Tests\n\n❌ `passthru.tests` **failed**\n\n");
            body.push_str(
                "This PR is opened as a draft because the package's passthru.tests did not pass \
                 after the update.\n\n",
            );
            // Truncate very long output
            let truncated = if stderr.len() > 4000 {
                format!("{}...\n\n(truncated)", crate::text::head(stderr, 4000))
            } else {
                stderr.clone()
            };
            body.push_str(&format!(
                "<details>\n<summary>Test output</summary>\n\n```\n{truncated}\n```\n\n</details>"
            ));
            true
        },
        _ => false,
    };
    (body, draft)
}

/// A PR proposing an update.
#[derive(Debug, Clone)]
pub(super) struct ProposedPr {
    pub(super) url: String,
    pub(super) number: i64,
    /// The version the PR proposes, when it is not the requested one (an
    /// open PR for a newer version was reused).
    pub(super) version: Option<String>,
}

impl From<(String, i64)> for ProposedPr {
    fn from((url, number): (String, i64)) -> Self {
        Self {
            url,
            number,
            version: None,
        }
    }
}

/// Create a pull request for a successful update
///
/// `eval_entry_point` is the worktree's entry point (the updated tree).
/// Returns the PR; recording it is up to the caller.
async fn create_pr_for_update(
    db: &Database,
    repo_name: &str,
    worktree_path: &Path,
    worktree_entry_point: &str,
    attr_path: &str,
    old_version: &str,
    new_version: &str,
    config: &PrConfig,
    fork: &str,
    rebuild_analysis: Option<&crate::nix::rebuild_count::RebuildAnalysis>,
    pr_enhancements: &PrEnhancementsConfig,
    test_result: &crate::commands::update::TestResult,
    components: &[crate::commands::update::ComponentUpdate],
) -> anyhow::Result<ProposedPr> {
    let github_token = crate::github::auth::token_for(&config.owner, &config.repo).await?;

    // Known vulnerabilities this version fixes (from the last CVE scan): a
    // summary line in the body and the security label, on every PR path.
    let security_fixes = pr_enhancements
        .security_fixes(db, repo_name, attr_path, old_version, new_version)
        .await;
    let (owner, repo, token): (&str, &str, &str) = (&config.owner, &config.repo, &github_token);
    let fixes_vulnerabilities = !security_fixes.is_empty();
    let label = move |number: i64| {
        pr_enhancements.label_security_pr(owner, repo, number, fixes_vulnerabilities, token)
    };

    // A branch pushed to a fork must be addressed as `<fork-owner>:<branch>`.
    let branch_name = crate::git::update_branch_name(attr_path, new_version);
    let push_repo = match crate::git::remote_github_repo(worktree_path, fork).await {
        Ok(repo) => Some(repo),
        Err(e) => {
            debug!(
                "{}: could not determine owner of remote '{}': {e:#}",
                attr_path, fork
            );
            None
        },
    };
    let push_owner = push_repo.as_ref().map(|r| r.owner.clone());
    let head = crate::git::pr_head(&config.owner, push_owner.as_deref(), &branch_name);

    // A retry of a version whose PR already exists (e.g. recording it
    // failed) reuses that PR, without pushing over its branch.
    let qualified_head = format!(
        "{}:{branch_name}",
        push_owner.as_deref().unwrap_or(&config.owner)
    );
    match crate::github::find_open_pull_request(
        &config.owner,
        &config.repo,
        &qualified_head,
        &github_token,
    )
    .await
    {
        Ok(Some(existing)) => {
            info!(
                "{}: PR #{} from {} is already open, reusing it",
                attr_path, existing.number, branch_name
            );
            label(existing.number).await;
            return Ok((existing.html_url, existing.number).into());
        },
        Ok(None) => {},
        Err(e) => debug!("{}: open PR lookup failed: {e:#}", attr_path),
    }

    // Our open PRs for this package from any branch: one proposing this
    // version or a newer one is reused as it is; the newest older one takes
    // the new version when its branch can be replaced, and the rest are
    // superseded.
    let existing = crate::github::existing_prs::scan(
        &config.owner,
        &config.repo,
        attr_path,
        new_version,
        &github_token,
    )
    .await;
    if let crate::github::existing_prs::ExistingPrs::Covered(pr) = &existing {
        info!(
            "{}: open PR #{} ({}) already covers {}, not opening another",
            attr_path, pr.number, pr.title, new_version
        );
        let version = crate::github::existing_prs::proposed_version(&pr.title, attr_path)
            .filter(|v| *v != new_version)
            .map(str::to_owned);
        // It proposes this version or a newer one, so it fixes them too.
        label(pr.number).await;
        return Ok(ProposedPr {
            url: pr.html_url.clone(),
            number: pr.number,
            version,
        });
    }
    let reuse = crate::github::existing_prs::reusable_pr(
        &config.owner,
        &config.repo,
        attr_path,
        &existing,
        push_repo.as_ref(),
        &github_token,
    )
    .await;
    let superseded = crate::github::existing_prs::still_superseded(&existing, reuse.as_ref());

    // Create (or reset) and force-push the branch: a retry after a failed
    // push / PR replaces what the earlier attempt left behind, and a reused
    // PR's branch is replaced by the new version.
    crate::git::create_and_push_branch(
        worktree_path,
        attr_path,
        old_version,
        new_version,
        fork,
        reuse.as_ref().map(|r| r.head_ref.as_str()),
    )
    .await?;

    // Fetch package metadata for PR body from the updated worktree (not
    // `<nixpkgs>`, which resolves through NIX_PATH to an unrelated tree).
    let eval_entry_point = normalize_entry_point(worktree_entry_point);
    let metadata = PackageMetadata::from_attr_path(&eval_entry_point, attr_path)
        .await
        .ok();

    // Analyze CVE changes if metadata is available and CVE checking is enabled
    let cve_analysis = if let Some(ref meta) = metadata {
        crate::cve::analyze_cve_changes(
            db.pool(),
            meta,
            old_version,
            new_version,
            pr_enhancements.skip_cve_check,
        )
        .await
        .ok()
    } else {
        None
    };
    if let Some(analysis) = cve_analysis.as_ref() {
        if let Err(e) = db
            .record_cve_counts(
                repo_name,
                attr_path,
                analysis.resolved.len(),
                analysis.introduced.len(),
            )
            .await
        {
            warn!("{}: Failed to record CVE counts: {}", attr_path, e);
        }
    }

    // Push build outputs to Cachix (if enabled) before the directory diff
    // step, since the diff pass runs `git checkout HEAD~1` and would
    // invalidate the worktree state we want to push from. Failures are
    // swallowed: Cachix is a non-blocking enhancement, and the result is
    // intentionally not surfaced in the PR body — reviewers of nixpkgs-style
    // updates don't typically need the raw store paths or `cachix use`
    // boilerplate, and the cache name is already visible in the deployment.
    if let Err(e) = pr_enhancements
        .perform_worktree_cachix_push(worktree_path, &eval_entry_point, attr_path)
        .await
    {
        warn!("{}: Cachix push raised an error: {:#}", attr_path, e);
    }

    // Audit the built package if requested
    let audit_markdown = match pr_enhancements
        .perform_worktree_audit(worktree_path, &eval_entry_point, attr_path)
        .await
    {
        Ok(md) => md,
        Err(e) => {
            warn!("{}: Audit failed: {:#}", attr_path, e);
            None
        },
    };

    // Perform directory diff if requested
    let diff_markdown = pr_enhancements
        .perform_worktree_directory_diff(worktree_path, &eval_entry_point, attr_path)
        .await
        .ok()
        .flatten();

    // Create PR title and body
    let title = crate::git::update_title(attr_path, old_version, new_version);
    let mut body = format!(
        "## Summary\n\nThis PR updates `{attr_path}` from version {old_version} to \
         {new_version}.{}\n\n## Changes\n\n- Updated package version\n- Updated source hash",
        super::super::pr_enhancements::security_fixes_line(&security_fixes)
    );
    for component in components {
        body.push_str(&format!(
            "\n- Updated bundled {} from {} to {}",
            component.name, component.old, component.new
        ));
    }

    // Add optional metadata fields if available
    if let Some(meta) = metadata.as_ref() {
        body.push_str("\n\n## Package Information");

        if let Some(description) = &meta.description {
            body.push_str(&format!("\n\n**Description:** {description}"));
        }

        if let Some(homepage) = &meta.homepage {
            body.push_str(&format!("\n\n**Homepage:** {homepage}"));
        }

        if let Some(changelog) = &meta.changelog {
            body.push_str(&format!("\n\n**Changelog:** {changelog}"));
        }
    }

    // Add rebuild impact analysis if available
    if let Some(analysis) = rebuild_analysis {
        body.push_str(&rebuild_impact_section(analysis));
    }

    // Add CVE analysis if available
    if let Some(analysis) = cve_analysis {
        if let Some(cve_section) = analysis.to_markdown() {
            body.push_str("\n\n");
            body.push_str(&cve_section);
        }
    }

    // Add directory diff if available
    if let Some(diff) = diff_markdown {
        body.push_str("\n\n");
        body.push_str(&diff);
    }

    // Add audit results if available
    if let Some(audit) = audit_markdown {
        body.push_str("\n\n");
        body.push_str(&audit);
    }

    // Add test results section
    let (tests, draft) = test_section(test_result);
    body.push_str(&tests);

    body.push_str(&crate::github::existing_prs::supersedes_section(
        &superseded,
    ));
    body.push_str("\n\n🤖 Generated with ekapkgs-update");

    if let Some(reuse) = reuse {
        // Its draft state is left as it is.
        let pr = crate::github::update_pull_request(
            &config.owner,
            &config.repo,
            reuse.pr.number,
            &title,
            &body,
            &github_token,
        )
        .await?;
        info!(
            "{}: updated PR #{} ({}) to {}",
            attr_path, pr.number, reuse.pr.title, new_version
        );
        label(pr.number).await;
        return Ok((pr.html_url, pr.number).into());
    }

    // Create PR via GitHub API (draft if tests failed)
    let pr = crate::github::create_pull_request_with_options(
        &config.owner,
        &config.repo,
        &title,
        &body,
        &head,
        &config.base_branch,
        &github_token,
        draft,
    )
    .await?;
    label(pr.number).await;

    // The caller records the PR (`Attempt::record_pr_outcome`).
    Ok((pr.html_url, pr.number).into())
}

/// Prompt user for confirmation before creating a PR (interactive mode)
async fn prompt_for_pr_confirmation(
    worktree_path: &Path,
    attr_path: &str,
    old_version: &str,
    new_version: &str,
    config: &PrConfig,
    fork: &str,
    rebuild_analysis: Option<&crate::nix::rebuild_count::RebuildAnalysis>,
    _pr_enhancements: &PrEnhancementsConfig,
) -> anyhow::Result<bool> {
    use tokio::process::Command;

    let branch_name = crate::git::update_branch_name(attr_path, new_version);

    // Create PR title
    let title = crate::git::update_title(attr_path, old_version, new_version);

    // Build PR body (same logic as in create_pr_for_update, but simplified for preview)
    let mut body = format!(
        "## Summary\n\nThis PR updates `{attr_path}` from version {old_version} to \
         {new_version}.\n\n## Changes\n\n- Updated package version\n- Updated source hash"
    );

    // Add rebuild impact if available
    if let Some(analysis) = rebuild_analysis {
        body.push_str("\n\n## Rebuild Impact\n\n");
        body.push_str(&format!(
            "- **Packages affected:** {}\n",
            analysis.rebuild_count
        ));
        body.push_str(&format!(
            "- **Impact:** {:.1}% of {} total packages\n",
            analysis.rebuild_percentage(),
            analysis.total_packages
        ));
    }

    body.push_str("\n\n🤖 Generated with ekapkgs-update");

    // Get commits in the worktree
    let commits_output = Command::new("git")
        .args(["-C", &worktree_path.to_string_lossy(), "log", "--oneline"])
        .output()
        .await?;

    let commits = if commits_output.status.success() {
        String::from_utf8_lossy(&commits_output.stdout).to_string()
    } else {
        "(Unable to retrieve commits)".to_owned()
    };

    // Display PR information
    println!("\n{}", "=".repeat(80));
    println!("PR PREVIEW for {}", attr_path);
    println!("{}", "=".repeat(80));
    println!("\nTitle: {}", title);
    println!(
        "\nTarget: {}/{} (branch: {})",
        config.owner, config.repo, config.base_branch
    );
    println!("Push to: {} (as branch: {})", fork, branch_name);
    println!("\n--- PR Body ---");
    println!("{}", body);
    println!("\n--- Commits ---");
    println!("{}", commits.trim());
    println!("{}", "=".repeat(80));

    confirm("Create this PR?")
}

/// Ask `question` on the terminal; only `y` / `yes` confirms.
pub(super) fn confirm(question: &str) -> anyhow::Result<bool> {
    use std::io::{self, Write};

    print!("\n{question} [y/N]: ");
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;

    let response = response.trim().to_lowercase();
    Ok(response == "y" || response == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::run::branch_git::DirtySnapshot;
    use crate::database::{SessionMode, UpdateStatus};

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

    /// A repo with one committed package, hooks read from `.githooks`.
    fn init_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "core.hooksPath", ".githooks"]);
        std::fs::create_dir_all(root.join("pkgs/foo")).unwrap();
        std::fs::write(root.join("pkgs/foo/default.nix"), "v1").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        (dir, root)
    }

    fn simulate_update(pkg_dir: &Path) {
        std::fs::write(pkg_dir.join("default.nix"), "v2").unwrap();
        std::fs::write(pkg_dir.join("new.nix"), "new").unwrap();
    }

    #[tokio::test]
    async fn test_commit_or_revert_commits_update() {
        let (_dir, root) = init_repo();
        let pkg_dir = root.join("pkgs/foo");
        let snapshot = DirtySnapshot::take(&pkg_dir).await.unwrap();
        simulate_update(&pkg_dir);
        let before = git(&root, &["rev-parse", "HEAD"]);

        commit_or_revert(&snapshot, "foo", &pkg_dir.to_string_lossy(), "foo: 1 -> 2")
            .await
            .unwrap();

        assert_ne!(git(&root, &["rev-parse", "HEAD"]), before);
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }

    #[tokio::test]
    async fn test_commit_or_revert_reverts_on_hook_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = init_repo();
        let hook = root.join(".githooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho rejected >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pkg_dir = root.join("pkgs/foo");
        let snapshot = DirtySnapshot::take(&pkg_dir).await.unwrap();
        simulate_update(&pkg_dir);
        let before = git(&root, &["rev-parse", "HEAD"]);

        let err = commit_or_revert(&snapshot, "foo", &pkg_dir.to_string_lossy(), "foo: 1 -> 2")
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("rejected"), "{err:#}");
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
        assert_eq!(
            std::fs::read_to_string(pkg_dir.join("default.nix")).unwrap(),
            "v1"
        );
        assert!(!pkg_dir.join("new.nix").exists());
        // Nothing left staged; only the pre-existing untracked hooks remain.
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(&root, &["status", "--porcelain"]), "?? .githooks/\n");
    }

    #[tokio::test]
    async fn test_commit_or_revert_nothing_staged_is_error() {
        let (_dir, root) = init_repo();
        let pkg_dir = root.join("pkgs/foo");
        let snapshot = DirtySnapshot::take(&pkg_dir).await.unwrap();
        let before = git(&root, &["rev-parse", "HEAD"]);

        let err = commit_or_revert(&snapshot, "foo", &pkg_dir.to_string_lossy(), "foo: 1 -> 2")
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("nothing staged"), "{err:#}");
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
    }

    /// A snapshot failure is a setup failure reported as `Skipped`, not an
    /// `Err` that `run_service` would count as failed without recording it.
    #[tokio::test]
    async fn test_snapshot_failure_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let result = take_snapshot("hello", &dir.path().to_string_lossy()).await;
        match result {
            Err(UpdateResult::Skipped(reason)) => {
                assert!(
                    reason.starts_with("Working tree snapshot failed"),
                    "{reason}"
                );
            },
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    fn request() -> UpdateRequest {
        UpdateRequest {
            attr_path: "hello".to_owned(),
            drv_path: None,
            current_version: "1.2".to_owned(),
            new_version: "1.3".to_owned(),
            repo_name: None,
            eval_entry_point: None,
            pr_config: None,
            fork: None,
        }
    }

    /// A 404 on the target's GitHub release asset holds the version back
    /// for a few hours the first time (skipped, no failure); the second
    /// miss at that version is left to the failure path.
    #[tokio::test]
    async fn missing_release_assets_are_held_back_once() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Watch, None).await.unwrap();
        db.record_update_available("", "hello", "1.2", "1.3")
            .await
            .unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);
        let log = "trying https://github.com/o/hello/releases/download/v1.3/hello.tar.gz\n\
                   curl: (22) The requested URL returned error: 404\n\
                   error: cannot download hello.tar.gz from any mirror";

        // Not a missing asset of the target: an ordinary failure.
        assert!(
            attempt
                .hold_unpublished_assets("error: hash mismatch")
                .await
                .is_none()
        );
        assert!(
            attempt
                .hold_unpublished_assets(&log.replace("v1.3", "v1.1"))
                .await
                .is_none()
        );

        let Some(UpdateResult::Skipped(reason)) = attempt.hold_unpublished_assets(log).await else {
            panic!("first miss is held back");
        };
        assert!(
            reason.starts_with(
                "release assets not published yet: \
                 https://github.com/o/hello/releases/download/v1.3/"
            ),
            "{reason}"
        );
        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::Outdated);
        assert_eq!(record.failure_count, 0);
        assert_eq!(record.failed_version, None);
        assert_eq!(record.skipped_version.as_deref(), Some("1.3"));
        let now = chrono::Utc::now();
        assert!(record.in_backoff(now + chrono::Duration::hours(3)));
        assert!(!record.in_backoff(now + chrono::Duration::hours(5)));

        // Held back once already at 1.3: a real failure now.
        assert!(attempt.hold_unpublished_assets(log).await.is_none());
    }

    #[test]
    fn package_location_parsing() {
        // (eval output, expected file, expected version)
        let cases: &[(&str, &str, Option<&str>)] = &[
            (
                "/r/pkgs/grpc/default.nix:12\n1.85.3",
                "/r/pkgs/grpc/default.nix",
                Some("1.85.3"),
            ),
            // No version: the trailing newline is trimmed away by eval_nix_expr.
            ("/r/pkgs/foo/default.nix:3", "/r/pkgs/foo/default.nix", None),
            (
                "/r/pkgs/foo/default.nix:3\n",
                "/r/pkgs/foo/default.nix",
                None,
            ),
            ("/r/a:b/default.nix:7\n2", "/r/a:b/default.nix", Some("2")),
        ];
        for &(output, file, version) in cases {
            let loc = PackageLocation::parse(output).unwrap();
            assert_eq!(loc.file, file, "{output:?}");
            assert_eq!(loc.version.as_deref(), version, "{output:?}");
        }
        for bad in ["", "\n1.0", "no-line-number\n1.0"] {
            assert!(PackageLocation::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stale_current_version_is_corrected() {
        let req = request();
        let at = |version: Option<&str>| PackageLocation {
            file: "/r/default.nix".to_owned(),
            version: version.map(str::to_owned),
        };
        assert!(at(None).corrected_request(&req).is_none());
        assert!(at(Some("1.2")).corrected_request(&req).is_none());
        // The proposal 1.2 -> 1.2.5 was merged since the index was built.
        let corrected = at(Some("1.2.5")).corrected_request(&req).unwrap();
        assert_eq!(corrected.current_version, "1.2.5");
        assert_eq!(corrected.new_version, "1.3");
        assert_eq!(corrected.attr_path, "hello");
    }

    async fn pr_columns(db: &Database) -> (Option<String>, Option<i64>) {
        sqlx::query_as("SELECT pr_url, pr_number FROM updates WHERE attr_path = 'hello'")
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn created_pr_is_recorded_as_proposed() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        let pr = attempt
            .record_pr_outcome(Some(3), Ok(("https://pr/7".to_owned(), 7).into()))
            .await;
        assert!(pr.is_ok());

        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::Proposed);
        assert_eq!(record.proposed_version.as_deref(), Some("1.3"));
        assert_eq!(
            pr_columns(&db).await,
            (Some("https://pr/7".to_owned()), Some(7))
        );
    }

    #[tokio::test]
    async fn reused_pr_for_a_newer_version_is_recorded_at_that_version() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        let pr = ProposedPr {
            url: "https://pr/9".to_owned(),
            number: 9,
            version: Some("1.4".to_owned()),
        };
        assert!(attempt.record_pr_outcome(None, Ok(pr)).await.is_ok());

        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::Proposed);
        assert_eq!(record.proposed_version.as_deref(), Some("1.4"));
        assert_eq!(
            pr_columns(&db).await,
            (Some("https://pr/9".to_owned()), Some(9))
        );
    }

    #[tokio::test]
    async fn failed_pr_is_recorded_as_failed_update() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        for expected_failures in 1..=2 {
            let pr = attempt
                .tracker
                .run(UpdatePhase::PrCreation, async {
                    Err::<ProposedPr, _>(anyhow::anyhow!("git push failed: rate limited"))
                })
                .await;
            let result = attempt.record_pr_outcome(None, pr).await;
            assert!(matches!(result, Err(UpdateResult::Failed(_))));

            let record = db.get_update_record("", "hello").await.unwrap().unwrap();
            assert_eq!(record.status, UpdateStatus::Failed);
            assert_eq!(record.failed_version.as_deref(), Some("1.3"));
            assert_eq!(record.proposed_version, None);
            // Repeated PR failures escalate the failure backoff.
            assert_eq!(record.failure_count, expected_failures);
            assert!(record.in_backoff(chrono::Utc::now()));
            assert!(
                record
                    .last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("pr_creation")),
                "{:?}",
                record.last_error
            );
        }
        assert_eq!(pr_columns(&db).await, (None, None));
    }

    /// The fork is behind a base that changed `.github/workflows/` and the
    /// token lacks the `workflow` scope: every push is refused. Not the
    /// package's failure: the version is held back for a few hours, without
    /// failure count or backoff.
    #[tokio::test]
    async fn workflow_scope_rejection_holds_instead_of_failing() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        let rejection = "Failed to push branch 'update/hello/1.3' to remote 'fork': To \
                         https://github.com/bot/repo.git\n ! [remote rejected] update/hello/1.3 \
                         -> update/hello/1.3 (refusing to allow a Personal Access Token to create \
                         or update workflow `.github/workflows/nix.yml` without `workflow` scope)";
        let pr = attempt
            .tracker
            .run(UpdatePhase::PrCreation, async {
                Err::<ProposedPr, _>(anyhow::anyhow!(rejection))
            })
            .await;
        let result = attempt.record_pr_outcome(None, pr).await;
        assert!(
            matches!(&result, Err(UpdateResult::Skipped(reason)) if reason == PUSH_REJECTED_REASON),
            "{result:?}"
        );

        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_ne!(record.status, UpdateStatus::Failed);
        assert_eq!(record.failure_count, 0);
        assert_eq!(record.failed_version, None);
        assert_eq!(pr_columns(&db).await, (None, None));

        for (message, expected) in [
            (rejection, true),
            (
                "refusing to allow an OAuth App to create or update workflow \
                 `.github/workflows/ci.yml` without `workflow` scope",
                true,
            ),
            (
                "refusing to allow a GitHub App to create or update workflow \
                 `.github/workflows/ci.yml` without `workflows` permission",
                true,
            ),
            ("git push failed: rate limited", false),
            (
                "! [remote rejected] main -> main (protected branch hook declined)",
                false,
            ),
        ] {
            assert_eq!(is_workflow_scope_rejection(message), expected, "{message}");
        }
    }

    /// A push the credentials may not make (`Permission to … denied`) is a
    /// configuration problem: the version is held back briefly without a
    /// failure, and the repo's pre-flight check is recorded as failed.
    #[tokio::test]
    async fn push_permission_denial_holds_and_fails_the_repo_preflight() {
        use crate::database::{PreflightStatus, WatchedRepoInfo};

        let db = setup_db().await;
        db.upsert_watched_repo(&WatchedRepoInfo {
            name: "",
            upstream: None,
            path: "/repo",
            entrypoint: "/repo/default.nix",
            base_branch: Some("master"),
            fork_remote: Some("fork"),
        })
        .await
        .unwrap();
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        let denial = "Failed to push branch 'update/hello/1.3' to remote 'fork': remote: \
                      Permission to bot/repo.git denied to bot.\nfatal: unable to access \
                      'https://github.com/bot/repo.git/': The requested URL returned error: 403";
        let pr = attempt
            .tracker
            .run(UpdatePhase::PrCreation, async {
                Err::<ProposedPr, _>(anyhow::anyhow!(denial))
            })
            .await;
        let result = attempt.record_pr_outcome(None, pr).await;
        assert!(
            matches!(&result, Err(UpdateResult::Skipped(reason)) if reason == PUSH_DENIED_REASON),
            "{result:?}"
        );
        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_ne!(record.status, UpdateStatus::Failed);
        assert_eq!(record.failure_count, 0);
        assert_eq!(record.skipped_version.as_deref(), Some("1.3"));
        let preflight = db.repo_preflight("").await.unwrap().unwrap();
        assert_eq!(preflight.status, PreflightStatus::Failed);
        assert!(
            preflight
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("push: push refused while proposing hello 1.3")),
            "{preflight:?}"
        );

        for (message, expected) in [
            (denial, true),
            (
                "Failed to push branch 'b' to remote 'fork': fatal: could not read Username for \
                 'https://github.com': terminal prompts disabled",
                true,
            ),
            (
                "Failed to push branch 'b' to remote 'fork': remote: Invalid username or token.",
                true,
            ),
            // Rejected for its content, not the credentials.
            (
                "Failed to push branch 'b' to remote 'fork': ! [remote rejected] b -> b \
                 (protected branch hook declined)",
                false,
            ),
            // A 403 from the PR API, not the push.
            ("GitHub PR creation failed with status 403 Forbidden", false),
        ] {
            assert_eq!(is_push_permission_denial(message), expected, "{message}");
        }
    }

    /// arro3-core after arro3-compute bumped their shared file: the update
    /// finds the target already in place. That is an up-to-date package,
    /// not a failure (no failure count, no backoff on the version).
    #[tokio::test]
    async fn already_at_version_is_recorded_up_to_date() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Run, None).await.unwrap();
        db.record_update_available("", "hello", "1.2", "1.3")
            .await
            .unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        // As update_from_file_path reports it
        let err = anyhow::Error::from(AlreadyAtVersion {
            current: "1.3".to_owned(),
            target: "1.3".to_owned(),
        });
        let already = err.downcast_ref::<AlreadyAtVersion>().expect("downcast");
        let result = attempt.already_at_version(already).await;
        assert!(
            matches!(&result, UpdateResult::Skipped(reason) if reason.contains("already at version 1.3")),
            "{result:?}"
        );

        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::UpToDate);
        assert_eq!(record.current_version.as_deref(), Some("1.3"));
        assert_eq!(record.failure_count, 0);
        assert_eq!(record.failed_version, None);
    }

    /// An update stopped by an upstream API rate limit (marked with its
    /// platform by the workflow, or a bare throttled status) is skipped:
    /// the phase is recorded as skipped and the `updates` row is untouched
    /// (no failure, no backoff). Other errors are left to the failure path.
    #[tokio::test]
    async fn rate_limited_update_is_skipped_without_recording() {
        use reqwest::StatusCode;

        use crate::vcs_sources::HttpStatusError;

        let status =
            |request, status| -> anyhow::Error { HttpStatusError::new(request, status).into() };
        // (error, expected skip reason)
        let cases = [
            (
                RateLimited::mark(
                    status("GitLab tags API request", StatusCode::TOO_MANY_REQUESTS),
                    "gitlab:gitlab.com".to_owned(),
                ),
                Some("gitlab:gitlab.com API rate limited"),
            ),
            (
                status("GitHub tags API request", StatusCode::TOO_MANY_REQUESTS)
                    .context("fetching releases"),
                Some("GitHub tags API request API rate limited"),
            ),
            (
                RateLimited::mark(
                    status("GitHub tags API request", StatusCode::FORBIDDEN),
                    "github".to_owned(),
                ),
                None,
            ),
            (
                anyhow::anyhow!("GitLab tags API request failed with status: 429"),
                None,
            ),
        ];
        for (err, expected) in cases {
            let db = setup_db().await;
            let session = db.create_session(SessionMode::Run, None).await.unwrap();
            db.record_update_available("", "hello", "1.2", "1.3")
                .await
                .unwrap();
            let before = db.get_update_record("", "hello").await.unwrap().unwrap();
            let req = request();
            let attempt = Attempt::new(&db, &session, &req);

            let message = format!("{err:#}");
            let err = attempt
                .tracker
                .run(UpdatePhase::VersionSelection, async { Err::<(), _>(err) })
                .await
                .unwrap_err();
            let result = attempt.skip_if_rate_limited(&err);
            match (expected, &result) {
                (Some(reason), Some(UpdateResult::Skipped(r))) => assert_eq!(r, reason),
                (None, None) => continue,
                _ => panic!("{message}: {result:?}"),
            }

            let phases = db.get_phases_by_attr(None, "hello").await.unwrap();
            assert_eq!(phases.len(), 1, "{message}");
            assert_eq!(phases[0].status, "skipped", "{message}");
            assert!(attempt.tracker.last_failure().is_none(), "{message}");
            let after = db.get_update_record("", "hello").await.unwrap().unwrap();
            assert_eq!(after.status, before.status, "{message}");
            assert_eq!(after.status, UpdateStatus::Outdated, "{message}");
            assert_eq!(after.failure_count, 0, "{message}");
            assert_eq!(after.failed_version, None, "{message}");
            assert_eq!(after.next_attempt, before.next_attempt, "{message}");
            assert_eq!(after.last_attempted, before.last_attempted, "{message}");
        }
    }

    #[test]
    fn setup_checks_classify_paths_outside_the_repository() {
        let repo = Path::new("/var/lib/ekapkgs-update/repos/corepkgs");
        let inside = "/var/lib/ekapkgs-update/repos/corepkgs/pkgs/hello/default.nix";
        let outside = "/nix/store/abc-source/pkgs/hello/default.nix";
        let lasting = |component, message: &str| {
            Err(SetupFailure::Lasting {
                component,
                message: message.to_owned(),
            })
        };
        type Located = Result<PathBuf, SetupFailure>;
        let cases: Vec<(&str, Located, Located)> = vec![
            (
                inside,
                Ok(PathBuf::from("pkgs/hello/default.nix")),
                Ok(PathBuf::from("pkgs/hello/default.nix")),
            ),
            (
                outside,
                lasting(
                    "meta.position",
                    "Package file /nix/store/abc-source/pkgs/hello/default.nix is outside \
                     repository /var/lib/ekapkgs-update/repos/corepkgs",
                ),
                lasting(
                    "entry_point",
                    "Entry point /nix/store/abc-source/pkgs/hello/default.nix is outside \
                     repository /var/lib/ekapkgs-update/repos/corepkgs",
                ),
            ),
        ];
        for (path, package, entry) in cases {
            assert_eq!(package_file_in_repo(path, repo), package, "{path}");
            assert_eq!(entry_point_in_repo(path, repo), entry, "{path}");
        }
    }

    /// A package (or entry point) outside the repository is a lasting setup
    /// failure: recorded as failed with failure backoff, so watch stops
    /// re-dispatching it. A worktree that cannot be created is transient:
    /// skipped, the `updates` row left as it was.
    #[tokio::test]
    async fn lasting_setup_failure_is_recorded_transient_is_skipped() {
        let db = setup_db().await;
        let session = db.create_session(SessionMode::Watch, None).await.unwrap();
        db.record_update_available("", "hello", "1.2", "1.3")
            .await
            .unwrap();
        let req = request();
        let attempt = Attempt::new(&db, &session, &req);

        let transient = SetupFailure::Transient("Worktree creation failed: locked".to_owned());
        let result = attempt.setup_failed(&transient).await;
        assert!(
            matches!(&result, UpdateResult::Skipped(r) if r == "Worktree creation failed: locked"),
            "{result:?}"
        );
        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::Outdated);
        assert_eq!(record.failure_count, 0);
        assert!(!record.in_backoff(chrono::Utc::now()));

        let lasting = package_file_in_repo("/nix/store/x/default.nix", Path::new("/repo"))
            .expect_err("outside the repository");
        let result = attempt.setup_failed(&lasting).await;
        assert!(matches!(result, UpdateResult::Failed(_)), "{result:?}");
        let record = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(record.status, UpdateStatus::Failed);
        assert_eq!(record.failed_version.as_deref(), Some("1.3"));
        assert_eq!(record.failure_count, 1);
        assert!(record.in_backoff(chrono::Utc::now()));
        assert!(
            record
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("outside repository /repo")),
            "{:?}",
            record.last_error
        );
    }

    #[test]
    fn relative_to_repo_maps_paths_inside_the_repository() {
        let repo = Path::new("/var/lib/ekapkgs-update/repos/corepkgs");
        assert_eq!(
            relative_to_repo(
                Path::new("/var/lib/ekapkgs-update/repos/corepkgs/pkgs/zlib/default.nix"),
                repo
            ),
            Some(PathBuf::from("pkgs/zlib/default.nix"))
        );
        // An entry point in a subdirectory keeps its subdirectory.
        assert_eq!(
            relative_to_repo(
                Path::new("/var/lib/ekapkgs-update/repos/corepkgs/ci/packages.nix"),
                repo
            ),
            Some(PathBuf::from("ci/packages.nix"))
        );
    }

    #[test]
    fn relative_to_repo_rejects_paths_outside_the_repository() {
        let repo = Path::new("/var/lib/ekapkgs-update/repos/ekapkgs");
        // A package inherited from a pinned input lives in the Nix store.
        assert_eq!(
            relative_to_repo(
                Path::new(
                    "/nix/store/0000000000000000000000000000000-source/pkgs/zlib/default.nix"
                ),
                repo
            ),
            None
        );
        // A sibling checkout with a common prefix is not inside the repo.
        assert_eq!(
            relative_to_repo(
                Path::new("/var/lib/ekapkgs-update/repos/ekapkgs-other/default.nix"),
                repo
            ),
            None
        );
    }

    #[test]
    fn relative_to_repo_resolves_symlinked_checkouts() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("pkgs")).unwrap();
        std::fs::write(real.join("pkgs/foo.nix"), "{}").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let canonical_repo = std::fs::canonicalize(&real).unwrap();
        assert_eq!(
            relative_to_repo(&link.join("pkgs/foo.nix"), &canonical_repo),
            Some(PathBuf::from("pkgs/foo.nix"))
        );
    }
}
