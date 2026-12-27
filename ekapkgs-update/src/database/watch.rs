//! Watch-mode bookkeeping: watched repositories (`watched_repos`), the
//! poll/index cycle log (`watch_cycles`) and per-source poll health
//! (`upstream_sources`).
//!
//! These tables are written by `ekapkgs-update watch` and read by the web
//! dashboard's Watch page.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use sqlx::Row;

use super::{Database, parse_rfc3339};

/// Static configuration of a watched repository.
#[derive(Debug, Clone, Default)]
pub struct WatchedRepoInfo<'a> {
    /// `''` for legacy single-repo mode (current directory).
    pub name: &'a str,
    /// Upstream URL from the config (`None` in legacy mode).
    pub upstream: Option<&'a str>,
    /// Local checkout.
    pub path: &'a str,
    /// Absolute eval entry point.
    pub entrypoint: &'a str,
    pub base_branch: Option<&'a str>,
    pub fork_remote: Option<&'a str>,
}

/// Result of syncing a repository checkout with its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSyncStatus {
    /// Fetched and fast-forwarded (or already up to date).
    Ok,
    /// Local branch has diverged from upstream; the stale tree is kept.
    Diverged,
    /// Fetch or merge failed.
    Error,
    /// Not managed by watch (legacy mode): never fetched or merged.
    Unmanaged,
}

impl RepoSyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Diverged => "diverged",
            Self::Error => "error",
            Self::Unmanaged => "unmanaged",
        }
    }
}

/// Outcome of a repository's pre-flight check (`watched_repos.preflight_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightStatus {
    /// Every check passed.
    Ok,
    /// Updates work, but something is limited (e.g. no `workflow` scope).
    Warn,
    /// Updates cannot be proposed: watch dispatches none for the repo.
    Failed,
}

impl PreflightStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Self::Ok),
            "warn" => Some(Self::Warn),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// A repository's last pre-flight check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPreflight {
    pub status: PreflightStatus,
    pub error: Option<String>,
    pub checked_at: Option<DateTime<Utc>>,
}

/// Health of an upstream source as of its last poll (`upstream_sources.health`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceHealth {
    /// Polled successfully at the indexed location.
    Ok,
    /// Poll failed for a possibly transient reason (network, rate limit, 5xx).
    Error,
    /// HTTP 404/410: deleted, made private, renamed without a redirect, or
    /// the package points at the wrong location.
    NotFound,
    /// Polled successfully, but only through a redirect to another
    /// repository (`moved_to`).
    Moved,
}

impl SourceHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::NotFound => "not_found",
            Self::Moved => "moved",
        }
    }

    /// Parse a stored value; unknown values are treated as [`Self::Ok`].
    pub fn parse(s: &str) -> Self {
        match s {
            "error" => Self::Error,
            "not_found" => Self::NotFound,
            "moved" => Self::Moved,
            _ => Self::Ok,
        }
    }
}

/// Outcome of building a repository's upstream index.
#[derive(Debug, Clone, Default)]
pub struct IndexOutcome {
    /// `Some` when the index build failed (e.g. iets eval-jobs crashed).
    pub error: Option<String>,
    pub duration_ms: i64,
    /// Derivations produced by iets eval-jobs.
    pub evaluated: usize,
    /// Packages with a resolvable upstream source.
    pub indexed: usize,
    /// skip=true / no upstream / pinned / metadata errors.
    pub skipped: usize,
    /// Evaluation errors.
    pub errors: usize,
    /// What the index was built from (see [`RepoIndexState::config`]).
    pub config: Option<String>,
    /// `HEAD` of the checkout when the build started (see
    /// [`RepoIndexState::indexed_commit`]).
    pub commit: Option<String>,
}

/// A repo's last index build, as recorded in `watched_repos`.
#[derive(Debug, Clone, Default)]
pub struct RepoIndexState {
    /// `indexing`, `ok` or `error`.
    pub status: Option<String>,
    pub last_indexed_at: Option<DateTime<Utc>>,
    pub indexed_count: i64,
    /// Fingerprint of the binary, entry points and select expression the
    /// index was built from.
    pub config: Option<String>,
    /// Commit of the last successful build; a failed build keeps it.
    pub indexed_commit: Option<String>,
}

/// When an upstream source was last polled, and how that went.
#[derive(Debug, Clone, Copy)]
pub struct SourcePollState {
    pub last_polled_at: Option<DateTime<Utc>>,
    pub health: SourceHealth,
    /// Failed polls since the last successful one (drives the poll backoff).
    pub consecutive_failures: i64,
}

/// `(upstream_type, upstream_key, instance)`, instance `''` when absent.
pub type SourceKey = (String, String, String);

/// An upstream source that needs attention ([`Database::problem_sources`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemSource {
    pub upstream_type: String,
    pub upstream_key: String,
    /// `''` when not applicable.
    pub instance: String,
    pub health: SourceHealth,
    /// New `owner/repo` of a `moved` source.
    pub moved_to: Option<String>,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub last_polled_at: Option<DateTime<Utc>>,
    /// Packages indexed against the source.
    pub packages: Vec<SourcePackage>,
}

