//! History retention: which old rows `ekapkgs-update gc` may delete.
//!
//! History tables grow by one or more rows per attempt or cycle:
//! `update_sessions`, `update_phases`, `update_logs` (full build logs),
//! `autofix_queue`/`autofix_attempts`/`autofix_embeddings` and
//! `watch_cycles`. A row older than the cutoff is deleted unless something
//! still reads it as current state. Each table's rule is one SQL predicate
//! ("kept"), shared by the dry run (counts) and the deletion (which checks it
//! again per row), so both agree:
//!
//! - **Running sessions** and every row of them are kept.
//! - **`update_logs`** of a package whose status is `failed`: its newest log
//!   and the logs of its `last_session_id` (`report`, `log`, `inspect`,
//!   `export`, the dashboard's failures and package pages, and
//!   `reset-failures --error-match`, which reads that session's log).
//! - **`update_phases`** of each package's `last_session_id` (the latest
//!   attempt, failed or proposed, shown on the package page), and the phases
//!   of a kept log's attempt.
//! - Logs and phases of an **open autofix queue item** (`queued`/
//!   `processing`): the processor still reads its session's artifacts.
//! - **Autofix**: a queue item is deleted with its attempts and embeddings,
//!   never part of it. Open items, items with a successful attempt (the RAG
//!   retriever's examples, and the SFT/DPO dataset export's chosen samples
//!   with their rejected siblings) and items touched since the cutoff are
//!   kept whole. Failed attempts of old, closed items are deleted.
//! - **`watch_cycles`**: running cycles are kept. With a repo filter only
//!   that repo's index cycles are in scope (poll cycles span repos).
//! - **`update_sessions`** go last: one is deleted only when it ended before
//!   the cutoff and no kept row (phase, log, queue item, watch cycle, or an
//!   `updates.last_session_id`) references it. So sessions are never
//!   repo-scoped: with a repo filter, a session that still has rows of
//!   another repo is kept.
//!
//! `updates`, `upstream_index`, `upstream_sources`, `watched_repos` and the
//! CVE/Repology caches are current state (or have their own expiry) and are
//! never touched. Timestamps are RFC 3339 UTC strings, compared as text.
//!
//! Deletion runs in chunks of rowids, one short write transaction each, so a
//! live `watch` sharing the database is never locked out for long.

use std::collections::HashSet;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};

use super::Database;

/// What to delete: rows older than `cutoff`, optionally of one repo only.
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    pub cutoff: DateTime<Utc>,
    /// `Some(repo)`: only rows of this `repo_name` (`''` = run / single-repo
    /// watch). Sessions are deleted once nothing references them.
    pub repo_name: Option<String>,
}

/// Rows deleted (or, on a dry run, that would be deleted) per table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionCounts {
    pub update_sessions: u64,
    pub update_phases: u64,
    pub update_logs: u64,
    pub autofix_queue: u64,
    pub autofix_attempts: u64,
    pub autofix_embeddings: u64,
    pub watch_cycles: u64,
}

impl RetentionCounts {
    /// `(table, rows)` in deletion order, for reports.
    pub fn tables(&self) -> [(&'static str, u64); 7] {
        [
            ("autofix_embeddings", self.autofix_embeddings),
            ("autofix_attempts", self.autofix_attempts),
            ("autofix_queue", self.autofix_queue),
            ("update_phases", self.update_phases),
            ("update_logs", self.update_logs),
            ("watch_cycles", self.watch_cycles),
            ("update_sessions", self.update_sessions),
        ]
    }

    pub fn total(&self) -> u64 {
        self.tables().iter().map(|(_, n)| n).sum()
    }
}

/// Result of a retention pass.
#[derive(Debug, Clone, Default)]
pub struct RetentionOutcome {
    pub counts: RetentionCounts,
    /// Ids of the sessions deleted (dry run: that would be deleted).
    pub sessions: Vec<String>,
}

/// Preserved failures (`failed/<session>/<package>/`) the database still
/// relies on.
#[derive(Debug, Clone, Default)]
pub struct PreservedProtection {
    /// Sessions still running: everything under them is kept.
    pub running_sessions: HashSet<String>,
    /// `(session_id, repo_name, attr_path)` of current failures: a failing
    /// package's last attempt or newest log, and open autofix queue items.
    pub packages: HashSet<(String, String, String)>,
}

impl PreservedProtection {
    pub fn protects(&self, session_id: &str, repo_name: &str, attr_path: &str) -> bool {
        self.running_sessions.contains(session_id)
            || self.packages.contains(&(
                session_id.to_owned(),
                repo_name.to_owned(),
                attr_path.to_owned(),
            ))
    }
}

/// How [`Database::vacuum`] reclaimed space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VacuumKind {
    /// `PRAGMA incremental_vacuum` (the database uses `auto_vacuum = INCREMENTAL`).
    Incremental,
    /// A full `VACUUM`.
    Full,
}

