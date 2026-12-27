//! SQLite database interface for tracking package update attempts and history.
//!
//! ## Schema
//!
//! - **`updates`**: Per-package state, keyed by `(repo_name, attr_path)`.
//!   `repo_name` is `''` for the `run` command and legacy single-repo watch
//!   mode. Holds the lifecycle [`UpdateStatus`], current/latest/proposed
//!   versions, the watch bootstrap `baseline_version`, failure bookkeeping,
//!   backoff timestamps, PR details and cached package metadata.
//! - **`update_logs`**: Full error logs of failed attempts, keyed by derivation
//!   path (or a synthetic `<repo>:<attr>@<version>` key).
//! - **`update_sessions`** / **`update_phases`**: One session per `run` (or per
//!   watch poll cycle that dispatched updates) and one row per update phase,
//!   with live counters (see [`sessions`]).
//! - **`watched_repos`**, **`watch_cycles`**, **`upstream_sources`**: Watch
//!   mode repository state, poll/index cycle log and per-source poll health
//!   (see [`watch`]).
//! - **`upstream_index`**: Reverse index from upstream source to attr_path.
//! - `updates.group_parent` / `updates.group_root`: update groups (see
//!   [`crate::groups`] and [`groups`]).
//!
//! History tables are pruned by `ekapkgs-update gc` (and `watch
//! --retention-days`); [`retention`] decides which rows are still needed.
//!
//! ## Backoff Semantics
//!
//! Checks that find nothing to do back off 2 days → 4 days → 6 days (max).
//! Failed attempts back off by consecutive failure count: 2 days → 4 days →
//! 6 days (max). Successful updates reset the backoff to 2 days and clear the
//! failure counter. A failed update that would fix a known vulnerability at
//! or above the security threshold (`--security-min-severity`, default
//! high; see [`crate::cve::store::security_fixes`]) backs off for at most
//! one day.
//!
//! ## Connection Pool and Cleanup
//!
//! [`Database::new`] establishes a connection pool and runs schema migrations via
//! `sqlx::migrate!`. Before that, it accepts the stored checksums of applied
//! migrations that were later edited without changing their schema
//! (`SUPERSEDED_MIGRATION_CHECKSUMS`). After migrations, it repairs package state the SQL migrations
//! cannot derive (`repair_derived_state`: stale proposals and missing failure
//! summaries in databases upgraded from before the dashboard data model), then
//! opportunistically cleans up expired cache entries for both CVE and Repology data
//! by calling their respective `cleanup_cache` functions. Repair and cleanup failures
//! are logged but do not fail database initialization.
//!
//! The connection pool remains alive as long as the `Database` struct is in scope.
//! `Database` is `Clone`, so multiple handles can share the same underlying pool.

mod failure_categories;
mod groups;
mod retention;
mod sessions;
mod types;
mod updates;
mod watch;

use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
pub use failure_categories::LogToClassify;
pub use groups::GroupedPackage;
#[allow(unused_imports)] // Some re-exports are only used by ekapkgs-update-web / tests
pub use retention::{
    DEFAULT_CHUNK_SIZE as RETENTION_CHUNK_SIZE, PreservedProtection, RetentionCounts,
    RetentionOutcome, RetentionPolicy, VacuumKind,
};
#[allow(unused_imports)] // Some re-exports are only used by ekapkgs-update-web / tests
pub use sessions::{PhaseRecord, SessionCounter, SessionMode, SessionStatus, UpdateSession};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use tracing::{debug, info, warn};
#[allow(unused_imports)] // Some re-exports are only used by ekapkgs-update-web / tests
pub use types::{
    FailedUpdate, FailureResetFilter, PackageInfo, ResetFailure, ResetScope, UpdateLog,
    UpdateRecord, UpdateStatus,
};
pub use updates::effective_current_version;
pub(crate) use updates::version_at_least;
#[allow(unused_imports)] // Some re-exports are only used by ekapkgs-update-web / tests
pub use watch::{
    IndexOutcome, PreflightStatus, ProblemSource, RepoIndexState, RepoPreflight, RepoSyncStatus,
    SourceHealth, SourceKey, SourcePackage, SourcePoll, SourcePollState, WatchCycleKind,
    WatchCycleStats, WatchedRepoInfo,
};