/// A package indexed against a [`ProblemSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePackage {
    /// `''` for `run` / single-repo watch.
    pub repo_name: String,
    pub attr_path: String,
    /// `meta.position` (`<file>:<line>`) from the index, when recorded.
    pub position: Option<String>,
}

impl SourcePackage {
    /// The package file from `position` (without the line number).
    pub fn file(&self) -> Option<&str> {
        let position = self.position.as_deref()?;
        Some(position.rsplit_once(':').map_or(position, |(file, _)| file))
    }
}

/// Kind of a `watch_cycles` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchCycleKind {
    Poll,
    Index,
}

impl WatchCycleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Index => "index",
        }
    }
}

/// Counters written when a watch cycle finishes.
#[derive(Debug, Clone, Default)]
pub struct WatchCycleStats {
    /// Poll: at least one package baseline was recorded.
    pub bootstrap: bool,
    pub sources_polled: usize,
    pub sources_failed: usize,
    /// Poll: packages compared against upstream. Index: packages indexed.
    pub packages_observed: usize,
    /// Poll: sources whose latest version changed.
    pub new_releases: usize,
    /// Poll: update jobs' package updates handed to the update queue. Their
    /// outcomes are added to the row as they finish
    /// ([`Database::add_watch_cycle_outcomes`]), usually after the cycle.
    pub dispatched: usize,
    /// Poll: the update session its updates joined.
    pub session_id: Option<String>,
}

