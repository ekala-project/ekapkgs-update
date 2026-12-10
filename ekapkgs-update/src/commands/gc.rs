//! `gc`: delete history older than a cutoff.
//!
//! Database rows are selected by [`crate::database::RetentionPolicy`] (see
//! `database/retention.rs` for what is kept: running sessions, current
//! failures, open autofix items, successful autofix examples, each package's
//! latest attempt). Preserved failures (`failed/<session>/<package>/`) older
//! than the cutoff are removed unless they belong to a running session, a
//! still-failing package's current failure or an open autofix item; their
//! git worktrees are removed from the source repository too
//! ([`remove_preserved_failure`]). `watch --retention-days` runs the same
//! collection daily ([`run_periodically`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use tracing::{info, warn};

use crate::commands::run::preservation::{
    FailureArtifacts, remove_preserved_failure, repo_from_label,
};
use crate::database::{
    Database, PreservedProtection, RETENTION_CHUNK_SIZE, RetentionOutcome, RetentionPolicy,
    VacuumKind,
};

/// Options of the `gc` command.
#[derive(Debug, Clone)]
pub struct GcOptions {
    pub database: String,
    pub older_than_days: u32,
    pub repo: Option<String>,
    pub dry_run: bool,
    pub vacuum: bool,
}

/// What a collection deleted (or, on a dry run, would delete).
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    pub outcome: RetentionOutcome,
    /// Preserved-failure directories removed (dry run: to remove).
    pub directories: Vec<PathBuf>,
    /// Directories that could not be removed.
    pub directory_errors: usize,
}

/// The policy for "older than `days`", optionally limited to one repo label
/// (`default` = the unnamed scope).
pub fn policy(days: u32, repo: Option<&str>) -> RetentionPolicy {
    RetentionPolicy {
        cutoff: Utc::now() - chrono::Duration::days(i64::from(days)),
        repo_name: repo.map(|r| repo_from_label(r).to_owned()),
    }
}

/// Delete (or count, with `dry_run`) the history `policy` selects, then the
/// preserved failures under `failed_root` it no longer needs.
pub async fn collect(
    db: &Database,
    policy: &RetentionPolicy,
    failed_root: &Path,
    dry_run: bool,
) -> Result<GcReport> {
    let outcome = if dry_run {
        db.retention_preview(policy).await?
    } else {
        db.apply_retention(policy, RETENTION_CHUNK_SIZE).await?
    };
    let protection = db.preserved_failure_protection(policy).await?;
    let sessions: HashSet<&str> = outcome.sessions.iter().map(String::as_str).collect();
    let directories = preserved_removals(failed_root, &protection, &sessions, policy)
        .with_context(|| format!("scan {}", failed_root.display()))?;

    let mut directory_errors = 0;
    if !dry_run {
        for dir in &directories {
            if let Err(e) = remove_preserved_failure(dir).await {
                warn!("Failed to remove {}: {:#}", dir.display(), e);
                directory_errors += 1;
            }
        }
        remove_empty_session_dirs(failed_root);
    }
    Ok(GcReport {
        outcome,
        directories,
        directory_errors,
    })
}

/// Preserved-failure package directories to remove, sorted.
///
/// A directory with a manifest goes when its repo is in scope, it is older
/// than the cutoff and `protection` does not cover it. One without a
/// readable manifest only goes with its session (`deleted_sessions`).
fn preserved_removals(
    failed_root: &Path,
    protection: &PreservedProtection,
    deleted_sessions: &HashSet<&str>,
    policy: &RetentionPolicy,
) -> std::io::Result<Vec<PathBuf>> {
    let mut remove = Vec::new();
    let sessions = match std::fs::read_dir(failed_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(remove),
        Err(e) => return Err(e),
    };
    for session in sessions {
        let session = session?;
        if !session.file_type()?.is_dir() {
            continue;
        }
        let session_name = session.file_name().to_string_lossy().into_owned();
        for package in std::fs::read_dir(session.path())? {
            let package = package?;
            if !package.file_type()?.is_dir() {
                continue;
            }
            let manifest = std::fs::read_to_string(package.path().join("manifest.json"))
                .ok()
                .and_then(|m| serde_json::from_str::<FailureArtifacts>(&m).ok());
            let doomed = match manifest {
                Some(a) => {
                    policy.repo_name.as_ref().is_none_or(|r| *r == a.repo_name)
                        && a.timestamp < policy.cutoff
                        && !protection.protects(&a.session_id, &a.repo_name, &a.attr_path)
                },
                None => deleted_sessions.contains(session_name.as_str()),
            };
            if doomed {
                remove.push(package.path());
            }
        }
    }
    remove.sort();
    Ok(remove)
}

/// Remove session directories left empty.
fn remove_empty_session_dirs(failed_root: &Path) {
    let Ok(sessions) = std::fs::read_dir(failed_root) else {
        return;
    };
    for session in sessions.flatten() {
        let path = session.path();
        if std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_none()) {
            let _ = std::fs::remove_dir(&path);
        }
    }
}

