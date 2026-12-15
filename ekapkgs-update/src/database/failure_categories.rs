//! Failure categories of `update_logs` rows ([`crate::failure_category`]):
//! storage, the startup backfill and the queries `categorize-failures` uses.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::FromRow;

use super::Database;
use crate::failure_category::{
    self, CLASSIFIER_VERSION, CategorySource, Classification, FailureCategory, FailureInput,
};

/// Rows the startup backfill reads per query.
const BACKFILL_CHUNK: i64 = 200;

/// How long the startup backfill may run; the rest waits for the next start.
const BACKFILL_BUDGET: Duration = Duration::from_secs(10);

/// An `update_logs` row with what [`failure_category::classify`] reads.
#[derive(Debug, Clone, FromRow)]
pub struct LogToClassify {
    pub id: i64,
    pub repo_name: String,
    pub attr_path: String,
    pub drv_path: String,
    pub new_version: Option<String>,
    pub phase: Option<String>,
    pub error_type: Option<String>,
    pub error_log: String,
    /// `updates.pname` of the package, when known.
    pub pname: Option<String>,
    pub failure_category: Option<String>,
    pub failure_category_source: Option<String>,
}

impl LogToClassify {
    pub fn input(&self) -> FailureInput<'_> {
        FailureInput {
            log: &self.error_log,
            error_type: self.error_type.as_deref(),
            phase: self.phase.as_deref(),
            attr_path: &self.attr_path,
            pname: self.pname.as_deref(),
            drv_path: Some(&self.drv_path),
            new_version: self.new_version.as_deref(),
        }
    }

    /// Classify the row. A category the LLM gave is kept while the rules
    /// still only reach a weak result (`other` or phase-only).
    pub fn classify(&self) -> Classification {
        let fresh = failure_category::classify(&self.input());
        let llm = self
            .failure_category_source
            .as_deref()
            .and_then(CategorySource::parse)
            == Some(CategorySource::Llm);
        match self
            .failure_category
            .as_deref()
            .and_then(FailureCategory::parse)
        {
            Some(category) if llm && failure_category::wants_llm(&fresh) => Classification {
                category,
                source: CategorySource::Llm,
                ..fresh
            },
            _ => fresh,
        }
    }
}

/// Count of rows per (category, source), for `categorize-failures --stats`.
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct CategoryCount {
    pub category: Option<String>,
    pub source: Option<String>,
    pub dependency: bool,
    pub count: i64,
}