// ── Predicates ──────────────────────────────────────────────────────────
//
// Each `*_kept(alias)` is a SQL condition on a row of its table under
// `alias`, with `?1` = cutoff and `?2` = repo filter (NULL = all repos).
// Sub-query aliases are derived from `alias`, so predicates nest.

/// The row's repo is outside the filter.
fn out_of_scope(a: &str) -> String {
    format!("(?2 IS NOT NULL AND {a}.repo_name != ?2)")
}

/// The row's session is still running.
fn session_running(a: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM update_sessions {a}_s \
         WHERE {a}_s.id = {a}.session_id AND {a}_s.status = 'running')"
    )
}

/// An open autofix queue item covers the row's (repo, attr, session).
fn open_autofix(a: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM autofix_queue {a}_q \
         WHERE {a}_q.repo_name = {a}.repo_name AND {a}_q.attr_path = {a}.attr_path \
         AND {a}_q.session_id = {a}.session_id AND {a}_q.status IN ('queued', 'processing'))"
    )
}

fn queue_kept(q: &str) -> String {
    format!(
        "({q}.status IN ('queued', 'processing') OR {q}.created_at >= ?1 \
         OR {q}.updated_at >= ?1 OR {scope} \
         OR EXISTS (SELECT 1 FROM autofix_attempts {q}_a WHERE {q}_a.queue_id = {q}.id \
           AND ({q}_a.started_at >= ?1 OR {q}_a.status = 'success' \
                OR COALESCE({q}_a.build_success, 0) = 1)))",
        scope = out_of_scope(q),
    )
}

fn log_kept(l: &str) -> String {
    format!(
        "({l}.timestamp >= ?1 OR {scope} OR {running} OR {autofix} \
         OR EXISTS (SELECT 1 FROM updates {l}_u \
           WHERE {l}_u.repo_name = {l}.repo_name AND {l}_u.attr_path = {l}.attr_path \
           AND {l}_u.status = 'failed' \
           AND ({l}_u.last_session_id = {l}.session_id \
                OR {l}.rowid = (SELECT {l}_n.rowid FROM update_logs {l}_n \
                    WHERE {l}_n.repo_name = {l}.repo_name AND {l}_n.attr_path = {l}.attr_path \
                    ORDER BY {l}_n.timestamp DESC, {l}_n.rowid DESC LIMIT 1))))",
        scope = out_of_scope(l),
        running = session_running(l),
        autofix = open_autofix(l),
    )
}

fn phase_kept(p: &str) -> String {
    let log = format!("{p}_l");
    format!(
        "({p}.started_at >= ?1 OR {scope} OR {running} OR {autofix} \
         OR EXISTS (SELECT 1 FROM updates {p}_u \
           WHERE {p}_u.repo_name = {p}.repo_name AND {p}_u.attr_path = {p}.attr_path \
           AND {p}_u.last_session_id = {p}.session_id) \
         OR EXISTS (SELECT 1 FROM update_logs {log} \
           WHERE {log}.session_id = {p}.session_id AND {log}.repo_name = {p}.repo_name \
           AND {log}.attr_path = {p}.attr_path AND {log_kept}))",
        scope = out_of_scope(p),
        running = session_running(p),
        autofix = open_autofix(p),
        log_kept = log_kept(&log),
    )
}