/// `ekapkgs-update gc`.
pub async fn gc(options: GcOptions) -> Result<()> {
    let expanded_path = shellexpand::tilde(&options.database).to_string();
    let db = Database::new(&expanded_path).await?;
    let policy = policy(options.older_than_days, options.repo.as_deref());
    let failed_root = FailureArtifacts::failed_root()?;

    let report = collect(&db, &policy, &failed_root, options.dry_run).await?;

    let scope = options
        .repo
        .as_deref()
        .map(|r| format!(", repo {r}"))
        .unwrap_or_default();
    if options.dry_run {
        println!(
            "Dry run: history older than {} days{scope} that would be deleted:",
            options.older_than_days
        );
    } else {
        println!(
            "Deleted history older than {} days{scope}:",
            options.older_than_days
        );
    }
    for (table, rows) in report.outcome.counts.tables() {
        println!("  {table:<20} {rows:>8}");
    }
    println!(
        "  {:<20} {:>8}  ({})",
        "preserved failures",
        report.directories.len(),
        failed_root.display()
    );
    if options.dry_run {
        for dir in &report.directories {
            println!("    {}", dir.display());
        }
    }
    if report.directory_errors > 0 {
        println!(
            "  {} directories could not be removed (see the warnings above)",
            report.directory_errors
        );
    }

    if options.vacuum && !options.dry_run {
        match db.vacuum().await? {
            VacuumKind::Incremental => println!("Ran PRAGMA incremental_vacuum."),
            VacuumKind::Full => println!("Ran VACUUM."),
        }
    }
    Ok(())
}

/// First collection after `watch` starts (after its startup index and first
/// poll), then daily.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(15 * 60);
const INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// `watch --retention-days`: collect history older than `days` daily, for
/// all repos. With `dry_run` (watch's `--dry-run`) only counts are logged.
pub async fn run_periodically(db: Database, days: u32, dry_run: bool) {
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + FIRST_RUN_DELAY, INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let failed_root = match FailureArtifacts::failed_root() {
            Ok(root) => root,
            Err(e) => {
                warn!("History retention: {:#}", e);
                continue;
            },
        };
        match collect(&db, &policy(days, None), &failed_root, dry_run).await {
            Ok(report) => {
                let rows = report.outcome.counts.total();
                if rows > 0 || !report.directories.is_empty() {
                    info!(
                        "History retention ({days} days){}: {} rows ({}), {} preserved failures",
                        if dry_run { ", dry run" } else { "" },
                        rows,
                        report
                            .outcome
                            .counts
                            .tables()
                            .iter()
                            .filter(|(_, n)| *n > 0)
                            .map(|(t, n)| format!("{t} {n}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        report.directories.len()
                    );
                }
            },
            Err(e) => warn!("History retention failed: {:#}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::update::types::UpdatePhase;

    fn manifest(dir: &Path, session: &str, repo: &str, attr: &str, days: i64) {
        std::fs::create_dir_all(dir).unwrap();
        let artifacts = FailureArtifacts {
            session_id: session.to_owned(),
            repo_name: repo.to_owned(),
            attr_path: attr.to_owned(),
            failed_phase: UpdatePhase::Build,
            timestamp: Utc::now() - chrono::Duration::days(days),
            worktree_path: dir.join("worktree"),
            build_log_path: None,
            test_output_path: None,
            diff_path: dir.join("changes.diff"),
            metadata_path: dir.join("metadata.json"),
            error_context_path: dir.join("error-context.json"),
        };
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&artifacts).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn preserved_failures_to_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        manifest(&root.join("s1/old"), "s1", "", "old", 100);
        manifest(&root.join("s1/recent"), "s1", "", "recent", 1);
        manifest(&root.join("s1/failing"), "s1", "", "failing", 100);
        manifest(&root.join("s1/core+other"), "s1", "core", "other", 100);
        manifest(&root.join("live/slow"), "live", "", "slow", 100);
        std::fs::create_dir_all(root.join("gone/no-manifest")).unwrap();
        std::fs::create_dir_all(root.join("kept/no-manifest")).unwrap();

        let protection = PreservedProtection {
            running_sessions: ["live".to_owned()].into_iter().collect(),
            packages: [("s1".to_owned(), String::new(), "failing".to_owned())]
                .into_iter()
                .collect(),
        };
        let deleted: HashSet<&str> = ["gone"].into_iter().collect();
        let names = |policy: &RetentionPolicy| {
            preserved_removals(root, &protection, &deleted, policy)
                .unwrap()
                .iter()
                .map(|p| p.strip_prefix(root).unwrap().display().to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            names(&policy(30, None)),
            ["gone/no-manifest", "s1/core+other", "s1/old"]
        );
        assert_eq!(
            names(&policy(30, Some("core"))),
            ["gone/no-manifest", "s1/core+other"]
        );
        assert_eq!(
            names(&policy(30, Some("default"))),
            ["gone/no-manifest", "s1/old"]
        );

        assert!(
            preserved_removals(
                &root.join("missing"),
                &protection,
                &deleted,
                &policy(30, None)
            )
            .unwrap()
            .is_empty()
        );
    }
}
