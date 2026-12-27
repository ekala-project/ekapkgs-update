//! Main event loop for the watch command.
//!
//! 1. On startup every repo is synced (fast-forward) and indexed, unless its
//!    last successful index is younger than `index_refresh_interval` and was
//!    built from the same binary and configuration (a restart reuses it).
//! 2. Poll cycles run immediately, then every `poll_interval`. A cycle polls
//!    only the sources that are due according to `upstream_sources`
//!    (`last_polled_at`), so a restart does not re-poll everything; sources
//!    that were not found are rechecked daily. Each poll is recorded in
//!    `watch_cycles`; each source's health in `upstream_sources`; each
//!    package's observation in `updates`.
//! 3. The first observation of a package records its baseline and dispatches
//!    nothing (observe-only bootstrap). Later releases newer than the
//!    baseline are dispatched to the updater service.
//! 4. Updates are handed to the update queue ([`updates`]) as soon as their
//!    source has been polled. The queue runs them, and owns the update
//!    sessions, independently of poll cycles: a cycle ends when its sweep is
//!    done, not when its updates are, so a slow build never delays the next
//!    poll or re-index. A package already queued or being updated is not
//!    dispatched again. Each managed checkout is fast-forwarded before its
//!    repo's first update of the cycle (unless the checkout is busy), so
//!    update worktrees (created from `HEAD`) start from the current upstream
//!    branch.
//! 5. Every `head_check_interval`, a background task re-indexes each repo
//!    whose upstream branch moved past the commit its index was built from
//!    (e.g. a merged PR), see [`refresh`]. Poll cycles reload the sources
//!    from the database, so they pick up re-indexed packages.
//! 6. Repos are re-synced and re-indexed every `index_refresh_interval`.
//! 7. Every `pr_check_interval`, a background task asks GitHub about the
//!    PRs still recorded as open, withdrawing closed ones and announcing
//!    merged ones to the head watcher, see [`prs`].
//! 8. In worktree mode, each repo with a GitHub upstream gets a pre-flight
//!    check of its push and PR credentials ([`crate::commands::preflight`])
//!    at startup and before poll cycles (failed repos every cycle, others
//!    when their check is older than [`PREFLIGHT_MAX_AGE`]). No updates are
//!    dispatched for a repo whose check failed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use super::feeds::{
    ApiGate, ApiSkipped, FeedVerdict, PolledSource, ReleaseLookup, failure_health,
    feed_release_verdict, lookup_feed_release, poll_source, releases_usable,
    source_publishes_releases, update_version_for_entry, upstream_source_from_index,
};
use super::prs;
use super::refresh::{self, index_config, index_repo_locked};
use super::updates::{CycleRef, QueueHandle, Submitted, UpdateQueue};
use super::webhook::{self, WebhookState};
use super::{ResolvedRepo, sync};
use crate::commands::run::{UpdateJob, UpdateRequest, UpdaterServiceConfig, group_jobs};
use crate::database::{
    Database, RepoIndexState, SourceHealth, SourcePoll, SourcePollState, UpdateRecord,
    UpstreamIndexEntry, WatchCycleKind, WatchCycleStats, effective_current_version,
};
use crate::vcs_sources::{Release, compare_version_components, find_explicit_release};

/// Concurrent feed / API fetches per poll cycle.
const POLL_CONCURRENCY: usize = 8;
/// Uneventful poll cycles are kept this long.
const CYCLE_RETENTION_DAYS: i64 = 7;
/// Shortest allowed poll / index interval (`interval` panics on zero).
const MIN_INTERVAL: Duration = Duration::from_secs(60);
/// How often a source that answered 404/410 is checked again.
const NOT_FOUND_RECHECK: Duration = Duration::from_secs(24 * 60 * 60);
/// Longest wait between polls of a source that keeps failing.
const MAX_FAILURE_BACKOFF: Duration = Duration::from_secs(24 * 60 * 60);
/// Healthy repos' pre-flight checks are repeated when older than this
/// (failed ones before every poll cycle).
const PREFLIGHT_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Repos due for re-indexing within this much of each other are re-indexed
/// together.
const INDEX_SLACK: Duration = Duration::from_secs(5 * 60);

/// `(repo, attr_path, version)` already reported by a dry-run dispatch.
type DryRunReported = HashSet<(String, String, String)>;

/// Set once SIGINT or SIGTERM arrived.
type Stop = watch::Receiver<bool>;

