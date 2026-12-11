//! Keep each repo's upstream index at the commit its checkout is on.
//!
//! An index records the commit it was built from
//! (`watched_repos.indexed_commit`). Every head-check interval, the watcher
//! asks each managed repo's upstream for its base branch (`git ls-remote`, no
//! fetch). When that moved, the checkout is synced; when the checkout's
//! `HEAD` then differs from the indexed commit, the repo is re-indexed.
//! Unmanaged checkouts are re-indexed when their `HEAD` moves. A webhook
//! delivery (push, merged PR) triggers the same check for its repo at once;
//! the interval check then only catches missed deliveries. So does a merge
//! found by the PR check ([`super::prs`]); a PR closed without merging moves
//! no branch, so only the webhook and the PR check notice it.
//!
//! This is what notices merged PRs: re-indexing registers the merged version
//! as the package's current version, which marks its proposal merged
//! ([`Database::upsert_package_info`]) and makes the next update start from
//! it. A full index costs one `iets eval-jobs` pass (seconds), so there is no
//! attempt to re-evaluate only the changed packages.
//!
//! Sync, index builds, update worktree creation and branch-mode updates all
//! hold the checkout lock ([`crate::git::checkout_lock`]), so this runs
//! alongside poll cycles without moving `HEAD` under a running update.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::index::IndexTarget;
use super::{ResolvedRepo, index, sync};
use crate::database::{Database, IndexOutcome, RepoSyncStatus, WatchCycleKind, WatchCycleStats};

/// What an index build depends on besides the checkout: the running binary
/// (a new build may index differently), the entry points and the select
/// expression.
pub(super) fn index_config(repo: &ResolvedRepo) -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "exe={exe}\nenumerate={}\nselect={}\neval={}",
        repo.enumerate_entry_point,
        repo.select.as_deref().unwrap_or(""),
        repo.eval_entry_point
    )
}

/// Build one repo's index at `commit` (its `HEAD`), recording it as an
/// `index` watch cycle and in `watched_repos`. The caller holds the checkout
/// lock, so `HEAD` cannot move during the build. Returns whether the build
/// succeeded.
pub(super) async fn index_repo_locked(
    repo: &ResolvedRepo,
    db: &Database,
    config: String,
    commit: Option<String>,
) -> bool {
    let cycle = db
        .start_watch_cycle(WatchCycleKind::Index, Some(&repo.name))
        .await
        .map_err(|e| warn!("[{}] Failed to record index cycle: {:#}", repo.label(), e))
        .ok();
    if let Err(e) = db.record_repo_index_start(&repo.name).await {
        warn!("[{}] Failed to record index start: {:#}", repo.label(), e);
    }

    let started = Instant::now();
    let target = IndexTarget {
        repo_name: &repo.name,
        enumerate_file: &repo.enumerate_entry_point,
        select: repo.select.as_deref(),
        repo_dir: Some(&repo.repo_dir),
    };
    let stats = index::build_upstream_index(target, db, None).await;
    let outcome = IndexOutcome {
        error: stats.stream_error.clone(),
        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        evaluated: stats.evaluated,
        indexed: stats.indexed,
        skipped: stats.skipped,
        errors: stats.errors,
        config: Some(config),
        commit,
    };

    if let Err(e) = db.record_repo_index_result(&repo.name, &outcome).await {
        warn!("[{}] Failed to record index result: {:#}", repo.label(), e);
    }
    if let Some(id) = cycle {
        let cycle_stats = WatchCycleStats {
            packages_observed: stats.indexed,
            ..WatchCycleStats::default()
        };
        if let Err(e) = db
            .finish_watch_cycle(id, &cycle_stats, outcome.error.as_deref())
            .await
        {
            warn!("[{}] Failed to finish index cycle: {:#}", repo.label(), e);
        }
    }
    outcome.error.is_none()
}

/// Check every repo for new commits every `interval`, and the repos named
/// on `triggers` (webhook deliveries) right away, re-indexing the ones that
/// moved. Runs until the task is aborted.
pub(super) async fn watch_heads(
    repos: Arc<Vec<ResolvedRepo>>,
    db: Database,
    interval: Option<Duration>,
    mut triggers: Option<mpsc::UnboundedReceiver<String>>,
) {
    let mut heads = Heads::default();
    let mut ticker = interval.map(|interval| {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker
    });
    loop {
        tokio::select! {
            () = tick(ticker.as_mut()) => {
                for repo in repos.iter() {
                    check_repo(repo, &db, &mut heads).await;
                }
            },
            name = recv(triggers.as_mut()) => {
                let Some(name) = name else {
                    triggers = None;
                    continue;
                };
                // Coalesce a burst (push + pull_request for one merge).
                let mut names = BTreeSet::from([name]);
                if let Some(rx) = triggers.as_mut() {
                    while let Ok(name) = rx.try_recv() {
                        names.insert(name);
                    }
                }
                for repo in repos.iter().filter(|r| names.contains(&r.name)) {
                    debug!("[{}] Checking for new commits (webhook)", repo.label());
                    // Sync, and retry a failed index, even if nothing
                    // looks changed.
                    heads.synced.remove(&repo.name);
                    heads.failed.remove(&repo.name);
                    check_repo(repo, &db, &mut heads).await;
                }
            },
        }
    }
}

async fn tick(ticker: Option<&mut tokio::time::Interval>) {
    match ticker {
        Some(ticker) => {
            ticker.tick().await;
        },
        None => std::future::pending().await,
    }
}

