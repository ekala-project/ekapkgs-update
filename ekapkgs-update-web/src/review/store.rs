//! Database access of the review portal: the open proposals it reviews
//! (`updates`, read only), and its own `review_queue` and `review_actions`
//! (migration `20261222_review_portal.sql`).

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};

use super::PrKey;

/// Queue states the worker still acts on.
pub const LIVE: [&str; 3] = ["queued", "waiting", "merging"];

/// A timestamp in the portal's tables (fixed width, so they compare as text).
pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A package with an open proposal (`pr_url` and `proposed_version` set).
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct OpenProposal {
    pub repo_name: String,
    pub attr_path: String,
    pub pname: Option<String>,
    pub current_version: Option<String>,
    pub proposed_version: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub rebuild_count: Option<i64>,
    pub last_attempted: Option<String>,
    pub group_root: Option<String>,
}

/// Every package with an open proposal, optionally of one repo.
pub async fn open_proposals(
    pool: &SqlitePool,
    repo: Option<&str>,
) -> sqlx::Result<Vec<OpenProposal>> {
    sqlx::query_as(
        "SELECT repo_name, attr_path, pname, current_version, proposed_version, pr_url, \
                pr_number, rebuild_count, last_attempted, group_root \
         FROM updates \
         WHERE pr_url IS NOT NULL AND proposed_version IS NOT NULL AND pr_number IS NOT NULL \
           AND (?1 IS NULL OR repo_name = ?1) \
         ORDER BY pr_url, attr_path",
    )
    .bind(repo)
    .fetch_all(pool)
    .await
}

/// A vulnerability of a package's current version that its newer upstream
/// release fixes (see `cve::store::security_fixes`).
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct FixRow {
    pub repo_name: String,
    pub attr_path: String,
    pub vuln_id: String,
    pub severity: String,
    pub cvss_score: Option<f64>,
    pub summary: Option<String>,
    pub version: String,
    pub latest_version: Option<String>,
}

const FIXES_SQL: &str = "SELECT v.repo_name, v.attr_path, v.vuln_id, v.severity, v.cvss_score, \
        v.summary, v.version, v.latest_version \
     FROM package_vulnerabilities v JOIN updates u \
       ON u.repo_name = v.repo_name AND u.attr_path = v.attr_path \
      AND u.current_version = v.version \
     WHERE v.fixed_in_latest = 1 AND u.pr_url IS NOT NULL AND u.proposed_version IS NOT NULL";

/// Fixes of every package with an open proposal.
pub async fn open_fixes(pool: &SqlitePool) -> sqlx::Result<Vec<FixRow>> {
    sqlx::query_as(FIXES_SQL).fetch_all(pool).await
}

/// Fixes of the packages proposed by one PR.
pub async fn pr_fixes(pool: &SqlitePool, key: &PrKey) -> sqlx::Result<Vec<FixRow>> {
    sqlx::query_as(&format!("{FIXES_SQL} AND u.pr_url = ?1 COLLATE NOCASE"))
        .bind(key.url())
        .fetch_all(pool)
        .await
}

/// A package recorded with a PR (open or not), for the review page.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct PrPackage {
    pub repo_name: String,
    pub attr_path: String,
    pub pname: Option<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub status: String,
    pub current_version: Option<String>,
    pub proposed_version: Option<String>,
    pub latest_upstream_version: Option<String>,
    pub pr_url: String,
    pub rebuild_count: Option<i64>,
    pub cve_resolved_count: Option<i64>,
    pub cve_introduced_count: Option<i64>,
    pub failure_count: i64,
    pub last_error: Option<String>,
    pub last_failure_category: Option<String>,
    pub group_root: Option<String>,
    pub last_attempted: Option<String>,
}

/// The packages recorded with PR `key`.
pub async fn pr_packages(pool: &SqlitePool, key: &PrKey) -> sqlx::Result<Vec<PrPackage>> {
    sqlx::query_as(
        "SELECT repo_name, attr_path, pname, description, homepage, status, current_version, \
                proposed_version, latest_upstream_version, pr_url, rebuild_count, \
                cve_resolved_count, cve_introduced_count, COALESCE(failure_count, 0) AS failure_count, \
                last_error, last_failure_category, group_root, last_attempted \
         FROM updates WHERE pr_url = ?1 COLLATE NOCASE \
         ORDER BY proposed_version IS NULL, attr_path",
    )
    .bind(key.url())
    .fetch_all(pool)
    .await
}