use crate::cve::scan::VulnSeverity;
use crate::vcs_sources::{SemverStrategy, VersionPolicy};

/// Parse an optional RFC 3339 timestamp string into UTC, ignoring parse errors.
///
/// Used by row-mapping code where invalid stored timestamps degrade to `None`
/// rather than aborting record loading.
fn parse_rfc3339(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

/// First backoff step (days): first check, or first failed attempt.
const FIRST_BACKOFF_DAYS: i64 = 2;
/// Second backoff step (days): re-check shortly after the previous window,
/// or second consecutive failure.
const SECOND_BACKOFF_DAYS: i64 = 4;
/// Maximum backoff (days).
const MAX_BACKOFF_DAYS: i64 = 6;

/// Upper bound (inclusive) of the "small" rebuild bucket.
const REBUILD_BUCKET_SMALL_MAX: i64 = 10;
/// Upper bound (inclusive) of the "medium" rebuild bucket.
const REBUILD_BUCKET_MEDIUM_MAX: i64 = 50;
/// Upper bound (inclusive) of the "large" rebuild bucket.
const REBUILD_BUCKET_LARGE_MAX: i64 = 100;

/// Histogram bucket for `rebuild_count` distributions.
///
/// The label values returned by [`RebuildBucket::label`] match exactly the
/// strings the rebuild-distribution SQL `CASE` expression emits, so they are
/// also used as map keys when consumers need a stable ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RebuildBucket {
    /// `0..=REBUILD_BUCKET_SMALL_MAX`
    Small,
    /// `(REBUILD_BUCKET_SMALL_MAX..=REBUILD_BUCKET_MEDIUM_MAX]`
    Medium,
    /// `(REBUILD_BUCKET_MEDIUM_MAX..=REBUILD_BUCKET_LARGE_MAX]`
    Large,
    /// `> REBUILD_BUCKET_LARGE_MAX`
    Huge,
}

impl RebuildBucket {
    /// Render the human-readable bucket label (e.g. `"0-10"`, `"101+"`).
    ///
    /// The string matches the SQL `CASE` branches in
    /// [`Database::get_rebuild_distribution`].
    pub fn label(self) -> String {
        match self {
            RebuildBucket::Small => format!("0-{REBUILD_BUCKET_SMALL_MAX}"),
            RebuildBucket::Medium => format!(
                "{}-{REBUILD_BUCKET_MEDIUM_MAX}",
                REBUILD_BUCKET_SMALL_MAX + 1
            ),
            RebuildBucket::Large => format!(
                "{}-{REBUILD_BUCKET_LARGE_MAX}",
                REBUILD_BUCKET_MEDIUM_MAX + 1
            ),
            RebuildBucket::Huge => format!("{}+", REBUILD_BUCKET_LARGE_MAX + 1),
        }
    }
}

impl std::fmt::Display for RebuildBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// Database connection wrapper for tracking package updates
#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
    /// Failed updates that fix a known vulnerability at least this severe
    /// back off for at most [`SECURITY_BACKOFF_DAYS`]; `None` turns that off
    /// (`--security-min-severity`).
    security_min_severity: Option<VulnSeverity>,
}

/// Default of `--security-min-severity`.
pub const DEFAULT_SECURITY_MIN_SEVERITY: Option<VulnSeverity> = Some(VulnSeverity::High);

/// Longest failure backoff (days) of an update that fixes a vulnerability at
/// or above the security threshold.
pub const SECURITY_BACKOFF_DAYS: i64 = 1;

