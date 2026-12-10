//! Configuration for PR enhancement features
//!
//! Bundles options that influence what additional analyses and metadata are
//! attached to PRs created by the updater (CVE checks, Repology comparison,
//! directory diff, rebuild analysis). This struct is shared between the `run`
//! and `update` commands so both code paths can pass a single value around.

use std::path::Path;

use serde::Serialize;

use crate::cve::scan::VulnSeverity;
use crate::cve::store::SecurityFix;

/// Configuration for optional PR enhancements.
///
/// Naming convention: positive flags are `true` to enable a feature
/// (`directory_diff`, `analyze_rebuilds`), and `skip_*` flags are `true` to
/// disable a feature (`skip_cve_check`, `skip_repology`). CLI flags use the
/// `--no-*` form and are translated when constructing this struct.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PrEnhancementsConfig {
    /// Whether to include directory diff comparison in PR body
    pub directory_diff: bool,

    /// Whether to skip CVE vulnerability checking
    pub skip_cve_check: bool,

    /// Whether to skip Repology cross-distribution version checking
    pub skip_repology: bool,

    /// Whether to analyze and report rebuild counts for each update
    pub analyze_rebuilds: bool,

    /// Skip updates that would cause more than N rebuilds
    pub max_rebuilds: Option<usize>,

    /// Whether to skip pushing build outputs to Cachix
    pub skip_cachix: bool,

    /// Cachix cache name to push successful builds to. `None` disables
    /// Cachix push entirely. Resolved from CLI flag → `CACHIX_CACHE_NAME`
    /// env var by [`crate::cachix::resolve_cache_name`].
    pub cachix_cache: Option<String>,

    /// Whether to run package audits after successful builds
    pub run_audit: bool,

    /// Whether to skip security checks during audits
    pub skip_security: bool,

    /// GitHub label added to PRs whose new version fixes known
    /// vulnerabilities (`--security-label`); `None` adds none.
    pub security_label: Option<String>,

    /// Failed updates fixing a vulnerability at least this severe back off
    /// for at most a day (`--security-min-severity`; applied to the
    /// [`crate::database::Database`] handle of `run`/`watch`).
    pub security_min_severity: Option<VulnSeverity>,
}

/// `--security-min-severity`: a [`VulnSeverity`] name, or `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityThreshold(pub Option<VulnSeverity>);

impl std::str::FromStr for SecurityThreshold {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self(None)),
            "critical" => Ok(Self(Some(VulnSeverity::Critical))),
            "high" => Ok(Self(Some(VulnSeverity::High))),
            "medium" => Ok(Self(Some(VulnSeverity::Medium))),
            "low" => Ok(Self(Some(VulnSeverity::Low))),
            "unknown" | "any" => Ok(Self(Some(VulnSeverity::Unknown))),
            other => Err(format!(
                "unknown severity '{other}' (expected critical, high, medium, low, unknown or off)"
            )),
        }
    }
}