/// Resolves once a shutdown signal arrived (never, if the signal task is gone
/// without one).
async fn stopped(stop: &mut Stop) {
    if stop.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Polls one upstream source and records its observations. The watch loop
/// uses [`source_poller`]; tests inject their own.
type Poller = Arc<dyn Fn(UpstreamIndexEntry) -> PollFuture + Send + Sync>;
type PollFuture = Pin<Box<dyn Future<Output = SourceOutcome> + Send>>;

/// The poller of one cycle: [`poll_one_source`], sharing the cycle's API
/// gate (rate limit state) and observation time.
fn source_poller(db: &Database, repos: &[ResolvedRepo]) -> Poller {
    let db = db.clone();
    let configured: Arc<HashSet<String>> = Arc::new(repos.iter().map(|r| r.name.clone()).collect());
    let gate = Arc::new(ApiGate::default());
    let now = Utc::now();
    Arc::new(move |source_row| {
        let db = db.clone();
        let configured = Arc::clone(&configured);
        let gate = Arc::clone(&gate);
        Box::pin(async move { poll_one_source(&db, &source_row, &configured, &gate, now).await })
    })
}

/// Run the watch event loop until `shutdown` resolves (the caller passes
/// [`crate::commands::run::shutdown_signal`]: SIGINT or SIGTERM).
///
/// A signal stops dispatching (a poll cycle in progress is recorded as
/// interrupted), aborts the update queue's service (and the updates in
/// flight) and closes its session as `cancelled`;
/// `recover_interrupted_watch_state` remains the fallback for a killed
/// process.
pub async fn run_watch_loop(
    repos: Arc<Vec<ResolvedRepo>>,
    db: Database,
    updater_config: UpdaterServiceConfig,
    poll_interval: Duration,
    index_refresh_interval: Duration,
    head_check_interval: Option<Duration>,
    pr_check_interval: Option<Duration>,
    webhook: Option<super::WebhookListen>,
    session_config: serde_json::Value,
    shutdown: impl Future<Output = &'static str> + Send + 'static,
) -> anyhow::Result<()> {
    let poll_interval = poll_interval.max(MIN_INTERVAL);
    let index_refresh_interval = index_refresh_interval.max(MIN_INTERVAL);

    let (stop_tx, mut stop) = watch::channel(false);
    tokio::spawn(async move {
        let signal = shutdown.await;
        info!("Received {}, shutting down watch service...", signal);
        let _ = stop_tx.send(true);
    });

    // Pre-flight checks apply where updates are pushed and proposed.
    let gate_preflight = updater_config.commit_strategy == crate::cli::CommitStrategy::Worktrees;
    let preflight_targets: Vec<_> = repos
        .iter()
        .filter(|r| gate_preflight && r.pr_config.is_some())
        .map(ResolvedRepo::preflight_target)
        .collect();
    for repo in repos
        .iter()
        .filter(|r| !(gate_preflight && r.pr_config.is_some()))
    {
        if let Err(e) = db.record_repo_preflight(&repo.name, None, None, None).await {
            debug!(
                "[{}] Failed to clear pre-flight check: {:#}",
                repo.label(),
                e
            );
        }
    }
    tokio::select! {
        () = refresh_preflight(&db, &preflight_targets, Duration::ZERO) => {},
        () = stopped(&mut stop) => return Ok(()),
    }

    let all: Vec<&ResolvedRepo> = repos.iter().collect();
    let mut next_index: HashMap<String, tokio::time::Instant> = tokio::select! {
        remaining = refresh_repos(&all, &db, Some(index_refresh_interval), index_refresh_interval) => {
            index_deadlines(remaining).collect()
        },
        () = stopped(&mut stop) => return Ok(()),
    };
    let mut sources = load_sources(&db, None).await;

    let head_check_interval = head_check_interval.map(|i| i.max(MIN_INTERVAL));
    if let Some(interval) = head_check_interval {
        info!(
            "Re-indexing repos whose upstream branch moved (checked every {})",
            humantime(interval)
        );
    }
    // Webhook deliveries and merged PRs found by the PR check ask the head
    // watcher to check a repo right away.
    let pr_check_interval = pr_check_interval.map(|i| i.max(MIN_INTERVAL));
    let (trigger_tx, triggers) = if webhook.is_some() || pr_check_interval.is_some() {
        let (tx, rx) = mpsc::unbounded_channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let webhook_server = match (webhook, trigger_tx.clone()) {
        (Some(webhook), Some(tx)) => {
            let state = WebhookState::new(webhook.secret, db.clone(), Arc::clone(&repos), tx);
            Some(webhook::serve(webhook.listen, state).await?)
        },
        _ => None,
    };
    let pr_checker = match (pr_check_interval, trigger_tx) {
        (Some(interval), Some(tx)) => {
            info!(
                "Checking open PRs for closures and merges every {}",
                humantime(interval)
            );
            Some(tokio::spawn(prs::watch_prs(
                Arc::clone(&repos),
                db.clone(),
                interval,
                tx,
                prs::github_fetcher(),
            )))
        },
        _ => None,
    };
    let head_watcher = (head_check_interval.is_some() || triggers.is_some()).then(|| {
        tokio::spawn(refresh::watch_heads(
            Arc::clone(&repos),
            db.clone(),
            head_check_interval,
            triggers,
        ))
    });

    // The first poll tick fires immediately (polling only the sources that
    // are due); on a fresh database that poll records baselines.
    let mut poll_ticker = tokio::time::interval(poll_interval);
    poll_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // Dry runs leave no trace in the database, so without this every poll
    // would report (and open a session for) the same releases again.
    let mut dry_run_reported = DryRunReported::new();
    let scan_cves = !updater_config.pr_enhancements.skip_cve_check;
    let dry_run = updater_config.dry_run;
    // Updates run on their own: poll cycles only hand them over.
    let queue = UpdateQueue::spawn(db.clone(), updater_config, session_config, stop.clone());
    let mut cycles = CycleTokens::default();

    loop {
        // Each repo is re-indexed when its own index expires (a restart may
        // have reused some indexes and rebuilt others).
        let wake = next_index
            .values()
            .min()
            .copied()
            .unwrap_or_else(|| tokio::time::Instant::now() + index_refresh_interval);
        tokio::select! {
            _ = poll_ticker.tick() => {
                // The head watcher may have re-indexed since the last cycle.
                sources = load_sources(&db, Some(sources)).await;
                // Failed repos may have been fixed; an update may have found
                // a push refused since the last check.
                tokio::select! {
                    () = refresh_preflight(&db, &preflight_targets, PREFLIGHT_MAX_AGE) => {},
                    () = stopped(&mut stop) => {},
                }
                run_poll_cycle(
                    &sources,
                    poll_interval,
                    source_poller(&db, &repos),
                    &repos,
                    &db,
                    &queue.handle(),
                    cycles.next(),
                    dry_run,
                    gate_preflight,
                    &mut dry_run_reported,
                    &stop,
                )
                .await;
                // Known vulnerabilities of packages whose version changed, or
                // whose last scan is older than a day (cheap when none is due).
                if scan_cves && !*stop.borrow() {
                    tokio::select! {
                        () = scan_vulnerabilities(&db) => {},
                        () = stopped(&mut stop) => {},
                    }
                }
            },
            () = tokio::time::sleep_until(wake) => {
                let due: Vec<&ResolvedRepo> = repos
                    .iter()
                    .filter(|r| next_index.get(&r.name).is_none_or(|&at| at <= wake + INDEX_SLACK))
                    .collect();
                info!(
                    "Refreshing {} of {} repositories and their upstream indexes...",
                    due.len(),
                    repos.len()
                );
                tokio::select! {
                    remaining = refresh_repos(&due, &db, None, index_refresh_interval) => {
                        next_index.extend(index_deadlines(remaining));
                    },
                    () = stopped(&mut stop) => {},
                }
            },
            () = stopped(&mut stop) => {},
        }
        if *stop.borrow() {
            break;
        }
    }

    for task in [head_watcher, webhook_server, pr_checker]
        .into_iter()
        .flatten()
    {
        task.abort();
    }
    // The stop signal cancels the queue's updates and closes its session.
    queue.close().await;
    info!("Watch service stopped");
    Ok(())
}

/// Run the pre-flight checks of `targets` that are due: never checked,
/// failed, or older than `max_age`.
async fn refresh_preflight(
    db: &Database,
    targets: &[crate::commands::preflight::PreflightTarget],
    max_age: Duration,
) {
    let now = Utc::now();
    for target in targets {
        let last = db.repo_preflight(&target.name).await.unwrap_or_else(|e| {
            warn!(
                "[{}] Failed to read pre-flight check: {:#}",
                target.label(),
                e
            );
            None
        });
        if preflight_due(last.as_ref(), now, max_age) {
            crate::commands::preflight::check_and_record(db, target).await;
        }
    }
}

/// Whether a repo's pre-flight check should run again.
fn preflight_due(
    last: Option<&crate::database::RepoPreflight>,
    now: DateTime<Utc>,
    max_age: Duration,
) -> bool {
    let Some(last) = last else { return true };
    if last.status == crate::database::PreflightStatus::Failed {
        return true;
    }
    last.checked_at
        .is_none_or(|at| (now - at).to_std().is_ok_and(|age| age >= max_age))
}

/// Hands out [`CycleRef::token`]s.
#[derive(Default)]
struct CycleTokens(u64);

impl CycleTokens {
    fn next(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}

/// Refresh known vulnerabilities after a poll cycle (`--skip-cve` disables it).
async fn scan_vulnerabilities(db: &Database) {
    let options = crate::cve::scan::ScanOptions::default();
    if let Err(e) = crate::cve::scan::scan_due(db.pool(), &options).await {
        warn!("CVE scan failed: {:#}", e);
    }
    // Failures recorded before the scan found what they would fix.
    match db.apply_security_backoff(None).await {
        Ok(0) => {},
        Ok(n) => info!("Shortened the failure backoff of {} security fix(es)", n),
        Err(e) => warn!("Failed to apply the security backoff: {:#}", e),
    }
}

/// When each repo's index is due next.
fn index_deadlines(
    remaining: Vec<(String, Duration)>,
) -> impl Iterator<Item = (String, tokio::time::Instant)> {
    let now = tokio::time::Instant::now();
    remaining
        .into_iter()
        .map(move |(name, d)| (name, now + d.max(MIN_INTERVAL)))
}

/// Load the source list, keeping `previous` if the database read fails.
/// The count is logged when it changes.
async fn load_sources(
    db: &Database,
    previous: Option<Vec<UpstreamIndexEntry>>,
) -> Vec<UpstreamIndexEntry> {
    match db.get_all_upstream_sources().await {
        Ok(sources) => {
            if previous.as_ref().is_some_and(|p| p.len() == sources.len()) {
                debug!("Watching {} unique upstream sources", sources.len());
            } else if sources.is_empty() {
                warn!(
                    "Watching 0 upstream sources: no package could be indexed. Check the index \
                     log lines above (entry point, select expression, iets eval-jobs errors)."
                );
            } else {
                info!("Watching {} unique upstream sources", sources.len());
            }
            sources
        },
        Err(e) => {
            warn!("Failed to load upstream sources: {:#}", e);
            previous.unwrap_or_default()
        },
    }
}

/// Sync and re-index `repos` (sequentially: each index build already runs
/// iets eval-jobs with many workers).
///
/// With `reuse_within`, a repo whose last index is still reusable
/// ([`index_reuse_remaining`]) is synced but not re-indexed. Returns how long
/// until each repo is due again: the reused index's remaining time, or
/// `interval` for a repo indexed now.
async fn refresh_repos(
    repos: &[&ResolvedRepo],
    db: &Database,
    reuse_within: Option<Duration>,
    interval: Duration,
) -> Vec<(String, Duration)> {
    let mut next = Vec::with_capacity(repos.len());
    for &repo in repos {
        let lock = crate::git::checkout_lock(&repo.repo_dir);
        let _checkout = lock.lock().await;
        sync::sync_repo_locked(repo, db).await;
        let head = sync::local_head(&repo.repo_dir).await;
        let config = index_config(repo);
        if let Some(reuse) = reuse_within {
            let state = db
                .repo_index_state(&repo.name)
                .await
                .map_err(|e| warn!("[{}] Failed to read index state: {:#}", repo.label(), e))
                .ok()
                .flatten();
            if let Some(remaining) =
                index_reuse_remaining(state.as_ref(), &config, head.as_deref(), Utc::now(), reuse)
            {
                info!(
                    "[{}] Reusing the upstream index from {} ago (re-index in {})",
                    repo.label(),
                    humantime(reuse.saturating_sub(remaining)),
                    humantime(remaining)
                );
                next.push((repo.name.clone(), remaining));
                continue;
            }
        }
        index_repo_locked(repo, db, config, head).await;
        next.push((repo.name.clone(), interval));
    }
    next
}

/// How much longer a repo's last index can be reused, or `None` when the
/// repo must be indexed now: the last build failed, was interrupted, indexed
/// nothing, was built from another binary, configuration or commit than
/// `head`, or is older than `interval`.
fn index_reuse_remaining(
    state: Option<&RepoIndexState>,
    config: &str,
    head: Option<&str>,
    now: DateTime<Utc>,
    interval: Duration,
) -> Option<Duration> {
    let state = state?;
    if state.status.as_deref() != Some("ok")
        || state.indexed_count <= 0
        || state.config.as_deref() != Some(config)
        || refresh::head_moved(head, state.indexed_commit.as_deref())
    {
        return None;
    }
    let age = (now - state.last_indexed_at?).to_std().ok()?;
    interval.checked_sub(age).filter(|r| !r.is_zero())
}

/// Whether a source should be polled in this cycle. A source is due half a
/// poll interval before its next scheduled poll, so a source polled late in
/// the previous cycle is not skipped until the one after.
///
/// Sources that were not found are rechecked every [`NOT_FOUND_RECHECK`].
/// Sources whose polls keep failing back off: the wait doubles with each
/// consecutive failure after the first, up to [`MAX_FAILURE_BACKOFF`].
fn source_due(
    state: Option<&SourcePollState>,
    now: DateTime<Utc>,
    poll_interval: Duration,
) -> bool {
    let Some(last) = state.and_then(|s| s.last_polled_at) else {
        return true;
    };
    let interval = match state {
        Some(s) if s.health == SourceHealth::NotFound => NOT_FOUND_RECHECK.max(poll_interval),
        Some(s) if s.health == SourceHealth::Error => {
            failure_backoff(poll_interval, s.consecutive_failures)
        },
        _ => poll_interval,
    };
    // A last poll in the future (clock change) counts as just polled.
    let elapsed = (now - last).to_std().unwrap_or_default();
    elapsed + poll_interval / 2 >= interval
}

/// `poll_interval * 2^(failures - 1)`, capped at [`MAX_FAILURE_BACKOFF`]
/// (never below `poll_interval`).
fn failure_backoff(poll_interval: Duration, consecutive_failures: i64) -> Duration {
    let doublings = u32::try_from(consecutive_failures.saturating_sub(1).clamp(0, 16)).unwrap_or(0);
    poll_interval
        .saturating_mul(1 << doublings)
        .min(MAX_FAILURE_BACKOFF)
        .max(poll_interval)
}

fn humantime(d: Duration) -> String {
    let mins = d.as_secs() / 60;
    if mins >= 60 {
        format!("{}h{:02}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    }
}

// ── Poll cycle ────────────────────────────────────────────────────────

/// What a poll does with one package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    /// First observation: the baseline was recorded, nothing dispatched.
    Baseline,
    /// No newer compatible release.
    UpToDate,
    /// Newer than the package, but not newer than the baseline: part of the
    /// pre-existing backlog (left to `ekapkgs-update run`).
    Backlog,
    /// This version was already proposed.
    AlreadyProposed,
    /// This version failed, or built without being proposed (no PR
    /// configuration, PR declined), recently; waiting for the backoff to
    /// expire.
    Backoff,
    /// Another attr path with the same source, current and target version
    /// (typically an alias) is handled instead.
    Duplicate,
    Dispatch,
}

/// Decide whether to dispatch an update for one package. `prev` is the
/// package's `updates` record *before* this observation.
fn dispatch_decision(
    current: &str,
    latest: &str,
    prev: Option<&UpdateRecord>,
    now: DateTime<Utc>,
) -> Decision {
    let Some(prev) = prev else {
        return Decision::Baseline;
    };
    let Some(baseline) = prev.baseline_version.as_deref() else {
        return Decision::Baseline;
    };
    if current == latest || !is_newer(latest, current) {
        return Decision::UpToDate;
    }
    if !is_newer(latest, baseline) {
        return Decision::Backlog;
    }
    if prev.proposed_version.as_deref() == Some(latest) {
        return Decision::AlreadyProposed;
    }
    let held_back = prev.failed_version.as_deref() == Some(latest)
        || prev.skipped_version.as_deref() == Some(latest);
    if held_back && prev.in_backoff(now) {
        return Decision::Backoff;
    }
    Decision::Dispatch
}

fn is_newer(candidate: &str, than: &str) -> bool {
    compare_version_components(candidate, than) == std::cmp::Ordering::Greater
}

/// One package's observation in a poll cycle.
#[derive(Debug)]
struct Observation {
    entry: UpstreamIndexEntry,
    current: String,
    latest: String,
    decision: Decision,
}

/// Collapse aliases: among packages in the same repo with the same `pname`,
/// current and target version (one source), only the shortest attr path is
/// dispatched, and none if any of them was already proposed or is backing
/// off for that version. Separate packages built from one source (a
/// monorepo's `foo` and `foo-cli`, both at its version) have different
/// pnames and are updated separately, like `run`'s (pname, version) dedup.
fn resolve_siblings(observations: &mut [Observation]) {
    type Key = (String, Option<String>, String, String);
    let mut groups: HashMap<Key, Vec<usize>> = HashMap::new();
    for (i, o) in observations.iter().enumerate() {
        if matches!(
            o.decision,
            Decision::Dispatch | Decision::AlreadyProposed | Decision::Backoff
        ) {
            groups
                .entry((
                    o.entry.repo_name.clone(),
                    o.entry.pname.clone(),
                    o.current.clone(),
                    o.latest.clone(),
                ))
                .or_default()
                .push(i);
        }
    }
    for members in groups.values() {
        let handled = members.iter().any(|&i| {
            matches!(
                observations[i].decision,
                Decision::AlreadyProposed | Decision::Backoff
            )
        });
        let chosen = if handled {
            None
        } else {
            members
                .iter()
                .copied()
                .filter(|&i| observations[i].decision == Decision::Dispatch)
                .min_by(|&a, &b| {
                    let (a, b) = (
                        &observations[a].entry.attr_path,
                        &observations[b].entry.attr_path,
                    );
                    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
                })
        };
        for &i in members {
            if observations[i].decision == Decision::Dispatch && Some(i) != chosen {
                observations[i].decision = Decision::Duplicate;
            }
        }
    }
}

/// Newest stable release of a source, ignoring per-package strategies.
fn newest_stable(releases: &[Release]) -> Option<&Release> {
    releases
        .iter()
        .filter(|r| !r.is_prerelease)
        .max_by(|a, b| compare_version_components(&a.version(), &b.version()))
}

/// Best release for one package (its strategy / regex / prerelease
/// settings). `current` when nothing newer is compatible.
fn best_for_package(releases: &[Release], entry: &UpstreamIndexEntry, current: &str) -> String {
    update_version_for_entry(entry, releases).unwrap_or_else(|| current.to_owned())
}

/// Result of polling one source.
#[derive(Debug, Default)]
struct SourceOutcome {
    failed: bool,
    /// Not polled: it needed the API, which is rate limited this cycle.
    skipped: bool,
    new_release: bool,
    observations: Vec<Observation>,
}

/// Why packages whose source polled fine but listed nothing are not observed.
const NO_RELEASES: &str = "upstream lists no releases or tags";
/// Why packages of a source that cannot be reconstructed are not observed.
const NOT_POLLABLE: &str = "cannot poll this upstream source";

/// Record every configured package tracking a source as `upstream_error`
/// when the source could not be observed (poll failed, no releases, or not
/// pollable). Without this a newly indexed package stays `pending` forever.
async fn record_unobserved(db: &Database, entries: &[UpstreamIndexEntry], error: &str) {
    for entry in entries {
        let Some(current) = entry.current_version.as_deref().filter(|v| !v.is_empty()) else {
            continue;
        };
        if let Err(e) = db
            .record_upstream_error(&entry.repo_name, &entry.attr_path, current, error)
            .await
        {
            warn!(
                "{}: failed to record upstream error: {:#}",
                entry.attr_path, e
            );
        }
    }
}

/// Record a failed poll of a source (its health and failure count, which
/// drive [`source_due`]'s backoff) and the packages tracking it.
async fn record_poll_failure(
    db: &Database,
    source_row: &UpstreamIndexEntry,
    entries: &[UpstreamIndexEntry],
    message: &str,
    health: SourceHealth,
) {
    let (kind, key, instance) = (
        source_row.upstream_type.as_str(),
        source_row.upstream_key.as_str(),
        source_row.instance.as_deref(),
    );
    if let Err(e) = db
        .record_source_poll(
            kind,
            key,
            instance,
            &SourcePoll::Failure {
                error: message,
                health,
            },
        )
        .await
    {
        warn!("{}/{}: failed to record poll failure: {:#}", kind, key, e);
    }
    record_unobserved(db, entries, message).await;
}

/// Poll one source and record observations for every package tracking it.
async fn poll_one_source(
    db: &Database,
    source_row: &UpstreamIndexEntry,
    configured: &HashSet<String>,
    gate: &ApiGate,
    now: DateTime<Utc>,
) -> SourceOutcome {
    let (kind, key, instance) = (
        source_row.upstream_type.as_str(),
        source_row.upstream_key.as_str(),
        source_row.instance.as_deref(),
    );
    let mut outcome = SourceOutcome::default();

    let entries: Vec<UpstreamIndexEntry> =
        match db.get_attr_paths_for_source(kind, key, instance).await {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| configured.contains(&e.repo_name))
                .collect(),
            Err(e) => {
                warn!("{}/{}: failed to load packages: {:#}", kind, key, e);
                return outcome;
            },
        };

    let Some(source) = upstream_source_from_index(kind, key, instance) else {
        debug!("{}/{}: cannot reconstruct upstream source", kind, key);
        // Recorded as a failed poll so the source backs off like any other
        // (instead of being due, and opening a cycle, on every tick).
        outcome.failed = true;
        record_poll_failure(db, source_row, &entries, NOT_POLLABLE, SourceHealth::Error).await;
        return outcome;
    };

    let polled = poll_source(&source, |r| releases_usable(&entries, r), gate).await;
    let PolledSource {
        mut releases,
        moved_to,
        from_feed,
        listed_at,
    } = match polled {
        Ok(polled) => polled,
        Err(e) if e.downcast_ref::<ApiSkipped>().is_some() => {
            debug!("{}/{}: {}", kind, key, e);
            outcome.skipped = true;
            return outcome;
        },
        Err(e) => {
            let message = format!("{e:#}");
            debug!("{}/{}: poll failed: {}", kind, key, message);
            outcome.failed = true;
            record_poll_failure(db, source_row, &entries, &message, failure_health(&e)).await;
            return outcome;
        },
    };

    if !releases.is_empty() {
        // What the platform says about the feed releases about to be
        // dispatched (checked per dispatch candidate only).
        let mut checks = FeedChecks {
            from_feed,
            listed_at,
            ..FeedChecks::default()
        };
        for entry in &entries {
            match observe(db, &source, entry, &mut releases, &mut checks, gate, now).await {
                Ok(Some(observation)) => outcome.observations.push(observation),
                Ok(None) => {},
                Err(deferred) => {
                    // Like an API-skipped source: nothing dispatched or
                    // recorded for the source, so it stays due.
                    debug!("{}/{}: {}, poll deferred", kind, key, deferred);
                    outcome.observations.clear();
                    outcome.skipped = true;
                    return outcome;
                },
            }
        }
        resolve_siblings(&mut outcome.observations);
    }

    // After the prerelease checks, so a flagged release is not recorded as
    // the source's latest.
    let newest = newest_stable(&releases);
    let newest_version = newest.map(Release::version);
    match db
        .record_source_poll(
            kind,
            key,
            instance,
            &SourcePoll::Success {
                latest_version: newest_version.as_deref(),
                latest_tag: newest.map(|r| r.tag_name.as_str()),
                release_count: releases.len(),
                moved_to: moved_to.as_deref(),
            },
        )
        .await
    {
        Ok(changed) => outcome.new_release = changed,
        Err(e) => warn!("{}/{}: failed to record poll: {:#}", kind, key, e),
    }
    if releases.is_empty() {
        record_unobserved(db, &entries, NO_RELEASES).await;
    }
    outcome
}

/// A dispatch candidate of a feed could not be dispatched yet: its release
/// check could not run (the platform's API is rate limited, [`ApiGate`]), or
/// its GitHub release is not published yet ([`FeedVerdict::Defer`]). The
/// source is polled again later.
#[derive(Debug)]
enum ReleaseCheckDeferred {
    RateLimited,
    NotPublished(String),
}

impl std::fmt::Display for ReleaseCheckDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited => f.write_str("release check rate limited"),
            Self::NotPublished(tag) => write!(f, "release {tag} not published yet"),
        }
    }
}