impl From<SqlitePool> for Database {
    /// Construct a `Database` from a pre-built `SqlitePool`.
    ///
    /// This is primarily useful for tests, which want to bind to
    /// `SqlitePool::connect("sqlite::memory:")` and skip
    /// [`Database::new`]'s schema-bootstrap steps when the test fixture
    /// has already run them.
    fn from(pool: SqlitePool) -> Self {
        Self {
            pool,
            security_min_severity: DEFAULT_SECURITY_MIN_SEVERITY,
        }
    }
}

/// Applied migrations that were later edited without changing their schema,
/// as `(version, checksum of the edited-out file as uppercase hex)`.
///
/// sqlx checksums the whole file, comments included, and refuses to start when
/// an applied migration's checksum differs from the embedded one. Never edit an
/// applied migration; when it has happened anyway and the edit is
/// schema-neutral, list the old checksum here so databases that ran it keep
/// working.
const SUPERSEDED_MIGRATION_CHECKSUMS: &[(i64, &str)] = &[
    // c358116 added column comments to 20261111_dashboard_data.sql
    // (pr_url/pr_number); databases migrated by 885f05d stored this checksum.
    (
        20_261_111,
        "09D059AA41805A264A5DB67C5413C2D9B19C181C987FAE7DFE83AACAB2E2582F3106F94922E22B3A87119E0875AE2501",
    ),
];