impl Database {
    /// Rows to classify, by ascending id after `after_id`: of `repo` (any
    /// when `None`), and only unclassified or outdated ones unless `all`.
    pub async fn logs_to_classify(
        &self,
        repo: Option<&str>,
        all: bool,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<LogToClassify>> {
        sqlx::query_as(
            r#"
            SELECT l.id, l.repo_name, l.attr_path, l.drv_path, l.new_version, l.phase, l.error_type,
                   l.error_log, u.pname, l.failure_category, l.failure_category_source
            FROM update_logs l
            LEFT JOIN updates u ON u.repo_name = l.repo_name AND u.attr_path = l.attr_path
            WHERE l.id > ?1 AND l.status = 'failed'
              AND (?2 IS NULL OR l.repo_name = ?2)
              AND (?3 OR l.failure_category IS NULL OR l.failure_category_version IS NULL
                   OR l.failure_category_version < ?4)
            ORDER BY l.id LIMIT ?5
            "#,
        )
        .bind(after_id)
        .bind(repo)
        .bind(all)
        .bind(CLASSIFIER_VERSION)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("list failure logs to classify")
    }

    /// Store a classification on the `update_logs` row `id`.
    pub async fn store_failure_category(&self, id: i64, c: &Classification) -> Result<()> {
        store(&self.pool, id, c).await
    }

    /// Set `updates.last_failure_category` of every failed package to
    /// the category of its newest failure log, where it differs.
    pub async fn refresh_last_failure_categories(&self) -> Result<u64> {
        let changed = sqlx::query(
            r#"
            UPDATE updates SET last_failure_category = (
                SELECT l.failure_category FROM update_logs l
                WHERE l.repo_name = updates.repo_name AND l.attr_path = updates.attr_path
                  AND l.status = 'failed'
                ORDER BY julianday(l.timestamp) DESC, l.id DESC LIMIT 1)
            WHERE status = 'failed'
              AND last_failure_category IS NOT (
                SELECT l.failure_category FROM update_logs l
                WHERE l.repo_name = updates.repo_name AND l.attr_path = updates.attr_path
                  AND l.status = 'failed'
                ORDER BY julianday(l.timestamp) DESC, l.id DESC LIMIT 1)
            "#,
        )
        .execute(&self.pool)
        .await
        .context("refresh last failure categories")?
        .rows_affected();
        Ok(changed)
    }

    /// Classify unclassified and outdated rows, [`BACKFILL_CHUNK`] at a time,
    /// for at most [`BACKFILL_BUDGET`]. Part of `repair_derived_state`.
    /// Returns the number of log rows classified.
    pub(crate) async fn backfill_failure_categories(&self) -> Result<u64> {
        let started = Instant::now();
        let mut after = 0;
        let mut classified = 0;
        loop {
            let rows = self
                .logs_to_classify(None, false, after, BACKFILL_CHUNK)
                .await?;
            let Some(last) = rows.last() else { break };
            after = last.id;
            let mut tx = self.pool.begin().await.context("begin backfill")?;
            for row in &rows {
                let c = row.classify();
                store(&mut *tx, row.id, &c).await?;
            }
            tx.commit().await.context("commit backfill")?;
            classified += rows.len() as u64;
            if started.elapsed() > BACKFILL_BUDGET {
                tracing::info!(
                    "Classified {classified} failure log(s); the rest continues at the next start"
                );
                break;
            }
        }
        if classified > 0 {
            self.refresh_last_failure_categories().await?;
        }
        Ok(classified)
    }

    /// Rows per (category, source, dependency) of `repo` (any when `None`).
    pub async fn failure_category_counts(&self, repo: Option<&str>) -> Result<Vec<CategoryCount>> {
        sqlx::query_as(
            r#"
            SELECT failure_category AS category, failure_category_source AS source,
                   COALESCE(failure_dependency, 0) AS dependency, COUNT(*) AS count
            FROM update_logs
            WHERE status = 'failed' AND (?1 IS NULL OR repo_name = ?1)
            GROUP BY 1, 2, 3 ORDER BY 4 DESC, 1, 2, 3
            "#,
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await
        .context("count failure categories")
    }
}

async fn store<'e, E: sqlx::SqliteExecutor<'e>>(
    executor: E,
    id: i64,
    c: &Classification,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE update_logs SET failure_category = ?, failure_phase = ?, failure_detail = ?,
            failed_drv = ?, failure_dependency = ?, failure_category_source = ?,
            failure_category_version = ?
        WHERE id = ?
        "#,
    )
    .bind(c.category.as_str())
    .bind(c.phase.as_deref())
    .bind(c.detail.as_deref())
    .bind(c.failed_drv.as_deref())
    .bind(c.dependency_failed)
    .bind(c.source.as_str())
    .bind(CLASSIFIER_VERSION)
    .bind(id)
    .execute(executor)
    .await
    .with_context(|| format!("store failure category of log {id}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::FailedUpdate;

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    const PATCH_LOG: &str = "error: Cannot build '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.1.drv'.\n\
        Reason: builder failed with exit code 1.\n\
        Last 4 log lines:\n\
        > Running phase: patchPhase\n\
        > applying patch /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-fix.patch\n\
        > patching file a.c\n\
        > Hunk #1 FAILED at 10.";

    const PHASE_ONLY_LOG: &str = "error: Cannot build '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bar-2.1.drv'.\n\
        Last 2 log lines:\n\
        > Running phase: configurePhase\n\
        > huh";

    type Stored = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<bool>,
    );

    async fn stored(db: &Database, attr: &str) -> Stored {
        sqlx::query_as(
            "SELECT failure_category, failure_category_source, failure_detail, \
             failure_category_version, failure_dependency FROM update_logs WHERE attr_path = ?",
        )
        .bind(attr)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    }

    async fn last_category(db: &Database, attr: &str) -> Option<String> {
        sqlx::query_scalar("SELECT last_failure_category FROM updates WHERE attr_path = ?")
            .bind(attr)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn failures_are_categorized_when_recorded() {
        let db = setup_db().await;
        db.record_failed_update(&FailedUpdate {
            repo_name: "",
            attr_path: "foo",
            drv_path: Some("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.0.drv"),
            session_id: None,
            old_version: Some("1.0"),
            new_version: Some("1.1"),
            error_log: PATCH_LOG,
            phase: Some("build"),
            error_type: Some("BuildError"),
        })
        .await
        .unwrap();
        assert_eq!(
            stored(&db, "foo").await,
            (
                Some("patch".into()),
                Some("rule".into()),
                Some("fix.patch".into()),
                Some(CLASSIFIER_VERSION),
                Some(false)
            )
        );
        assert_eq!(last_category(&db, "foo").await.as_deref(), Some("patch"));
        // Already current: the startup backfill has nothing to do.
        assert_eq!(db.backfill_failure_categories().await.unwrap(), 0);

        // A success forgets the category.
        db.record_successful_update("", "foo", "1.0", "1.1", None, None)
            .await
            .unwrap();
        assert_eq!(last_category(&db, "foo").await, None);
    }

    #[tokio::test]
    async fn backfill_reclassifies_unclassified_and_outdated_rows() {
        let db = setup_db().await;
        sqlx::query(
            "INSERT INTO updates (repo_name, attr_path, status) VALUES \
             ('', 'foo', 'failed'), ('', 'old', 'failed'), ('', 'bar', 'failed'), \
             ('', 'current', 'failed')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        // (attr, log, category, source, version): never classified, classified
        // by an older version, the LLM's label while the rules are still weak
        // (kept), current version (left alone).
        for (attr, log, category, source, version) in [
            ("foo", PATCH_LOG, None, None, None),
            ("old", PATCH_LOG, Some("other"), Some("fallback"), Some(0)),
            ("bar", PHASE_ONLY_LOG, Some("compile"), Some("llm"), Some(0)),
            (
                "current",
                PATCH_LOG,
                Some("test"),
                Some("rule"),
                Some(CLASSIFIER_VERSION),
            ),
        ] {
            sqlx::query(
                "INSERT INTO update_logs (drv_path, repo_name, attr_path, timestamp, status, \
                 error_log, failure_category, failure_category_source, failure_category_version) \
                 VALUES (?1, '', ?1, '2026-12-01T00:00:00+00:00', 'failed', ?2, ?3, ?4, ?5)",
            )
            .bind(attr)
            .bind(log)
            .bind(category)
            .bind(source)
            .bind(version)
            .execute(&db.pool)
            .await
            .unwrap();
        }

        assert_eq!(db.backfill_failure_categories().await.unwrap(), 3);
        for attr in ["foo", "old"] {
            let (category, source, detail, version, _) = stored(&db, attr).await;
            assert_eq!(category.as_deref(), Some("patch"), "{attr}");
            assert_eq!(source.as_deref(), Some("rule"), "{attr}");
            assert_eq!(detail.as_deref(), Some("fix.patch"), "{attr}");
            assert_eq!(version, Some(CLASSIFIER_VERSION), "{attr}");
            assert_eq!(last_category(&db, attr).await.as_deref(), Some("patch"));
        }
        let (category, source, ..) = stored(&db, "bar").await;
        assert_eq!(
            (category.as_deref(), source.as_deref()),
            (Some("compile"), Some("llm"))
        );
        assert_eq!(last_category(&db, "bar").await.as_deref(), Some("compile"));
        assert_eq!(stored(&db, "current").await.0.as_deref(), Some("test"));
        assert_eq!(last_category(&db, "current").await.as_deref(), Some("test"));

        // Idempotent.
        assert_eq!(db.backfill_failure_categories().await.unwrap(), 0);

        let counts = db.failure_category_counts(None).await.unwrap();
        let patch: i64 = counts
            .iter()
            .filter(|c| c.category.as_deref() == Some("patch"))
            .map(|c| c.count)
            .sum();
        assert_eq!(patch, 2);
    }
}