/// Result of polling one upstream source.
#[derive(Debug, Clone)]
pub enum SourcePoll<'a> {
    Success {
        /// Newest stable release (ignoring per-package strategies), if any.
        latest_version: Option<&'a str>,
        latest_tag: Option<&'a str>,
        release_count: usize,
        /// Where the source redirected to, when it has moved
        /// (e.g. `new-owner/repo`).
        moved_to: Option<&'a str>,
    },
    Failure {
        error: &'a str,
        /// [`SourceHealth::Error`] or [`SourceHealth::NotFound`].
        health: SourceHealth,
    },
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl Database {
    // ── watched_repos ────────────────────────────────────────────────

    /// Insert or refresh the static configuration of a watched repository.
    /// Sync/index state columns are left untouched.
    pub async fn upsert_watched_repo(&self, repo: &WatchedRepoInfo<'_>) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO watched_repos
                (name, upstream, path, entrypoint, base_branch, fork_remote, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(name) DO UPDATE SET
                upstream = excluded.upstream,
                path = excluded.path,
                entrypoint = excluded.entrypoint,
                base_branch = excluded.base_branch,
                fork_remote = excluded.fork_remote,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(repo.name)
        .bind(repo.upstream)
        .bind(repo.path)
        .bind(repo.entrypoint)
        .bind(repo.base_branch)
        .bind(repo.fork_remote)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .with_context(|| format!("upsert watched repo '{}'", repo.name))?;
        Ok(())
    }

    /// Forget repositories that are no longer configured: their
    /// `watched_repos` rows and `upstream_index` entries are deleted (their
    /// `updates` history is kept). Returns the number of repos removed.
    pub async fn retain_watched_repos(&self, names: &[&str]) -> Result<u64> {
        let keep = serde_json::to_string(names).context("encode repo names")?;
        let removed = sqlx::query(
            "DELETE FROM watched_repos WHERE name NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(&keep)
        .execute(&self.pool)
        .await
        .context("prune watched repos")?;
        sqlx::query(
            "DELETE FROM upstream_index WHERE repo_name NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(&keep)
        .execute(&self.pool)
        .await
        .context("prune upstream index of removed repos")?;
        Ok(removed.rows_affected())
    }

    /// Record the result of syncing a repository checkout.
    pub async fn record_repo_sync(
        &self,
        name: &str,
        status: RepoSyncStatus,
        error: Option<&str>,
        head_commit: Option<&str>,
        head_subject: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            UPDATE watched_repos SET
                sync_status = ?,
                sync_error = ?,
                head_commit = COALESCE(?, head_commit),
                head_subject = COALESCE(?, head_subject),
                last_synced_at = ?,
                updated_at = ?
            WHERE name = ?
            "#,
        )
        .bind(status.as_str())
        .bind(error)
        .bind(head_commit)
        .bind(head_subject)
        .bind(&now)
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .with_context(|| format!("record sync of watched repo '{name}'"))?;
        Ok(())
    }

    /// Record a repository's pre-flight check (`status = None` clears it:
    /// the check does not apply). A repo without a `watched_repos` row (`run`)
    /// is left alone.
    pub async fn record_repo_preflight(
        &self,
        name: &str,
        status: Option<PreflightStatus>,
        error: Option<&str>,
        report: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE watched_repos SET preflight_status = ?, preflight_error = ?, \
             preflight_report = ?, preflight_checked_at = ?, updated_at = ? WHERE name = ?",
        )
        .bind(status.map(PreflightStatus::as_str))
        .bind(error)
        .bind(report)
        .bind(status.map(|_| now.clone()))
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .with_context(|| format!("record pre-flight check of watched repo '{name}'"))?;
        Ok(())
    }

    /// A repository's last pre-flight check, if one is recorded.
    pub async fn repo_preflight(&self, name: &str) -> Result<Option<RepoPreflight>> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT preflight_status, preflight_error, preflight_checked_at FROM watched_repos \
             WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("read pre-flight check of watched repo '{name}'"))?;
        Ok(row.and_then(|(status, error, checked_at)| {
            Some(RepoPreflight {
                status: PreflightStatus::parse(status.as_deref()?)?,
                error,
                checked_at: checked_at
                    .as_deref()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&Utc)),
            })
        }))
    }

    /// Mark a repository as currently being indexed.
    pub async fn record_repo_index_start(&self, name: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE watched_repos SET index_status = 'indexing', index_error = NULL, \
             updated_at = ? WHERE name = ?",
        )
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .with_context(|| format!("record index start of watched repo '{name}'"))?;
        Ok(())
    }

    /// Record the result of an index build.
    pub async fn record_repo_index_result(&self, name: &str, outcome: &IndexOutcome) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let status = if outcome.error.is_some() {
            "error"
        } else {
            "ok"
        };
        sqlx::query(
            r#"
            UPDATE watched_repos SET
                index_status = ?,
                index_error = ?,
                last_indexed_at = ?,
                index_duration_ms = ?,
                evaluated_count = ?,
                indexed_count = ?,
                index_skipped = ?,
                index_errors = ?,
                index_config = ?,
                indexed_commit = COALESCE(?, indexed_commit),
                updated_at = ?
            WHERE name = ?
            "#,
        )
        .bind(status)
        .bind(outcome.error.as_deref())
        .bind(&now)
        .bind(outcome.duration_ms)
        .bind(to_i64(outcome.evaluated))
        .bind(to_i64(outcome.indexed))
        .bind(to_i64(outcome.skipped))
        .bind(to_i64(outcome.errors))
        .bind(outcome.config.as_deref())
        // Only a successful build vouches for its commit.
        .bind(outcome.commit.as_deref().filter(|_| outcome.error.is_none()))
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .with_context(|| format!("record index result of watched repo '{name}'"))?;
        Ok(())
    }

    /// The repo's last recorded index build (`None` for an unknown repo).
    pub async fn repo_index_state(&self, name: &str) -> Result<Option<RepoIndexState>> {
        let row = sqlx::query(
            "SELECT index_status, last_indexed_at, indexed_count, index_config, indexed_commit \
             FROM watched_repos WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .context("read repo index state")?;
        Ok(row.map(|row| RepoIndexState {
            status: row.get("index_status"),
            last_indexed_at: parse_rfc3339(row.get("last_indexed_at")),
            indexed_count: row.get::<Option<i64>, _>("indexed_count").unwrap_or(0),
            config: row.get("index_config"),
            indexed_commit: row.get("indexed_commit"),
        }))
    }

    /// Record a webhook delivery. Returns `false` when it was already
    /// recorded (a redelivery, or the same signed body replayed under another
    /// delivery id), in which case it must not be processed again.
    pub async fn record_webhook_delivery(
        &self,
        delivery_id: &str,
        event: &str,
        action: Option<&str>,
        repository: Option<&str>,
        signature: &str,
    ) -> Result<bool> {
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO webhook_deliveries \
             (delivery_id, event, action, repository, received_at, signature) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(event)
        .bind(action)
        .bind(repository)
        .bind(Utc::now().to_rfc3339())
        .bind(signature)
        .execute(&self.pool)
        .await
        .context("record webhook delivery")?
        .rows_affected();
        Ok(inserted == 1)
    }

    /// Forget a webhook delivery that could not be acted on, so a
    /// redelivery is handled.
    pub async fn forget_webhook_delivery(&self, delivery_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM webhook_deliveries WHERE delivery_id = ?")
            .bind(delivery_id)
            .execute(&self.pool)
            .await
            .context("forget webhook delivery")?;
        Ok(())
    }

    /// Record what was done with a webhook delivery.
    pub async fn set_webhook_outcome(&self, delivery_id: &str, outcome: &str) -> Result<()> {
        sqlx::query("UPDATE webhook_deliveries SET outcome = ? WHERE delivery_id = ?")
            .bind(outcome)
            .bind(delivery_id)
            .execute(&self.pool)
            .await
            .context("record webhook outcome")?;
        Ok(())
    }

    /// Delete webhook deliveries older than `keep_days`.
    pub async fn prune_webhook_deliveries(&self, keep_days: i64) -> Result<u64> {
        let cutoff = (Utc::now() - Duration::days(keep_days)).to_rfc3339();
        Ok(
            sqlx::query("DELETE FROM webhook_deliveries WHERE received_at < ?")
                .bind(cutoff)
                .execute(&self.pool)
                .await
                .context("prune webhook deliveries")?
                .rows_affected(),
        )
    }

    /// Record the first completed poll for a repository (baselines recorded).
    /// Later calls keep the original timestamp.
    pub async fn mark_repo_bootstrapped(&self, name: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE watched_repos SET bootstrapped_at = COALESCE(bootstrapped_at, ?), \
             updated_at = ? WHERE name = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .with_context(|| format!("mark watched repo '{name}' bootstrapped"))?;
        Ok(())
    }

    /// Close out state left behind by a watch process that was killed:
    /// running cycles become failed, repos stuck in 'indexing' become
    /// 'error' and running watch sessions are cancelled. Returns the number
    /// of cycles closed.
    pub async fn recover_interrupted_watch_state(&self) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let cycles = sqlx::query(
            "UPDATE watch_cycles SET status = 'failed', completed_at = ?, \
             error = COALESCE(error, 'interrupted') WHERE status = 'running'",
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("close interrupted watch cycles")?;
        sqlx::query(
            "UPDATE watched_repos SET index_status = 'error', \
             index_error = COALESCE(index_error, 'interrupted'), updated_at = ? \
             WHERE index_status = 'indexing'",
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("reset interrupted repo indexing")?;
        sqlx::query(
            "UPDATE update_phases SET status = 'skipped', completed_at = ? \
             WHERE status = 'running' AND session_id IN \
             (SELECT id FROM update_sessions WHERE mode = 'watch' AND status = 'running')",
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("close interrupted watch phases")?;
        sqlx::query(
            "UPDATE update_sessions SET status = 'cancelled', completed_at = ?, updated_at = ? \
             WHERE mode = 'watch' AND status = 'running'",
        )
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("cancel interrupted watch sessions")?;
        Ok(cycles.rows_affected())
    }

    // ── watch_cycles ─────────────────────────────────────────────────

    /// Start a poll or index cycle. Returns the cycle id.
    pub async fn start_watch_cycle(&self, kind: WatchCycleKind, repo: Option<&str>) -> Result<i64> {
        let now = Utc::now().to_rfc3339();
        let id = sqlx::query(
            "INSERT INTO watch_cycles (kind, repo_name, started_at, status) \
             VALUES (?, ?, ?, 'running')",
        )
        .bind(kind.as_str())
        .bind(repo)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("start watch cycle")?
        .last_insert_rowid();
        Ok(id)
    }

    /// Finish a cycle. `error = Some` marks it failed.
    pub async fn finish_watch_cycle(
        &self,
        id: i64,
        stats: &WatchCycleStats,
        error: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now();
        let status = if error.is_some() {
            "failed"
        } else {
            "completed"
        };
        sqlx::query(
            r#"
            UPDATE watch_cycles SET
                completed_at = ?,
                duration_ms = CAST(ROUND((julianday(?) - julianday(started_at)) * 86400000) AS INTEGER),
                status = ?,
                bootstrap = ?,
                sources_polled = ?,
                sources_failed = ?,
                packages_observed = ?,
                new_releases = ?,
                dispatched = ?,
                session_id = ?,
                error = ?
            WHERE id = ?
            "#,
        )
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .bind(status)
        .bind(stats.bootstrap)
        .bind(to_i64(stats.sources_polled))
        .bind(to_i64(stats.sources_failed))
        .bind(to_i64(stats.packages_observed))
        .bind(to_i64(stats.new_releases))
        .bind(to_i64(stats.dispatched))
        .bind(stats.session_id.as_deref())
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .with_context(|| format!("finish watch cycle {id}"))?;
        Ok(())
    }

    /// Count the outcome of updates a poll cycle dispatched. Updates finish
    /// on their own schedule, during or long after their cycle, so the
    /// cycle's `updated`/`failed` grow as they do (dry runs count as updated).
    pub async fn add_watch_cycle_outcomes(
        &self,
        id: i64,
        updated: usize,
        failed: usize,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE watch_cycles SET updated = updated + ?, failed = failed + ? WHERE id = ?",
        )
        .bind(to_i64(updated))
        .bind(to_i64(failed))
        .bind(id)
        .execute(&self.pool)
        .await
        .with_context(|| format!("count outcomes of watch cycle {id}"))?;
        Ok(())
    }

    /// Delete uneventful poll cycles (nothing dispatched, no error) older
    /// than `keep_days`. Index cycles and cycles that did work are kept.
    pub async fn prune_watch_cycles(&self, keep_days: i64) -> Result<u64> {
        let cutoff = (Utc::now() - Duration::days(keep_days)).to_rfc3339();
        let result = sqlx::query(
            "DELETE FROM watch_cycles WHERE kind = 'poll' AND status = 'completed' \
             AND dispatched = 0 AND bootstrap = 0 AND started_at < ?",
        )
        .bind(&cutoff)
        .execute(&self.pool)
        .await
        .context("prune watch cycles")?;
        Ok(result.rows_affected())
    }

    // ── upstream_sources ─────────────────────────────────────────────

    /// When every recorded upstream source was last polled, and its health.
    pub async fn source_poll_states(&self) -> Result<HashMap<SourceKey, SourcePollState>> {
        let rows = sqlx::query(
            "SELECT upstream_type, upstream_key, instance, last_polled_at, health, \
             consecutive_failures FROM upstream_sources",
        )
        .fetch_all(&self.pool)
        .await
        .context("read upstream source poll state")?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    (
                        row.get("upstream_type"),
                        row.get("upstream_key"),
                        row.get("instance"),
                    ),
                    SourcePollState {
                        last_polled_at: parse_rfc3339(row.get("last_polled_at")),
                        health: SourceHealth::parse(row.get::<&str, _>("health")),
                        consecutive_failures: row.get("consecutive_failures"),
                    },
                )
            })
            .collect())
    }

    /// Upstream sources that need attention (`health` other than `ok`, or
    /// failing polls), with the packages indexed against them: not found
    /// first, then moved, then other failures, most failures first.
    ///
    /// `repo` limits the packages (and so the sources) to one repository;
    /// `health` to one health value.
    pub async fn problem_sources(
        &self,
        repo: Option<&str>,
        health: Option<SourceHealth>,
    ) -> Result<Vec<ProblemSource>> {
        let rows = sqlx::query(
            r#"
            SELECT s.upstream_type, s.upstream_key, s.instance, s.health, s.moved_to,
                   s.consecutive_failures, s.last_error, s.last_polled_at,
                   i.repo_name, i.attr_path, i.position
            FROM upstream_sources s
            LEFT JOIN upstream_index i
              ON i.upstream_type = s.upstream_type
             AND i.upstream_key = s.upstream_key
             AND COALESCE(i.instance, '') = s.instance
            WHERE (s.health <> 'ok' OR s.consecutive_failures > 0)
              AND (?1 IS NULL OR s.health = ?1)
              AND (?2 IS NULL OR i.repo_name = ?2)
            ORDER BY CASE s.health WHEN 'not_found' THEN 0 WHEN 'moved' THEN 1 ELSE 2 END,
                     s.consecutive_failures DESC, s.upstream_type, s.upstream_key, s.instance,
                     i.repo_name, i.attr_path
            "#,
        )
        .bind(health.map(SourceHealth::as_str))
        .bind(repo)
        .fetch_all(&self.pool)
        .await
        .context("read problem sources")?;

        let mut sources: Vec<ProblemSource> = Vec::new();
        for row in &rows {
            let key: (String, String, String) = (
                row.get("upstream_type"),
                row.get("upstream_key"),
                row.get("instance"),
            );
            let same = sources.last().is_some_and(|s| {
                (&s.upstream_type, &s.upstream_key, &s.instance) == (&key.0, &key.1, &key.2)
            });
            if !same {
                sources.push(ProblemSource {
                    upstream_type: key.0,
                    upstream_key: key.1,
                    instance: key.2,
                    health: SourceHealth::parse(row.get::<&str, _>("health")),
                    moved_to: row.get("moved_to"),
                    consecutive_failures: row.get("consecutive_failures"),
                    last_error: row.get("last_error"),
                    last_polled_at: parse_rfc3339(row.get("last_polled_at")),
                    packages: Vec::new(),
                });
            }
            if let Some(attr_path) = row.get::<Option<String>, _>("attr_path") {
                let source = sources.last_mut().expect("pushed above");
                source.packages.push(SourcePackage {
                    repo_name: row.get("repo_name"),
                    attr_path,
                    position: row.get("position"),
                });
            }
        }
        Ok(sources)
    }

    /// Record the result of polling an upstream source.
    ///
    /// Returns `true` when a successful poll found a different latest version
    /// than the one previously recorded (the first observation of a source
    /// is a baseline, not a new release).
    pub async fn record_source_poll(
        &self,
        upstream_type: &str,
        upstream_key: &str,
        instance: Option<&str>,
        poll: &SourcePoll<'_>,
    ) -> Result<bool> {
        let instance = instance.unwrap_or("");
        let now = Utc::now().to_rfc3339();
        let previous: Option<Option<String>> = sqlx::query_scalar(
            "SELECT latest_version FROM upstream_sources \
             WHERE upstream_type = ? AND upstream_key = ? AND instance = ?",
        )
        .bind(upstream_type)
        .bind(upstream_key)
        .bind(instance)
        .fetch_optional(&self.pool)
        .await
        .context("read upstream source")?;
        let previous = previous.flatten();

        match *poll {
            SourcePoll::Success {
                latest_version,
                latest_tag,
                release_count,
                moved_to,
            } => {
                let health = if moved_to.is_some() {
                    SourceHealth::Moved
                } else {
                    SourceHealth::Ok
                };
                sqlx::query(
                    r#"
                    INSERT INTO upstream_sources
                        (upstream_type, upstream_key, instance, latest_version, latest_tag,
                         release_count, latest_changed_at, first_seen_at, last_polled_at,
                         last_success_at, last_error, consecutive_failures, health, moved_to)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, 0, ?, ?)
                    ON CONFLICT(upstream_type, upstream_key, instance) DO UPDATE SET
                        latest_changed_at = CASE
                            WHEN excluded.latest_version IS NULL
                                 OR upstream_sources.latest_version IS excluded.latest_version
                            THEN upstream_sources.latest_changed_at
                            ELSE excluded.latest_changed_at
                        END,
                        latest_version = COALESCE(excluded.latest_version, upstream_sources.latest_version),
                        latest_tag = COALESCE(excluded.latest_tag, upstream_sources.latest_tag),
                        release_count = excluded.release_count,
                        last_polled_at = excluded.last_polled_at,
                        last_success_at = excluded.last_success_at,
                        last_error = NULL,
                        consecutive_failures = 0,
                        health = excluded.health,
                        moved_to = excluded.moved_to
                    "#,
                )
                .bind(upstream_type)
                .bind(upstream_key)
                .bind(instance)
                .bind(latest_version)
                .bind(latest_tag)
                .bind(to_i64(release_count))
                .bind(latest_version.map(|_| now.as_str()))
                .bind(&now)
                .bind(&now)
                .bind(&now)
                .bind(health.as_str())
                .bind(moved_to)
                .execute(&self.pool)
                .await
                .context("record successful source poll")?;

                Ok(matches!(
                    (previous.as_deref(), latest_version),
                    (Some(prev), Some(new)) if prev != new
                ))
            },
            SourcePoll::Failure { error, health } => {
                sqlx::query(
                    r#"
                    INSERT INTO upstream_sources
                        (upstream_type, upstream_key, instance, first_seen_at, last_polled_at,
                         last_error, consecutive_failures, health)
                    VALUES (?, ?, ?, ?, ?, ?, 1, ?)
                    ON CONFLICT(upstream_type, upstream_key, instance) DO UPDATE SET
                        last_polled_at = excluded.last_polled_at,
                        last_error = excluded.last_error,
                        consecutive_failures = upstream_sources.consecutive_failures + 1,
                        health = excluded.health
                    "#,
                )
                .bind(upstream_type)
                .bind(upstream_key)
                .bind(instance)
                .bind(&now)
                .bind(&now)
                .bind(error)
                .bind(health.as_str())
                .execute(&self.pool)
                .await
                .context("record failed source poll")?;
                Ok(false)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::Row;

    use super::*;

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    #[tokio::test]
    async fn watched_repo_lifecycle() {
        let db = setup_db().await;
        let info = WatchedRepoInfo {
            name: "core",
            upstream: Some("https://github.com/o/r"),
            path: "/var/lib/repos/core",
            entrypoint: "/var/lib/repos/core/default.nix",
            base_branch: Some("master"),
            fork_remote: Some("fork"),
        };
        db.upsert_watched_repo(&info).await.unwrap();
        db.upsert_watched_repo(&info).await.unwrap();
        db.record_repo_sync(
            "core",
            RepoSyncStatus::Diverged,
            Some("not a fast-forward"),
            Some("abc123"),
            Some("subject"),
        )
        .await
        .unwrap();
        db.record_repo_index_start("core").await.unwrap();
        db.record_repo_index_result(
            "core",
            &IndexOutcome {
                error: None,
                duration_ms: 1500,
                evaluated: 10,
                indexed: 7,
                skipped: 2,
                errors: 1,
                config: None,
                commit: None,
            },
        )
        .await
        .unwrap();
        db.mark_repo_bootstrapped("core").await.unwrap();

        let row = sqlx::query("SELECT * FROM watched_repos WHERE name = 'core'")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("sync_status"), "diverged");
        assert_eq!(row.get::<String, _>("head_commit"), "abc123");
        assert_eq!(row.get::<String, _>("index_status"), "ok");
        assert_eq!(row.get::<i64, _>("indexed_count"), 7);
        assert_eq!(row.get::<i64, _>("index_errors"), 1);
        let first: String = row.get("bootstrapped_at");

        // Removing a repo from the config forgets it and its index.
        db.upsert_indexed_package(&crate::database::IndexedPackage {
            repo_name: "core",
            attr_path: "hello",
            upstream_type: "github",
            upstream_key: "o/hello",
            current_version: "1.0",
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(db.retain_watched_repos(&["core"]).await.unwrap(), 0);
        assert_eq!(db.upstream_index_count(Some("core")).await.unwrap(), 1);

        db.mark_repo_bootstrapped("core").await.unwrap();
        let again: String =
            sqlx::query_scalar("SELECT bootstrapped_at FROM watched_repos WHERE name = 'core'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(first, again);

        assert_eq!(db.retain_watched_repos(&["other"]).await.unwrap(), 1);
        assert_eq!(db.upstream_index_count(Some("core")).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn cycles_record_and_prune() {
        let db = setup_db().await;
        let busy = db
            .start_watch_cycle(WatchCycleKind::Poll, None)
            .await
            .unwrap();
        let idle = db
            .start_watch_cycle(WatchCycleKind::Poll, None)
            .await
            .unwrap();
        let index = db
            .start_watch_cycle(WatchCycleKind::Index, Some("core"))
            .await
            .unwrap();
        db.finish_watch_cycle(
            busy,
            &WatchCycleStats {
                sources_polled: 3,
                dispatched: 1,
                session_id: Some("s1".into()),
                ..WatchCycleStats::default()
            },
            None,
        )
        .await
        .unwrap();
        db.finish_watch_cycle(idle, &WatchCycleStats::default(), None)
            .await
            .unwrap();

        // `index` is still running; recovering closes it out.
        assert_eq!(db.recover_interrupted_watch_state().await.unwrap(), 1);
        let status: String = sqlx::query_scalar("SELECT status FROM watch_cycles WHERE id = ?")
            .bind(index)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(status, "failed");

        // Nothing is older than the cutoff yet.
        assert_eq!(db.prune_watch_cycles(1).await.unwrap(), 0);
        // With a cutoff in the future only the idle poll cycle goes.
        assert_eq!(db.prune_watch_cycles(-1).await.unwrap(), 1);
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM watch_cycles")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(remaining, 2);

        let busy_row = sqlx::query("SELECT * FROM watch_cycles WHERE id = ?")
            .bind(busy)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(busy_row.get::<String, _>("status"), "completed");
        assert_eq!(busy_row.get::<i64, _>("dispatched"), 1);
        assert_eq!(busy_row.get::<String, _>("session_id"), "s1");
        assert!(busy_row.get::<Option<i64>, _>("duration_ms").is_some());
    }

    #[tokio::test]
    async fn source_poll_detects_changes() {
        let db = setup_db().await;
        let ok = |v: &'static str| SourcePoll::Success {
            latest_version: Some(v),
            latest_tag: Some(v),
            release_count: 5,
            moved_to: None,
        };

        // First observation is a baseline, not a new release.
        assert!(
            !db.record_source_poll("github", "o/r", None, &ok("1.0"))
                .await
                .unwrap()
        );
        assert!(
            !db.record_source_poll("github", "o/r", None, &ok("1.0"))
                .await
                .unwrap()
        );
        // Failures do not lose the known version.
        assert!(
            !db.record_source_poll(
                "github",
                "o/r",
                None,
                &SourcePoll::Failure {
                    error: "503",
                    health: SourceHealth::Error,
                }
            )
            .await
            .unwrap()
        );
        assert!(
            !db.record_source_poll(
                "github",
                "o/r",
                None,
                &SourcePoll::Failure {
                    error: "503",
                    health: SourceHealth::Error,
                }
            )
            .await
            .unwrap()
        );
        let row = sqlx::query("SELECT * FROM upstream_sources WHERE upstream_key = 'o/r'")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(row.get::<i64, _>("consecutive_failures"), 2);
        assert_eq!(row.get::<String, _>("last_error"), "503");
        assert_eq!(row.get::<String, _>("latest_version"), "1.0");

        assert!(
            db.record_source_poll("github", "o/r", None, &ok("1.1"))
                .await
                .unwrap()
        );
        let row = sqlx::query("SELECT * FROM upstream_sources WHERE upstream_key = 'o/r'")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(row.get::<i64, _>("consecutive_failures"), 0);
        assert_eq!(row.get::<Option<String>, _>("last_error"), None);
        assert_eq!(row.get::<String, _>("latest_version"), "1.1");

        // Instances are distinct sources.
        assert!(
            !db.record_source_poll("gitlab", "o/r", Some("gitlab.gnome.org"), &ok("2.0"))
                .await
                .unwrap()
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM upstream_sources")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn source_poll_records_health() {
        let db = setup_db().await;
        let health = |db: &Database| {
            let pool = db.pool().clone();
            async move {
                let row = sqlx::query(
                    "SELECT health, moved_to FROM upstream_sources WHERE upstream_key = 'o/r'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                (
                    row.get::<String, _>("health"),
                    row.get::<Option<String>, _>("moved_to"),
                )
            }
        };
        let fail = |health| SourcePoll::Failure {
            error: "GitHub tags API request failed with status: 404 Not Found",
            health,
        };
        let ok = |moved_to| SourcePoll::Success {
            latest_version: Some("1.0"),
            latest_tag: Some("v1.0"),
            release_count: 1,
            moved_to,
        };

        db.record_source_poll("github", "o/r", None, &fail(SourceHealth::NotFound))
            .await
            .unwrap();
        assert_eq!(health(&db).await, ("not_found".to_owned(), None));

        db.record_source_poll("github", "o/r", None, &ok(Some("new/r")))
            .await
            .unwrap();
        assert_eq!(
            health(&db).await,
            ("moved".to_owned(), Some("new/r".to_owned()))
        );

        // A transient failure keeps the known new location.
        db.record_source_poll("github", "o/r", None, &fail(SourceHealth::Error))
            .await
            .unwrap();
        assert_eq!(
            health(&db).await,
            ("error".to_owned(), Some("new/r".to_owned()))
        );

        db.record_source_poll("github", "o/r", None, &ok(None))
            .await
            .unwrap();
        assert_eq!(health(&db).await, ("ok".to_owned(), None));
    }

    #[tokio::test]
    async fn resume_state_readers() {
        let db = setup_db().await;
        assert!(db.repo_index_state("core").await.unwrap().is_none());
        db.upsert_watched_repo(&WatchedRepoInfo {
            name: "core",
            path: "/r",
            entrypoint: "/r/default.nix",
            ..WatchedRepoInfo::default()
        })
        .await
        .unwrap();
        db.record_repo_index_result(
            "core",
            &IndexOutcome {
                indexed: 7,
                config: Some("cfg".to_owned()),
                ..IndexOutcome::default()
            },
        )
        .await
        .unwrap();
        let state = db.repo_index_state("core").await.unwrap().unwrap();
        assert_eq!(state.status.as_deref(), Some("ok"));
        assert_eq!(state.indexed_count, 7);
        assert_eq!(state.config.as_deref(), Some("cfg"));
        assert!(state.last_indexed_at.is_some());
        assert_eq!(state.indexed_commit, None);

        // A successful build records its commit; a failed one keeps it.
        for (commit, error, expected) in [
            ("aaa", None, "aaa"),
            ("bbb", Some("iets eval-jobs crashed"), "aaa"),
            ("ccc", None, "ccc"),
        ] {
            db.record_repo_index_result(
                "core",
                &IndexOutcome {
                    indexed: 7,
                    commit: Some(commit.to_owned()),
                    error: error.map(str::to_owned),
                    ..IndexOutcome::default()
                },
            )
            .await
            .unwrap();
            let state = db.repo_index_state("core").await.unwrap().unwrap();
            assert_eq!(state.indexed_commit.as_deref(), Some(expected), "{commit}");
        }

        db.record_source_poll(
            "gitlab",
            "o/r",
            Some("gitlab.gnome.org"),
            &SourcePoll::Failure {
                error: "404",
                health: SourceHealth::NotFound,
            },
        )
        .await
        .unwrap();
        let states = db.source_poll_states().await.unwrap();
        let state = states
            .get(&(
                "gitlab".to_owned(),
                "o/r".to_owned(),
                "gitlab.gnome.org".to_owned(),
            ))
            .unwrap();
        assert_eq!(state.health, SourceHealth::NotFound);
        assert!(state.last_polled_at.is_some());
    }

    fn index_entry(
        attr: &str,
        key: &str,
        position: Option<&str>,
    ) -> crate::database::NewUpstreamIndexEntry {
        crate::database::NewUpstreamIndexEntry {
            attr_path: attr.to_owned(),
            pname: None,
            upstream_type: "github".to_owned(),
            upstream_key: key.to_owned(),
            instance: None,
            current_version: "1.0".to_owned(),
            src_url: None,
            drv_path: None,
            policy: crate::vcs_sources::VersionPolicy::default(),
            position: position.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn problem_sources_lists_packages_per_source() {
        let db = setup_db().await;
        db.replace_upstream_index(
            "core",
            &[
                index_entry(
                    "moved-a",
                    "old/moved",
                    Some("/r/core/pkgs/a/default.nix:12"),
                ),
                index_entry("moved-b", "old/moved", None),
                index_entry("gone", "o/gone", Some("/r/core/pkgs/gone.nix:3")),
                index_entry("fine", "o/fine", None),
                index_entry("flaky", "o/flaky", None),
            ],
            true,
            &[],
        )
        .await
        .unwrap();
        db.replace_upstream_index(
            "extra",
            &[index_entry("moved-c", "old/moved", None)],
            true,
            &[],
        )
        .await
        .unwrap();
        let ok = |moved_to| SourcePoll::Success {
            latest_version: Some("1.0"),
            latest_tag: Some("v1.0"),
            release_count: 1,
            moved_to,
        };
        db.record_source_poll("github", "old/moved", None, &ok(Some("new/moved")))
            .await
            .unwrap();
        db.record_source_poll("github", "o/fine", None, &ok(None))
            .await
            .unwrap();
        for _ in 0..2 {
            db.record_source_poll(
                "github",
                "o/gone",
                None,
                &SourcePoll::Failure {
                    error: "HTTP 404 Not Found",
                    health: SourceHealth::NotFound,
                },
            )
            .await
            .unwrap();
        }
        db.record_source_poll(
            "github",
            "o/flaky",
            None,
            &SourcePoll::Failure {
                error: "timeout",
                health: SourceHealth::Error,
            },
        )
        .await
        .unwrap();

        let all = db.problem_sources(None, None).await.unwrap();
        let summary: Vec<(&str, SourceHealth, Vec<&str>)> = all
            .iter()
            .map(|s| {
                (
                    s.upstream_key.as_str(),
                    s.health,
                    s.packages.iter().map(|p| p.attr_path.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("o/gone", SourceHealth::NotFound, vec!["gone"]),
                (
                    "old/moved",
                    SourceHealth::Moved,
                    vec!["moved-a", "moved-b", "moved-c"]
                ),
                ("o/flaky", SourceHealth::Error, vec!["flaky"]),
            ]
        );
        assert_eq!(all[0].consecutive_failures, 2);
        assert_eq!(all[0].last_error.as_deref(), Some("HTTP 404 Not Found"));
        assert_eq!(all[0].packages[0].file(), Some("/r/core/pkgs/gone.nix"));
        assert_eq!(all[1].moved_to.as_deref(), Some("new/moved"));
        assert_eq!(all[1].packages[1].file(), None);

        let moved = db
            .problem_sources(Some("core"), Some(SourceHealth::Moved))
            .await
            .unwrap();
        assert_eq!(moved.len(), 1);
        let attrs: Vec<_> = moved[0].packages.iter().map(|p| &p.attr_path).collect();
        assert_eq!(attrs, ["moved-a", "moved-b"]);
        assert_eq!(moved[0].packages[0].repo_name, "core");

        assert!(
            db.problem_sources(Some("nope"), None)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