/// Rewrite the stored checksum of each [`SUPERSEDED_MIGRATION_CHECKSUMS`]
/// entry to the embedded migration's checksum, so `migrator.run` accepts it.
///
/// Only rows still holding the listed old checksum are touched, and a database
/// without `_sqlx_migrations` (new or never migrated) is left alone.
async fn reconcile_migration_checksums(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<()> {
    let has_table: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master \
         WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await?;
    if !has_table {
        return Ok(());
    }

    for &(version, old_checksum) in SUPERSEDED_MIGRATION_CHECKSUMS {
        let Some(migration) = migrator.iter().find(|m| m.version == version) else {
            continue;
        };
        let updated = sqlx::query(
            "UPDATE _sqlx_migrations SET checksum = ? WHERE version = ? AND hex(checksum) = ?",
        )
        .bind(migration.checksum.as_ref())
        .bind(version)
        .bind(old_checksum)
        .execute(pool)
        .await?
        .rows_affected();
        if updated > 0 {
            info!(
                "Updated checksum of migration {} (edited after it was applied)",
                version
            );
        }
    }
    Ok(())
}

impl Database {
    /// Initialize the database connection and create tables if needed
    pub async fn new(db_path: &str) -> Result<Self> {
        // Ensure parent directory exists
        if let Some(parent) = Path::new(db_path).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("create database directory {}", parent.display()))?;
        }

        // Create connection options
        let options = SqliteConnectOptions::from_str(db_path)
            .with_context(|| format!("parse sqlite URL {db_path}"))?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);

        // Connect to database
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("connect to sqlite database {db_path}"))?;

        info!("Connected to database at {}", db_path);

        // Run migrations
        let migrator = sqlx::migrate!("./migrations");
        reconcile_migration_checksums(&pool, &migrator)
            .await
            .context("Failed to reconcile migration checksums")?;
        migrator
            .run(&pool)
            .await
            .context("Failed to run database migrations")?;

        debug!("Database migrations completed");

        let db = Self::from(pool);

        // State the SQL migrations can't derive (needs Rust version comparison).
        // Best effort: a failure here must not stop the CLI or the dashboard.
        match db.repair_derived_state().await {
            Ok(0) => {},
            Ok(n) => info!("Repaired derived state of {} row(s)", n),
            Err(e) => warn!("Failed to repair derived package state: {:#}", e),
        }
        let pool = db.pool;

        // Cleanup expired CVE cache entries
        if let Err(e) = crate::cve::cleanup_cache(&pool).await {
            debug!("Failed to cleanup CVE cache: {}", e);
        }

        // Cleanup expired Repology cache entries
        if let Err(e) = crate::repology::cleanup_cache(&pool).await {
            debug!("Failed to cleanup Repology cache: {}", e);
        }

        Ok(Self::from(pool))
    }

    /// Set the severity at which a failed update's backoff is capped at
    /// [`SECURITY_BACKOFF_DAYS`] (`None`: never). Set it before cloning the
    /// handle; clones keep the value they were made with.
    pub fn set_security_min_severity(&mut self, min: Option<VulnSeverity>) {
        self.security_min_severity = min;
    }

    /// Get a reference to the database connection pool
    ///
    /// This is used by other modules (like CVE) that need direct database access
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Get rebuild count for a specific package (most recent update)
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_rebuild_count(&self, attr_path: &str) -> Result<Option<i64>> {
        let count: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT rebuild_count
            FROM updates
            WHERE attr_path = ?
            "#,
        )
        .bind(attr_path)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("get rebuild count for {attr_path}"))?
        .flatten();

        Ok(count)
    }

    /// Get packages with highest rebuild impact
    ///
    /// Returns packages sorted by rebuild count (descending), including only
    /// those with non-null rebuild counts.
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_high_impact_packages(&self, limit: i64) -> Result<Vec<(String, i64)>> {
        let results: Vec<(String, i64)> = sqlx::query_as(
            r#"
            SELECT attr_path, rebuild_count
            FROM updates
            WHERE rebuild_count IS NOT NULL
            ORDER BY rebuild_count DESC
            LIMIT ?
            "#,
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("get high impact packages")?;

        Ok(results)
    }

    /// Get average rebuild count across all packages
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_average_rebuild_count(&self) -> Result<Option<f64>> {
        let avg: Option<f64> = sqlx::query_scalar(
            r#"
            SELECT AVG(rebuild_count)
            FROM updates
            WHERE rebuild_count IS NOT NULL
            "#,
        )
        .fetch_optional(&self.pool)
        .await
        .context("get average rebuild count")?
        .flatten();

        Ok(avg)
    }

    /// Get rebuild count distribution (histogram buckets)
    ///
    /// Returns counts of packages in different rebuild impact ranges:
    /// - 0-10 rebuilds
    /// - 11-50 rebuilds
    /// - 51-100 rebuilds
    /// - 101+ rebuilds
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_rebuild_distribution(&self) -> Result<Vec<(String, i64)>> {
        // Build SQL with bucket boundaries from named constants. The
        // bucket-label strings in the inner and outer `CASE` must match,
        // so we render them once via `RebuildBucket::label`.
        let small_label = RebuildBucket::Small.label();
        let medium_label = RebuildBucket::Medium.label();
        let large_label = RebuildBucket::Large.label();
        let huge_label = RebuildBucket::Huge.label();
        let sql = format!(
            r#"
            SELECT
                CASE
                    WHEN rebuild_count <= {small_max} THEN '{small_label}'
                    WHEN rebuild_count <= {medium_max} THEN '{medium_label}'
                    WHEN rebuild_count <= {large_max} THEN '{large_label}'
                    ELSE '{huge_label}'
                END as range,
                COUNT(*) as count
            FROM updates
            WHERE rebuild_count IS NOT NULL
            GROUP BY range
            ORDER BY
                CASE range
                    WHEN '{small_label}' THEN 1
                    WHEN '{medium_label}' THEN 2
                    WHEN '{large_label}' THEN 3
                    ELSE 4
                END
            "#,
            small_max = REBUILD_BUCKET_SMALL_MAX,
            medium_max = REBUILD_BUCKET_MEDIUM_MAX,
            large_max = REBUILD_BUCKET_LARGE_MAX,
        );
        let results: Vec<(String, i64)> = sqlx::query_as(&sql)
            .fetch_all(&self.pool)
            .await
            .context("get rebuild distribution")?;

        Ok(results)
    }

    /// Get packages with rebuild counts in a specific range
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_packages_by_rebuild_range(
        &self,
        min: i64,
        max: i64,
    ) -> Result<Vec<(String, i64, String)>> {
        let results: Vec<(String, i64, String)> = sqlx::query_as(
            r#"
            SELECT attr_path, rebuild_count, current_version
            FROM updates
            WHERE rebuild_count IS NOT NULL
                AND rebuild_count >= ?
                AND rebuild_count <= ?
            ORDER BY rebuild_count DESC
            "#,
        )
        .bind(min)
        .bind(max)
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("get packages by rebuild range [{min}, {max}]"))?;

        Ok(results)
    }

    /// Get total number of packages with rebuild count data
    #[allow(dead_code)] // planned API: reporting/stats commands
    pub async fn get_packages_with_rebuild_data_count(&self) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM updates
            WHERE rebuild_count IS NOT NULL
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .context("count packages with rebuild data")?;

        Ok(count)
    }

    // ── Upstream index (watch command) ──────────────────────────────

    /// Store `entries` as the upstream index of `repo_name`, in one
    /// transaction so pollers never observe a half-written index.
    ///
    /// With `prune`, the repo's entries not in `entries` are deleted too
    /// (packages that disappeared), making this an atomic replacement.
    /// Without it, they are kept: the indexer passes `false` when the
    /// evaluation looks incomplete. Rows of the attr paths in `keep` survive
    /// pruning: packages that failed to evaluate this time are broken, not
    /// gone. Returns the number of entries pruned.
    pub async fn replace_upstream_index(
        &self,
        repo_name: &str,
        entries: &[NewUpstreamIndexEntry],
        prune: bool,
        keep: &[String],
    ) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self
            .pool
            .begin()
            .await
            .context("begin upstream_index transaction")?;

        for entry in entries {
            sqlx::query(
                r#"
                INSERT INTO upstream_index
                    (repo_name, attr_path, upstream_type, upstream_key, instance,
                     current_version, src_url, indexed_at, pname, drv_path, semver_strategy,
                     include_prereleases, version_regex, allowed_suffixes, position)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(repo_name, attr_path, upstream_type, upstream_key)
                DO UPDATE SET
                    instance = excluded.instance,
                    current_version = excluded.current_version,
                    src_url = excluded.src_url,
                    indexed_at = excluded.indexed_at,
                    pname = excluded.pname,
                    drv_path = excluded.drv_path,
                    semver_strategy = excluded.semver_strategy,
                    include_prereleases = excluded.include_prereleases,
                    version_regex = excluded.version_regex,
                    allowed_suffixes = excluded.allowed_suffixes,
                    position = excluded.position
                "#,
            )
            .bind(repo_name)
            .bind(&entry.attr_path)
            .bind(&entry.upstream_type)
            .bind(&entry.upstream_key)
            .bind(&entry.instance)
            .bind(&entry.current_version)
            .bind(&entry.src_url)
            .bind(&now)
            .bind(&entry.pname)
            .bind(&entry.drv_path)
            .bind(entry.policy.strategy.to_string())
            .bind(entry.policy.include_prereleases)
            .bind(&entry.policy.version_regex)
            .bind(allowed_suffixes_column(&entry.policy.allowed_suffixes))
            .bind(&entry.position)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("insert upstream_index entry {}", entry.attr_path))?;
        }

        let pruned = if prune {
            for attr_path in keep {
                sqlx::query(
                    "UPDATE upstream_index SET indexed_at = ? \
                     WHERE repo_name = ? AND attr_path = ?",
                )
                .bind(&now)
                .bind(repo_name)
                .bind(attr_path)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("keep upstream_index entry {attr_path}"))?;
            }
            let pruned =
                sqlx::query("DELETE FROM upstream_index WHERE repo_name = ? AND indexed_at != ?")
                    .bind(repo_name)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .context("prune upstream_index for repo")?
                    .rows_affected();
            // Sources no repo's packages are indexed against any more (e.g.
            // a URL now parsed differently) would otherwise stay on the
            // dashboard with their last health forever.
            sqlx::query(
                "DELETE FROM upstream_sources WHERE NOT EXISTS ( \
                 SELECT 1 FROM upstream_index i \
                 WHERE i.upstream_type = upstream_sources.upstream_type \
                   AND i.upstream_key = upstream_sources.upstream_key \
                   AND COALESCE(i.instance, '') = upstream_sources.instance)",
            )
            .execute(&mut *tx)
            .await
            .context("prune orphaned upstream_sources")?;
            pruned
        } else {
            0
        };

        tx.commit()
            .await
            .context("commit upstream_index transaction")?;
        Ok(pruned)
    }

    /// Insert or update an upstream index entry mapping an attr_path to its
    /// upstream source (with the default `latest` version policy).
    ///
    /// The watch indexer uses [`Database::replace_upstream_index`]; this is
    /// kept for incremental callers and tests.
    #[allow(dead_code)] // public API used by tests/watch_tests.rs
    pub async fn upsert_upstream_index(
        &self,
        repo_name: &str,
        attr_path: &str,
        upstream_type: &str,
        upstream_key: &str,
        instance: Option<&str>,
        current_version: &str,
        src_url: Option<&str>,
    ) -> Result<()> {
        self.upsert_indexed_package(&IndexedPackage {
            repo_name,
            attr_path,
            upstream_type,
            upstream_key,
            instance,
            current_version,
            src_url,
            ..IndexedPackage::default()
        })
        .await
    }

    /// Insert or update an upstream index entry, including the per-package
    /// version-selection settings used by the watch poller.
    pub async fn upsert_indexed_package(&self, pkg: &IndexedPackage<'_>) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO upstream_index
                (repo_name, attr_path, upstream_type, upstream_key, instance, current_version,
                 src_url, indexed_at, pname, semver_strategy, version_regex, include_prereleases,
                 allowed_suffixes)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(repo_name, attr_path, upstream_type, upstream_key)
            DO UPDATE SET
                instance = excluded.instance,
                current_version = excluded.current_version,
                src_url = excluded.src_url,
                indexed_at = excluded.indexed_at,
                pname = excluded.pname,
                semver_strategy = excluded.semver_strategy,
                version_regex = excluded.version_regex,
                include_prereleases = excluded.include_prereleases,
                allowed_suffixes = excluded.allowed_suffixes
            "#,
        )
        .bind(pkg.repo_name)
        .bind(pkg.attr_path)
        .bind(pkg.upstream_type)
        .bind(pkg.upstream_key)
        .bind(pkg.instance)
        .bind(pkg.current_version)
        .bind(pkg.src_url)
        .bind(&now)
        .bind(pkg.pname)
        .bind(pkg.semver_strategy)
        .bind(pkg.version_regex)
        .bind(pkg.include_prereleases)
        .bind(allowed_suffixes_column(pkg.allowed_suffixes))
        .execute(&self.pool)
        .await
        .context("upsert upstream_index")?;

        Ok(())
    }

    /// Look up all attr_paths that track a given upstream source.
    pub async fn get_attr_paths_for_source(
        &self,
        upstream_type: &str,
        upstream_key: &str,
        instance: Option<&str>,
    ) -> Result<Vec<UpstreamIndexEntry>> {
        let rows = sqlx::query(
            r#"
            SELECT repo_name, attr_path, upstream_type, upstream_key, instance, current_version,
                   src_url, pname, drv_path, semver_strategy, version_regex, include_prereleases,
                   allowed_suffixes
            FROM upstream_index
            WHERE upstream_type = ? AND upstream_key = ?
              AND (instance IS ? OR (instance IS NOT NULL AND instance = ?))
            ORDER BY repo_name, attr_path
            "#,
        )
        .bind(upstream_type)
        .bind(upstream_key)
        .bind(instance)
        .bind(instance)
        .fetch_all(&self.pool)
        .await
        .context("get attr_paths for source")?;

        Ok(rows.iter().map(UpstreamIndexEntry::from_row).collect())
    }

    /// Get all unique upstream sources from the index, for feed subscription.
    pub async fn get_all_upstream_sources(&self) -> Result<Vec<UpstreamIndexEntry>> {
        let rows = sqlx::query(
            r#"
            SELECT upstream_type, upstream_key, instance,
                   MIN(repo_name) AS repo_name, MIN(attr_path) AS attr_path,
                   MIN(current_version) AS current_version,
                   MIN(src_url) AS src_url, MIN(pname) AS pname,
                   MIN(semver_strategy) AS semver_strategy,
                   MIN(version_regex) AS version_regex,
                   MAX(include_prereleases) AS include_prereleases
            FROM upstream_index
            GROUP BY upstream_type, upstream_key, instance
            ORDER BY upstream_type, upstream_key
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("get all upstream sources")?;

        Ok(rows.iter().map(UpstreamIndexEntry::from_row).collect())
    }

    /// Remove entries from the upstream index before a re-index.
    ///
    /// When `repo_name` is `Some`, only entries for that repo are cleared.
    /// When `None`, all entries are cleared (full re-index).
    #[allow(dead_code)] // the indexer prunes stale rows instead; kept for tooling/tests
    pub async fn clear_upstream_index(&self, repo_name: Option<&str>) -> Result<()> {
        match repo_name {
            Some(name) => {
                sqlx::query("DELETE FROM upstream_index WHERE repo_name = ?")
                    .bind(name)
                    .execute(&self.pool)
                    .await
                    .context("clear upstream_index for repo")?;
            },
            None => {
                sqlx::query("DELETE FROM upstream_index")
                    .execute(&self.pool)
                    .await
                    .context("clear upstream_index")?;
            },
        }
        Ok(())
    }

    /// Count entries in the upstream index (all repos, or one repo).
    pub async fn upstream_index_count(&self, repo_name: Option<&str>) -> Result<i64> {
        let count: i64 = match repo_name {
            Some(name) => {
                sqlx::query_scalar("SELECT COUNT(*) FROM upstream_index WHERE repo_name = ?")
                    .bind(name)
                    .fetch_one(&self.pool)
                    .await
            },
            None => {
                sqlx::query_scalar("SELECT COUNT(*) FROM upstream_index")
                    .fetch_one(&self.pool)
                    .await
            },
        }
        .context("count upstream_index")?;
        Ok(count)
    }
}