fn cycle_kept(c: &str) -> String {
    format!(
        "({c}.status = 'running' OR {c}.started_at >= ?1 \
         OR (?2 IS NOT NULL AND NOT ({c}.kind = 'index' AND {c}.repo_name IS NOT NULL \
             AND {c}.repo_name = ?2)))"
    )
}

fn session_kept(s: &str) -> String {
    let (p, l, q, c) = (
        format!("{s}_p"),
        format!("{s}_l"),
        format!("{s}_q"),
        format!("{s}_c"),
    );
    format!(
        "({s}.status = 'running' \
         OR COALESCE({s}.completed_at, {s}.updated_at, {s}.started_at) >= ?1 \
         OR EXISTS (SELECT 1 FROM updates {s}_u WHERE {s}_u.last_session_id = {s}.id) \
         OR EXISTS (SELECT 1 FROM update_phases {p} WHERE {p}.session_id = {s}.id AND {pk}) \
         OR EXISTS (SELECT 1 FROM update_logs {l} WHERE {l}.session_id = {s}.id AND {lk}) \
         OR EXISTS (SELECT 1 FROM autofix_queue {q} WHERE {q}.session_id = {s}.id AND {qk}) \
         OR EXISTS (SELECT 1 FROM watch_cycles {c} WHERE {c}.session_id = {s}.id AND {ck}))",
        pk = phase_kept(&p),
        lk = log_kept(&l),
        qk = queue_kept(&q),
        ck = cycle_kept(&c),
    )
}

/// A table swept by rowid, with its "kept" predicate under alias `t`.
struct Sweep {
    table: &'static str,
    kept: String,
}

impl Sweep {
    fn new(table: &'static str, kept: fn(&str) -> String) -> Self {
        Self {
            table,
            kept: kept("t"),
        }
    }

    /// `WHERE` condition of a deletable row (a NULL predicate counts as kept).
    fn deletable(&self) -> String {
        format!("COALESCE(({}), 1) = 0", self.kept)
    }

    /// Rowids (of `rowids`, a JSON array bound as `?3`) still deletable.
    fn confirmed(&self) -> String {
        format!(
            "SELECT t.rowid FROM {} t WHERE t.rowid IN (SELECT value FROM json_each(?3)) AND {}",
            self.table,
            self.deletable()
        )
    }
}

/// Number of rows per delete transaction.
pub const DEFAULT_CHUNK_SIZE: usize = 500;

fn cutoff(policy: &RetentionPolicy) -> String {
    policy.cutoff.to_rfc3339()
}