/// A merge queue entry.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct QueueEntry {
    pub id: i64,
    pub repo_name: String,
    pub owner: String,
    pub repo: String,
    pub pr_number: i64,
    pub title: String,
    pub head_sha: String,
    pub requested_by: String,
    pub status: String,
    pub detail: Option<String>,
    pub checks: i64,
    pub queued_at: String,
    pub updated_at: String,
    pub next_check_at: Option<String>,
    pub finished_at: Option<String>,
    pub merge_sha: Option<String>,
}

impl QueueEntry {
    pub fn key(&self) -> PrKey {
        PrKey::new(&self.owner, &self.repo, self.pr_number)
    }

    /// Still waiting to be merged (or being merged).
    pub fn is_live(&self) -> bool {
        LIVE.contains(&self.status.as_str())
    }
}

const QUEUE_COLUMNS: &str = "id, repo_name, owner, repo, pr_number, title, head_sha, \
    requested_by, status, detail, checks, queued_at, updated_at, next_check_at, finished_at, \
    merge_sha";

/// Live entries (oldest first), then the `recent` latest finished ones.
pub async fn queue_overview(pool: &SqlitePool, recent: i64) -> sqlx::Result<Vec<QueueEntry>> {
    let mut live: Vec<QueueEntry> = sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue \
         WHERE status IN ('queued', 'waiting', 'merging') ORDER BY queued_at, id"
    ))
    .fetch_all(pool)
    .await?;
    let finished: Vec<QueueEntry> = sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue \
         WHERE status NOT IN ('queued', 'waiting', 'merging') \
         ORDER BY COALESCE(finished_at, updated_at) DESC, id DESC LIMIT ?1"
    ))
    .bind(recent)
    .fetch_all(pool)
    .await?;
    live.extend(finished);
    Ok(live)
}

/// The newest entry of every PR ever queued.
pub async fn latest_entries(pool: &SqlitePool) -> sqlx::Result<Vec<QueueEntry>> {
    sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue WHERE id IN \
           (SELECT MAX(id) FROM review_queue GROUP BY owner, repo, pr_number)"
    ))
    .fetch_all(pool)
    .await
}

/// The newest entry of PR `key`.
pub async fn latest_entry(pool: &SqlitePool, key: &PrKey) -> sqlx::Result<Option<QueueEntry>> {
    sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue \
         WHERE owner = ?1 COLLATE NOCASE AND repo = ?2 COLLATE NOCASE AND pr_number = ?3 \
         ORDER BY id DESC LIMIT 1"
    ))
    .bind(&key.owner)
    .bind(&key.repo)
    .bind(key.number)
    .fetch_optional(pool)
    .await
}

pub async fn entry(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<QueueEntry>> {
    sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue WHERE id = ?1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// A new queue entry.
pub struct NewEntry<'a> {
    pub repo_name: &'a str,
    pub key: &'a PrKey,
    pub title: &'a str,
    pub head_sha: &'a str,
    pub requested_by: &'a str,
    pub next_check_at: DateTime<Utc>,
}

/// Queue a PR. `Ok(None)` when it already has a live entry.
pub async fn enqueue(pool: &SqlitePool, new: &NewEntry<'_>) -> sqlx::Result<Option<i64>> {
    let now = ts(Utc::now());
    let result = sqlx::query(
        "INSERT INTO review_queue (repo_name, owner, repo, pr_number, title, head_sha, \
            requested_by, status, detail, queued_at, updated_at, next_check_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', NULL, ?8, ?8, ?9)",
    )
    .bind(new.repo_name)
    .bind(&new.key.owner)
    .bind(&new.key.repo)
    .bind(new.key.number)
    .bind(new.title)
    .bind(new.head_sha)
    .bind(new.requested_by)
    .bind(&now)
    .bind(ts(new.next_check_at))
    .execute(pool)
    .await;
    match result {
        Ok(done) => Ok(Some(done.last_insert_rowid())),
        Err(e)
            if e.as_database_error()
                .is_some_and(sqlx::error::DatabaseError::is_unique_violation) =>
        {
            Ok(None)
        },
        Err(e) => Err(e),
    }
}

/// Entries due for a look at `now`, oldest first.
pub async fn due_entries(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<Vec<QueueEntry>> {
    sqlx::query_as(&format!(
        "SELECT {QUEUE_COLUMNS} FROM review_queue \
         WHERE status IN ('queued', 'waiting') \
           AND (next_check_at IS NULL OR next_check_at <= ?1) \
         ORDER BY queued_at, id"
    ))
    .bind(ts(now))
    .fetch_all(pool)
    .await
}

/// When the next queued or waiting entry is due.
pub async fn next_due(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT MIN(COALESCE(next_check_at, '')) FROM review_queue \
         WHERE status IN ('queued', 'waiting')",
    )
    .fetch_one(pool)
    .await
}

/// A queue entry's new state.
pub struct Transition<'a> {
    pub status: &'a str,
    pub detail: Option<&'a str>,
    pub next_check_at: Option<DateTime<Utc>>,
    pub merge_sha: Option<&'a str>,
}