/// A package to write into the `upstream_index` table.
#[derive(Debug, Clone, Default)]
pub struct IndexedPackage<'a> {
    pub repo_name: &'a str,
    pub attr_path: &'a str,
    pub upstream_type: &'a str,
    pub upstream_key: &'a str,
    pub instance: Option<&'a str>,
    pub current_version: &'a str,
    pub src_url: Option<&'a str>,
    pub pname: Option<&'a str>,
    /// Effective semver strategy (`SemverStrategy` display form).
    pub semver_strategy: Option<&'a str>,
    pub version_regex: Option<&'a str>,
    pub include_prereleases: bool,
    pub allowed_suffixes: &'a [String],
}

/// A row from the `upstream_index` table.
#[derive(Debug, Clone)]
pub struct UpstreamIndexEntry {
    /// Name of the source repository (empty string for single-repo legacy mode).
    pub repo_name: String,
    pub attr_path: String,
    pub upstream_type: String,
    pub upstream_key: String,
    pub instance: Option<String>,
    pub current_version: Option<String>,
    #[allow(dead_code)] // informational; read by tests and library users
    pub src_url: Option<String>,
    #[allow(dead_code)] // informational; read by tests and library users
    pub pname: Option<String>,
    /// Derivation path from the index evaluation (keys failure logs).
    pub drv_path: Option<String>,
    /// Effective semver strategy recorded at index time (`None` = latest).
    pub semver_strategy: Option<String>,
    pub version_regex: Option<String>,
    pub include_prereleases: bool,
    /// `passthru.ekapkgs-update.allowed-suffixes` recorded at index time.
    pub allowed_suffixes: Vec<String>,
}