/// `--security-label`: an empty value turns labelling off.
pub fn security_label(label: &str) -> Option<String> {
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

/// The PR body line naming the vulnerabilities an update fixes (empty
/// without any).
pub fn security_fixes_line(fixes: &[SecurityFix]) -> String {
    if fixes.is_empty() {
        return String::new();
    }
    format!(
        "\n\n**Fixes known vulnerabilities:** {}",
        crate::cve::store::fixes_list(fixes)
    )
}

impl PrEnhancementsConfig {
    /// Known vulnerabilities that updating `attr_path` from `current` to
    /// `target` fixes, according to the last CVE scan (see
    /// [`crate::cve::store::security_fixes`]). Empty with `--skip-cve` or
    /// when the lookup fails (logged).
    pub async fn security_fixes(
        &self,
        db: &crate::database::Database,
        repo_name: &str,
        attr_path: &str,
        current: &str,
        target: &str,
    ) -> Vec<SecurityFix> {
        if self.skip_cve_check {
            return Vec::new();
        }
        match crate::cve::store::security_fixes_for_update(
            db.pool(),
            repo_name,
            attr_path,
            current,
            target,
        )
        .await
        {
            Ok(fixes) => fixes,
            Err(e) => {
                tracing::warn!("{}: security fix lookup failed: {:#}", attr_path, e);
                Vec::new()
            },
        }
    }

    /// Add the security label to PR `number` when it fixes vulnerabilities.
    /// Best effort: a failure is logged.
    pub async fn label_security_pr(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        fixes: bool,
        token: &str,
    ) {
        let Some(label) = self.security_label.as_deref().filter(|_| fixes) else {
            return;
        };
        match crate::github::add_labels(owner, repo, number, &[label], token).await {
            Ok(()) => tracing::info!("Labelled PR #{} '{}'", number, label),
            Err(e) => tracing::warn!("Failed to label PR #{} '{}': {:#}", number, label, e),
        }
    }
    /// Whether any rebuild-count threshold should cause this update to be
    /// skipped.
    pub fn should_skip_for_rebuilds(&self, rebuild_count: usize) -> bool {
        self.max_rebuilds
            .is_some_and(|threshold| rebuild_count > threshold)
    }

    /// Build the package in the worktree and push all of its outputs to the
    /// configured Cachix cache. The push is a side effect — the result is
    /// intentionally not surfaced anywhere in the PR body (reviewers don't
    /// need the raw store paths). Push failures are logged inside
    /// [`crate::cachix::push_outputs`] and not propagated.
    ///
    /// Returns `Ok(())` when the feature is disabled or no cache is
    /// configured. Returns `Err(_)` only for build failures, which the
    /// caller logs but does not propagate.
    ///
    /// `eval_entry_point` must be the worktree's copy of the entry point.
    pub async fn perform_worktree_cachix_push(
        &self,
        worktree_path: &Path,
        eval_entry_point: &str,
        attr_path: &str,
    ) -> anyhow::Result<()> {
        if self.skip_cachix {
            return Ok(());
        }
        let Some(cache_name) = self.cachix_cache.as_deref() else {
            return Ok(());
        };

        use anyhow::Context;
        use tracing::{debug, info};

        use crate::commands::update::build_and_get_outputs;

        info!(
            "{}: Building for Cachix push to '{}'",
            attr_path, cache_name
        );

        // Build in the worktree (never via `set_current_dir`: updates run
        // concurrently and the cwd is process-wide). The Nix store
        // deduplicates with any build performed earlier (e.g. by
        // `update_from_file_path` or the directory-diff pass), so this is
        // typically near-instant.
        let outputs = build_and_get_outputs(Some(worktree_path), eval_entry_point, attr_path, None)
            .await
            .with_context(|| format!("Failed to build {attr_path} for Cachix push"))?;

        debug!(
            "{}: Built {} output(s) for Cachix push",
            attr_path,
            outputs.len()
        );

        // Discard the push result: PR rendering does not use it.
        let _ = crate::cachix::push_outputs(Some(cache_name), &outputs, false).await;
        Ok(())
    }

    /// Perform a directory diff against the previous commit in the given
    /// worktree, returning the formatted markdown if the feature is enabled.
    ///
    /// Returns `Ok(None)` when the feature is disabled.
    pub async fn perform_worktree_directory_diff(
        &self,
        worktree_path: &Path,
        eval_entry_point: &str,
        attr_path: &str,
    ) -> anyhow::Result<Option<String>> {
        let mut diffs = self
            .perform_worktree_directory_diffs(
                worktree_path,
                eval_entry_point,
                &[attr_path],
                "HEAD~1",
            )
            .await?;
        diffs.pop().map(|(_, diff)| diff).transpose()
    }

    /// Directory diffs of `attr_paths` between `base` (a commit) and the
    /// worktree's `HEAD`, as formatted markdown, one per attr path in order
    /// (an update group compares each member against the group's start).
    ///
    /// This function:
    /// 1. Builds every package at the current `HEAD`
    /// 2. Checks out `base`
    /// 3. Builds the old versions
    /// 4. Restores the original `HEAD`
    /// 5. Compares the build outputs and formats markdown
    ///
    /// A package whose old or new build fails gets its own error; the
    /// others are still compared. Returns an empty list when the feature is
    /// disabled, and an error when the checkout cannot be moved.
    pub async fn perform_worktree_directory_diffs(
        &self,
        worktree_path: &Path,
        eval_entry_point: &str,
        attr_paths: &[&str],
        base: &str,
    ) -> anyhow::Result<Vec<(String, anyhow::Result<String>)>> {
        if !self.directory_diff || attr_paths.is_empty() {
            return Ok(Vec::new());
        }

        use anyhow::Context;
        use tokio::process::Command;
        use tracing::{debug, info};

        use crate::commands::update::build_and_get_outputs;
        use crate::directory_diff::{DiffConfig, compare_build_outputs, format_for_pr_body};

        info!(
            "{}: Performing directory diff in worktree",
            attr_paths.join(", ")
        );

        // Every build and git command below runs in `worktree_path`
        // explicitly; the process cwd is shared by concurrent updates.

        // Step 1: Build the new versions (current HEAD)
        let mut new_outputs = Vec::with_capacity(attr_paths.len());
        for attr_path in attr_paths {
            debug!("{}: Building new version", attr_path);
            new_outputs.push(
                build_and_get_outputs(Some(worktree_path), eval_entry_point, attr_path, None)
                    .await
                    .with_context(|| {
                        format!("Failed to build new version of {attr_path} for directory diff")
                    }),
            );
        }

        // Step 2: Check out the base commit
        debug!("Checking out {} for the directory diff", base);
        let checkout_output = Command::new("git")
            .args(["checkout", base])
            .current_dir(worktree_path)
            .output()
            .await?;

        if !checkout_output.status.success() {
            let stderr = String::from_utf8_lossy(&checkout_output.stderr);
            anyhow::bail!("Failed to checkout {base}: {stderr}");
        }

        // Step 3: Build the old versions (only of packages that built new)
        let mut old_outputs = Vec::with_capacity(attr_paths.len());
        for (attr_path, new) in attr_paths.iter().zip(&new_outputs) {
            if new.is_err() {
                old_outputs.push(None);
                continue;
            }
            debug!("{}: Building old version", attr_path);
            old_outputs.push(Some(
                build_and_get_outputs(Some(worktree_path), eval_entry_point, attr_path, None)
                    .await
                    .with_context(|| {
                        format!("Failed to build old version of {attr_path} for directory diff")
                    }),
            ));
        }

        // Step 4: Check back to the new version (return to branch HEAD)
        debug!("Restoring to current commit");
        let restore_output = Command::new("git")
            .args(["checkout", "-"])
            .current_dir(worktree_path)
            .output()
            .await?;

        if !restore_output.status.success() {
            let stderr = String::from_utf8_lossy(&restore_output.stderr);
            anyhow::bail!("Failed to restore to current commit: {stderr}");
        }

        // Steps 5 and 6: Compare outputs, format as markdown
        let config = DiffConfig::default();
        let diffs = attr_paths
            .iter()
            .zip(new_outputs)
            .zip(old_outputs)
            .map(|((attr_path, new), old)| {
                let diff = new.and_then(|new| {
                    let old = old.expect("built for every new build")?;
                    debug!("{}: Comparing build outputs", attr_path);
                    let diff = compare_build_outputs(&old, &new, &config).with_context(|| {
                        format!("Failed to compare directory outputs for {attr_path}")
                    })?;
                    info!("{}: Directory diff completed successfully", attr_path);
                    Ok(format_for_pr_body(&diff))
                });
                ((*attr_path).to_owned(), diff)
            })
            .collect();
        Ok(diffs)
    }

    /// Audit the built package in the given worktree, returning formatted
    /// markdown if any findings exist.
    ///
    /// Returns `Ok(None)` when the feature is disabled or no findings were
    /// produced.
    ///
    /// `eval_entry_point` must be the worktree's copy of the entry point.
    pub async fn perform_worktree_audit(
        &self,
        worktree_path: &Path,
        eval_entry_point: &str,
        attr_path: &str,
    ) -> anyhow::Result<Option<String>> {
        if !self.run_audit {
            return Ok(None);
        }

        use anyhow::Context;
        use tracing::info;

        use crate::commands::audit::types::AuditConfig;
        use crate::commands::audit::{checks, report};
        use crate::commands::update::build_and_get_outputs;

        info!("{}: Running package audit", attr_path);

        let outputs = build_and_get_outputs(Some(worktree_path), eval_entry_point, attr_path, None)
            .await
            .with_context(|| format!("Failed to build {attr_path} for audit"))?;

        let config = AuditConfig {
            check_security: !self.skip_security,
            ..AuditConfig::default()
        };
        let audit_report =
            checks::run_audit(&outputs, Some(eval_entry_point), Some(attr_path), &config).await;

        if audit_report.findings.is_empty() {
            info!("{}: Audit passed with no findings", attr_path);
            return Ok(None);
        }

        info!(
            "{}: Audit found {} error(s), {} warning(s), {} info",
            attr_path,
            audit_report.error_count(),
            audit_report.warning_count(),
            audit_report.info_count()
        );

        Ok(Some(report::format_markdown(&audit_report)))
    }

    /// Perform a directory diff for the in-place update flow (uses git stash
    /// rather than checkout, since changes are still uncommitted).
    ///
    /// Returns `Ok(None)` when the feature is disabled or
    /// `eval_entry_point` is `None`.
    pub async fn perform_inplace_directory_diff(
        &self,
        eval_entry_point: Option<&str>,
        attr_path: &str,
    ) -> anyhow::Result<Option<String>> {
        if !self.directory_diff {
            return Ok(None);
        }
        let Some(eval_entry_point) = eval_entry_point else {
            return Ok(None);
        };

        use anyhow::Context;
        use tokio::process::Command;
        use tracing::{debug, info};

        use crate::commands::update::build_and_get_outputs;
        use crate::directory_diff::{DiffConfig, compare_build_outputs, format_for_pr_body};

        info!("Performing directory diff for {}", attr_path);

        // Step 1: Build the new version (files are already updated)
        debug!("Building new version");
        let new_outputs = build_and_get_outputs(None, eval_entry_point, attr_path, None)
            .await
            .context("Failed to build new version for directory diff")?;

        // Step 2: Stash changes to access the old version
        debug!("Stashing changes to access old version");
        let stash_output = Command::new("git")
            .args([
                "stash",
                "push",
                "-m",
                "ekapkgs-update: temporary stash for directory diff",
            ])
            .output()
            .await
            .context("git stash push")?;

        if !stash_output.status.success() {
            let stderr = String::from_utf8_lossy(&stash_output.stderr);
            anyhow::bail!("Failed to stash changes: {stderr}");
        }

        // Step 3: Build the old version
        debug!("Building old version");
        let old_outputs_result =
            build_and_get_outputs(None, eval_entry_point, attr_path, None).await;

        // Step 4: Restore changes (pop stash)
        debug!("Restoring changes");
        let pop_output = Command::new("git")
            .args(["stash", "pop"])
            .output()
            .await
            .context("git stash pop")?;

        if !pop_output.status.success() {
            let stderr = String::from_utf8_lossy(&pop_output.stderr);
            anyhow::bail!("Failed to restore stashed changes: {stderr}");
        }

        let old_outputs =
            old_outputs_result.context("Failed to build old version for directory diff")?;

        // Step 5: Compare the outputs
        debug!("Comparing build outputs");
        let config = DiffConfig::default();
        let diff = compare_build_outputs(&old_outputs, &new_outputs, &config)
            .context("Failed to compare directory outputs")?;

        // Step 6: Format as markdown
        let markdown = format_for_pr_body(&diff);

        info!("Directory diff completed successfully");
        Ok(Some(markdown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_threshold_parses() {
        for (input, expected) in [
            ("high", Ok(Some(VulnSeverity::High))),
            ("Critical", Ok(Some(VulnSeverity::Critical))),
            ("medium", Ok(Some(VulnSeverity::Medium))),
            ("low", Ok(Some(VulnSeverity::Low))),
            ("unknown", Ok(Some(VulnSeverity::Unknown))),
            ("off", Ok(None)),
            ("none", Ok(None)),
            ("severe", Err(())),
        ] {
            assert_eq!(
                input
                    .parse::<SecurityThreshold>()
                    .map(|t| t.0)
                    .map_err(|_| ()),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn security_label_and_fixes_line() {
        assert_eq!(security_label("security"), Some("security".to_owned()));
        assert_eq!(security_label(" "), None);
        assert_eq!(security_label(""), None);

        assert_eq!(security_fixes_line(&[]), "");
        let fix = SecurityFix {
            vuln_id: "CVE-2026-1".to_owned(),
            severity: VulnSeverity::Critical,
            cvss_score: Some(9.81),
            summary: None,
            version: "1.0".to_owned(),
            latest_version: Some("1.1".to_owned()),
        };
        assert_eq!(
            security_fixes_line(&[fix]),
            "\n\n**Fixes known vulnerabilities:** CVE-2026-1 (critical, 9.8)"
        );
    }
}