/// A source's feed release checks within one poll ([`observe`]).
#[derive(Debug, Default)]
struct FeedChecks {
    /// The releases came from a feed ([`PolledSource::from_feed`]).
    from_feed: bool,
    /// When the feed listed each tag ([`PolledSource::listed_at`]).
    listed_at: HashMap<String, DateTime<Utc>>,
    /// [`lookup_feed_release`] by tag; `None` when the lookup failed.
    lookups: HashMap<String, Option<ReleaseLookup>>,
    /// [`source_publishes_releases`], once asked.
    publishes: Option<bool>,
}

impl FeedChecks {
    /// Look `tag` up once per poll ([`lookup_feed_release`]).
    async fn lookup(
        &mut self,
        source: &crate::vcs_sources::UpstreamSource,
        tag: &str,
        gate: &ApiGate,
    ) -> Result<Option<ReleaseLookup>, ReleaseCheckDeferred> {
        if let Some(&lookup) = self.lookups.get(tag) {
            return Ok(lookup);
        }
        let platform = source.api_platform();
        if gate.is_rate_limited(&platform) {
            return Err(ReleaseCheckDeferred::RateLimited);
        }
        let lookup = match lookup_feed_release(source, tag).await {
            Ok(lookup) => Some(lookup),
            Err(e) if gate.note_error(&platform, &e) => {
                return Err(ReleaseCheckDeferred::RateLimited);
            },
            Err(e) => {
                debug!("release check of {tag} failed: {e:#}");
                None
            },
        };
        self.lookups.insert(tag.to_owned(), lookup);
        Ok(lookup)
    }