/// `upstream_index.allowed_suffixes` for a list: a JSON array, or NULL when
/// it is empty.
fn allowed_suffixes_column(suffixes: &[String]) -> Option<String> {
    if suffixes.is_empty() {
        None
    } else {
        serde_json::to_string(suffixes).ok()
    }
}

impl UpstreamIndexEntry {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        Self {
            repo_name: row.get("repo_name"),
            attr_path: row.get("attr_path"),
            upstream_type: row.get("upstream_type"),
            upstream_key: row.get("upstream_key"),
            instance: row.get("instance"),
            current_version: row.get("current_version"),
            src_url: row.get("src_url"),
            pname: row.try_get("pname").unwrap_or_default(),
            drv_path: row.try_get("drv_path").unwrap_or_default(),
            semver_strategy: row.try_get("semver_strategy").unwrap_or_default(),
            version_regex: row.try_get("version_regex").unwrap_or_default(),
            include_prereleases: row
                .try_get::<Option<i64>, _>("include_prereleases")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            allowed_suffixes: row
                .try_get::<Option<String>, _>("allowed_suffixes")
                .ok()
                .flatten()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
        }
    }

    /// The effective semver strategy for release selection.
    pub fn strategy(&self) -> SemverStrategy {
        self.semver_strategy
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(SemverStrategy::Latest)
    }

    /// The version policy recorded for this entry when it was indexed.
    pub fn version_policy(&self) -> VersionPolicy {
        VersionPolicy {
            strategy: self.strategy(),
            include_prereleases: self.include_prereleases,
            version_regex: self.version_regex.clone(),
            allowed_suffixes: self.allowed_suffixes.clone(),
        }
    }
}

