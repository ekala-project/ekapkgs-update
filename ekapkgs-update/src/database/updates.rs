//! Per-package update state (`updates`) and failure logs (`update_logs`).
//!
//! Every package row is scoped by `repo_name` (`''` for the `run` command and
//! legacy single-repo watch mode), so the same attr_path can be tracked
//! independently in several watched repositories.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use sqlx::{QueryBuilder, Row, Sqlite};
use tracing::{debug, info, warn};

use super::types::{
    FailedUpdate, FailureResetFilter, PackageInfo, ResetFailure, ResetScope, UpdateLog,
    UpdateRecord, UpdateStatus, summarize_error,
};
use super::{
    Database, FIRST_BACKOFF_DAYS, MAX_BACKOFF_DAYS, SECOND_BACKOFF_DAYS, SECURITY_BACKOFF_DAYS,
    parse_rfc3339,
};
use crate::cve::scan::VulnSeverity;
use crate::failure_category::FailureInput;
use crate::vcs_sources::compare_version_components;

/// Columns selected for [`UpdateLog`] rows.
const LOG_COLUMNS: &str = "drv_path, attr_path, timestamp, status, error_log, old_version, \
                           new_version, repo_name, session_id, phase, error_type, \
                           failure_category";

/// `a >= b` using the same comparison as release selection
/// ([`compare_version_components`]): numeric components, prereleases below
/// their release (`1.0.0rc1 < 1.0.0`, `1.0-rc1 < 1.0-rc2`), and date-based
/// versions such as `0-unstable-2024-02-01` ordered by their date.
///
/// This is the single rule for "the tree has reached this version" (merged
/// proposals, stale failures, updates a sibling attribute already made).
pub(crate) fn version_at_least(a: &str, b: &str) -> bool {
    a == b || compare_version_components(a, b).is_ge()
}

/// The version a `watch` poll treats as a package's current version: the
/// indexed one, unless `updates` already records a newer one.
///
/// `upstream_index` is only refreshed by a re-index, but updates land in
/// between: an update that finds the tree already at its target (a merged
/// PR) records the new version (`record_no_update`). Without this, the next
/// poll would write the stale indexed version back and dispatch the merged
/// update again on every poll until the next re-index. A re-index writes the
/// tree's version to both tables, so a genuine downgrade is picked up then.
pub fn effective_current_version<'a>(indexed: &'a str, recorded: Option<&'a str>) -> &'a str {
    match recorded.filter(|r| !r.is_empty()) {
        Some(recorded) if !version_at_least(indexed, recorded) => recorded,
        _ => indexed,
    }
}

/// Backoff applied after a check that found nothing to do.
///
/// First check → 2 days; re-checked soon after the previous window → 4 days;
/// otherwise → 6 days (max).
pub(crate) fn check_backoff_days(last_checked: Option<DateTime<Utc>>, now: DateTime<Utc>) -> i64 {
    match last_checked {
        None => FIRST_BACKOFF_DAYS,
        Some(last) if (now - last).num_days() <= FIRST_BACKOFF_DAYS => SECOND_BACKOFF_DAYS,
        Some(_) => MAX_BACKOFF_DAYS,
    }
}

/// Backoff applied after `failure_count` consecutive failed attempts:
/// 2 days → 4 days → 6 days (max).
pub(crate) fn failure_backoff_days(failure_count: i64) -> i64 {
    match failure_count {
        ..=1 => FIRST_BACKOFF_DAYS,
        2 => SECOND_BACKOFF_DAYS,
        _ => MAX_BACKOFF_DAYS,
    }
}

/// Failure backoff of an update whose target fixes known vulnerabilities up
/// to `fixed` severity (`None`: none known), with security threshold `min`
/// (`None`: off): [`failure_backoff_days`], capped at
/// [`SECURITY_BACKOFF_DAYS`] when `fixed` reaches `min`.
pub(crate) fn security_failure_backoff_days(
    failure_count: i64,
    fixed: Option<VulnSeverity>,
    min: Option<VulnSeverity>,
) -> i64 {
    let days = failure_backoff_days(failure_count);
    match (fixed, min) {
        (Some(fixed), Some(min)) if fixed >= min => days.min(SECURITY_BACKOFF_DAYS),
        _ => days,
    }
}

/// State of a row after reconciling a fresh observation with what was stored.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reconciled {
    status: UpdateStatus,
    latest: Option<String>,
    proposed: Option<String>,
    failed_version: Option<String>,
    failure_count: i64,
    last_error: Option<String>,
}

/// Merge an observation (`current`, best compatible `latest`) into the stored
/// record.
///
/// - A proposed version that the tree has caught up with (merged) is cleared.
/// - Failure bookkeeping for a version the tree has caught up with is cleared.
/// - `latest = None` means upstream could not be queried: the previously known
///   latest version is kept and the status becomes `upstream_error`.
fn reconcile(
    prev: Option<&UpdateRecord>,
    current: &str,
    latest: Option<&str>,
    upstream_error: Option<&str>,
) -> Reconciled {
    let proposed = prev
        .and_then(|r| r.proposed_version.clone())
        .filter(|p| !version_at_least(current, p));
    let failed_version = prev
        .and_then(|r| r.failed_version.clone())
        .filter(|f| !version_at_least(current, f));
    let (failure_count, prev_error) = if failed_version.is_some() {
        (
            prev.map_or(0, |r| r.failure_count),
            prev.and_then(|r| r.last_error.clone()),
        )
    } else {
        (0, None)
    };

    match latest {
        Some(latest) => {
            let status = UpdateStatus::observed(
                current,
                latest,
                proposed.as_deref(),
                failed_version.as_deref(),
            );
            let last_error = if status == UpdateStatus::Failed {
                prev_error
            } else {
                None
            };
            Reconciled {
                status,
                latest: Some(latest.to_owned()),
                proposed,
                failed_version,
                failure_count,
                last_error,
            }
        },
        None => Reconciled {
            status: UpdateStatus::UpstreamError,
            latest: prev.and_then(|r| r.latest_upstream_version.clone()),
            proposed,
            failed_version,
            failure_count,
            last_error: upstream_error.map(summarize_error).or(prev_error),
        },
    }
}