    /// Whether the source publishes releases, asked once per poll
    /// ([`source_publishes_releases`]). A failed check counts as no (the
    /// tag is dispatched, as before the check existed).
    async fn publishes(
        &mut self,
        source: &crate::vcs_sources::UpstreamSource,
        gate: &ApiGate,
    ) -> Result<bool, ReleaseCheckDeferred> {
        if let Some(publishes) = self.publishes {
            return Ok(publishes);
        }
        let platform = source.api_platform();
        if gate.is_rate_limited(&platform) {
            return Err(ReleaseCheckDeferred::RateLimited);
        }
        let publishes = match source_publishes_releases(source).await {
            Ok(publishes) => publishes,
            Err(e) if gate.note_error(&platform, &e) => {
                return Err(ReleaseCheckDeferred::RateLimited);
            },
            Err(e) => {
                debug!("release listing check failed: {e:#}");
                false
            },
        };
        self.publishes = Some(publishes);
        Ok(publishes)
    }
}

/// Observe one package: pick its target, decide, record the observation.
///
/// The current version is the newer of the indexed one and the one
/// `updates` records ([`effective_current_version`]): a merged update is not
/// dispatched again before the next re-index.
///
/// Feeds carry no prerelease flags, and GitHub's list tags before their
/// release is published. When the decision is to dispatch a release from a
/// feed, the platform is asked once per tag ([`lookup_feed_release`]) for
/// GitHub sources, and for PyPI ones when the package excludes prereleases
/// (yanked); [`feed_release_verdict`] decides. A release flagged as a
/// prerelease (or yanked) is marked as one in `releases` and the target
/// picked again; a GitHub tag whose release is not published yet defers the
/// source ([`ReleaseCheckDeferred::NotPublished`]) unless the source only
/// pushes tags or the tag is older than
/// [`super::feeds::UNPUBLISHED_TAG_GRACE_HOURS`]. Only dispatch candidates
/// are checked, so polling stays one feed request per source; when a check
/// fails, the release is dispatched, except when the platform's API is rate
/// limited: then the source is deferred
/// ([`ReleaseCheckDeferred::RateLimited`]) rather than dispatching an
/// unchecked release.
async fn observe(
    db: &Database,
    source: &crate::vcs_sources::UpstreamSource,
    entry: &UpstreamIndexEntry,
    releases: &mut [Release],
    checks: &mut FeedChecks,
    gate: &ApiGate,
    now: DateTime<Utc>,
) -> Result<Option<Observation>, ReleaseCheckDeferred> {
    let Some(indexed) = entry.current_version.as_deref().filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let prev = match db
        .get_update_record(&entry.repo_name, &entry.attr_path)
        .await
    {
        Ok(prev) => prev,
        Err(e) => {
            warn!("{}: failed to read update record: {:#}", entry.attr_path, e);
            return Ok(None);
        },
    };
    let current = effective_current_version(
        indexed,
        prev.as_ref().and_then(|r| r.current_version.as_deref()),
    )
    .to_owned();
    let mut entry = entry.clone();
    entry.current_version = Some(current.clone());

    // GitHub feeds list unpublished tags: always checked. Other feeds
    // (PyPI) only lack the prerelease (yanked) flag.
    let check = checks.from_feed
        && (matches!(source, crate::vcs_sources::UpstreamSource::GitHub { .. })
            || !entry.include_prereleases);
    let (latest, decision) = loop {
        let latest = best_for_package(releases, &entry, &current);
        let decision = dispatch_decision(&current, &latest, prev.as_ref(), now);
        if decision != Decision::Dispatch || !check {
            break (latest, decision);
        }
        let Some(tag) =
            find_explicit_release(releases.to_vec(), &latest, entry.version_regex.as_deref())
                .map(|r| r.tag_name)
        else {
            break (latest, decision);
        };
        let lookup = checks.lookup(source, &tag, gate).await?;
        let listed_for = checks.listed_at.get(&tag).map(|at| now - *at);
        let include = entry.include_prereleases;
        let mut verdict = feed_release_verdict(lookup, include, listed_for, checks.publishes);
        if verdict == FeedVerdict::AskSource {
            let publishes = checks.publishes(source, gate).await?;
            verdict = feed_release_verdict(lookup, include, listed_for, Some(publishes));
        }
        match verdict {
            FeedVerdict::Dispatch | FeedVerdict::AskSource => break (latest, decision),
            FeedVerdict::Defer => {
                info!(
                    "{}: release {} is not published yet; not dispatching it",
                    entry.attr_path, tag
                );
                return Err(ReleaseCheckDeferred::NotPublished(tag));
            },
            FeedVerdict::Prerelease => {},
        }
        info!(
            "{}: {} is flagged as a prerelease upstream; not dispatching it",
            entry.attr_path, tag
        );
        for r in releases.iter_mut().filter(|r| r.tag_name == tag) {
            r.is_prerelease = true;
        }
    };

    if let Err(e) = db
        .record_observation(&entry.repo_name, &entry.attr_path, &current, &latest)
        .await
    {
        warn!("{}: failed to record observation: {:#}", entry.attr_path, e);
        return Ok(None);
    }
    Ok(Some(Observation {
        entry,
        current,
        latest,
        decision,
    }))
}

/// The sources due for polling now ([`source_due`]); every source when the
/// poll state cannot be read.
async fn due_sources(
    db: &Database,
    sources: &[UpstreamIndexEntry],
    poll_interval: Duration,
) -> Vec<UpstreamIndexEntry> {
    let states = db.source_poll_states().await.unwrap_or_else(|e| {
        warn!(
            "Failed to read source poll state, polling every source: {:#}",
            e
        );
        HashMap::new()
    });
    let now = Utc::now();
    sources
        .iter()
        .filter(|s| {
            let key = (
                s.upstream_type.clone(),
                s.upstream_key.clone(),
                s.instance.clone().unwrap_or_default(),
            );
            source_due(states.get(&key), now, poll_interval)
        })
        .cloned()
        .collect()
}

/// Run one poll cycle over the sources that are due, recording it in
/// `watch_cycles` (no cycle when nothing is due).
async fn run_poll_cycle(
    sources: &[UpstreamIndexEntry],
    poll_interval: Duration,
    poller: Poller,
    repos: &[ResolvedRepo],
    db: &Database,
    queue: &QueueHandle,
    token: u64,
    dry_run: bool,
    gate_preflight: bool,
    dry_run_reported: &mut DryRunReported,
    stop: &Stop,
) {
    let due = due_sources(db, sources, poll_interval).await;
    if due.is_empty() {
        debug!(
            "No upstream source is due ({} polled recently)",
            sources.len()
        );
        return;
    }
    let cycle_id = db
        .start_watch_cycle(WatchCycleKind::Poll, None)
        .await
        .map_err(|e| warn!("Failed to record poll cycle: {:#}", e))
        .ok();
    let started = Instant::now();
    let mut stats = WatchCycleStats::default();
    let cycle = CycleRef {
        token,
        id: cycle_id,
    };
    let result = poll_cycle(
        &due,
        sources.len(),
        poller,
        repos,
        db,
        queue,
        cycle,
        dry_run,
        gate_preflight,
        dry_run_reported,
        &mut stats,
        stop.clone(),
    )
    .await;
    let error = result.err().map(|e| format!("{e:#}"));

    if let Some(e) = &error {
        warn!("Poll cycle failed: {}", e);
    } else if stats.dispatched > 0 || stats.bootstrap {
        info!(
            "Poll cycle complete in {:.0?}: {} sources ({} failed), {} packages observed, \
             {} new releases, {} dispatched{}",
            started.elapsed(),
            stats.sources_polled,
            stats.sources_failed,
            stats.packages_observed,
            stats.new_releases,
            stats.dispatched,
            if stats.bootstrap {
                "; baselines recorded"
            } else {
                ""
            }
        );
    } else {
        debug!(
            "Poll cycle complete: {} sources, nothing to dispatch",
            stats.sources_polled
        );
    }

    if let Some(id) = cycle_id {
        if let Err(e) = db.finish_watch_cycle(id, &stats, error.as_deref()).await {
            warn!("Failed to finish poll cycle: {:#}", e);
        }
    }
    if let Err(e) = db.prune_watch_cycles(CYCLE_RETENTION_DAYS).await {
        debug!("Failed to prune watch cycles: {:#}", e);
    }
}