/// A package to store in the upstream index (see
/// [`Database::replace_upstream_index`]).
#[derive(Debug, Clone)]
pub struct NewUpstreamIndexEntry {
    pub attr_path: String,
    pub pname: Option<String>,
    pub upstream_type: String,
    pub upstream_key: String,
    pub instance: Option<String>,
    pub current_version: String,
    pub src_url: Option<String>,
    pub drv_path: Option<String>,
    pub policy: VersionPolicy,
    /// `meta.position` (`<file>:<line>`), when evaluated.
    pub position: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn stored_checksum(pool: &SqlitePool, version: i64) -> String {
        sqlx::query_scalar("SELECT hex(checksum) FROM _sqlx_migrations WHERE version = ?")
            .bind(version)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_reconcile_superseded_migration_checksums() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let migrator = sqlx::migrate!("./migrations");

        // A fresh database has nothing to reconcile.
        reconcile_migration_checksums(&pool, &migrator)
            .await
            .unwrap();
        migrator.run(&pool).await.unwrap();

        for &(version, old_checksum) in SUPERSEDED_MIGRATION_CHECKSUMS {
            let current = stored_checksum(&pool, version).await;
            assert_ne!(current, old_checksum, "{version} is still the old file");

            // Simulate a database migrated before the edit.
            sqlx::query("UPDATE _sqlx_migrations SET checksum = unhex(?) WHERE version = ?")
                .bind(old_checksum)
                .bind(version)
                .execute(&pool)
                .await
                .unwrap();
            assert!(migrator.run(&pool).await.is_err(), "{version} not rejected");

            reconcile_migration_checksums(&pool, &migrator)
                .await
                .unwrap();
            assert_eq!(stored_checksum(&pool, version).await, current);
            migrator.run(&pool).await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_reconcile_leaves_unknown_checksums() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let migrator = sqlx::migrate!("./migrations");
        migrator.run(&pool).await.unwrap();

        // An edit nobody vetted must still be reported by sqlx.
        sqlx::query("UPDATE _sqlx_migrations SET checksum = x'00' WHERE version = 20261111")
            .execute(&pool)
            .await
            .unwrap();
        reconcile_migration_checksums(&pool, &migrator)
            .await
            .unwrap();
        assert_eq!(stored_checksum(&pool, 20_261_111).await, "00");
        assert!(migrator.run(&pool).await.is_err());
    }
}