impl Database {
    /// Count what [`Self::apply_retention`] would delete, without deleting.
    pub async fn retention_preview(&self, policy: &RetentionPolicy) -> Result<RetentionOutcome> {
        let queue = Sweep::new("autofix_queue", queue_kept);
        let doomed_queue = format!(
            "SELECT t.id FROM autofix_queue t WHERE {}",
            queue.deletable()
        );
        let counts = RetentionCounts {
            autofix_embeddings: self
                .count(
                    &format!(
                        "SELECT COUNT(*) FROM autofix_embeddings WHERE attempt_id IN \
                         (SELECT id FROM autofix_attempts WHERE queue_id IN ({doomed_queue}))"
                    ),
                    policy,
                )
                .await
                .context("count autofix_embeddings")?,
            autofix_attempts: self
                .count(
                    &format!(
                        "SELECT COUNT(*) FROM autofix_attempts WHERE queue_id IN ({doomed_queue})"
                    ),
                    policy,
                )
                .await
                .context("count autofix_attempts")?,
            autofix_queue: self.count_sweep(&queue, policy).await?,
            update_phases: self
                .count_sweep(&Sweep::new("update_phases", phase_kept), policy)
                .await?,
            update_logs: self
                .count_sweep(&Sweep::new("update_logs", log_kept), policy)
                .await?,
            watch_cycles: self
                .count_sweep(&Sweep::new("watch_cycles", cycle_kept), policy)
                .await?,
            update_sessions: 0,
        };
        let sessions = Sweep::new("update_sessions", session_kept);
        let ids: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT t.id FROM update_sessions t WHERE {} ORDER BY t.rowid",
            sessions.deletable()
        ))
        .bind(cutoff(policy))
        .bind(policy.repo_name.clone())
        .fetch_all(&self.pool)
        .await
        .context("select deletable sessions")?;
        Ok(RetentionOutcome {
            counts: RetentionCounts {
                update_sessions: ids.len() as u64,
                ..counts
            },
            sessions: ids,
        })
    }

    /// Delete history older than the policy's cutoff (see the module docs for
    /// what is kept), `chunk_size` rows per transaction.
    pub async fn apply_retention(
        &self,
        policy: &RetentionPolicy,
        chunk_size: usize,
    ) -> Result<RetentionOutcome> {
        let chunk = chunk_size.max(1);
        let mut counts = RetentionCounts::default();

        // Autofix queue items, with their attempts and embeddings (both
        // reference their parent, and foreign keys are enforced).
        let queue = Sweep::new("autofix_queue", queue_kept);
        let confirmed = queue.confirmed();
        let statements = [
            format!(
                "DELETE FROM autofix_embeddings WHERE attempt_id IN \
                 (SELECT id FROM autofix_attempts WHERE queue_id IN ({confirmed}))"
            ),
            format!("DELETE FROM autofix_attempts WHERE queue_id IN ({confirmed})"),
            format!("DELETE FROM autofix_queue WHERE rowid IN ({confirmed})"),
        ];
        let mut after = 0;
        while let Some((ids, last)) = self.next_chunk(&queue, policy, after, chunk).await? {
            after = last;
            let mut tx = self.pool.begin().await?;
            let mut deleted = [0; 3];
            for (sql, n) in statements.iter().zip(&mut deleted) {
                *n = sqlx::query(sql)
                    .bind(cutoff(policy))
                    .bind(policy.repo_name.clone())
                    .bind(&ids)
                    .execute(&mut *tx)
                    .await
                    .context("delete autofix history")?
                    .rows_affected();
            }
            tx.commit().await?;
            counts.autofix_embeddings += deleted[0];
            counts.autofix_attempts += deleted[1];
            counts.autofix_queue += deleted[2];
            tokio::task::yield_now().await;
        }

        counts.update_phases = self
            .sweep(&Sweep::new("update_phases", phase_kept), policy, chunk)
            .await?;
        counts.update_logs = self
            .sweep(&Sweep::new("update_logs", log_kept), policy, chunk)
            .await?;
        counts.watch_cycles = self
            .sweep(&Sweep::new("watch_cycles", cycle_kept), policy, chunk)
            .await?;

        // Sessions last: whether one is still referenced depends on the rows
        // deleted above.
        let sessions = Sweep::new("update_sessions", session_kept);
        let delete = format!(
            "DELETE FROM update_sessions WHERE rowid IN ({}) RETURNING id",
            sessions.confirmed()
        );
        let mut deleted = Vec::new();
        let mut after = 0;
        while let Some((ids, last)) = self.next_chunk(&sessions, policy, after, chunk).await? {
            after = last;
            let mut gone: Vec<String> = sqlx::query_scalar(&delete)
                .bind(cutoff(policy))
                .bind(policy.repo_name.clone())
                .bind(&ids)
                .fetch_all(&self.pool)
                .await
                .context("delete update_sessions")?;
            deleted.append(&mut gone);
            tokio::task::yield_now().await;
        }
        counts.update_sessions = deleted.len() as u64;

        Ok(RetentionOutcome {
            counts,
            sessions: deleted,
        })
    }

    /// Preserved failures that must stay on disk (see [`PreservedProtection`]).
    pub async fn preserved_failure_protection(
        &self,
        policy: &RetentionPolicy,
    ) -> Result<PreservedProtection> {
        let running_sessions: Vec<String> =
            sqlx::query_scalar("SELECT id FROM update_sessions WHERE status = 'running'")
                .fetch_all(&self.pool)
                .await
                .context("list running sessions")?;
        let packages: Vec<(String, String, String)> = sqlx::query_as(&format!(
            "SELECT last_session_id, repo_name, attr_path FROM updates \
             WHERE status = 'failed' AND last_session_id IS NOT NULL \
             UNION SELECT session_id, repo_name, attr_path FROM autofix_queue \
             WHERE status IN ('queued', 'processing') \
             UNION SELECT l.session_id, l.repo_name, l.attr_path FROM update_logs l \
             WHERE l.session_id IS NOT NULL AND l.timestamp < ?1 AND {}",
            log_kept("l")
        ))
        .bind(cutoff(policy))
        .bind(policy.repo_name.clone())
        .fetch_all(&self.pool)
        .await
        .context("list protected preserved failures")?;
        Ok(PreservedProtection {
            running_sessions: running_sessions.into_iter().collect(),
            packages: packages.into_iter().collect(),
        })
    }

    /// Return the space freed by deletions to the file system:
    /// `PRAGMA incremental_vacuum` when the database uses incremental
    /// auto-vacuum, else `VACUUM` (which rewrites the file and needs a
    /// moment without other writers). The WAL is checkpointed afterwards.
    pub async fn vacuum(&self) -> Result<VacuumKind> {
        let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
            .fetch_one(&self.pool)
            .await
            .context("read auto_vacuum")?;
        let kind = if auto_vacuum == 2 {
            sqlx::query("PRAGMA incremental_vacuum")
                .execute(&self.pool)
                .await
                .context("incremental_vacuum")?;
            VacuumKind::Incremental
        } else {
            sqlx::query("VACUUM")
                .execute(&self.pool)
                .await
                .context("VACUUM")?;
            VacuumKind::Full
        };
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
            .context("checkpoint WAL")?;
        Ok(kind)
    }

    async fn count(&self, sql: &str, policy: &RetentionPolicy) -> sqlx::Result<u64> {
        let n: i64 = sqlx::query_scalar(sql)
            .bind(cutoff(policy))
            .bind(policy.repo_name.clone())
            .fetch_one(&self.pool)
            .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn count_sweep(&self, sweep: &Sweep, policy: &RetentionPolicy) -> Result<u64> {
        self.count(
            &format!(
                "SELECT COUNT(*) FROM {} t WHERE {}",
                sweep.table,
                sweep.deletable()
            ),
            policy,
        )
        .await
        .with_context(|| format!("count {}", sweep.table))
    }

    /// The next deletable rowids after `after`, as a JSON array (bound as
    /// `?3` by [`Sweep::confirmed`]), and the last of them.
    async fn next_chunk(
        &self,
        sweep: &Sweep,
        policy: &RetentionPolicy,
        after: i64,
        chunk: usize,
    ) -> Result<Option<(String, i64)>> {
        let ids: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT t.rowid FROM {} t WHERE t.rowid > ?3 AND {} ORDER BY t.rowid LIMIT ?4",
            sweep.table,
            sweep.deletable()
        ))
        .bind(cutoff(policy))
        .bind(policy.repo_name.clone())
        .bind(after)
        .bind(i64::try_from(chunk).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("select deletable {}", sweep.table))?;
        let Some(&last) = ids.last() else {
            return Ok(None);
        };
        Ok(Some((serde_json::to_string(&ids)?, last)))
    }

    /// Delete a table's deletable rows chunk by chunk; returns the count.
    async fn sweep(&self, sweep: &Sweep, policy: &RetentionPolicy, chunk: usize) -> Result<u64> {
        let delete = format!(
            "DELETE FROM {} WHERE rowid IN ({})",
            sweep.table,
            sweep.confirmed()
        );
        let mut deleted = 0;
        let mut after = 0;
        while let Some((ids, last)) = self.next_chunk(sweep, policy, after, chunk).await? {
            after = last;
            deleted += sqlx::query(&delete)
                .bind(cutoff(policy))
                .bind(policy.repo_name.clone())
                .bind(&ids)
                .execute(&self.pool)
                .await
                .with_context(|| format!("delete {}", sweep.table))?
                .rows_affected();
            tokio::task::yield_now().await;
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    fn ago(days: i64) -> String {
        (Utc::now() - Duration::days(days)).to_rfc3339()
    }

    fn policy(repo: Option<&str>) -> RetentionPolicy {
        RetentionPolicy {
            cutoff: Utc::now() - Duration::days(30),
            repo_name: repo.map(str::to_owned),
        }
    }

    /// Test fixture writer: raw rows with chosen ages.
    struct Fixture<'a>(&'a Database);

    impl Fixture<'_> {
        async fn exec(&self, sql: &str, binds: &[Option<&str>]) -> i64 {
            let mut q = sqlx::query(sql);
            for b in binds {
                q = q.bind(b.map(str::to_owned));
            }
            q.execute(self.0.pool()).await.unwrap().last_insert_rowid()
        }

        async fn session(&self, id: &str, status: &str, days: i64) {
            let t = ago(days);
            let done = (status != "running").then_some(t.as_str());
            self.exec(
                "INSERT INTO update_sessions (id, started_at, completed_at, updated_at, status) \
                 VALUES (?, ?, ?, ?, ?)",
                &[Some(id), Some(&t), done, Some(&t), Some(status)],
            )
            .await;
        }

        async fn phase(&self, session: &str, repo: &str, attr: &str, days: i64) -> i64 {
            self.exec(
                "INSERT INTO update_phases (session_id, repo_name, attr_path, phase, \
                 started_at, status) VALUES (?, ?, ?, 'build', ?, 'failed')",
                &[Some(session), Some(repo), Some(attr), Some(&ago(days))],
            )
            .await
        }

        async fn log(&self, session: &str, repo: &str, attr: &str, days: i64) -> i64 {
            let key = format!("{repo}:{attr}@{days}");
            self.exec(
                "INSERT INTO update_logs (drv_path, attr_path, timestamp, status, error_log, \
                 new_version, session_id, repo_name) VALUES (?, ?, ?, 'failed', 'boom', ?, ?, ?)",
                &[
                    Some(&key),
                    Some(attr),
                    Some(&ago(days)),
                    Some(&key),
                    Some(session),
                    Some(repo),
                ],
            )
            .await
        }

        async fn package(&self, repo: &str, attr: &str, status: &str, last_session: &str) {
            self.exec(
                "INSERT INTO updates (repo_name, attr_path, status, last_session_id) \
                 VALUES (?, ?, ?, ?)",
                &[Some(repo), Some(attr), Some(status), Some(last_session)],
            )
            .await;
        }

        /// A queue item with one attempt (and an embedding of it).
        async fn autofix(
            &self,
            session: &str,
            attr: &str,
            status: &str,
            attempt_status: &str,
            days: i64,
        ) -> i64 {
            let t = ago(days);
            let queue = self
                .exec(
                    "INSERT INTO autofix_queue (repo_name, attr_path, session_id, error_type, \
                     failed_phase, status, created_at, updated_at) \
                     VALUES ('', ?, ?, 'BuildError', 'build', ?, ?, ?)",
                    &[Some(attr), Some(session), Some(status), Some(&t), Some(&t)],
                )
                .await;
            let queue_id = queue.to_string();
            let attempt = self
                .exec(
                    "INSERT INTO autofix_attempts (queue_id, attempt_number, started_at, status) \
                     VALUES (?, 1, ?, ?)",
                    &[Some(&queue_id), Some(&t), Some(attempt_status)],
                )
                .await
                .to_string();
            self.exec(
                "INSERT INTO autofix_embeddings (attempt_id, error_type, error_summary, \
                 embedding, created_at) VALUES (?, 'BuildError', 's', '[]', ?)",
                &[Some(&attempt), Some(&t)],
            )
            .await;
            queue
        }

        async fn cycle(&self, kind: &str, repo: Option<&str>, status: &str, days: i64) -> i64 {
            self.exec(
                "INSERT INTO watch_cycles (kind, repo_name, started_at, status) \
                 VALUES (?, ?, ?, ?)",
                &[Some(kind), repo, Some(&ago(days)), Some(status)],
            )
            .await
        }
    }

    async fn ids(db: &Database, sql: &str) -> Vec<String> {
        let mut v: Vec<String> = sqlx::query_scalar(sql).fetch_all(db.pool()).await.unwrap();
        v.sort();
        v
    }

    async fn rowids(db: &Database, table: &str) -> Vec<i64> {
        let mut v: Vec<i64> = sqlx::query_scalar(&format!("SELECT rowid FROM {table}"))
            .fetch_all(db.pool())
            .await
            .unwrap();
        v.sort_unstable();
        v
    }

    #[tokio::test]
    async fn protected_history_survives() {
        let db = setup_db().await;
        let f = Fixture(&db);

        // Old history of a package that has moved on: all of it goes.
        f.session("old", "completed", 100).await;
        f.session("recent", "completed", 1).await;
        f.package("", "done", "up_to_date", "recent").await;
        f.phase("old", "", "done", 100).await;
        f.log("old", "", "done", 100).await;
        let recent_phase = f.phase("recent", "", "done", 1).await;

        // A package still failing: its last session's log and phases stay.
        f.session("failing", "completed", 100).await;
        f.package("", "broken", "failed", "failing").await;
        let failing_phase = f.phase("failing", "", "broken", 100).await;
        let failing_log = f.log("failing", "", "broken", 100).await;
        // An older failure of it goes.
        f.session("older", "completed", 200).await;
        let older_log = f.log("older", "", "broken", 200).await;

        // Still failing, but its last attempt left no log (or a newer
        // session): the newest log is kept, with its session.
        f.session("newest-log", "completed", 90).await;
        f.package("", "flaky", "failed", "recent").await;
        let newest_log = f.log("newest-log", "", "flaky", 90).await;
        f.log("older", "", "flaky", 200).await;

        // A running session keeps everything.
        f.session("running", "running", 100).await;
        let running_phase = f.phase("running", "", "slow", 100).await;

        // An open autofix item keeps its attempt's log, phases and session.
        f.session("autofix", "completed", 100).await;
        f.package("", "fixme", "outdated", "recent").await;
        let open_queue = f
            .autofix("autofix", "fixme", "queued", "build_failed", 100)
            .await;
        let open_phase = f.phase("autofix", "", "fixme", 100).await;
        let open_log = f.log("autofix", "", "fixme", 100).await;

        // Closed autofix items: a failed one goes (attempts, embeddings too),
        // a successful one stays as a RAG example.
        let closed_queue = f
            .autofix("old", "a", "escalated", "build_failed", 100)
            .await;
        let fixed_queue = f.autofix("old", "b", "fixed", "success", 100).await;

        // Watch cycles.
        let running_cycle = f.cycle("poll", None, "running", 100).await;
        let recent_cycle = f.cycle("poll", None, "completed", 1).await;
        f.cycle("index", Some("core"), "completed", 100).await;

        let preview = db.retention_preview(&policy(None)).await.unwrap();
        let applied = db.apply_retention(&policy(None), 1).await.unwrap();
        assert_eq!(preview.counts, applied.counts);
        assert_eq!(preview.sessions, applied.sessions);
        assert_eq!(
            applied.counts,
            RetentionCounts {
                update_sessions: 1,
                update_phases: 1,
                update_logs: 3,
                autofix_queue: 1,
                autofix_attempts: 1,
                autofix_embeddings: 1,
                watch_cycles: 1,
            }
        );
        assert_eq!(applied.sessions, ["older"]);

        // "old" lost its phases and logs, but the kept (fixed) autofix item
        // still references it.
        assert_eq!(
            ids(&db, "SELECT id FROM update_sessions").await,
            [
                "autofix",
                "failing",
                "newest-log",
                "old",
                "recent",
                "running"
            ]
        );
        assert_eq!(
            rowids(&db, "update_phases").await,
            [recent_phase, failing_phase, running_phase, open_phase]
        );
        let mut logs = vec![failing_log, newest_log, open_log];
        logs.sort_unstable();
        assert_eq!(rowids(&db, "update_logs").await, logs);
        assert!(!logs.contains(&older_log));
        assert_eq!(
            rowids(&db, "autofix_queue").await,
            [open_queue, fixed_queue]
        );
        assert!(!rowids(&db, "autofix_queue").await.contains(&closed_queue));
        assert_eq!(rowids(&db, "autofix_attempts").await.len(), 2);
        assert_eq!(rowids(&db, "autofix_embeddings").await.len(), 2);
        assert_eq!(
            rowids(&db, "watch_cycles").await,
            [running_cycle, recent_cycle]
        );

        // Nothing left to do.
        let again = db.apply_retention(&policy(None), 1).await.unwrap();
        assert_eq!(again.counts, RetentionCounts::default());
    }

    #[tokio::test]
    async fn repo_filter_limits_deletion() {
        let db = setup_db().await;
        let f = Fixture(&db);
        f.session("shared", "completed", 100).await;
        f.phase("shared", "core", "a", 100).await;
        let other_phase = f.phase("shared", "other", "b", 100).await;
        f.log("shared", "core", "a", 100).await;
        let other_log = f.log("shared", "other", "b", 100).await;
        f.cycle("index", Some("core"), "completed", 100).await;
        let other_cycle = f.cycle("index", Some("other"), "completed", 100).await;
        let poll_cycle = f.cycle("poll", None, "completed", 100).await;

        let applied = db.apply_retention(&policy(Some("core")), 10).await.unwrap();
        assert_eq!(applied.counts.update_phases, 1);
        assert_eq!(applied.counts.update_logs, 1);
        assert_eq!(applied.counts.watch_cycles, 1);
        // The session still has rows of `other`.
        assert_eq!(applied.counts.update_sessions, 0);
        assert_eq!(rowids(&db, "update_phases").await, [other_phase]);
        assert_eq!(rowids(&db, "update_logs").await, [other_log]);
        assert_eq!(rowids(&db, "watch_cycles").await, [other_cycle, poll_cycle]);

        let applied = db.apply_retention(&policy(None), 10).await.unwrap();
        assert_eq!(applied.sessions, ["shared"]);
    }

    #[tokio::test]
    async fn preserved_failures_of_current_failures_are_protected() {
        let db = setup_db().await;
        let f = Fixture(&db);
        f.session("running", "running", 100).await;
        f.session("s", "completed", 100).await;
        f.package("", "broken", "failed", "s").await;
        f.package("", "fine", "up_to_date", "s").await;
        f.autofix("q", "fixme", "processing", "pending", 100).await;
        f.session("t", "completed", 100).await;
        f.package("", "flaky", "failed", "recent").await;
        f.log("t", "", "flaky", 90).await;

        let p = db
            .preserved_failure_protection(&policy(None))
            .await
            .unwrap();
        let cases = [
            ("running", "", "anything", true),
            ("s", "", "broken", true),
            ("s", "", "fine", false),
            ("s", "core", "broken", false),
            ("q", "", "fixme", true),
            ("t", "", "flaky", true),
            ("old", "", "gone", false),
        ];
        for (session, repo, attr, expected) in cases {
            assert_eq!(
                p.protects(session, repo, attr),
                expected,
                "{session}/{repo}/{attr}"
            );
        }
    }

    #[tokio::test]
    async fn vacuum_runs() {
        let db = setup_db().await;
        // In-memory databases report auto_vacuum = NONE.
        assert_eq!(db.vacuum().await.unwrap(), VacuumKind::Full);
    }
}