async fn poll_cycle(
    due: &[UpstreamIndexEntry],
    total: usize,
    poller: Poller,
    repos: &[ResolvedRepo],
    db: &Database,
    queue: &QueueHandle,
    cycle: CycleRef,
    dry_run: bool,
    gate_preflight: bool,
    dry_run_reported: &mut DryRunReported,
    stats: &mut WatchCycleStats,
    mut stop: Stop,
) -> anyhow::Result<()> {
    info!(
        "Polling {} of {} upstream sources for new releases ({} polled recently)...",
        due.len(),
        total,
        total - due.len()
    );
    let semaphore = Arc::new(Semaphore::new(POLL_CONCURRENCY));

    let mut tasks = JoinSet::new();
    for source_row in due {
        let poll = poller(source_row.clone());
        let semaphore = Arc::clone(&semaphore);
        tasks.spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return SourceOutcome::default();
            };
            poll.await
        });
    }

    // Updates are queued as soon as a polled source yields one, so building
    // overlaps with the rest of the sweep instead of waiting for it. Members
    // of update groups are held until the sweep is done and then dispatched
    // per group (with the group's other outdated members).
    let mut dispatcher = Dispatcher::new(repos, db, queue, cycle, dry_run, dry_run_reported);
    // Dry runs push nothing, so they are not held back.
    dispatcher.gate_preflight = gate_preflight && !dry_run;
    let mut packages_observed = 0;
    let mut backoff = 0;
    let mut observed_repos: HashSet<String> = HashSet::new();
    let mut skipped = 0;
    loop {
        // A signal wins over polls that finished at the same time: nothing
        // is dispatched after it.
        let joined = tokio::select! {
            biased;
            () = stopped(&mut stop) => {
                tasks.abort_all();
                dispatcher.cancel(stats);
                anyhow::bail!("interrupted by a shutdown signal");
            },
            joined = tasks.join_next() => match joined {
                Some(joined) => joined,
                None => break,
            },
        };
        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!("Source poll task panicked: {}", e);
                stats.sources_polled += 1;
                stats.sources_failed += 1;
                continue;
            },
        };
        if outcome.skipped {
            skipped += 1;
            continue;
        }
        stats.sources_polled += 1;
        stats.sources_failed += usize::from(outcome.failed);
        stats.new_releases += usize::from(outcome.new_release);
        packages_observed += outcome.observations.len();
        for o in &outcome.observations {
            match o.decision {
                Decision::Baseline => stats.bootstrap = true,
                Decision::Backoff => backoff += 1,
                Decision::Dispatch => dispatcher.dispatch(o).await,
                _ => {},
            }
            observed_repos.insert(o.entry.repo_name.clone());
        }
    }

    if skipped > 0 {
        info!(
            "{} sources not polled (API rate limited); they stay due",
            skipped
        );
    }
    stats.packages_observed = packages_observed;
    for repo in &observed_repos {
        if let Err(e) = db.mark_repo_bootstrapped(repo).await {
            debug!("[{}] Failed to mark bootstrapped: {:#}", repo, e);
        }
    }

    dispatcher.finish(stats, packages_observed, backoff).await
}

/// Hands a poll cycle's updates to the update queue. Requests for members of
/// update groups are held and sent as group jobs by [`Dispatcher::finish`].
struct Dispatcher<'a> {
    repos: &'a [ResolvedRepo],
    db: &'a Database,
    queue: &'a QueueHandle,
    cycle: CycleRef,
    dry_run: bool,
    dry_run_reported: &'a mut DryRunReported,
    /// Repos whose checkout was synced before their first update this cycle.
    synced: HashSet<String>,
    /// The update session the cycle's updates joined.
    session_id: Option<String>,
    dispatched: usize,
    /// Group roots (attr → root) per repo, loaded on the repo's first dispatch.
    roots: HashMap<String, BTreeMap<String, String>>,
    /// Requests for group members, per repo, dispatched after the sweep.
    held: BTreeMap<String, Vec<UpdateRequest>>,
    /// Set when the queue refused a job; nothing more is dispatched.
    error: Option<anyhow::Error>,
    /// Hold back updates of repos whose pre-flight check failed.
    gate_preflight: bool,
    /// Per repo: the pre-flight failure holding its updates back (`None`:
    /// healthy), read on the repo's first dispatch.
    preflight: HashMap<String, Option<String>>,
    /// Updates held back per repo by a failed pre-flight check.
    held_back: BTreeMap<String, usize>,
}

impl<'a> Dispatcher<'a> {
    fn new(
        repos: &'a [ResolvedRepo],
        db: &'a Database,
        queue: &'a QueueHandle,
        cycle: CycleRef,
        dry_run: bool,
        dry_run_reported: &'a mut DryRunReported,
    ) -> Self {
        Self {
            repos,
            db,
            queue,
            cycle,
            dry_run,
            dry_run_reported,
            synced: HashSet::new(),
            session_id: None,
            dispatched: 0,
            roots: HashMap::new(),
            held: BTreeMap::new(),
            error: None,
            gate_preflight: false,
            preflight: HashMap::new(),
            held_back: BTreeMap::new(),
        }
    }

    /// The pre-flight failure of `repo`, if its updates are held back.
    async fn preflight_failure(&mut self, repo: &ResolvedRepo) -> Option<String> {
        if !self.gate_preflight || repo.pr_config.is_none() {
            return None;
        }
        if !self.preflight.contains_key(&repo.name) {
            let failure = match self.db.repo_preflight(&repo.name).await {
                Ok(Some(p)) if p.status == crate::database::PreflightStatus::Failed => {
                    Some(p.error.unwrap_or_default())
                },
                Ok(_) => None,
                Err(e) => {
                    warn!(
                        "[{}] Failed to read pre-flight check: {:#}",
                        repo.label(),
                        e
                    );
                    None
                },
            };
            self.preflight.insert(repo.name.clone(), failure);
        }
        self.preflight[&repo.name].clone()
    }

    async fn dispatch(&mut self, o: &Observation) {
        if self.error.is_some() {
            return;
        }
        let Some(repo) = self.repos.iter().find(|r| r.name == o.entry.repo_name) else {
            return;
        };
        if self.dry_run
            && !self.dry_run_reported.insert((
                repo.name.clone(),
                o.entry.attr_path.clone(),
                o.latest.clone(),
            ))
        {
            return;
        }
        if self.preflight_failure(repo).await.is_some() {
            debug!(
                "[{}] {}: new release {} -> {}, held back (pre-flight check failed)",
                repo.label(),
                o.entry.attr_path,
                o.current,
                o.latest
            );
            *self.held_back.entry(repo.name.clone()).or_default() += 1;
            return;
        }
        info!(
            "[{}] {}: new release {} -> {}",
            repo.label(),
            o.entry.attr_path,
            o.current,
            o.latest
        );

        // Base the repo's update worktrees (created from `HEAD`) on the
        // current upstream branch. Updates of earlier cycles may still be
        // running: worktrees already created are not affected, and a busy
        // checkout (a branch-mode update, an index build) is left alone
        // rather than waited for. (Fast-forward only; unmanaged checkouts
        // are never touched.)
        if !self.dry_run
            && self.synced.insert(repo.name.clone())
            && sync::try_sync_repo(repo, self.db).await.is_none()
        {
            debug!(
                "[{}] Checkout is busy; not syncing it before dispatching",
                repo.label()
            );
        }

        let request = UpdateRequest {
            attr_path: o.entry.attr_path.clone(),
            drv_path: o.entry.drv_path.clone(),
            current_version: o.current.clone(),
            new_version: o.latest.clone(),
            repo_name: Some(repo.name.clone()),
            eval_entry_point: Some(repo.eval_entry_point.clone()),
            pr_config: repo.pr_config.clone(),
            fork: Some(repo.fork.clone()),
        };

        if !self.roots.contains_key(&repo.name) {
            let roots = self.db.group_roots(&repo.name).await.unwrap_or_else(|e| {
                warn!("[{}] Failed to load update groups: {:#}", repo.label(), e);
                BTreeMap::new()
            });
            self.roots.insert(repo.name.clone(), roots);
        }
        if self.roots[&repo.name].contains_key(&request.attr_path) {
            self.held
                .entry(repo.name.clone())
                .or_default()
                .push(request);
            return;
        }
        self.send(UpdateJob::Single(request)).await;
    }

    /// Queue a job (the queue starts an update session if it has none).
    async fn send(&mut self, job: UpdateJob) {
        if self.error.is_some() {
            return;
        }
        let attempts = job.attempts();
        match self.queue.submit(self.cycle, job).await {
            Submitted::Queued { session_id } => {
                self.session_id.get_or_insert(session_id);
                self.dispatched += attempts;
            },
            Submitted::Running(key) => {
                info!(
                    "{}: an update is already queued or running; not dispatching it again",
                    key
                );
            },
            Submitted::Failed(e) => {
                warn!("Update queue refused an update, not dispatching: {}", e);
                self.error = Some(anyhow::anyhow!(e));
            },
        }
    }

    /// Dispatch the held group jobs and hand the sweep's totals to the
    /// queue. The cycle does not wait for its updates.
    async fn finish(
        mut self,
        stats: &mut WatchCycleStats,
        packages_observed: usize,
        backoff: usize,
    ) -> anyhow::Result<()> {
        for (repo, requests) in std::mem::take(&mut self.held) {
            let roots = self.roots.remove(&repo).unwrap_or_default();
            for job in group_jobs(self.db, &repo, requests, &roots).await {
                self.send(job).await;
            }
        }
        for (repo, count) in &self.held_back {
            let label = if repo.is_empty() { "default" } else { repo };
            warn!(
                "[{}] {} update(s) not dispatched: the repository's pre-flight check failed ({})",
                label,
                count,
                self.preflight
                    .get(repo)
                    .cloned()
                    .flatten()
                    .unwrap_or_default()
            );
        }
        self.queue
            .cycle_done(self.cycle, packages_observed, backoff);
        stats.dispatched = self.dispatched;
        stats.session_id = self.session_id;
        self.error.map_or(Ok(()), Err)
    }