async fn recv(rx: Option<&mut mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// What the head watcher remembers per repo between checks.
#[derive(Default)]
struct Heads {
    /// Upstream heads already synced to. Starts empty, so the first check
    /// syncs every managed checkout once.
    synced: HashMap<String, String>,
    /// The commit whose index build failed last. A failed build keeps the
    /// old `indexed_commit`, so without this every check would rebuild it;
    /// it is retried when `HEAD` moves, on a webhook delivery, or by the
    /// periodic re-index.
    failed: HashMap<String, String>,
}

/// Sync and re-index `repo` if its upstream branch or its `HEAD` moved.
async fn check_repo(repo: &ResolvedRepo, db: &Database, heads: &mut Heads) {
    let synced = &mut heads.synced;
    let failed = heads.failed.get(&repo.name).map(String::as_str);
    let remote = sync::remote_head(repo).await.unwrap_or_else(|e| {
        debug!(
            "[{}] Could not read the upstream head: {:#}",
            repo.label(),
            e
        );
        None
    });
    let local = sync::local_head(&repo.repo_dir).await;
    let indexed = indexed_commit(repo, db).await;
    let upstream_moved = remote_moved(remote.as_deref(), synced.get(&repo.name));
    if !upstream_moved && !needs_index(local.as_deref(), indexed.as_deref(), failed) {
        return;
    }

    let lock = crate::git::checkout_lock(&repo.repo_dir);
    let _checkout = lock.lock().await;
    if upstream_moved {
        let status = sync::sync_repo_locked(repo, db).await;
        // A failed fetch is retried at the next check; a diverged checkout
        // is not fetched again until upstream moves.
        if let (Some(remote), true) = (remote, status != RepoSyncStatus::Error) {
            synced.insert(repo.name.clone(), remote);
        }
    }
    // Re-read under the lock: the periodic refresh may have indexed
    // meanwhile.
    let head = sync::local_head(&repo.repo_dir).await;
    let indexed = indexed_commit(repo, db).await;
    let failed = heads.failed.get(&repo.name).map(String::as_str);
    if needs_index(head.as_deref(), indexed.as_deref(), failed) {
        info!(
            "[{}] Checkout moved to {} (indexed at {}); re-indexing",
            repo.label(),
            short(head.as_deref()),
            short(indexed.as_deref())
        );
        let commit = head.clone();
        if index_repo_locked(repo, db, index_config(repo), head).await {
            heads.failed.remove(&repo.name);
        } else if let Some(commit) = commit {
            heads.failed.insert(repo.name.clone(), commit);
        }
    }
}

async fn indexed_commit(repo: &ResolvedRepo, db: &Database) -> Option<String> {
    db.repo_index_state(&repo.name)
        .await
        .map_err(|e| warn!("[{}] Failed to read index state: {:#}", repo.label(), e))
        .ok()
        .flatten()
        .and_then(|state| state.indexed_commit)
}

/// Whether the upstream branch points somewhere the checkout was not synced
/// to yet. An unknown upstream head (unmanaged checkout, `ls-remote` failed)
/// never counts as moved.
fn remote_moved(remote: Option<&str>, synced: Option<&String>) -> bool {
    remote.is_some_and(|r| synced.is_none_or(|s| s != r))
}

/// Whether the checkout is on a commit the index was not built from. An
/// unreadable `HEAD` is left alone.
pub(super) fn head_moved(head: Option<&str>, indexed: Option<&str>) -> bool {
    head.is_some() && head != indexed
}

/// Whether the head watcher should index `head`: it moved off the indexed
/// commit and is not the commit whose build just failed.
fn needs_index(head: Option<&str>, indexed: Option<&str>, failed: Option<&str>) -> bool {
    head_moved(head, indexed) && head != failed
}

fn short(sha: Option<&str>) -> &str {
    sha.map_or("nothing", |s| s.get(..12).unwrap_or(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_cases() {
        let synced = "aaa".to_owned();
        // (upstream head, synced to, moved)
        let remote_cases = [
            (None, None, false),
            (None, Some(&synced), false),
            (Some("aaa"), None, true),
            (Some("aaa"), Some(&synced), false),
            (Some("bbb"), Some(&synced), true),
        ];
        for (remote, synced, expected) in remote_cases {
            assert_eq!(
                remote_moved(remote, synced),
                expected,
                "{remote:?} {synced:?}"
            );
        }

        // (HEAD, indexed commit, moved)
        let head_cases = [
            (None, None, false),
            (None, Some("aaa"), false),
            (Some("aaa"), None, true),
            (Some("aaa"), Some("aaa"), false),
            (Some("bbb"), Some("aaa"), true),
        ];
        // A commit whose build failed is not rebuilt until HEAD moves on.
        // (HEAD, indexed commit, failed commit, index)
        let index_cases = [
            (Some("bbb"), Some("aaa"), None, true),
            (Some("bbb"), Some("aaa"), Some("bbb"), false),
            (Some("ccc"), Some("aaa"), Some("bbb"), true),
            (Some("aaa"), Some("aaa"), Some("bbb"), false),
            (None, Some("aaa"), None, false),
        ];
        for (head, indexed, failed, expected) in index_cases {
            assert_eq!(
                needs_index(head, indexed, failed),
                expected,
                "{head:?} {indexed:?} {failed:?}"
            );
        }
        for (head, indexed, expected) in head_cases {
            assert_eq!(head_moved(head, indexed), expected, "{head:?} {indexed:?}");
        }
    }
}