impl Database {
    /// Every attr path tracked in a repo (`''` = default repo).
    pub async fn attr_paths(&self, repo_name: &str) -> Result<std::collections::HashSet<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT attr_path FROM updates WHERE repo_name = ?")
                .bind(repo_name)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(attr,)| attr).collect())
    }

    /// Get the update record for a package in a repo (`''` = default repo).
    pub async fn get_update_record(
        &self,
        repo_name: &str,
        attr_path: &str,
    ) -> Result<Option<UpdateRecord>> {
        let row = sqlx::query(
            r#"
            SELECT status, current_version, latest_upstream_version, proposed_version,
                   baseline_version, failed_version, failure_count, last_error,
                   last_checked, last_attempted, next_attempt, skipped_version
            FROM updates
            WHERE repo_name = ? AND attr_path = ?
            "#,
        )
        .bind(repo_name)
        .bind(attr_path)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("get update record for {repo_name}:{attr_path}"))?;

        row.map(|row| {
            let status: String = row.try_get("status")?;
            Ok(UpdateRecord {
                status: UpdateStatus::parse(&status).unwrap_or(UpdateStatus::Pending),
                current_version: row.try_get("current_version")?,
                latest_upstream_version: row.try_get("latest_upstream_version")?,
                proposed_version: row.try_get("proposed_version")?,
                baseline_version: row.try_get("baseline_version")?,
                failed_version: row.try_get("failed_version")?,
                failure_count: row.try_get("failure_count")?,
                last_error: row.try_get("last_error")?,
                last_checked: parse_rfc3339(row.try_get("last_checked")?),
                last_attempted: parse_rfc3339(row.try_get("last_attempted")?),
                next_attempt: parse_rfc3339(row.try_get("next_attempt")?),
                skipped_version: row.try_get("skipped_version")?,
            })
        })
        .transpose()
    }

    /// Check if a package should be checked for updates.
    ///
    /// Returns true if there is no record, no `next_attempt`, or `next_attempt`
    /// is in the past.
    pub async fn should_check_update(&self, repo_name: &str, attr_path: &str) -> Result<bool> {
        let Some(record) = self.get_update_record(repo_name, attr_path).await? else {
            debug!("{}: No record found, should check", attr_path);
            return Ok(true);
        };
        let should_check = !record.in_backoff(Utc::now());
        debug!(
            "{}: next_attempt {:?}, should check: {}",
            attr_path, record.next_attempt, should_check
        );
        Ok(should_check)
    }

    /// Register a package (or refresh its metadata) without touching its
    /// upstream/backoff state. New rows start as `pending`.
    ///
    /// When the tree's `current_version` has caught up with (or moved past) a
    /// proposed version, the proposal is considered merged. This is the same
    /// [`version_at_least`] rule observation reconciliation uses.
    pub async fn upsert_package_info(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        info: &PackageInfo,
    ) -> Result<()> {
        // The merge rule is a Rust comparison, so decide it from the stored
        // row. The SQL only clears the proposal if it is still the one judged
        // merged here, so a proposal recorded in between is never dropped.
        let merged_proposal = self
            .get_update_record(repo_name, attr_path)
            .await?
            .and_then(|r| r.proposed_version)
            .filter(|p| version_at_least(current_version, p));
        sqlx::query(
            r#"
            INSERT INTO updates (repo_name, attr_path, status, current_version, pname,
                                 description, homepage, upstream_type, upstream_key,
                                 upstream_instance, semver_strategy)
            VALUES (?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path) DO UPDATE SET
                status = CASE
                    WHEN updates.status = 'proposed'
                         AND updates.proposed_version = ?
                    THEN 'up_to_date' ELSE updates.status END,
                proposed_version = CASE
                    WHEN updates.proposed_version = ?
                    THEN NULL ELSE updates.proposed_version END,
                current_version = excluded.current_version,
                pname = excluded.pname,
                description = excluded.description,
                homepage = excluded.homepage,
                upstream_type = excluded.upstream_type,
                upstream_key = excluded.upstream_key,
                upstream_instance = excluded.upstream_instance,
                semver_strategy = excluded.semver_strategy
            "#,
        )
        .bind(repo_name)
        .bind(attr_path)
        .bind(current_version)
        .bind(&info.pname)
        .bind(&info.description)
        .bind(&info.homepage)
        .bind(&info.upstream_type)
        .bind(&info.upstream_key)
        .bind(&info.upstream_instance)
        .bind(&info.semver_strategy)
        .bind(&merged_proposal)
        .bind(&merged_proposal)
        .execute(&self.pool)
        .await
        .with_context(|| format!("upsert package info for {repo_name}:{attr_path}"))?;
        Ok(())
    }

    /// Repair state that the SQL migrations cannot derive, because it needs
    /// the Rust version comparison or error summary. Runs after every
    /// migration in [`Database::new`]. It is idempotent: on a database the
    /// current code has kept up to date it finds nothing to change.
    ///
    /// - A `proposed` row whose tree has reached or passed the proposed
    ///   version is merged, by the same rule as [`Self::upsert_package_info`]:
    ///   `up_to_date`, proposal cleared, PR kept as history. Databases
    ///   upgraded from before 20261111 can hold these, because that migration
    ///   only compared the versions for equality.
    /// - A `failed` row with no `last_error` (backfilled by
    ///   20261113_legacy_failure_backfill) gets the summary of its newest
    ///   failure log.
    /// - Failure logs with no category, or one from an older classifier
    ///   ([`crate::failure_category::CLASSIFIER_VERSION`]), are classified,
    ///   in chunks and for at most a few seconds per start
    ///   (`backfill_failure_categories`).
    ///
    /// Returns the number of rows changed.
    pub(crate) async fn repair_derived_state(&self) -> Result<u64> {
        let mut changed = 0;

        let proposals: Vec<(String, String, String, String)> = sqlx::query_as(
            r#"
            SELECT repo_name, attr_path, current_version, proposed_version FROM updates
            WHERE status = 'proposed' AND current_version IS NOT NULL
              AND proposed_version IS NOT NULL AND proposed_version != current_version
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("list proposals to reconcile")?;
        for (repo_name, attr_path, current, proposed) in proposals {
            if !version_at_least(&current, &proposed) {
                continue;
            }
            changed += sqlx::query(
                r#"
                UPDATE updates SET status = 'up_to_date', proposed_version = NULL
                WHERE repo_name = ? AND attr_path = ? AND status = 'proposed'
                  AND proposed_version = ?
                "#,
            )
            .bind(&repo_name)
            .bind(&attr_path)
            .bind(&proposed)
            .execute(&self.pool)
            .await
            .with_context(|| format!("reconcile proposal for {repo_name}:{attr_path}"))?
            .rows_affected();
        }

        let missing_errors: Vec<(String, String, String)> = sqlx::query_as(
            r#"
            SELECT u.repo_name, u.attr_path,
                   (SELECT l.error_log FROM update_logs l
                    WHERE l.repo_name = u.repo_name AND l.attr_path = u.attr_path
                      AND l.status = 'failed'
                    ORDER BY julianday(l.timestamp) DESC LIMIT 1) AS error_log
            FROM updates u
            WHERE u.status = 'failed' AND u.last_error IS NULL AND error_log IS NOT NULL
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("list failures without a summary")?;
        for (repo_name, attr_path, error_log) in missing_errors {
            changed += sqlx::query(
                "UPDATE updates SET last_error = ? \
                 WHERE repo_name = ? AND attr_path = ? AND last_error IS NULL",
            )
            .bind(summarize_error(&error_log))
            .bind(&repo_name)
            .bind(&attr_path)
            .execute(&self.pool)
            .await
            .with_context(|| format!("summarize failure for {repo_name}:{attr_path}"))?
            .rows_affected();
        }

        changed += self
            .backfill_failure_categories()
            .await
            .context("classify failure logs")?;

        Ok(changed)
    }

    /// Write a reconciled observation. `next_attempt` is written verbatim.
    async fn write_observation(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        state: &Reconciled,
        baseline: Option<&str>,
        next_attempt: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO updates (repo_name, attr_path, status, current_version,
                                 latest_upstream_version, proposed_version, baseline_version,
                                 failed_version, failure_count, last_error, last_checked,
                                 next_attempt)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path) DO UPDATE SET
                status = excluded.status,
                current_version = excluded.current_version,
                latest_upstream_version = excluded.latest_upstream_version,
                proposed_version = excluded.proposed_version,
                baseline_version = excluded.baseline_version,
                failed_version = excluded.failed_version,
                failure_count = excluded.failure_count,
                last_error = excluded.last_error,
                last_failure_category = CASE WHEN excluded.last_error IS NULL THEN NULL
                    ELSE updates.last_failure_category END,
                last_checked = excluded.last_checked,
                next_attempt = excluded.next_attempt
            "#,
        )
        .bind(repo_name)
        .bind(attr_path)
        .bind(state.status.as_str())
        .bind(current_version)
        .bind(&state.latest)
        .bind(&state.proposed)
        .bind(baseline)
        .bind(&state.failed_version)
        .bind(state.failure_count)
        .bind(&state.last_error)
        .bind(&now)
        .bind(next_attempt.map(|t| t.to_rfc3339()))
        .execute(&self.pool)
        .await
        .with_context(|| format!("record observation for {repo_name}:{attr_path}"))?;
        Ok(())
    }

    /// Record a check that will not dispatch an update (already up to date,
    /// already proposed, or upstream could not be queried).
    ///
    /// Applies the check backoff: 2 days → 4 days → 6 days (max).
    /// `latest = None` records an upstream error (with `error` as the reason).
    pub async fn record_no_update(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        latest_upstream_version: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now();
        let prev = self.get_update_record(repo_name, attr_path).await?;
        let backoff_days = check_backoff_days(
            prev.as_ref()
                .and_then(|r| r.last_checked.or(r.last_attempted)),
            now,
        );
        let next_attempt = now + Duration::days(backoff_days);
        debug!(
            "{}: No update to dispatch, next check {} ({} days)",
            attr_path,
            next_attempt.to_rfc3339(),
            backoff_days
        );

        let state = reconcile(
            prev.as_ref(),
            current_version,
            latest_upstream_version,
            error,
        );
        let baseline = prev.as_ref().and_then(|r| r.baseline_version.as_deref());
        self.write_observation(
            repo_name,
            attr_path,
            current_version,
            &state,
            baseline,
            Some(next_attempt),
        )
        .await
    }

    /// Another attr path of `repo_name` with the same `pname`,
    /// `current_version` and upstream that already has `target` proposed: an alias of the
    /// package (`python312Packages.foo` / `python313Packages.foo`) whose
    /// update covers this one too. Returns its attr path.
    ///
    /// Unlike the checker's in-run dedup set, this survives across runs: the
    /// alias proposed last run is in its success backoff and not checked
    /// again, so only the database knows the update is already proposed.
    pub async fn proposed_alias(
        &self,
        repo_name: &str,
        attr_path: &str,
        pname: &str,
        current_version: &str,
        target: &str,
        upstream: &crate::vcs_sources::UpstreamSource,
    ) -> Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT attr_path FROM updates
             WHERE repo_name = ? AND attr_path <> ? AND pname = ?
               AND current_version = ? AND proposed_version = ?
               AND upstream_type IS ? AND upstream_key IS ?
               AND upstream_instance IS ?
             ORDER BY attr_path LIMIT 1",
        )
        .bind(repo_name)
        .bind(attr_path)
        .bind(pname)
        .bind(current_version)
        .bind(target)
        .bind(upstream.source_type())
        .bind(upstream.source_key())
        .bind(upstream.instance())
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("look up proposed aliases of {repo_name}:{attr_path}"))
    }

    /// Record that the checker found a newer compatible release and is about
    /// to dispatch an update. Leaves backoff untouched (the attempt sets it).
    pub async fn record_update_available(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        latest_upstream_version: &str,
    ) -> Result<()> {
        let prev = self.get_update_record(repo_name, attr_path).await?;
        let state = reconcile(
            prev.as_ref(),
            current_version,
            Some(latest_upstream_version),
            None,
        );
        self.write_observation(
            repo_name,
            attr_path,
            current_version,
            &state,
            prev.as_ref().and_then(|r| r.baseline_version.as_deref()),
            prev.as_ref().and_then(|r| r.next_attempt),
        )
        .await
    }

    /// Record a `watch` observation of the best compatible upstream release.
    ///
    /// The first observation of a package records `latest` as its
    /// `baseline_version` (observe-only bootstrap). Returns the record as it
    /// was *before* this observation so the caller can decide whether to
    /// dispatch. Backoff is left untouched.
    pub async fn record_observation(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        latest_upstream_version: &str,
    ) -> Result<Option<UpdateRecord>> {
        let prev = self.get_update_record(repo_name, attr_path).await?;
        let current_version = effective_current_version(
            current_version,
            prev.as_ref().and_then(|r| r.current_version.as_deref()),
        );
        let state = reconcile(
            prev.as_ref(),
            current_version,
            Some(latest_upstream_version),
            None,
        );
        let baseline = prev
            .as_ref()
            .and_then(|r| r.baseline_version.as_deref())
            .unwrap_or(latest_upstream_version);
        self.write_observation(
            repo_name,
            attr_path,
            current_version,
            &state,
            Some(baseline),
            prev.as_ref().and_then(|r| r.next_attempt),
        )
        .await?;
        Ok(prev)
    }

    /// Record that a `watch` poll could not observe a package's upstream: the
    /// source failed, listed no releases, or cannot be polled. The status
    /// becomes `upstream_error` with `error` as the reason; the previously
    /// known latest version, the baseline and the backoff are kept, so the
    /// next successful observation picks up where this one left off.
    pub async fn record_upstream_error(
        &self,
        repo_name: &str,
        attr_path: &str,
        current_version: &str,
        error: &str,
    ) -> Result<()> {
        let prev = self.get_update_record(repo_name, attr_path).await?;
        let current_version = effective_current_version(
            current_version,
            prev.as_ref().and_then(|r| r.current_version.as_deref()),
        );
        let state = reconcile(prev.as_ref(), current_version, None, Some(error));
        self.write_observation(
            repo_name,
            attr_path,
            current_version,
            &state,
            prev.as_ref().and_then(|r| r.baseline_version.as_deref()),
            prev.as_ref().and_then(|r| r.next_attempt),
        )
        .await
    }

    /// Record a successful update (built and committed / PR opened).
    ///
    /// Sets the status to `proposed`, clears failure bookkeeping and resets the
    /// backoff to 2 days. PR details are recorded afterwards via
    /// [`Self::record_pr_info`].
    pub async fn record_successful_update(
        &self,
        repo_name: &str,
        attr_path: &str,
        old_version: &str,
        new_version: &str,
        rebuild_count: Option<usize>,
        session_id: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now();
        let next_attempt = now + Duration::days(FIRST_BACKOFF_DAYS);

        match rebuild_count {
            Some(count) => info!(
                "{}: Successful update from {} to {} ({} rebuilds)",
                attr_path, old_version, new_version, count
            ),
            None => info!(
                "{}: Successful update from {} to {}",
                attr_path, old_version, new_version
            ),
        }

        let rebuild_count = rebuild_count
            .map(i64::try_from)
            .transpose()
            .context("rebuild_count overflowed i64")?;

        sqlx::query(
            r#"
            INSERT INTO updates (repo_name, attr_path, status, current_version,
                                 latest_upstream_version, proposed_version, failure_count,
                                 last_attempted, next_attempt, rebuild_count, last_session_id)
            VALUES (?, ?, 'proposed', ?, ?, ?, 0, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path) DO UPDATE SET
                status = 'proposed',
                current_version = excluded.current_version,
                latest_upstream_version = excluded.latest_upstream_version,
                proposed_version = excluded.proposed_version,
                failed_version = NULL,
                failure_count = 0,
                last_error = NULL,
                last_failure_category = NULL,
                last_attempted = excluded.last_attempted,
                next_attempt = excluded.next_attempt,
                rebuild_count = COALESCE(excluded.rebuild_count, updates.rebuild_count),
                last_session_id = excluded.last_session_id,
                pr_url = NULL,
                pr_number = NULL,
                skipped_version = NULL,
                skipped_reason = NULL
            "#,
        )
        .bind(repo_name)
        .bind(attr_path)
        .bind(old_version)
        .bind(new_version)
        .bind(new_version)
        .bind(now.to_rfc3339())
        .bind(next_attempt.to_rfc3339())
        .bind(rebuild_count)
        .bind(session_id)
        .execute(&self.pool)
        .await
        .context("Failed to record successful update")?;

        Ok(())
    }

    /// An update of `attr_path` to `version` built but was not proposed
    /// (`reason`: no PR configuration, PR declined). The status is left as
    /// it is (`outdated`); `skipped_version`/`skipped_reason` record the
    /// outcome and `next_attempt` holds the version back for
    /// [`FIRST_BACKOFF_DAYS`], so it is not rebuilt on every run or poll.
    pub async fn record_skipped_update(
        &self,
        repo_name: &str,
        attr_path: &str,
        version: &str,
        reason: &str,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.record_skipped_update_until(
            repo_name,
            attr_path,
            version,
            reason,
            session_id,
            Duration::days(FIRST_BACKOFF_DAYS),
        )
        .await
    }

    /// [`Self::record_skipped_update`], holding the version back for `hold`
    /// (release assets not published yet: a few hours).
    pub async fn record_skipped_update_until(
        &self,
        repo_name: &str,
        attr_path: &str,
        version: &str,
        reason: &str,
        session_id: Option<&str>,
        hold: Duration,
    ) -> Result<()> {
        let now = Utc::now();
        let next_attempt = now + hold;
        sqlx::query(
            r#"
            INSERT INTO updates (repo_name, attr_path, status, latest_upstream_version,
                                 skipped_version, skipped_reason, last_attempted,
                                 next_attempt, last_session_id)
            VALUES (?, ?, 'outdated', ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path) DO UPDATE SET
                skipped_version = excluded.skipped_version,
                skipped_reason = excluded.skipped_reason,
                last_attempted = excluded.last_attempted,
                next_attempt = excluded.next_attempt,
                last_session_id = excluded.last_session_id
            "#,
        )
        .bind(repo_name)
        .bind(attr_path)
        .bind(version)
        .bind(version)
        .bind(reason)
        .bind(now.to_rfc3339())
        .bind(next_attempt.to_rfc3339())
        .bind(session_id)
        .execute(&self.pool)
        .await
        .context("Failed to record skipped update")?;
        Ok(())
    }

    /// The row's current hold of a skipped update: `skipped_version` and
    /// `skipped_reason` ([`Self::record_skipped_update`]).
    pub async fn skipped_hold(
        &self,
        repo_name: &str,
        attr_path: &str,
    ) -> Result<Option<(String, String)>> {
        let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT skipped_version, skipped_reason FROM updates \
             WHERE repo_name = ? AND attr_path = ?",
        )
        .bind(repo_name)
        .bind(attr_path)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("get skipped hold of {repo_name}:{attr_path}"))?;
        Ok(row.and_then(|(version, reason)| Some((version?, reason.unwrap_or_default()))))
    }

    /// A proposed update's PR was closed without being merged: the proposal
    /// is withdrawn and recorded like a failed attempt at that version
    /// (`failed`, failure backoff), so the same version is proposed again
    /// only after the backoff, while a newer release is proposed right away.
    /// A group PR carries every member's proposal, so all of them are
    /// withdrawn.
    ///
    /// A package that moved on since (a newer release is `outdated`, or a
    /// failed attempt at it is `failed`) still has the PR's proposal: only
    /// the proposal is withdrawn, the newer state is kept.
    ///
    /// Returns the attr path and version of each withdrawn proposal; empty
    /// when no package has a proposal with that PR (unknown PR, or already
    /// merged or handled).
    pub async fn record_pr_closed(
        &self,
        repo_name: &str,
        pr_number: i64,
    ) -> Result<Vec<(String, String)>> {
        let mut tx = self.pool.begin().await.context("begin transaction")?;
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            r#"
            SELECT attr_path, proposed_version, failure_count FROM updates
            WHERE repo_name = ? AND pr_number = ? AND proposed_version IS NOT NULL
            ORDER BY attr_path
            "#,
        )
        .bind(repo_name)
        .bind(pr_number)
        .fetch_all(&mut *tx)
        .await
        .context("look up proposals by PR number")?;
        let now = Utc::now();
        let mut withdrawn = Vec::with_capacity(rows.len());
        for (attr_path, version, failure_count) in rows {
            let next_attempt = now + Duration::days(failure_backoff_days(failure_count + 1));
            let changed = sqlx::query(
                r#"
                UPDATE updates SET
                    failed_version = CASE WHEN status = 'proposed'
                        THEN proposed_version ELSE failed_version END,
                    failure_count = CASE WHEN status = 'proposed'
                        THEN failure_count + 1 ELSE failure_count END,
                    last_error = CASE WHEN status = 'proposed'
                        THEN ?1 ELSE last_error END,
                    last_attempted = CASE WHEN status = 'proposed'
                        THEN ?2 ELSE last_attempted END,
                    next_attempt = CASE WHEN status = 'proposed'
                        THEN ?3 ELSE next_attempt END,
                    status = CASE WHEN status = 'proposed'
                        THEN 'failed' ELSE status END,
                    proposed_version = NULL
                WHERE repo_name = ?4 AND attr_path = ?5
                  AND pr_number = ?6 AND proposed_version = ?7
                "#,
            )
            .bind(format!("PR #{pr_number} was closed without merging"))
            .bind(now.to_rfc3339())
            .bind(next_attempt.to_rfc3339())
            .bind(repo_name)
            .bind(&attr_path)
            .bind(pr_number)
            .bind(&version)
            .execute(&mut *tx)
            .await
            .context("withdraw closed proposal")?
            .rows_affected();
            if changed > 0 {
                withdrawn.push((attr_path, version));
            }
        }
        tx.commit().await.context("commit withdrawn proposals")?;
        Ok(withdrawn)
    }

    /// The numbers of `repo_name`'s PRs still recorded as open (`pr_url` and
    /// `proposed_version` both set), each once: a group PR is shared by its
    /// members. Rows without a `pr_number` are left out.
    pub async fn open_pr_numbers(&self, repo_name: &str) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            r#"
            SELECT DISTINCT pr_number FROM updates
            WHERE repo_name = ? AND pr_number IS NOT NULL
              AND pr_url IS NOT NULL AND proposed_version IS NOT NULL
            ORDER BY pr_number
            "#,
        )
        .bind(repo_name)
        .fetch_all(&self.pool)
        .await
        .context("list open PRs")
    }

    /// Record PR information for a successful update
    pub async fn record_pr_info(
        &self,
        repo_name: &str,
        attr_path: &str,
        pr_url: &str,
        pr_number: i64,
    ) -> Result<()> {
        info!("{}: Recording PR #{} ({})", attr_path, pr_number, pr_url);

        sqlx::query(
            r#"
            UPDATE updates
            SET pr_url = ?, pr_number = ?
            WHERE repo_name = ? AND attr_path = ?
            "#,
        )
        .bind(pr_url)
        .bind(pr_number)
        .bind(repo_name)
        .bind(attr_path)
        .execute(&self.pool)
        .await
        .context("Failed to record PR info")?;

        Ok(())
    }

    /// Record the CVE delta of a proposed update (shown on the dashboard).
    pub async fn record_cve_counts(
        &self,
        repo_name: &str,
        attr_path: &str,
        resolved: usize,
        introduced: usize,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE updates SET cve_resolved_count = ?, cve_introduced_count = ? \
             WHERE repo_name = ? AND attr_path = ?",
        )
        .bind(i64::try_from(resolved).unwrap_or(i64::MAX))
        .bind(i64::try_from(introduced).unwrap_or(i64::MAX))
        .bind(repo_name)
        .bind(attr_path)
        .execute(&self.pool)
        .await
        .with_context(|| format!("record CVE counts for {repo_name}:{attr_path}"))?;
        Ok(())
    }

    /// The most severe known vulnerability that updating `attr` from
    /// `current` to `target` fixes (see [`crate::cve::store::security_fixes`]),
    /// when the security backoff is on. Lookup errors are logged and count
    /// as none.
    async fn fixed_severity(
        &self,
        repo_name: &str,
        attr_path: &str,
        current: Option<&str>,
        target: Option<&str>,
    ) -> Option<VulnSeverity> {
        self.security_min_severity?;
        let (current, target) = (current?, target?);
        match crate::cve::store::security_fixes_for_update(
            &self.pool, repo_name, attr_path, current, target,
        )
        .await
        {
            Ok(fixes) => crate::cve::store::max_severity(&fixes),
            Err(e) => {
                warn!("{attr_path}: security fix lookup failed: {e:#}");
                None
            },
        }
    }

    /// Cap the failure backoff of `failed` packages whose failed version
    /// fixes a vulnerability at or above the security threshold at
    /// [`SECURITY_BACKOFF_DAYS`] after their last attempt. The vulnerability
    /// may have been found (or its severity raised) after the failure was
    /// recorded, so this runs after every CVE scan. Returns the number of
    /// rows changed.
    pub async fn apply_security_backoff(&self, repo_name: Option<&str>) -> Result<u64> {
        let Some(min) = self.security_min_severity else {
            return Ok(0);
        };
        let rows: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
            r#"
            SELECT u.repo_name, u.attr_path, u.current_version, u.failed_version,
                   u.last_attempted, u.next_attempt
            FROM updates u
            WHERE u.status = 'failed' AND u.failed_version IS NOT NULL
              AND u.current_version IS NOT NULL AND u.last_attempted IS NOT NULL
              AND u.next_attempt IS NOT NULL
              AND (?1 IS NULL OR u.repo_name = ?1)
              AND EXISTS (SELECT 1 FROM package_vulnerabilities v
                          WHERE v.repo_name = u.repo_name AND v.attr_path = u.attr_path
                            AND v.version = u.current_version AND v.fixed_in_latest = 1)
            "#,
        )
        .bind(repo_name)
        .fetch_all(&self.pool)
        .await
        .context("select failed packages with security fixes")?;
        let mut changed = 0;
        for (repo, attr, current, failed, last_attempted, next_attempt) in rows {
            let fixes = crate::cve::store::security_fixes_for_update(
                &self.pool, &repo, &attr, &current, &failed,
            )
            .await?;
            if crate::cve::store::max_severity(&fixes).is_none_or(|s| s < min) {
                continue;
            }
            let (Some(last), Some(next)) = (
                parse_rfc3339(Some(last_attempted)),
                parse_rfc3339(Some(next_attempt)),
            ) else {
                continue;
            };
            let cap = last + Duration::days(SECURITY_BACKOFF_DAYS);
            if next <= cap {
                continue;
            }
            info!(
                "{}: {} fixes {}; retrying the failed update after {}",
                attr,
                failed,
                crate::cve::store::fixes_list(&fixes),
                cap.to_rfc3339()
            );
            changed += sqlx::query(
                "UPDATE updates SET next_attempt = ?1 \
                 WHERE repo_name = ?2 AND attr_path = ?3 AND status = 'failed' \
                   AND failed_version = ?4",
            )
            .bind(cap.to_rfc3339())
            .bind(&repo)
            .bind(&attr)
            .bind(&failed)
            .execute(&self.pool)
            .await
            .context("shorten security fix backoff")?
            .rows_affected();
        }
        Ok(changed)
    }

    /// Record a failed update attempt.
    ///
    /// Writes the full error log to `update_logs` and marks the package as
    /// `failed` with a stepped backoff based on consecutive failures:
    /// 2 days → 4 days → 6 days (max), at most [`SECURITY_BACKOFF_DAYS`] when
    /// the target version fixes a known vulnerability at or above the
    /// security threshold ([`Database::set_security_min_severity`]).
    pub async fn record_failed_update(&self, failure: &FailedUpdate<'_>) -> Result<()> {
        let now = Utc::now();
        let key = failure.log_key();
        debug!(
            "{}: Recording failed update attempt ({})",
            failure.attr_path, key
        );

        let pname: Option<String> =
            sqlx::query_scalar("SELECT pname FROM updates WHERE repo_name = ? AND attr_path = ?")
                .bind(failure.repo_name)
                .bind(failure.attr_path)
                .fetch_optional(&self.pool)
                .await
                .context("Failed to read package name")?
                .flatten();
        let category = crate::failure_category::classify(&FailureInput {
            log: failure.error_log,
            error_type: failure.error_type,
            phase: failure.phase,
            attr_path: failure.attr_path,
            pname: pname.as_deref(),
            drv_path: Some(&key),
            new_version: failure.new_version,
        });

        sqlx::query(
            r#"
            INSERT INTO update_logs (drv_path, attr_path, timestamp, status, error_log,
                                     old_version, new_version, repo_name, session_id,
                                     phase, error_type, failure_category, failure_phase,
                                     failure_detail, failed_drv, failure_dependency,
                                     failure_category_source, failure_category_version)
            VALUES (?, ?, ?, 'failed', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, drv_path, COALESCE(new_version, '')) DO UPDATE SET
                timestamp = excluded.timestamp,
                error_log = excluded.error_log,
                old_version = excluded.old_version,
                session_id = excluded.session_id,
                phase = excluded.phase,
                error_type = excluded.error_type,
                failure_category = excluded.failure_category,
                failure_phase = excluded.failure_phase,
                failure_detail = excluded.failure_detail,
                failed_drv = excluded.failed_drv,
                failure_dependency = excluded.failure_dependency,
                failure_category_source = excluded.failure_category_source,
                failure_category_version = excluded.failure_category_version
            "#,
        )
        .bind(&key)
        .bind(failure.attr_path)
        .bind(now.to_rfc3339())
        .bind(failure.error_log)
        .bind(failure.old_version)
        .bind(failure.new_version)
        .bind(failure.repo_name)
        .bind(failure.session_id)
        .bind(failure.phase)
        .bind(failure.error_type)
        .bind(category.category.as_str())
        .bind(category.phase.as_deref())
        .bind(category.detail.as_deref())
        .bind(category.failed_drv.as_deref())
        .bind(category.dependency_failed)
        .bind(category.source.as_str())
        .bind(crate::failure_category::CLASSIFIER_VERSION)
        .execute(&self.pool)
        .await
        .context("Failed to record failed update log")?;

        let summary = {
            let line = summarize_error(failure.error_log);
            match failure.phase {
                Some(phase) if !line.is_empty() => format!("{phase}: {line}"),
                Some(phase) => format!("{phase} failed"),
                None => line,
            }
        };
        let fixed = self
            .fixed_severity(
                failure.repo_name,
                failure.attr_path,
                failure.old_version,
                failure.new_version,
            )
            .await;
        let min = self.security_min_severity;
        let backoff_at = |count: i64| {
            (now + Duration::days(security_failure_backoff_days(count, fixed, min))).to_rfc3339()
        };

        sqlx::query(
            r#"
            INSERT INTO updates (repo_name, attr_path, status, current_version, failed_version,
                                 failure_count, last_error, last_failure_category,
                                 last_session_id, last_attempted, next_attempt)
            VALUES (?, ?, 'failed', ?, ?, 1, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path) DO UPDATE SET
                status = 'failed',
                current_version = COALESCE(excluded.current_version, updates.current_version),
                failed_version = excluded.failed_version,
                failure_count = updates.failure_count + 1,
                last_error = excluded.last_error,
                last_failure_category = excluded.last_failure_category,
                last_session_id = excluded.last_session_id,
                last_attempted = excluded.last_attempted,
                next_attempt = CASE updates.failure_count + 1
                    WHEN 1 THEN ? WHEN 2 THEN ? ELSE ? END,
                skipped_version = NULL,
                skipped_reason = NULL
            "#,
        )
        .bind(failure.repo_name)
        .bind(failure.attr_path)
        .bind(failure.old_version)
        .bind(failure.new_version)
        .bind(&summary)
        .bind(category.category.as_str())
        .bind(failure.session_id)
        .bind(now.to_rfc3339())
        .bind(backoff_at(1))
        .bind(backoff_at(1))
        .bind(backoff_at(2))
        .bind(backoff_at(3))
        .execute(&self.pool)
        .await
        .context("Failed to record failed update state")?;

        Ok(())
    }

    /// Get a log entry by drv_path (supports both full path and hash-name format)
    pub async fn get_log_by_drv(&self, drv_identifier: &str) -> Result<Option<UpdateLog>> {
        let mut log = sqlx::query_as::<_, UpdateLog>(&format!(
            "SELECT {LOG_COLUMNS} FROM update_logs WHERE drv_path = ? \
             ORDER BY timestamp DESC LIMIT 1"
        ))
        .bind(drv_identifier)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("get log by drv {drv_identifier}"))?;

        // If no exact match and identifier doesn't start with /nix/store/,
        // try matching the end of drv_path
        if log.is_none() && !drv_identifier.starts_with("/nix/store/") {
            log = sqlx::query_as::<_, UpdateLog>(&format!(
                "SELECT {LOG_COLUMNS} FROM update_logs WHERE drv_path LIKE ? \
                 ORDER BY timestamp DESC LIMIT 1"
            ))
            .bind(format!("%/{drv_identifier}"))
            .fetch_optional(&self.pool)
            .await
            .with_context(|| format!("get log by drv suffix {drv_identifier}"))?;
        }

        Ok(log)
    }

    /// Get all failed logs for an attr_path (of `repo_name`, or any repo),
    /// most recent first
    pub async fn get_all_failed_logs_by_attr(
        &self,
        repo_name: Option<&str>,
        attr_path: &str,
    ) -> Result<Vec<UpdateLog>> {
        let logs = sqlx::query_as::<_, UpdateLog>(&format!(
            "SELECT {LOG_COLUMNS} FROM update_logs
             WHERE attr_path = ?1 AND (?2 IS NULL OR repo_name = ?2)
             ORDER BY timestamp DESC"
        ))
        .bind(attr_path)
        .bind(repo_name)
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("get failed logs for {attr_path}"))?;

        Ok(logs)
    }

    /// Query failed update logs with optional filtering.
    ///
    /// With `still_failing`, only logs of packages whose `updates` row is
    /// still `failed` are returned (packages fixed since are left out).
    pub async fn query_failed_logs(
        &self,
        repo_name: Option<&str>,
        package_pattern: Option<&str>,
        since: Option<DateTime<Utc>>,
        limit: Option<usize>,
        still_failing: bool,
    ) -> Result<Vec<UpdateLog>> {
        let columns = LOG_COLUMNS
            .split(',')
            .map(|c| {
                let c = c.trim();
                format!("l.{c} AS {c}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut query = format!("SELECT {columns} FROM update_logs l");
        if still_failing {
            query.push_str(
                " JOIN updates u ON u.repo_name = l.repo_name AND u.attr_path = l.attr_path \
                 AND u.status = 'failed'",
            );
        }
        query.push_str(" WHERE l.status = 'failed'");

        if repo_name.is_some() {
            query.push_str(" AND l.repo_name = ?");
        }
        if package_pattern.is_some() {
            query.push_str(" AND l.attr_path LIKE ?");
        }
        if since.is_some() {
            query.push_str(" AND l.timestamp >= ?");
        }

        query.push_str(" ORDER BY l.timestamp DESC");

        if let Some(lim) = limit {
            query.push_str(&format!(" LIMIT {lim}"));
        }

        let mut q = sqlx::query_as::<_, UpdateLog>(&query);

        if let Some(repo) = repo_name {
            q = q.bind(repo.to_owned());
        }
        if let Some(pattern) = package_pattern {
            q = q.bind(pattern.to_owned());
        }
        if let Some(since_dt) = since {
            q = q.bind(since_dt.to_rfc3339());
        }

        let logs = q
            .fetch_all(&self.pool)
            .await
            .context("query failed update logs")?;

        Ok(logs)
    }
}

/// Escape `%`, `_` and `\` for a `LIKE ... ESCAPE '\'` pattern.
fn like_substring(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len() + 2);
    out.push('%');
    for c in needle.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// SQL predicate of a skipped row (built but not proposed). It is the row's
/// latest hold: the next failure or success clears `skipped_version`.
const SKIPPED_ROW: &str = "skipped_version IS NOT NULL";
/// SQL predicate of a failed row. A `failed` row with a later skip counts as
/// skipped, so the kinds never overlap.
const FAILED_ROW: &str = "(status = 'failed' AND skipped_version IS NULL)";

/// Append the `WHERE` clause selecting the rows `filter` matches.
fn push_failure_filter(qb: &mut QueryBuilder<'_, Sqlite>, filter: &FailureResetFilter) {
    match filter.scope {
        ResetScope::Failed => qb.push(" WHERE ").push(FAILED_ROW),
        ResetScope::Skipped => qb.push(" WHERE ").push(SKIPPED_ROW),
        ResetScope::FailedAndSkipped => qb
            .push(" WHERE (")
            .push(FAILED_ROW)
            .push(" OR ")
            .push(SKIPPED_ROW)
            .push(")"),
    };
    if let Some(repo) = &filter.repo_name {
        qb.push(" AND repo_name = ").push_bind(repo.clone());
    }
    if !filter.attr_paths.is_empty() {
        qb.push(" AND attr_path IN (");
        let mut sep = qb.separated(", ");
        for attr in &filter.attr_paths {
            sep.push_bind(attr.clone());
        }
        qb.push(")");
    }
    if !filter.session_ids.is_empty() {
        qb.push(" AND last_session_id IN (");
        let mut sep = qb.separated(", ");
        for session in &filter.session_ids {
            sep.push_bind(session.clone());
        }
        qb.push(")");
    }
    if let Some(since) = filter.since {
        qb.push(" AND julianday(last_attempted) >= julianday(")
            .push_bind(since.to_rfc3339())
            .push(")");
    }
    if let Some(until) = filter.until {
        qb.push(" AND julianday(last_attempted) <= julianday(")
            .push_bind(until.to_rfc3339())
            .push(")");
    }
    if let Some(needle) = &filter.error_match {
        let pattern = like_substring(needle);
        // Skipped rows match their reason; failed rows their error summary
        // or the full log of the last failure.
        qb.push(" AND (CASE WHEN ")
            .push(SKIPPED_ROW)
            .push(" THEN skipped_reason LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\' ELSE (last_error LIKE ")
            .push_bind(pattern.clone())
            .push(
                " ESCAPE '\\' OR EXISTS (SELECT 1 FROM update_logs l \
                 WHERE l.attr_path = updates.attr_path \
                   AND COALESCE(l.repo_name, '') = updates.repo_name \
                   AND l.status = 'failed' \
                   AND (updates.last_session_id IS NULL \
                        OR l.session_id = updates.last_session_id) \
                   AND l.error_log LIKE ",
            )
            .push_bind(pattern)
            .push(" ESCAPE '\\')) END)");
    }
}

impl Database {
    /// Clear the backoff of the rows `filter` matches (failed, skipped or
    /// both, [`ResetScope`]), so the next `run`/`watch` poll attempts them
    /// again.
    ///
    /// For failures that were not the package's fault (a broken nix daemon,
    /// a full disk): `next_attempt` is cleared and `failure_count` reset, so
    /// they do not step up the backoff of a later genuine failure. `status`,
    /// `failed_version` and `last_error` are kept for the dashboard until the
    /// retry overwrites them.
    ///
    /// For skipped updates (built, not proposed): `next_attempt` is cleared,
    /// which releases the hold (`run` checks `next_attempt`, and watch's
    /// `dispatch_decision` backs off a `skipped_version` only while it is in
    /// the future). `skipped_version`/`skipped_reason` stay as history until
    /// the retry overwrites them, like a failure's, and `failure_count` is
    /// left alone: no failure is being forgiven. With `dry_run`, nothing is
    /// changed.
    ///
    /// Returns the matched rows as they were before the reset.
    pub async fn reset_failures(
        &self,
        filter: &FailureResetFilter,
        dry_run: bool,
    ) -> Result<Vec<ResetFailure>> {
        let mut tx = self.pool.begin().await.context("begin reset_failures")?;

        let mut select = QueryBuilder::<Sqlite>::new(
            "SELECT repo_name, attr_path, failed_version, failure_count, last_error, \
                    last_attempted, next_attempt, skipped_version, skipped_reason \
             FROM updates",
        );
        push_failure_filter(&mut select, filter);
        select.push(" ORDER BY repo_name, attr_path");
        let rows = select
            .build()
            .fetch_all(&mut *tx)
            .await
            .context("select updates to reset")?;

        let matched = rows
            .iter()
            .map(|row| {
                Ok(ResetFailure {
                    repo_name: row.try_get("repo_name")?,
                    attr_path: row.try_get("attr_path")?,
                    failed_version: row.try_get("failed_version")?,
                    failure_count: row.try_get("failure_count")?,
                    last_error: row.try_get("last_error")?,
                    last_attempted: parse_rfc3339(row.try_get("last_attempted")?),
                    next_attempt: parse_rfc3339(row.try_get("next_attempt")?),
                    skipped_version: row.try_get("skipped_version")?,
                    skipped_reason: row.try_get("skipped_reason")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        if !dry_run && !matched.is_empty() {
            let mut update = QueryBuilder::<Sqlite>::new(
                "UPDATE updates SET next_attempt = NULL, failure_count = CASE WHEN ",
            );
            update
                .push(SKIPPED_ROW)
                .push(" THEN failure_count ELSE 0 END");
            push_failure_filter(&mut update, filter);
            let result = update
                .build()
                .execute(&mut *tx)
                .await
                .context("reset failure backoff")?;
            info!("Reset the backoff of {} packages", result.rows_affected());
        }

        tx.commit().await.context("commit reset_failures")?;
        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    fn record(proposed: Option<&str>, failed: Option<&str>, failures: i64) -> UpdateRecord {
        UpdateRecord {
            status: UpdateStatus::Pending,
            current_version: Some("1.0".into()),
            latest_upstream_version: Some("1.1".into()),
            proposed_version: proposed.map(Into::into),
            baseline_version: None,
            failed_version: failed.map(Into::into),
            failure_count: failures,
            last_error: failed.map(|_| "build: boom".into()),
            last_checked: None,
            last_attempted: None,
            next_attempt: None,
            skipped_version: None,
        }
    }

    /// Apply the migrations in `range` by executing their SQL directly.
    async fn apply_migrations(pool: &sqlx::SqlitePool, range: impl std::ops::RangeBounds<i64>) {
        use sqlx::Executor;
        for m in sqlx::migrate!("./migrations").iter() {
            if range.contains(&m.version) {
                pool.execute(&*m.sql).await.unwrap();
            }
        }
    }

    /// A database created before the dashboard data model (20261111), with
    /// the rows the old CLI wrote, upgraded through every later migration
    /// and then repaired as `Database::new` does.
    #[tokio::test]
    async fn legacy_database_is_upgraded_and_repaired() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        apply_migrations(&pool, ..20261111).await;
        sqlx::query(
            r#"
            INSERT INTO updates (attr_path, last_attempted, next_attempt, current_version,
                                 proposed_version, latest_upstream_version, pr_url, pr_number)
            VALUES
              -- open proposal with a PR: stays proposed
              ('hello', '2026-11-01T00:00:00+00:00', NULL, '2.12', '2.12.1', '2.12.1',
               'https://github.com/o/r/pull/5', 5),
              -- tree moved past the proposal: merged
              ('jq', '2026-11-01T00:00:00+00:00', NULL, '1.8', '1.7', '1.8', NULL, NULL),
              -- dated versions, tree past the proposal: merged
              ('nightly', '2026-11-01T00:00:00+00:00', NULL, '0-unstable-2026-02-01',
               '0-unstable-2026-01-15', NULL, NULL, NULL),
              -- failed twice after its last check: failed
              ('curl', '2026-11-01T00:00:00+00:00', '2026-11-09T00:00:00+00:00', '8.9', NULL,
               '8.10', NULL, NULL),
              -- failed, then a later check found it up to date: not failed
              ('zlib', '2026-11-05T00:00:00+00:00', NULL, '1.3', NULL, '1.3', NULL, NULL)
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            INSERT INTO update_logs (drv_path, attr_path, timestamp, status, error_log,
                                     old_version, new_version, session_id)
            VALUES
              ('/nix/store/a-curl.drv', 'curl', '2026-11-02T00:00:00+00:00', 'failed',
               'building' || char(10) || 'error: old failure', '8.9', '8.10', 's1'),
              ('/nix/store/b-curl.drv', 'curl', '2026-11-03T00:00:00+00:00', 'failed',
               'building' || char(10) || 'error: hash mismatch' || char(10) || 'note: x', '8.9', '8.10', 's2'),
              ('/nix/store/c-zlib.drv', 'zlib', '2026-11-04T00:00:00+00:00', 'failed',
               'error: boom', '1.2', '1.3', 's1')
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        apply_migrations(&pool, 20261111..).await;

        let db = Database::from(pool);
        // Three package rows, and the three failure logs classified.
        assert_eq!(db.repair_derived_state().await.unwrap(), 6);
        let unclassified: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM update_logs WHERE failure_category IS NULL")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(unclassified, 0);
        // Idempotent.
        assert_eq!(db.repair_derived_state().await.unwrap(), 0);

        let get = |attr: &'static str| {
            let db = db.clone();
            async move { db.get_update_record("", attr).await.unwrap().unwrap() }
        };

        let hello = get("hello").await;
        assert_eq!(hello.status, UpdateStatus::Proposed);
        assert_eq!(hello.proposed_version.as_deref(), Some("2.12.1"));

        for attr in ["jq", "nightly"] {
            let r = get(attr).await;
            assert_eq!(r.status, UpdateStatus::UpToDate, "{attr}");
            assert_eq!(r.proposed_version, None, "{attr}");
        }

        let curl = get("curl").await;
        assert_eq!(curl.status, UpdateStatus::Failed);
        assert_eq!(curl.failure_count, 2);
        assert_eq!(curl.failed_version.as_deref(), Some("8.10"));
        assert_eq!(curl.last_error.as_deref(), Some("error: hash mismatch"));
        // The legacy backoff is kept.
        assert_eq!(
            curl.next_attempt.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-11-09T00:00:00+00:00")
        );
        let session: Option<String> =
            sqlx::query_scalar("SELECT last_session_id FROM updates WHERE attr_path = 'curl'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(session.as_deref(), Some("s2"));

        let zlib = get("zlib").await;
        assert_eq!(zlib.status, UpdateStatus::UpToDate);
        assert_eq!(zlib.failure_count, 0);
    }

    /// Failures and proposals the current code writes are left alone.
    #[tokio::test]
    async fn repair_leaves_current_state_alone() {
        let db = setup_db().await;
        let session = db
            .create_session(super::super::SessionMode::Run, None)
            .await
            .unwrap();
        db.record_failed_update(&FailedUpdate {
            repo_name: "",
            attr_path: "curl",
            drv_path: None,
            error_log: "error: boom",
            old_version: Some("8.9"),
            new_version: Some("8.10"),
            session_id: Some(&session),
            phase: Some("build"),
            error_type: None,
        })
        .await
        .unwrap();
        // Proposal ahead of the tree: still open.
        db.record_successful_update("", "hello", "2.12", "2.13", None, Some(&session))
            .await
            .unwrap();

        assert_eq!(db.repair_derived_state().await.unwrap(), 0);
        let curl = db.get_update_record("", "curl").await.unwrap().unwrap();
        assert_eq!(curl.last_error.as_deref(), Some("build: error: boom"));
        assert_eq!(curl.failure_count, 1);
    }

    /// A built but unproposed update holds its version back, keeps the row
    /// `outdated`, and is forgotten by the next failure.
    #[tokio::test]
    async fn skipped_updates_are_held_back_until_the_next_attempt() {
        let db = setup_db().await;
        db.record_skipped_update("", "curl", "8.10", "built 8.10, PR declined", None)
            .await
            .unwrap();
        let curl = db.get_update_record("", "curl").await.unwrap().unwrap();
        assert_eq!(curl.skipped_version.as_deref(), Some("8.10"));
        assert!(curl.in_backoff(Utc::now()));
        assert_eq!(curl.status, UpdateStatus::Outdated);
        assert_eq!(curl.failure_count, 0);

        db.record_failed_update(&FailedUpdate {
            repo_name: "",
            attr_path: "curl",
            drv_path: None,
            error_log: "error: boom",
            old_version: Some("8.9"),
            new_version: Some("8.10"),
            session_id: None,
            phase: Some("build"),
            error_type: None,
        })
        .await
        .unwrap();
        let curl = db.get_update_record("", "curl").await.unwrap().unwrap();
        assert_eq!(curl.skipped_version, None);
        assert_eq!(curl.status, UpdateStatus::Failed);
        assert_eq!(db.skipped_hold("", "curl").await.unwrap(), None);
    }

    /// A short hold (release assets not published yet) ends after `hold`,
    /// and the reason is readable for the next attempt's decision.
    #[tokio::test]
    async fn skipped_updates_can_be_held_back_briefly() {
        let db = setup_db().await;
        assert_eq!(db.skipped_hold("", "pkl").await.unwrap(), None);
        db.record_skipped_update_until(
            "",
            "pkl",
            "0.33.2",
            "release assets not published yet: https://github.com/apple/pkl/releases/download/0.33.2/pkl",
            None,
            Duration::hours(4),
        )
        .await
        .unwrap();
        let pkl = db.get_update_record("", "pkl").await.unwrap().unwrap();
        assert!(pkl.in_backoff(Utc::now() + Duration::hours(3)));
        assert!(!pkl.in_backoff(Utc::now() + Duration::hours(5)));
        let (version, reason) = db.skipped_hold("", "pkl").await.unwrap().unwrap();
        assert_eq!(version, "0.33.2");
        assert!(reason.starts_with("release assets not published yet"));
    }

    #[tokio::test]
    async fn failure_logs_are_kept_per_repo_and_version() {
        let db = setup_db().await;
        let fail = |repo, version, log| FailedUpdate {
            repo_name: repo,
            attr_path: "curl",
            drv_path: Some("/nix/store/a-curl.drv"),
            error_log: log,
            old_version: Some("8.9"),
            new_version: Some(version),
            session_id: None,
            phase: Some("build"),
            error_type: None,
        };
        for failure in [
            fail("", "8.10", "first"),
            // Same pre-update drv in another repo, and another version.
            fail("corepkgs", "8.10", "watch"),
            fail("", "8.11", "newer"),
            // A retry of the same update replaces its row.
            fail("", "8.10", "retry"),
        ] {
            db.record_failed_update(&failure).await.unwrap();
        }
        let logs: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT repo_name, new_version, error_log FROM update_logs ORDER BY 1, 2",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        let row = |r: &str, v: &str, l: &str| (r.to_owned(), v.to_owned(), l.to_owned());
        assert_eq!(
            logs,
            [
                row("", "8.10", "retry"),
                row("", "8.11", "newer"),
                row("corepkgs", "8.10", "watch"),
            ]
        );
        let latest = db
            .get_log_by_drv("/nix/store/a-curl.drv")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.error_log, "retry");
    }

    #[test]
    fn security_backoff_steps() {
        use VulnSeverity::{Critical, High, Low, Medium, Unknown};
        for (count, fixed, min, days) in [
            (1, None, Some(High), 2),
            (2, None, Some(High), 4),
            (3, None, Some(High), 6),
            (1, Some(High), Some(High), 1),
            (2, Some(High), Some(High), 1),
            (5, Some(Critical), Some(High), 1),
            (3, Some(Medium), Some(High), 6),
            (2, Some(Unknown), Some(Low), 4),
            (2, Some(Unknown), Some(Unknown), 1),
            (3, Some(Low), Some(Low), 1),
            (3, Some(Critical), None, 6),
            (1, Some(Critical), None, 2),
        ] {
            assert_eq!(
                security_failure_backoff_days(count, fixed, min),
                days,
                "{count} failures, fixes {fixed:?}, threshold {min:?}"
            );
        }
    }

    /// `curl` at 8.9 (latest 8.10) with a vulnerability of `severity` that
    /// 8.10 fixes.
    async fn vulnerable_curl(db: &Database, severity: &str) {
        sqlx::query(
            "INSERT INTO updates (repo_name, attr_path, status, current_version, \
             latest_upstream_version) VALUES ('', 'curl', 'outdated', '8.9', '8.10')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO package_vulnerabilities (repo_name, attr_path, vuln_id, osv_ids, \
             version, severity, fixed_in_latest, latest_version, first_seen, last_seen) \
             VALUES ('', 'curl', 'CVE-1', '[]', '8.9', ?1, 1, '8.10', 't', 't')",
        )
        .bind(severity)
        .execute(db.pool())
        .await
        .unwrap();
    }

    fn curl_failure() -> FailedUpdate<'static> {
        FailedUpdate {
            repo_name: "",
            attr_path: "curl",
            old_version: Some("8.9"),
            new_version: Some("8.10"),
            error_log: "error: boom",
            ..FailedUpdate::default()
        }
    }

    async fn backoff_hours(db: &Database) -> i64 {
        let rec = db.get_update_record("", "curl").await.unwrap().unwrap();
        (rec.next_attempt.unwrap() - rec.last_attempted.unwrap()).num_hours()
    }

    #[tokio::test]
    async fn security_fixes_back_off_one_day() {
        for (severity, min, hours) in [
            ("high", Some(VulnSeverity::High), [24, 24]),
            ("critical", Some(VulnSeverity::High), [24, 24]),
            ("medium", Some(VulnSeverity::High), [48, 96]),
            ("medium", Some(VulnSeverity::Medium), [24, 24]),
            ("critical", None, [48, 96]),
        ] {
            let mut db = setup_db().await;
            db.set_security_min_severity(min);
            vulnerable_curl(&db, severity).await;
            for expected in hours {
                db.record_failed_update(&curl_failure()).await.unwrap();
                assert_eq!(backoff_hours(&db).await, expected, "{severity} / {min:?}");
            }
        }

        // A failure at an older target than the scan's proves nothing.
        let db = setup_db().await;
        vulnerable_curl(&db, "critical").await;
        db.record_failed_update(&FailedUpdate {
            new_version: Some("8.9.1"),
            ..curl_failure()
        })
        .await
        .unwrap();
        assert_eq!(backoff_hours(&db).await, 48);
    }

    #[tokio::test]
    async fn apply_security_backoff_caps_earlier_failures() {
        let mut db = setup_db().await;
        db.set_security_min_severity(None);
        vulnerable_curl(&db, "high").await;
        db.record_failed_update(&curl_failure()).await.unwrap();
        db.record_failed_update(&curl_failure()).await.unwrap();
        assert_eq!(backoff_hours(&db).await, 96);

        // Off: nothing changes.
        assert_eq!(db.apply_security_backoff(None).await.unwrap(), 0);
        db.set_security_min_severity(Some(VulnSeverity::Critical));
        assert_eq!(db.apply_security_backoff(None).await.unwrap(), 0);
        // Other repo.
        db.set_security_min_severity(Some(VulnSeverity::High));
        assert_eq!(db.apply_security_backoff(Some("x")).await.unwrap(), 0);

        assert_eq!(db.apply_security_backoff(Some("")).await.unwrap(), 1);
        assert_eq!(backoff_hours(&db).await, 24);
        // Idempotent.
        assert_eq!(db.apply_security_backoff(None).await.unwrap(), 0);
        assert_eq!(
            db.get_update_record("", "curl")
                .await
                .unwrap()
                .unwrap()
                .failure_count,
            2
        );
    }

    #[test]
    fn backoff_steps() {
        let now = Utc::now();
        assert_eq!(check_backoff_days(None, now), 2);
        assert_eq!(check_backoff_days(Some(now - Duration::days(2)), now), 4);
        assert_eq!(check_backoff_days(Some(now - Duration::days(4)), now), 6);
        assert_eq!(failure_backoff_days(1), 2);
        assert_eq!(failure_backoff_days(2), 4);
        assert_eq!(failure_backoff_days(3), 6);
        assert_eq!(failure_backoff_days(10), 6);
    }

    #[test]
    fn reconcile_clears_merged_proposal_and_stale_failure() {
        // Tree caught up with the proposed version: proposal is merged.
        let prev = record(Some("1.1"), None, 0);
        let r = reconcile(Some(&prev), "1.1", Some("1.1"), None);
        assert_eq!(r.status, UpdateStatus::UpToDate);
        assert_eq!(r.proposed, None);

        // Tree moved past the failed version: failure bookkeeping is dropped.
        let prev = record(None, Some("1.1"), 2);
        let r = reconcile(Some(&prev), "1.2", Some("1.2"), None);
        assert_eq!(r.failed_version, None);
        assert_eq!(r.failure_count, 0);
        assert_eq!(r.last_error, None);

        // Same failed version still latest: keep failed status and error.
        let prev = record(None, Some("1.1"), 2);
        let r = reconcile(Some(&prev), "1.0", Some("1.1"), None);
        assert_eq!(r.status, UpdateStatus::Failed);
        assert_eq!(r.failure_count, 2);
        assert_eq!(r.last_error.as_deref(), Some("build: boom"));

        // Upstream error keeps the last known latest version.
        let prev = record(None, None, 0);
        let r = reconcile(Some(&prev), "1.0", None, Some("HTTP 500"));
        assert_eq!(r.status, UpdateStatus::UpstreamError);
        assert_eq!(r.latest.as_deref(), Some("1.1"));
        assert_eq!(r.last_error.as_deref(), Some("HTTP 500"));
    }

    #[tokio::test]
    async fn success_records_proposed_version_and_rebuilds() {
        let db = setup_db().await;
        db.record_successful_update("", "hello", "1.0", "1.1", Some(42), Some("s1"))
            .await
            .unwrap();
        db.record_pr_info("", "hello", "https://example/pr/1", 1)
            .await
            .unwrap();

        let rec = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Proposed);
        assert_eq!(rec.current_version.as_deref(), Some("1.0"));
        assert_eq!(rec.proposed_version.as_deref(), Some("1.1"));
        assert_eq!(rec.latest_upstream_version.as_deref(), Some("1.1"));
        assert!(rec.in_backoff(Utc::now()));

        let (rebuilds, pr): (Option<i64>, Option<String>) =
            sqlx::query_as("SELECT rebuild_count, pr_url FROM updates WHERE attr_path = 'hello'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(rebuilds, Some(42));
        assert_eq!(pr.as_deref(), Some("https://example/pr/1"));

        // Checker sees the proposal is still pending merge: stays proposed.
        db.record_no_update("", "hello", "1.0", Some("1.1"), None)
            .await
            .unwrap();
        let rec = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Proposed);

        // After merge the tree reports 1.1: up to date, proposal cleared.
        db.record_no_update("", "hello", "1.1", Some("1.1"), None)
            .await
            .unwrap();
        let rec = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::UpToDate);
        assert_eq!(rec.proposed_version, None);
    }

    #[test]
    fn version_at_least_cases() {
        // (a, b, a >= b)
        let cases = [
            ("1.1", "1.1", true),
            ("1.2", "1.1", true),
            ("1.10", "1.9", true),
            ("1.0", "1.1", false),
            ("1.0", "1.0.0", true),
            ("1.0", "1.0-rc1", true),
            ("1.0-rc1", "1.0", false),
            ("1.0-rc2", "1.0-rc1", true),
            ("1.1-rc1", "1.0", true),
            ("2024-01-01", "2023-12-31", true),
            ("2023-12-31", "2024-01-01", false),
            ("0-unstable-2024-02-01", "0-unstable-2024-01-15", true),
            ("0-unstable-2024-01-15", "0-unstable-2024-02-01", false),
            ("abd", "abc", true),
            ("abc", "abd", false),
            // Unseparated (PEP 440) and separated prereleases.
            ("1.0.0rc1", "1.0.0", false),
            ("1.0.0", "1.0.0rc1", true),
            ("1.0.0rc1", "1.0.0rc2", false),
            ("1.0.0rc2", "1.0.0rc1", true),
            ("3.0.0rc1", "3.0.0", false),
            ("1.3.0-rc1", "1.3.0", false),
            ("1.3.0", "1.3.0-rc1", true),
            ("2.0b1", "2.0a2", true),
            ("2.0.dev1", "2.0a1", false),
            ("1.0.0-beta", "1.0.0-alpha.2", true),
        ];
        for (a, b, expected) in cases {
            assert_eq!(version_at_least(a, b), expected, "{a} >= {b}");
        }
    }

    #[tokio::test]
    async fn upsert_package_info_reconciles_proposal_like_observations() {
        // (proposed, tree version at re-index, expected status, expected proposal)
        let cases = [
            ("1.1", "1.1", UpdateStatus::UpToDate, None),
            ("1.1", "1.2", UpdateStatus::UpToDate, None),
            ("1.1", "1.0.5", UpdateStatus::Proposed, Some("1.1")),
            ("1.10", "1.9", UpdateStatus::Proposed, Some("1.10")),
            (
                "0-unstable-2024-02-01",
                "0-unstable-2024-03-01",
                UpdateStatus::UpToDate,
                None,
            ),
            (
                "0-unstable-2024-02-01",
                "0-unstable-2024-01-15",
                UpdateStatus::Proposed,
                Some("0-unstable-2024-02-01"),
            ),
        ];
        let info = PackageInfo::default();
        for (proposed, current, status, expected) in cases {
            let db = setup_db().await;
            db.upsert_package_info("", "hello", "1.0", &info)
                .await
                .unwrap();
            db.record_successful_update("", "hello", "1.0", proposed, None, None)
                .await
                .unwrap();
            db.upsert_package_info("", "hello", current, &info)
                .await
                .unwrap();
            let rec = db.get_update_record("", "hello").await.unwrap().unwrap();
            assert_eq!(rec.current_version.as_deref(), Some(current));
            assert_eq!(
                (rec.status, rec.proposed_version.as_deref()),
                (status, expected),
                "proposed={proposed} current={current}"
            );
        }
    }

    #[tokio::test]
    async fn reset_failures_filters_and_clears_backoff() {
        let db = setup_db().await;
        let fail = |repo, attr, session, log| FailedUpdate {
            repo_name: repo,
            attr_path: attr,
            old_version: Some("1.0"),
            new_version: Some("1.1"),
            // The daemon error is deep in the log, not in the summary.
            error_log: log,
            phase: Some("build"),
            session_id: Some(session),
            ..FailedUpdate::default()
        };
        let daemon = "error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket'\n\
                      error: builder failed\n";
        let genuine = "error: builder for '/nix/store/x.drv' failed\n";
        for f in [
            fail("", "hello", "s1", daemon),
            fail("", "hello", "s1", daemon),
            fail("", "world", "s1", genuine),
            fail("a", "hello", "s2", daemon),
            fail("", "100%_odd", "s1", genuine),
        ] {
            db.record_failed_update(&f).await.unwrap();
        }

        let attrs = |rows: &[ResetFailure]| {
            rows.iter()
                .map(|r| format!("{}:{}", r.repo_name, r.attr_path))
                .collect::<Vec<_>>()
        };
        let by_error = FailureResetFilter {
            error_match: Some("DAEMON-SOCKET".into()),
            ..FailureResetFilter::default()
        };
        // Dry run lists without changing anything.
        let rows = db.reset_failures(&by_error, true).await.unwrap();
        assert_eq!(attrs(&rows), [":hello", "a:hello"]);
        assert_eq!(rows[0].failure_count, 2);
        assert!(!db.should_check_update("", "hello").await.unwrap());

        let scoped = FailureResetFilter {
            repo_name: Some(String::new()),
            ..by_error.clone()
        };
        let rows = db.reset_failures(&scoped, false).await.unwrap();
        assert_eq!(attrs(&rows), [":hello"]);
        let rec = db.get_update_record("", "hello").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Failed);
        assert_eq!(rec.failure_count, 0);
        assert!(rec.next_attempt.is_none());
        assert_eq!(rec.failed_version.as_deref(), Some("1.1"));
        assert!(db.should_check_update("", "hello").await.unwrap());
        // Other repos and genuine failures keep their backoff.
        assert!(!db.should_check_update("a", "hello").await.unwrap());
        assert!(!db.should_check_update("", "world").await.unwrap());

        // LIKE wildcards in the needle are literal.
        let wildcard = FailureResetFilter {
            error_match: Some("%".into()),
            ..FailureResetFilter::default()
        };
        assert!(db.reset_failures(&wildcard, true).await.unwrap().is_empty());

        // Session, attr and time filters.
        let by_session = FailureResetFilter {
            session_ids: vec!["s2".into()],
            ..FailureResetFilter::default()
        };
        assert_eq!(
            attrs(&db.reset_failures(&by_session, true).await.unwrap()),
            ["a:hello"]
        );
        let by_attr = FailureResetFilter {
            attr_paths: vec!["world".into(), "100%_odd".into()],
            ..FailureResetFilter::default()
        };
        assert_eq!(
            attrs(&db.reset_failures(&by_attr, true).await.unwrap()),
            [":100%_odd", ":world"]
        );
        let future = FailureResetFilter {
            since: Some(Utc::now() + Duration::hours(1)),
            ..FailureResetFilter::default()
        };
        assert!(db.reset_failures(&future, true).await.unwrap().is_empty());
        let past = FailureResetFilter {
            since: Some(Utc::now() - Duration::hours(1)),
            until: Some(Utc::now() + Duration::hours(1)),
            ..FailureResetFilter::default()
        };
        assert_eq!(db.reset_failures(&past, true).await.unwrap().len(), 4);
    }

    /// Skipped updates (built, not proposed) are released by
    /// `ResetScope::Skipped`/`FailedAndSkipped` only; the filters apply to
    /// them too, `error_match` against `skipped_reason`.
    #[tokio::test]
    async fn reset_failures_releases_skipped_updates() {
        let db = setup_db().await;
        db.record_failed_update(&FailedUpdate {
            repo_name: "",
            attr_path: "broken",
            old_version: Some("1.0"),
            new_version: Some("1.1"),
            error_log: "error: builder failed\n",
            phase: Some("build"),
            session_id: Some("s1"),
            ..FailedUpdate::default()
        })
        .await
        .unwrap();
        db.record_skipped_update("", "curl", "8.10", "built 8.10, PR declined", Some("s1"))
            .await
            .unwrap();
        db.record_skipped_update("a", "curl", "8.10", "no PR configuration", Some("s2"))
            .await
            .unwrap();
        // Failed earlier, then skipped at a newer version: the skip is the
        // row's current hold, so it counts as skipped (and keeps its count).
        db.record_failed_update(&FailedUpdate {
            repo_name: "",
            attr_path: "both",
            old_version: Some("1.0"),
            new_version: Some("1.1"),
            error_log: "error: builder failed\n",
            phase: Some("build"),
            session_id: Some("s1"),
            ..FailedUpdate::default()
        })
        .await
        .unwrap();
        db.record_skipped_update("", "both", "1.2", "built 1.2, PR declined", Some("s1"))
            .await
            .unwrap();

        let listed = |rows: &[ResetFailure]| {
            rows.iter()
                .map(|r| {
                    let kind = if r.is_skipped() { "skipped" } else { "failed" };
                    format!("{}:{}:{kind}", r.repo_name, r.attr_path)
                })
                .collect::<Vec<_>>()
        };
        let scoped = |scope| FailureResetFilter {
            scope,
            ..FailureResetFilter::default()
        };
        assert_eq!(
            listed(
                &db.reset_failures(&scoped(ResetScope::Failed), true)
                    .await
                    .unwrap()
            ),
            [":broken:failed"]
        );
        assert_eq!(
            listed(
                &db.reset_failures(&scoped(ResetScope::Skipped), true)
                    .await
                    .unwrap()
            ),
            [":both:skipped", ":curl:skipped", "a:curl:skipped"]
        );
        assert_eq!(
            listed(
                &db.reset_failures(&scoped(ResetScope::FailedAndSkipped), true)
                    .await
                    .unwrap()
            ),
            [
                ":both:skipped",
                ":broken:failed",
                ":curl:skipped",
                "a:curl:skipped"
            ]
        );
        // Dry runs changed nothing.
        assert!(!db.should_check_update("", "curl").await.unwrap());

        // error_match is the skip reason; it does not match the failure log
        // of a skipped row or the reason of a failed one.
        let declined = FailureResetFilter {
            error_match: Some("pr DECLINED".into()),
            ..scoped(ResetScope::FailedAndSkipped)
        };
        assert_eq!(
            listed(&db.reset_failures(&declined, true).await.unwrap()),
            [":both:skipped", ":curl:skipped"]
        );
        let builder = FailureResetFilter {
            error_match: Some("builder failed".into()),
            ..scoped(ResetScope::FailedAndSkipped)
        };
        assert_eq!(
            listed(&db.reset_failures(&builder, true).await.unwrap()),
            [":broken:failed"]
        );
        let by_session = FailureResetFilter {
            session_ids: vec!["s2".into()],
            ..scoped(ResetScope::Skipped)
        };
        assert_eq!(
            listed(&db.reset_failures(&by_session, true).await.unwrap()),
            ["a:curl:skipped"]
        );
        let future = FailureResetFilter {
            since: Some(Utc::now() + Duration::hours(1)),
            ..scoped(ResetScope::Skipped)
        };
        assert!(db.reset_failures(&future, true).await.unwrap().is_empty());

        // Reset: the hold is gone, the skip is kept as history.
        let repo = FailureResetFilter {
            repo_name: Some(String::new()),
            ..scoped(ResetScope::Skipped)
        };
        let rows = db.reset_failures(&repo, false).await.unwrap();
        assert_eq!(listed(&rows), [":both:skipped", ":curl:skipped"]);
        for attr in ["curl", "both"] {
            let rec = db.get_update_record("", attr).await.unwrap().unwrap();
            assert!(rec.next_attempt.is_none(), "{attr}");
            assert!(rec.skipped_version.is_some(), "{attr}");
            assert!(db.should_check_update("", attr).await.unwrap(), "{attr}");
        }
        let both = db.get_update_record("", "both").await.unwrap().unwrap();
        assert_eq!(both.failure_count, 1);
        assert_eq!(both.status, UpdateStatus::Failed);
        // Other repos and failed rows keep their backoff.
        assert!(!db.should_check_update("a", "curl").await.unwrap());
        assert!(!db.should_check_update("", "broken").await.unwrap());
    }

    #[tokio::test]
    async fn failures_step_backoff_and_are_repo_scoped() {
        let db = setup_db().await;
        let failure = FailedUpdate {
            repo_name: "a",
            attr_path: "hello",
            old_version: Some("1.0"),
            new_version: Some("1.1"),
            error_log: "line\nerror: builder failed\n",
            phase: Some("build"),
            error_type: Some("BuildError"),
            ..FailedUpdate::default()
        };
        let now = Utc::now();
        db.record_failed_update(&failure).await.unwrap();
        let rec = db.get_update_record("a", "hello").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Failed);
        assert_eq!(rec.failure_count, 1);
        assert_eq!(rec.failed_version.as_deref(), Some("1.1"));
        assert_eq!(
            rec.last_error.as_deref(),
            Some("build: error: builder failed")
        );
        let days = (rec.next_attempt.unwrap() - now).num_hours();
        assert!((47..=48).contains(&days), "expected ~2 days, got {days}h");

        db.record_failed_update(&failure).await.unwrap();
        let rec = db.get_update_record("a", "hello").await.unwrap().unwrap();
        assert_eq!(rec.failure_count, 2);
        let hours = (rec.next_attempt.unwrap() - now).num_hours();
        assert!((95..=96).contains(&hours), "expected ~4 days, got {hours}h");

        // Other repos are unaffected.
        assert!(db.get_update_record("", "hello").await.unwrap().is_none());
        assert!(db.should_check_update("", "hello").await.unwrap());
        assert!(!db.should_check_update("a", "hello").await.unwrap());

        // Synthetic log key and metadata columns.
        let log = db.get_log_by_drv("a:hello@1.1").await.unwrap().unwrap();
        assert_eq!(log.repo_name, "a");
        assert_eq!(log.phase.as_deref(), Some("build"));
        assert_eq!(log.error_type.as_deref(), Some("BuildError"));

        // Success resets the failure counter.
        db.record_successful_update("a", "hello", "1.0", "1.1", None, None)
            .await
            .unwrap();
        let rec = db.get_update_record("a", "hello").await.unwrap().unwrap();
        assert_eq!(rec.failure_count, 0);
        assert_eq!(rec.failed_version, None);
    }

    #[tokio::test]
    async fn query_failed_logs_scopes_repos_and_skips_fixed_packages() {
        let db = setup_db().await;
        for repo in ["a", "b"] {
            let failure = FailedUpdate {
                repo_name: repo,
                attr_path: "hello",
                old_version: Some("1.0"),
                new_version: Some("1.1"),
                error_log: "error: builder failed\n",
                ..FailedUpdate::default()
            };
            db.record_failed_update(&failure).await.unwrap();
        }
        let keys = |logs: Vec<UpdateLog>| {
            let mut keys: Vec<_> = logs.into_iter().map(|l| l.repo_name).collect();
            keys.sort();
            keys
        };

        let all = db
            .query_failed_logs(None, None, None, None, true)
            .await
            .unwrap();
        assert_eq!(keys(all), ["a", "b"]);
        let only_b = db
            .query_failed_logs(Some("b"), None, None, None, true)
            .await
            .unwrap();
        assert_eq!(keys(only_b), ["b"]);

        // Fixed in repo a: its log stays, but it is no longer a failure.
        db.record_successful_update("a", "hello", "1.0", "1.1", None, None)
            .await
            .unwrap();
        let failing = db
            .query_failed_logs(None, None, None, None, true)
            .await
            .unwrap();
        assert_eq!(keys(failing), ["b"]);
        let history = db
            .query_failed_logs(None, None, None, None, false)
            .await
            .unwrap();
        assert_eq!(keys(history), ["a", "b"]);

        let logs = db
            .get_all_failed_logs_by_attr(Some("a"), "hello")
            .await
            .unwrap();
        assert_eq!(keys(logs), ["a"]);
    }

    #[test]
    fn effective_current_version_cases() {
        for (indexed, recorded, expected) in [
            ("1.2", None, "1.2"),
            ("1.2", Some(""), "1.2"),
            ("1.2", Some("1.2"), "1.2"),
            // A merged update recorded between re-indexes wins.
            ("1.2", Some("1.3"), "1.3"),
            ("1.3.0rc1", Some("1.3.0"), "1.3.0"),
            // The index is newer (re-index after an update): the index.
            ("1.4", Some("1.3"), "1.4"),
        ] {
            assert_eq!(
                effective_current_version(indexed, recorded),
                expected,
                "{indexed} / {recorded:?}"
            );
        }
    }

    #[tokio::test]
    async fn observation_never_regresses_current_version() {
        let db = setup_db().await;
        db.upsert_package_info("w", "foo", "1.2", &PackageInfo::default())
            .await
            .unwrap();
        db.record_observation("w", "foo", "1.2", "1.3")
            .await
            .unwrap();
        // A human merged 1.3; the dispatched update found the tree there.
        db.record_no_update("w", "foo", "1.3", Some("1.3"), None)
            .await
            .unwrap();
        // The next poll still sees the stale indexed 1.2.
        db.record_observation("w", "foo", "1.2", "1.3")
            .await
            .unwrap();
        let rec = db.get_update_record("w", "foo").await.unwrap().unwrap();
        assert_eq!(rec.current_version.as_deref(), Some("1.3"));
        assert_eq!(rec.status, UpdateStatus::UpToDate);
        db.record_upstream_error("w", "foo", "1.2", "503")
            .await
            .unwrap();
        let rec = db.get_update_record("w", "foo").await.unwrap().unwrap();
        assert_eq!(rec.current_version.as_deref(), Some("1.3"));
    }

    #[tokio::test]
    async fn observation_sets_baseline_once() {
        let db = setup_db().await;
        db.upsert_package_info("w", "jq", "1.6", &PackageInfo::default())
            .await
            .unwrap();
        let rec = db.get_update_record("w", "jq").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Pending);
        assert_eq!(rec.baseline_version, None);

        let prev = db
            .record_observation("w", "jq", "1.6", "1.7")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev.baseline_version, None);

        let prev = db
            .record_observation("w", "jq", "1.6", "1.8")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prev.baseline_version.as_deref(), Some("1.7"));
        let rec = db.get_update_record("w", "jq").await.unwrap().unwrap();
        assert_eq!(rec.baseline_version.as_deref(), Some("1.7"));
        assert_eq!(rec.latest_upstream_version.as_deref(), Some("1.8"));
        assert_eq!(rec.status, UpdateStatus::Outdated);
        // Observations never set a backoff.
        assert!(rec.next_attempt.is_none());
    }

    #[tokio::test]
    async fn upstream_error_is_recorded() {
        let db = setup_db().await;
        db.record_no_update("", "foo", "1.0", None, Some("rate limited"))
            .await
            .unwrap();
        let rec = db.get_update_record("", "foo").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::UpstreamError);
        assert_eq!(rec.last_error.as_deref(), Some("rate limited"));
        assert!(!db.should_check_update("", "foo").await.unwrap());
    }

    #[tokio::test]
    async fn watch_upstream_error_keeps_baseline_and_recovers() {
        let db = setup_db().await;
        let info = PackageInfo::default();
        db.upsert_package_info("r", "foo", "1.0", &info)
            .await
            .unwrap();
        db.record_observation("r", "foo", "1.0", "1.1")
            .await
            .unwrap();

        db.record_upstream_error("r", "foo", "1.0", "404 Not Found")
            .await
            .unwrap();
        let rec = db.get_update_record("r", "foo").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::UpstreamError);
        assert_eq!(rec.last_error.as_deref(), Some("404 Not Found"));
        assert_eq!(rec.latest_upstream_version.as_deref(), Some("1.1"));
        assert_eq!(rec.baseline_version.as_deref(), Some("1.1"));
        assert!(rec.next_attempt.is_none());

        // The next successful poll restores the observed state.
        db.record_observation("r", "foo", "1.0", "1.1")
            .await
            .unwrap();
        let rec = db.get_update_record("r", "foo").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::Outdated);
        assert_eq!(rec.last_error, None);

        // A pending package whose source never answers leaves `pending`.
        db.upsert_package_info("r", "bar", "2.0", &info)
            .await
            .unwrap();
        db.record_upstream_error("r", "bar", "2.0", "no releases")
            .await
            .unwrap();
        let rec = db.get_update_record("r", "bar").await.unwrap().unwrap();
        assert_eq!(rec.status, UpdateStatus::UpstreamError);
        assert_eq!(rec.baseline_version, None);
    }
}