    /// Stop on a shutdown signal: nothing more is dispatched. The queue
    /// cancels the updates on the same signal.
    fn cancel(self, stats: &mut WatchCycleStats) {
        self.queue.cycle_done(self.cycle, 0, 0);
        stats.dispatched = self.dispatched;
        stats.session_id = self.session_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{SessionStatus, UpdateStatus};

    const MIN: Duration = Duration::from_secs(60);

    fn ago(now: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
        now - chrono::Duration::minutes(minutes)
    }

    #[test]
    fn source_due_cases() {
        let now = Utc::now();
        let hour = 60 * MIN;
        let polled = |minutes, health| SourcePollState {
            last_polled_at: Some(ago(now, minutes)),
            health,
            consecutive_failures: i64::from(health == SourceHealth::Error),
        };
        let failing = |minutes, failures| SourcePollState {
            consecutive_failures: failures,
            ..polled(minutes, SourceHealth::Error)
        };
        for (state, due) in [
            (None, true),
            (
                Some(SourcePollState {
                    last_polled_at: None,
                    health: SourceHealth::Ok,
                    consecutive_failures: 0,
                }),
                true,
            ),
            // Restart shortly after a poll: not due.
            (Some(polled(5, SourceHealth::Ok)), false),
            (Some(polled(29, SourceHealth::Ok)), false),
            // Polled late in the previous cycle: still due on this tick.
            (Some(polled(30, SourceHealth::Ok)), true),
            (Some(polled(61, SourceHealth::Error)), true),
            (Some(polled(61, SourceHealth::Moved)), true),
            // Not found: daily.
            (Some(polled(61, SourceHealth::NotFound)), false),
            (Some(polled(23 * 60 + 30, SourceHealth::NotFound)), true),
            // Last poll in the future (clock change).
            (Some(polled(-30, SourceHealth::Ok)), false),
            // Failing sources back off: 1h, 2h, 4h, ... up to a day.
            (Some(failing(61, 2)), false),
            (Some(failing(2 * 60, 2)), true),
            (Some(failing(3 * 60, 3)), false),
            (Some(failing(4 * 60, 3)), true),
            (Some(failing(23 * 60, 40)), false),
            (Some(failing(24 * 60, 40)), true),
        ] {
            assert_eq!(source_due(state.as_ref(), now, hour), due, "{state:?}");
        }
    }

    #[test]
    fn preflight_due_cases() {
        use crate::database::{PreflightStatus, RepoPreflight};
        let now = Utc::now();
        let hour = 60 * MIN;
        let checked = |status, minutes| RepoPreflight {
            status,
            error: None,
            checked_at: Some(ago(now, minutes)),
        };
        for (last, max_age, due) in [
            (None, hour, true),
            (Some(checked(PreflightStatus::Ok, 10)), hour, false),
            (Some(checked(PreflightStatus::Warn, 59)), hour, false),
            (Some(checked(PreflightStatus::Ok, 60)), hour, true),
            // Failed repos are re-checked before every cycle.
            (Some(checked(PreflightStatus::Failed, 1)), hour, true),
            // Startup checks everything.
            (Some(checked(PreflightStatus::Ok, 1)), Duration::ZERO, true),
            // Checked "in the future" (clock change): not due.
            (Some(checked(PreflightStatus::Ok, -5)), hour, false),
        ] {
            assert_eq!(preflight_due(last.as_ref(), now, max_age), due, "{last:?}");
        }
    }

    #[test]
    fn failure_backoff_cases() {
        let hour = 60 * MIN;
        for (failures, poll, expected) in [
            (0, hour, hour),
            (1, hour, hour),
            (2, hour, 2 * hour),
            (5, hour, 16 * hour),
            (6, hour, 24 * hour),
            (i64::MAX, hour, 24 * hour),
            // Never shorter than the poll interval.
            (3, 48 * hour, 48 * hour),
        ] {
            assert_eq!(failure_backoff(poll, failures), expected, "{failures}");
        }
    }

    #[test]
    fn index_reuse_cases() {
        let now = Utc::now();
        let day = 24 * 60 * MIN;
        let ok = |minutes, config: &str| RepoIndexState {
            status: Some("ok".to_owned()),
            last_indexed_at: Some(ago(now, minutes)),
            indexed_count: 1305,
            config: Some(config.to_owned()),
            indexed_commit: Some("abc".to_owned()),
        };
        let remaining = |state: Option<RepoIndexState>| {
            index_reuse_remaining(state.as_ref(), "cfg", Some("abc"), now, day)
                .map(|d| d.as_secs() / 60)
        };
        assert_eq!(remaining(Some(ok(60, "cfg"))), Some(23 * 60));
        assert_eq!(
            remaining(Some(RepoIndexState {
                indexed_commit: Some("old".to_owned()),
                ..ok(60, "cfg")
            })),
            None,
            "checkout moved since (e.g. a PR was merged)"
        );
        assert_eq!(
            remaining(Some(RepoIndexState {
                indexed_commit: None,
                ..ok(60, "cfg")
            })),
            None,
            "built before the commit was recorded"
        );
        // An unreadable HEAD does not force a rebuild.
        assert_eq!(
            index_reuse_remaining(Some(&ok(60, "cfg")), "cfg", None, now, day)
                .map(|d| d.as_secs() / 60),
            Some(23 * 60)
        );
        assert_eq!(remaining(None), None);
        assert_eq!(remaining(Some(ok(24 * 60, "cfg"))), None, "expired");
        assert_eq!(remaining(Some(ok(60, "other"))), None, "config changed");
        assert_eq!(
            remaining(Some(RepoIndexState {
                config: None,
                ..ok(60, "cfg")
            })),
            None,
            "built before the fingerprint was recorded"
        );
        assert_eq!(
            remaining(Some(RepoIndexState {
                indexed_count: 0,
                ..ok(60, "cfg")
            })),
            None,
            "indexed nothing"
        );
        for status in [None, Some("error"), Some("indexing")] {
            assert_eq!(
                remaining(Some(RepoIndexState {
                    status: status.map(str::to_owned),
                    ..ok(60, "cfg")
                })),
                None,
                "{status:?}"
            );
        }
        assert_eq!(
            remaining(Some(RepoIndexState {
                last_indexed_at: None,
                ..ok(60, "cfg")
            })),
            None
        );
    }

    fn record(baseline: Option<&str>) -> UpdateRecord {
        UpdateRecord {
            status: UpdateStatus::Pending,
            current_version: Some("1.0".into()),
            latest_upstream_version: None,
            proposed_version: None,
            baseline_version: baseline.map(str::to_owned),
            failed_version: None,
            failure_count: 0,
            last_error: None,
            last_checked: None,
            last_attempted: None,
            next_attempt: None,
            skipped_version: None,
        }
    }

    #[test]
    fn decisions() {
        let now = Utc::now();
        let future = now + chrono::Duration::days(1);
        let past = now - chrono::Duration::days(1);

        let proposed = UpdateRecord {
            proposed_version: Some("1.3".into()),
            ..record(Some("1.1"))
        };
        let failed_backoff = UpdateRecord {
            failed_version: Some("1.3".into()),
            next_attempt: Some(future),
            ..record(Some("1.1"))
        };
        let failed_expired = UpdateRecord {
            failed_version: Some("1.3".into()),
            next_attempt: Some(past),
            ..record(Some("1.1"))
        };
        let failed_other = UpdateRecord {
            failed_version: Some("1.2".into()),
            next_attempt: Some(future),
            ..record(Some("1.1"))
        };
        let skipped = UpdateRecord {
            skipped_version: Some("1.3".into()),
            next_attempt: Some(future),
            ..record(Some("1.1"))
        };
        let skipped_expired = UpdateRecord {
            skipped_version: Some("1.3".into()),
            next_attempt: Some(past),
            ..record(Some("1.1"))
        };
        let skipped_older = UpdateRecord {
            skipped_version: Some("1.2".into()),
            next_attempt: Some(future),
            ..record(Some("1.1"))
        };

        let cases: Vec<(&str, &str, Option<UpdateRecord>, Decision)> = vec![
            ("1.0", "1.3", None, Decision::Baseline),
            // Registered by the indexer but never observed.
            ("1.0", "1.3", Some(record(None)), Decision::Baseline),
            ("1.0", "1.0", Some(record(Some("1.0"))), Decision::UpToDate),
            ("1.2", "1.1", Some(record(Some("1.1"))), Decision::UpToDate),
            // Backlog: newer than current but already known at bootstrap.
            ("1.0", "1.1", Some(record(Some("1.1"))), Decision::Backlog),
            ("1.0", "1.3", Some(record(Some("1.1"))), Decision::Dispatch),
            ("1.0", "1.3", Some(proposed), Decision::AlreadyProposed),
            ("1.0", "1.3", Some(failed_backoff), Decision::Backoff),
            ("1.0", "1.3", Some(failed_expired), Decision::Dispatch),
            // A failure of an older target doesn't block a new release.
            ("1.0", "1.3", Some(failed_other), Decision::Dispatch),
            // Built but not proposed: held back, unless a newer release
            // came out or the backoff expired.
            ("1.0", "1.3", Some(skipped), Decision::Backoff),
            ("1.0", "1.3", Some(skipped_expired), Decision::Dispatch),
            ("1.0", "1.3", Some(skipped_older), Decision::Dispatch),
        ];
        for (current, latest, prev, expected) in cases {
            assert_eq!(
                dispatch_decision(current, latest, prev.as_ref(), now),
                expected,
                "{current} -> {latest} with {prev:?}"
            );
        }
    }

    fn obs(repo: &str, attr: &str, current: &str, latest: &str, decision: Decision) -> Observation {
        let pname = attr.rsplit('.').next().map(|p| {
            p.trim_end_matches("-alias")
                .trim_end_matches("_0_9")
                .to_owned()
        });
        Observation {
            entry: UpstreamIndexEntry {
                repo_name: repo.into(),
                attr_path: attr.into(),
                upstream_type: "github".into(),
                upstream_key: "o/r".into(),
                instance: None,
                current_version: Some(current.into()),
                src_url: None,
                drv_path: None,
                pname,
                semver_strategy: None,
                version_regex: None,
                include_prereleases: false,
                allowed_suffixes: Vec::new(),
            },
            current: current.into(),
            latest: latest.into(),
            decision,
        }
    }

    #[test]
    fn siblings_collapse_to_shortest_attr() {
        use Decision::{AlreadyProposed, Dispatch, Duplicate, UpToDate};
        let mut observations = vec![
            obs("", "python312Packages.foo", "1.0", "1.1", Dispatch),
            obs("", "foo", "1.0", "1.1", Dispatch),
            obs("", "python3Packages.foo", "1.0", "1.1", Dispatch),
            // Other repo: independent.
            obs("other", "foo", "1.0", "1.1", Dispatch),
            // Different current version (another variant): independent.
            obs("", "foo_0_9", "0.9", "0.9.5", Dispatch),
            // Already proposed via a sibling: nothing new is dispatched.
            obs("", "bar", "2.0", "2.1", AlreadyProposed),
            obs("", "bar-alias", "2.0", "2.1", Dispatch),
            obs("", "baz", "1.0", "1.0", UpToDate),
            // One source, same versions, but another package (a monorepo's
            // second crate): independent.
            obs("", "foo-cli", "1.0", "1.1", Dispatch),
        ];
        resolve_siblings(&mut observations);
        let decisions: Vec<(&str, &str, Decision)> = observations
            .iter()
            .map(|o| {
                (
                    o.entry.repo_name.as_str(),
                    o.entry.attr_path.as_str(),
                    o.decision,
                )
            })
            .collect();
        assert_eq!(
            decisions,
            vec![
                ("", "python312Packages.foo", Duplicate),
                ("", "foo", Dispatch),
                ("", "python3Packages.foo", Duplicate),
                ("other", "foo", Dispatch),
                ("", "foo_0_9", Dispatch),
                ("", "bar", AlreadyProposed),
                ("", "bar-alias", Duplicate),
                ("", "baz", UpToDate),
                ("", "foo-cli", Dispatch),
            ]
        );
    }

    #[test]
    fn package_strategy_is_respected() {
        let releases: Vec<Release> = ["v2.0.0", "v1.5.0", "v1.4.2", "v1.4.1-rc1"]
            .iter()
            .map(|t| Release {
                tag_name: (*t).to_owned(),
                is_prerelease: false,
            })
            .collect();
        let mut entry = obs("", "foo", "1.4.0", "", Decision::Dispatch).entry;

        assert_eq!(
            newest_stable(&releases).map(|r| r.version().into_owned()),
            Some("2.0.0".to_owned())
        );
        assert_eq!(best_for_package(&releases, &entry, "1.4.0"), "2.0.0");
        entry.semver_strategy = Some("minor".into());
        assert_eq!(best_for_package(&releases, &entry, "1.4.0"), "1.5.0");
        entry.semver_strategy = Some("patch".into());
        assert_eq!(best_for_package(&releases, &entry, "1.4.0"), "1.4.2");
        // Nothing newer compatible: stays at current.
        assert_eq!(best_for_package(&releases, &entry, "1.4.2"), "1.4.2");
    }

    // ── Shutdown during a poll cycle ──────────────────────────────

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    /// `reset-failures --skipped` releases a skipped version: watch backs it
    /// off before the reset and dispatches it after, although the row keeps
    /// `skipped_version` as history.
    #[tokio::test]
    async fn reset_skipped_update_is_dispatched_again() {
        use crate::database::{FailureResetFilter, ResetScope};

        let db = setup_db().await;
        // Bootstrap: the first observation records the baseline.
        db.record_observation("r", "curl", "8.9", "8.9")
            .await
            .unwrap();
        db.record_skipped_update("r", "curl", "8.10", "built 8.10, PR declined", None)
            .await
            .unwrap();
        let decide = |prev: &UpdateRecord| dispatch_decision("8.9", "8.10", Some(prev), Utc::now());

        let prev = db.get_update_record("r", "curl").await.unwrap().unwrap();
        assert_eq!(decide(&prev), Decision::Backoff);

        // The default scope (failed rows only) leaves the skip alone.
        let failed_only = FailureResetFilter {
            attr_paths: vec!["curl".into()],
            ..FailureResetFilter::default()
        };
        assert!(
            db.reset_failures(&failed_only, false)
                .await
                .unwrap()
                .is_empty()
        );

        let skipped = FailureResetFilter {
            scope: ResetScope::Skipped,
            ..failed_only
        };
        let rows = db.reset_failures(&skipped, false).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_skipped());

        let prev = db.get_update_record("r", "curl").await.unwrap().unwrap();
        assert_eq!(prev.skipped_version.as_deref(), Some("8.10"));
        assert_eq!(decide(&prev), Decision::Dispatch);
        assert!(db.should_check_update("r", "curl").await.unwrap());
    }