/// Move a live entry to a new state (counting a check). A cancelled or
/// finished entry is left alone: `false`.
pub async fn transition(pool: &SqlitePool, id: i64, to: &Transition<'_>) -> sqlx::Result<bool> {
    let now = ts(Utc::now());
    let finished = !LIVE.contains(&to.status);
    let done = sqlx::query(
        "UPDATE review_queue SET status = ?1, detail = ?2, next_check_at = ?3, \
            merge_sha = COALESCE(?4, merge_sha), checks = checks + 1, updated_at = ?5, \
            finished_at = CASE WHEN ?6 THEN ?5 ELSE NULL END \
         WHERE id = ?7 AND status IN ('queued', 'waiting', 'merging')",
    )
    .bind(to.status)
    .bind(to.detail)
    .bind(to.next_check_at.map(ts))
    .bind(to.merge_sha)
    .bind(&now)
    .bind(finished)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Take a queued or waiting entry off the queue. `false` when it is being
/// merged or already finished.
pub async fn cancel(pool: &SqlitePool, id: i64, by: &str) -> sqlx::Result<bool> {
    let now = ts(Utc::now());
    let done = sqlx::query(
        "UPDATE review_queue SET status = 'cancelled', detail = ?1, next_check_at = NULL, \
            updated_at = ?2, finished_at = ?2 \
         WHERE id = ?3 AND status IN ('queued', 'waiting')",
    )
    .bind(format!("removed from the queue by {by}"))
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Entries left `merging` by a stopped server: look at them again (a PR
/// that was merged meanwhile is then recorded as merged).
pub async fn recover_merging(pool: &SqlitePool) -> sqlx::Result<u64> {
    let now = ts(Utc::now());
    let done = sqlx::query(
        "UPDATE review_queue SET status = 'waiting', next_check_at = ?1, updated_at = ?1 \
         WHERE status = 'merging'",
    )
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// Something a reviewer did.
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Action {
    pub id: i64,
    pub repo_name: String,
    pub owner: String,
    pub repo: String,
    pub pr_number: i64,
    pub head_sha: Option<String>,
    pub proposal: Option<String>,
    pub login: String,
    pub action: String,
    pub body: Option<String>,
    pub created_at: String,
}

impl Action {
    pub fn key(&self) -> PrKey {
        PrKey::new(&self.owner, &self.repo, self.pr_number)
    }
}

pub struct NewAction<'a> {
    pub repo_name: &'a str,
    pub key: &'a PrKey,
    pub head_sha: Option<&'a str>,
    pub proposal: &'a str,
    pub login: &'a str,
    pub action: &'a str,
    pub body: Option<&'a str>,
}

pub async fn record_action(pool: &SqlitePool, new: &NewAction<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO review_actions (repo_name, owner, repo, pr_number, head_sha, proposal, \
            login, action, body, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(new.repo_name)
    .bind(&new.key.owner)
    .bind(&new.key.repo)
    .bind(new.key.number)
    .bind(new.head_sha)
    .bind(new.proposal)
    .bind(new.login)
    .bind(new.action)
    .bind(new.body)
    .bind(ts(Utc::now()))
    .execute(pool)
    .await?;
    Ok(())
}

const ACTION_COLUMNS: &str = "id, repo_name, owner, repo, pr_number, head_sha, proposal, login, \
    action, body, created_at";

/// The newest decision (anything but a comment) on every PR.
pub async fn latest_decisions(pool: &SqlitePool) -> sqlx::Result<Vec<Action>> {
    sqlx::query_as(&format!(
        "SELECT {ACTION_COLUMNS} FROM review_actions WHERE id IN \
           (SELECT MAX(id) FROM review_actions WHERE action != 'comment' \
            GROUP BY owner, repo, pr_number)"
    ))
    .fetch_all(pool)
    .await
}

/// PR `key`'s actions, newest first.
pub async fn actions_for(pool: &SqlitePool, key: &PrKey, limit: i64) -> sqlx::Result<Vec<Action>> {
    sqlx::query_as(&format!(
        "SELECT {ACTION_COLUMNS} FROM review_actions \
         WHERE owner = ?1 COLLATE NOCASE AND repo = ?2 COLLATE NOCASE AND pr_number = ?3 \
         ORDER BY id DESC LIMIT ?4"
    ))
    .bind(&key.owner)
    .bind(&key.repo)
    .bind(key.number)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    async fn pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../ekapkgs-update/migrations")
            .run(&pool)
            .await
            .unwrap();
        pool
    }

    fn new_entry<'a>(key: &'a PrKey, at: DateTime<Utc>) -> NewEntry<'a> {
        NewEntry {
            repo_name: "",
            key,
            title: "hello: 1 -> 2",
            head_sha: "abc",
            requested_by: "alice",
            next_check_at: at,
        }
    }

    #[tokio::test]
    async fn one_live_entry_per_pr() {
        let pool = pool().await;
        let key = PrKey::new("o", "r", 1);
        let now = Utc::now();
        let id = enqueue(&pool, &new_entry(&key, now))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(enqueue(&pool, &new_entry(&key, now)).await.unwrap(), None);
        // Another PR is fine.
        let other = PrKey::new("o", "r", 2);
        assert!(
            enqueue(&pool, &new_entry(&other, now))
                .await
                .unwrap()
                .is_some()
        );

        // Once finished, the PR can be queued again.
        assert!(cancel(&pool, id, "bob").await.unwrap());
        let cancelled = entry(&pool, id).await.unwrap().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(
            cancelled.detail.as_deref(),
            Some("removed from the queue by bob")
        );
        assert!(cancelled.finished_at.is_some());
        assert!(!cancel(&pool, id, "bob").await.unwrap());
        let again = enqueue(&pool, &new_entry(&key, now))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest_entry(&pool, &key).await.unwrap().unwrap().id, again);
        let latest = latest_entries(&pool).await.unwrap();
        assert_eq!(latest.len(), 2);
        assert!(latest.iter().all(QueueEntry::is_live));
    }

    #[tokio::test]
    async fn due_entries_and_transitions() {
        let pool = pool().await;
        let now = Utc::now();
        let soon = PrKey::new("o", "r", 1);
        let later = PrKey::new("o", "r", 2);
        let a = enqueue(&pool, &new_entry(&soon, now - Duration::seconds(1)))
            .await
            .unwrap()
            .unwrap();
        let b = enqueue(&pool, &new_entry(&later, now + Duration::minutes(5)))
            .await
            .unwrap()
            .unwrap();
        let due: Vec<i64> = due_entries(&pool, now)
            .await
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(due, [a]);
        assert_eq!(
            next_due(&pool).await.unwrap(),
            Some(ts(now - Duration::seconds(1)))
        );

        assert!(
            transition(
                &pool,
                a,
                &Transition {
                    status: "merging",
                    detail: None,
                    next_check_at: None,
                    merge_sha: None,
                }
            )
            .await
            .unwrap()
        );
        // Being merged: neither due nor cancellable.
        assert!(due_entries(&pool, now).await.unwrap().is_empty());
        assert!(!cancel(&pool, a, "bob").await.unwrap());

        // A restart puts it back to waiting.
        assert_eq!(recover_merging(&pool).await.unwrap(), 1);
        assert_eq!(entry(&pool, a).await.unwrap().unwrap().status, "waiting");

        assert!(
            transition(
                &pool,
                a,
                &Transition {
                    status: "merged",
                    detail: None,
                    next_check_at: None,
                    merge_sha: Some("m1"),
                }
            )
            .await
            .unwrap()
        );
        let merged = entry(&pool, a).await.unwrap().unwrap();
        assert_eq!(merged.merge_sha.as_deref(), Some("m1"));
        assert_eq!(merged.checks, 2);
        assert!(merged.finished_at.is_some());
        // Finished entries stay finished.
        assert!(
            !transition(
                &pool,
                a,
                &Transition {
                    status: "waiting",
                    detail: None,
                    next_check_at: None,
                    merge_sha: None,
                }
            )
            .await
            .unwrap()
        );

        let overview = queue_overview(&pool, 10).await.unwrap();
        let ids: Vec<i64> = overview.iter().map(|e| e.id).collect();
        assert_eq!(ids, [b, a], "live entries first");
    }

    #[tokio::test]
    async fn decisions_skip_comments() {
        let pool = pool().await;
        let key = PrKey::new("o", "r", 1);
        for action in ["request_changes", "comment"] {
            record_action(
                &pool,
                &NewAction {
                    repo_name: "",
                    key: &key,
                    head_sha: Some("abc"),
                    proposal: "hello=2",
                    login: "alice",
                    action,
                    body: Some("why"),
                },
            )
            .await
            .unwrap();
        }
        let decisions = latest_decisions(&pool).await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].action, "request_changes");
        assert_eq!(decisions[0].key(), key);
        let all = actions_for(&pool, &PrKey::new("O", "R", 1), 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].action, "comment", "newest first");
    }
}