    fn test_repo() -> ResolvedRepo {
        ResolvedRepo {
            name: "r".into(),
            enumerate_entry_point: "/nonexistent/default.nix".into(),
            select: None,
            eval_entry_point: "/nonexistent/default.nix".into(),
            repo_dir: std::path::PathBuf::from("/nonexistent"),
            pr_config: None,
            fork: "origin".into(),
            upstream_url: None,
            managed: false,
        }
    }

    /// Dry run: dispatched updates are reported without nix or git.
    fn dry_run_config() -> UpdaterServiceConfig {
        UpdaterServiceConfig {
            session_id: String::new(),
            eval_entry_point: Arc::from("/nonexistent/default.nix"),
            pr_config: None,
            fork: Arc::from("origin"),
            run_passthru_tests: false,
            dry_run: true,
            concurrency: 1,
            pr_enhancements: crate::commands::pr_enhancements::PrEnhancementsConfig::default(),
            interactive: false,
            preserve_failures: false,
            commit_strategy: crate::cli::CommitStrategy::Worktrees,
            claude_fix: false,
            claude_fix_max_turns: 0,
            claude_fix_timeout: 0,
            pending_undo: crate::commands::run::PendingUndo::default(),
            executor: None,
        }
    }

    /// One source per attr (`o/<attr>`), never polled before (all due).
    fn sources(attrs: &[&str]) -> Vec<UpstreamIndexEntry> {
        attrs
            .iter()
            .map(|attr| UpstreamIndexEntry {
                upstream_key: format!("o/{attr}"),
                ..obs("r", attr, "1.0", "1.1", Decision::Dispatch).entry
            })
            .collect()
    }

    /// A poller whose sources all yield a new release to dispatch; `late`
    /// only answers once the shutdown signal arrived.
    fn dispatching_poller(stop: &Stop, late: &'static str) -> Poller {
        let stop = stop.clone();
        Arc::new(move |row: UpstreamIndexEntry| {
            let mut stop = stop.clone();
            Box::pin(async move {
                if row.attr_path == late {
                    stopped(&mut stop).await;
                }
                SourceOutcome {
                    observations: vec![Observation {
                        entry: row,
                        current: "1.0".into(),
                        latest: "1.1".into(),
                        decision: Decision::Dispatch,
                    }],
                    ..SourceOutcome::default()
                }
            })
        })
    }

    #[derive(Debug, sqlx::FromRow)]
    struct CycleRow {
        status: String,
        error: Option<String>,
        dispatched: i64,
        updated: i64,
        failed: i64,
        session_id: Option<String>,
    }

    async fn cycles(db: &Database) -> Vec<CycleRow> {
        sqlx::query_as(
            "SELECT status, error, dispatched, updated, failed, session_id FROM watch_cycles \
             ORDER BY id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    async fn only_cycle(db: &Database) -> CycleRow {
        let mut rows = cycles(db).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows.remove(0)
    }

    /// Sessions' `(packages_attempted, packages_skipped)`.
    async fn session_counts(db: &Database) -> Vec<(i64, i64)> {
        sqlx::query_as("SELECT packages_attempted, packages_skipped FROM update_sessions")
            .fetch_all(db.pool())
            .await
            .unwrap()
    }

    /// One poll cycle over `due` against the test repo.
    async fn poll(
        db: &Database,
        queue: &UpdateQueue,
        token: u64,
        due: &[UpstreamIndexEntry],
        poller: Poller,
        dry_run: bool,
        reported: &mut DryRunReported,
        stop: &Stop,
    ) {
        run_poll_cycle(
            due,
            MIN,
            poller,
            &[test_repo()],
            db,
            &queue.handle(),
            token,
            dry_run,
            true,
            reported,
            stop,
        )
        .await;
    }

    #[tokio::test]
    async fn shutdown_during_poll_cancels_session_and_stops_dispatch() {
        let db = setup_db().await;
        let (stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(
            db.clone(),
            dry_run_config(),
            serde_json::json!({}),
            stop.clone(),
        );
        let mut reported = DryRunReported::new();
        let due = sources(&["early", "late"]);

        let cycle = poll(
            &db,
            &queue,
            1,
            &due,
            dispatching_poller(&stop, "late"),
            true,
            &mut reported,
            &stop,
        );
        // Signal once the first update has been dispatched and reported.
        let signal = async {
            let wait = async {
                while session_counts(&db).await != [(1, 1)] {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("first update dispatched");
            stop_tx.send(true).unwrap();
        };
        tokio::join!(cycle, signal);
        queue.close().await;

        // The source answering after the signal was not dispatched.
        assert_eq!(
            reported,
            DryRunReported::from([("r".into(), "early".into(), "1.1".into())])
        );
        let row = only_cycle(&db).await;
        assert_eq!(row.status, "failed");
        assert!(
            row.error
                .as_deref()
                .is_some_and(|e| e.contains("interrupted by a shutdown signal")),
            "{row:?}"
        );
        assert_eq!(row.dispatched, 1);
        let session_id = row.session_id.expect("cycle links its session");
        let session = db.get_session(&session_id).await.unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Cancelled);
        assert!(session.completed_at.is_some());
        // Counters of the work done before the signal are kept.
        assert_eq!(session_counts(&db).await, [(1, 1)]);
    }

    #[tokio::test]
    async fn shutdown_before_any_dispatch_opens_no_session() {
        let db = setup_db().await;
        let (stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(
            db.clone(),
            dry_run_config(),
            serde_json::json!({}),
            stop.clone(),
        );
        let mut reported = DryRunReported::new();
        stop_tx.send(true).unwrap();

        let due = sources(&["a", "b"]);
        poll(
            &db,
            &queue,
            1,
            &due,
            dispatching_poller(&stop, ""),
            true,
            &mut reported,
            &stop,
        )
        .await;
        queue.close().await;

        assert!(reported.is_empty());
        assert!(session_counts(&db).await.is_empty());
        let row = only_cycle(&db).await;
        assert_eq!(row.status, "failed");
        assert_eq!((row.dispatched, row.session_id), (0, None));
    }

    #[tokio::test]
    async fn uninterrupted_poll_completes_session() {
        let db = setup_db().await;
        let (_stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(
            db.clone(),
            dry_run_config(),
            serde_json::json!({}),
            stop.clone(),
        );
        let mut reported = DryRunReported::new();

        let due = sources(&["a", "b"]);
        poll(
            &db,
            &queue,
            1,
            &due,
            dispatching_poller(&stop, ""),
            true,
            &mut reported,
            &stop,
        )
        .await;
        queue.close().await;

        assert_eq!(reported.len(), 2);
        let row = only_cycle(&db).await;
        assert_eq!((row.status.as_str(), row.error), ("completed", None));
        // Dry runs count as updated.
        assert_eq!((row.dispatched, row.updated, row.failed), (2, 2, 0));
        let session = db
            .get_session(&row.session_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.status, SessionStatus::Completed);
        assert_eq!(session_counts(&db).await, [(2, 2)]);
    }

    /// An executor that fails `a`, updates every other package, and runs
    /// the packages in `gated` only once their gate (sent on `started`) is
    /// released.
    fn gated_executor(
        gated: &'static [&'static str],
        started: mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<()>)>,
    ) -> crate::commands::run::JobExecutor {
        use crate::commands::run::{JobExecutor, UpdateResult};
        JobExecutor(Arc::new(move |job: UpdateJob| {
            let started = started.clone();
            Box::pin(async move {
                if gated.contains(&job.label().as_str()) {
                    let (gate_tx, gate) = tokio::sync::oneshot::channel::<()>();
                    started.send((job.label(), gate_tx)).unwrap();
                    if gate.await.is_err() {
                        return Vec::new();
                    }
                }
                job.requests()
                    .iter()
                    .map(|req| {
                        let result = if req.attr_path == "a" {
                            UpdateResult::Failed("build failed".to_owned())
                        } else {
                            UpdateResult::Updated {
                                old_version: req.current_version.clone(),
                                new_version: req.new_version.clone(),
                            }
                        };
                        (Ok(result), req.attr_path.clone())
                    })
                    .collect()
            })
        }))
    }

    /// Failed updates are counted, not a failed session: a service that went
    /// through every update closes its session as `completed`. Outcomes are
    /// added to the cycle that dispatched them.
    #[tokio::test]
    async fn cycle_with_failed_updates_completes_session() {
        let db = setup_db().await;
        let mut config = dry_run_config();
        config.dry_run = false;
        config.executor = Some(gated_executor(&[], mpsc::unbounded_channel().0));
        let (_stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(db.clone(), config, serde_json::json!({}), stop.clone());
        let mut reported = DryRunReported::new();

        let due = sources(&["a", "b"]);
        poll(
            &db,
            &queue,
            1,
            &due,
            dispatching_poller(&stop, ""),
            false,
            &mut reported,
            &stop,
        )
        .await;
        queue.close().await;

        let row = only_cycle(&db).await;
        assert_eq!((row.status.as_str(), row.error), ("completed", None));
        assert_eq!((row.dispatched, row.updated, row.failed), (2, 1, 1));
        let session = db
            .get_session(&row.session_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.status, SessionStatus::Completed);
        assert!(session.completed_at.is_some());
        assert_eq!(
            (
                session.packages_attempted,
                session.packages_succeeded,
                session.packages_failed
            ),
            (2, 1, 1)
        );
        assert_eq!(session.packages_evaluated, 2);
    }

    /// A cycle ends when its sweep is done, while its update still builds.
    /// The next cycle does not dispatch the running package again; its other
    /// updates join the same session, which closes once both are done.
    #[tokio::test]
    async fn cycle_ends_before_its_updates_and_running_packages_wait() {
        let db = setup_db().await;
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let mut config = dry_run_config();
        config.dry_run = false;
        config.concurrency = 2;
        config.executor = Some(gated_executor(&["slow"], started_tx));
        let (_stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(db.clone(), config, serde_json::json!({}), stop.clone());
        let mut reported = DryRunReported::new();

        let first = sources(&["slow"]);
        tokio::time::timeout(
            Duration::from_secs(10),
            poll(
                &db,
                &queue,
                1,
                &first,
                dispatching_poller(&stop, ""),
                false,
                &mut reported,
                &stop,
            ),
        )
        .await
        .expect("the cycle does not wait for its update");
        let (label, gate) = tokio::time::timeout(Duration::from_secs(10), started.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(label, "slow");
        let row = only_cycle(&db).await;
        assert_eq!(
            (row.status.as_str(), row.dispatched, row.updated),
            ("completed", 1, 0)
        );
        let session_id = row.session_id.expect("cycle links its session");
        let session = db.get_session(&session_id).await.unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Running);

        let second = sources(&["slow", "b"]);
        poll(
            &db,
            &queue,
            2,
            &second,
            dispatching_poller(&stop, ""),
            false,
            &mut reported,
            &stop,
        )
        .await;
        gate.send(()).unwrap();
        queue.close().await;
        assert!(started.try_recv().is_err(), "`slow` was updated once");

        let rows = cycles(&db).await;
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].dispatched, rows[0].updated), (1, 1));
        assert_eq!((rows[1].dispatched, rows[1].updated), (1, 1), "only `b`");
        assert_eq!(rows[1].session_id.as_deref(), Some(session_id.as_str()));
        let session = db.get_session(&session_id).await.unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Completed);
        assert_eq!(
            (session.packages_attempted, session.packages_succeeded),
            (2, 2)
        );
        // Both cycles' sweeps: 1 + 2 packages observed.
        assert_eq!(session.packages_evaluated, 3);
    }

    /// A shutdown signal while group jobs (sent once the sweep is done) are
    /// still queued, after their cycle ended, aborts the update in flight and
    /// the group queued behind it and cancels the session.
    #[tokio::test]
    async fn shutdown_aborts_queued_updates() {
        use crate::commands::run::JobExecutor;
        use crate::database::PackageInfo;
        use tokio::sync::oneshot;

        let db = setup_db().await;
        // Groups `g` (g1, g2) and `h` (h1), every member outdated.
        for attr in ["g1", "g2", "h1"] {
            db.upsert_package_info("r", attr, "1.0", &PackageInfo::default())
                .await
                .unwrap();
            db.record_update_available("r", attr, "1.0", "1.1")
                .await
                .unwrap();
        }
        let parents: BTreeMap<String, String> = [("g1", "g"), ("g2", "g"), ("h1", "h")]
            .into_iter()
            .map(|(c, p)| (c.to_owned(), p.to_owned()))
            .collect();
        db.replace_groups("r", &parents, &crate::groups::resolve_roots(&parents))
            .await
            .unwrap();

        // Each job reports that it started and waits for its gate; past it,
        // it would record its members as updated.
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let executor_db = db.clone();
        let mut config = dry_run_config();
        config.dry_run = false;
        config.executor = Some(JobExecutor(Arc::new(move |job: UpdateJob| {
            let started_tx = started_tx.clone();
            let db = executor_db.clone();
            Box::pin(async move {
                let (gate_tx, gate) = oneshot::channel::<()>();
                started_tx.send((job.label(), gate_tx)).unwrap();
                if gate.await.is_ok() {
                    for req in job.requests() {
                        db.record_successful_update(
                            "r",
                            &req.attr_path,
                            &req.current_version,
                            &req.new_version,
                            None,
                            None,
                        )
                        .await
                        .unwrap();
                    }
                }
                Vec::new()
            })
        })));

        let (stop_tx, stop) = watch::channel(false);
        let queue = UpdateQueue::spawn(db.clone(), config, serde_json::json!({}), stop.clone());
        let mut reported = DryRunReported::new();
        let due = sources(&["g1", "g2", "h1"]);
        tokio::time::timeout(
            Duration::from_secs(10),
            poll(
                &db,
                &queue,
                1,
                &due,
                dispatching_poller(&stop, ""),
                false,
                &mut reported,
                &stop,
            ),
        )
        .await
        .expect("the cycle does not wait for its updates");
        let (label, gate) = tokio::time::timeout(Duration::from_secs(10), started.recv())
            .await
            .expect("a group job started")
            .expect("executor alive");
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(30), queue.close())
            .await
            .expect("the queue stops on the signal");

        // Only the first group started (one update at a time); it was
        // aborted, so its gate is gone, and the second never started.
        assert_eq!(label, "group g");
        assert!(gate.send(()).is_err(), "the update in flight was aborted");
        assert!(started.try_recv().is_err(), "no other job started");

        let row = only_cycle(&db).await;
        assert_eq!((row.status.as_str(), row.error), ("completed", None));
        assert_eq!((row.dispatched, row.updated, row.failed), (3, 0, 0));
        let session_id = row.session_id.expect("cycle links its session");
        let session = db.get_session(&session_id).await.unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Cancelled);
        // The sweep's totals were recorded when the cycle ended, so the
        // cancelled session keeps them.
        assert_eq!(session.packages_evaluated, 3);
        assert_eq!(session_counts(&db).await, [(2, 0)]);
        for attr in ["g1", "g2", "h1"] {
            let record = db.get_update_record("r", attr).await.unwrap().unwrap();
            assert_eq!(record.status, UpdateStatus::Outdated, "{attr}");
            assert_eq!(record.proposed_version, None, "{attr}");
        }
    }
}
