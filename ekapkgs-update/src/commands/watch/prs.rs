//! Periodic check of the PRs watch still records as open.
//!
//! A PR closed without merging is otherwise only noticed through the webhook
//! ([`super::webhook`]): without `--webhook-listen`, or after a missed
//! delivery, its rows keep `pr_url`/`proposed_version` and watch treats the
//! version as already proposed forever. Every `--pr-check-interval`, this
//! task asks GitHub (`GET /repos/{owner}/{repo}/pulls/{number}`) about each
//! open proposal of every watched repo with a PR configuration:
//!
//! - closed without merging → [`Database::record_pr_closed`], as the webhook
//!   does;
//! - merged → the head watcher ([`super::refresh`]) checks the repo now, as
//!   for a webhook push. The merge itself is recorded by the re-index, never
//!   here;
//! - open → nothing.
//!
//! A PR is requested once per round however many rows (group members, or
//! watched repos sharing an upstream) reference it. A round makes at most
//! [`MAX_REQUESTS_PER_ROUND`] requests, least recently checked PRs first, and
//! stops at the first rate-limited answer; the rest wait for the next round.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::ResolvedRepo;
use crate::database::Database;
use crate::github::GithubPullRequestState;
use crate::vcs_sources::HttpStatusError;

/// Requests per round. GitHub allows 5000 per hour per token (installation
/// tokens at least as many), shared with release lookups and PR creation.
pub(super) const MAX_REQUESTS_PER_ROUND: usize = 200;

/// A pull request of an upstream repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct PrKey {
    pub owner: String,
    pub repo: String,
    pub number: i64,
}

impl std::fmt::Display for PrKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}#{}", self.owner, self.repo, self.number)
    }
}

/// Looks up a PR's state. Production uses [`github_fetcher`]; tests inject
/// their own.
pub(super) type PrFetcher = Arc<dyn Fn(PrKey) -> PrFetchFuture + Send + Sync>;
pub(super) type PrFetchFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<GithubPullRequestState>> + Send>>;

/// [`crate::github::get_pull_request_state`] with the repo's credentials.
pub(super) fn github_fetcher() -> PrFetcher {
    Arc::new(|key: PrKey| {
        Box::pin(async move {
            let token = crate::github::auth::token_for(&key.owner, &key.repo).await?;
            crate::github::get_pull_request_state(&key.owner, &key.repo, key.number, &token).await
        })
    })
}

/// What to do about a PR in a given state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrAction {
    /// Still open (or a state we don't know): leave the proposal alone.
    Keep,
    /// Closed without merging: withdraw its proposals.
    Withdraw,
    /// Merged: have the head watcher sync and re-index the repo.
    CheckHead,
}

pub(super) fn pr_action(state: &GithubPullRequestState) -> PrAction {
    if state.merged {
        PrAction::CheckHead
    } else if state.state.eq_ignore_ascii_case("closed") {
        PrAction::Withdraw
    } else {
        PrAction::Keep
    }
}

/// What the sweep remembers between rounds.
#[derive(Default)]
pub(super) struct SweepState {
    /// When each PR was last asked about.
    checked: HashMap<PrKey, Instant>,
    /// Merged PRs the head watcher was already told about. Its re-index
    /// normally clears the proposal; one that stays (a merge that didn't
    /// reach the checkout's version) is not re-announced every round.
    announced: HashSet<PrKey>,
}

/// The PRs to check this round: those never checked first, then the least
/// recently checked, at most `limit`.
pub(super) fn pick_batch(
    candidates: impl IntoIterator<Item = PrKey>,
    checked: &HashMap<PrKey, Instant>,
    limit: usize,
) -> Vec<PrKey> {
    let mut candidates: Vec<PrKey> = candidates.into_iter().collect();
    candidates.sort_by(|a, b| checked.get(a).cmp(&checked.get(b)).then_with(|| a.cmp(b)));
    candidates.truncate(limit);
    candidates
}

/// Outcome of one round.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SweepStats {
    pub checked: usize,
    /// Rows whose proposal was withdrawn.
    pub withdrawn: usize,
    /// Merged PRs announced to the head watcher.
    pub merged: usize,
    pub errors: usize,
    /// The round stopped at a rate limit.
    pub rate_limited: bool,
}

/// Check the open proposals of every repo once.
pub(super) async fn sweep_once(
    repos: &[ResolvedRepo],
    db: &Database,
    fetch: &PrFetcher,
    triggers: &mpsc::UnboundedSender<String>,
    state: &mut SweepState,
    limit: usize,
) -> SweepStats {
    // PR → the watched repos recording it (repos can share an upstream).
    let mut open: BTreeMap<PrKey, Vec<&ResolvedRepo>> = BTreeMap::new();
    for repo in repos {
        let Some(config) = repo.pr_config.as_ref() else {
            continue;
        };
        match db.open_pr_numbers(&repo.name).await {
            Ok(numbers) => {
                for number in numbers {
                    let key = PrKey {
                        owner: config.owner.clone(),
                        repo: config.repo.clone(),
                        number,
                    };
                    open.entry(key).or_default().push(repo);
                }
            },
            Err(e) => warn!("[{}] Failed to list open PRs: {:#}", repo.label(), e),
        }
    }
    state.checked.retain(|k, _| open.contains_key(k));
    state.announced.retain(|k| open.contains_key(k));

    let mut stats = SweepStats::default();
    for key in pick_batch(open.keys().cloned(), &state.checked, limit) {
        let result = fetch(key.clone()).await;
        if let Err(e) = &result {
            if HttpStatusError::find(e).is_some_and(HttpStatusError::is_rate_limited) {
                // Not counted as checked: it goes first next round.
                warn!("GitHub rate limit reached checking {key}; resuming next round");
                stats.rate_limited = true;
                break;
            }
        }
        state.checked.insert(key.clone(), Instant::now());
        let pr = match result {
            Ok(pr) => pr,
            Err(e) => {
                debug!("Could not check {key}: {e:#}");
                stats.errors += 1;
                continue;
            },
        };
        stats.checked += 1;
        let watched = open.get(&key).map(Vec::as_slice).unwrap_or_default();
        match pr_action(&pr) {
            PrAction::Keep => {},
            PrAction::Withdraw => {
                for repo in watched {
                    match db.record_pr_closed(&repo.name, key.number).await {
                        Ok(withdrawn) => {
                            for (attr_path, version) in &withdrawn {
                                info!(
                                    "[{}] {key} was closed without merging: withdrew {attr_path} \
                                     {version} (retried after the failure backoff)",
                                    repo.label()
                                );
                            }
                            stats.withdrawn += withdrawn.len();
                        },
                        Err(e) => {
                            warn!("[{}] Failed to withdraw {key}: {:#}", repo.label(), e);
                            stats.errors += 1;
                        },
                    }
                }
            },
            PrAction::CheckHead => {
                if !state.announced.insert(key.clone()) {
                    continue;
                }
                stats.merged += 1;
                for repo in watched {
                    info!(
                        "[{}] {key} was merged: checking for new commits",
                        repo.label()
                    );
                    if triggers.send(repo.name.clone()).is_err() {
                        debug!("[{}] Head watcher is not running", repo.label());
                    }
                }
            },
        }
    }
    stats
}

/// Check the open proposals every `interval` (the first round right away),
/// until the task is aborted.
pub(super) async fn watch_prs(
    repos: Arc<Vec<ResolvedRepo>>,
    db: Database,
    interval: Duration,
    triggers: mpsc::UnboundedSender<String>,
    fetch: PrFetcher,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut state = SweepState::default();
    loop {
        ticker.tick().await;
        let stats = sweep_once(
            &repos,
            &db,
            &fetch,
            &triggers,
            &mut state,
            MAX_REQUESTS_PER_ROUND,
        )
        .await;
        if stats != SweepStats::default() {
            debug!("PR check: {stats:?}");
        }
        if stats.errors > 0 {
            warn!(
                "PR check: {} of {} PRs could not be checked",
                stats.errors,
                stats.errors + stats.checked
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::git::PrConfig;

    fn pr(state: &str, merged: bool) -> GithubPullRequestState {
        GithubPullRequestState {
            state: state.into(),
            merged,
        }
    }

    fn key(number: i64) -> PrKey {
        PrKey {
            owner: "ekala-project".into(),
            repo: "corepkgs".into(),
            number,
        }
    }

    #[test]
    fn actions() {
        for (state, merged, action) in [
            ("open", false, PrAction::Keep),
            ("closed", false, PrAction::Withdraw),
            ("closed", true, PrAction::CheckHead),
            ("CLOSED", false, PrAction::Withdraw),
            ("unknown", false, PrAction::Keep),
        ] {
            assert_eq!(pr_action(&pr(state, merged)), action, "{state} {merged}");
        }
    }

    #[test]
    fn batches_prefer_unchecked_then_oldest() {
        let now = Instant::now();
        let checked = HashMap::from([(key(1), now), (key(2), now - Duration::from_secs(60))]);
        let all = [key(1), key(2), key(3), key(4)];
        assert_eq!(
            pick_batch(all.clone(), &checked, 10),
            [key(3), key(4), key(2), key(1)]
        );
        assert_eq!(pick_batch(all, &checked, 3), [key(3), key(4), key(2)]);
    }

    fn repo(name: &str) -> ResolvedRepo {
        ResolvedRepo {
            name: name.into(),
            enumerate_entry_point: "/r/default.nix".into(),
            select: None,
            eval_entry_point: "/r/default.nix".into(),
            repo_dir: PathBuf::from("/r"),
            pr_config: Some(PrConfig {
                owner: "ekala-project".into(),
                repo: "corepkgs".into(),
                base_branch: "master".into(),
            }),
            fork: "origin".into(),
            upstream_url: None,
            managed: true,
        }
    }

    async fn database() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let db = Database::from(pool);
        sqlx::query(
            "INSERT INTO updates (repo_name, attr_path, status, current_version, \
             proposed_version, pr_number, pr_url) VALUES \
             ('corepkgs', 'grpc', 'proposed', '1.85.1', '1.85.3', 302, 'u'), \
             ('corepkgs', 'aws-c-common', 'proposed', '0.1', '0.2', 400, 'u'), \
             ('corepkgs', 'aws-c-io', 'proposed', '0.3', '0.4', 400, 'u'), \
             ('corepkgs', 'zlib', 'proposed', '1.3', '1.3.1', 500, 'u'), \
             ('corepkgs', 'curl', 'proposed', '8.0', '8.1', 600, 'u'), \
             ('corepkgs', 'old', 'up_to_date', '1.0', NULL, 700, 'u')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        db
    }

    /// A fetcher answering from `states` and recording what it was asked.
    fn fetcher(
        states: Vec<(i64, anyhow::Result<GithubPullRequestState>)>,
    ) -> (PrFetcher, Arc<Mutex<Vec<i64>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let states = Arc::new(Mutex::new(states.into_iter().collect::<HashMap<_, _>>()));
        let log = Arc::clone(&asked);
        let fetch: PrFetcher = Arc::new(move |key: PrKey| {
            log.lock().unwrap().push(key.number);
            let answer = states
                .lock()
                .unwrap()
                .remove(&key.number)
                .unwrap_or_else(|| Ok(pr("open", false)));
            Box::pin(async move { answer })
        });
        (fetch, asked)
    }

    #[tokio::test]
    async fn sweep_withdraws_closed_and_announces_merged() {
        let db = database().await;
        let repos = [repo("corepkgs")];
        let (fetch, asked) = fetcher(vec![
            (400, Ok(pr("closed", false))),
            (500, Ok(pr("closed", true))),
            (600, Err(anyhow::anyhow!("boom"))),
        ]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = SweepState::default();

        let stats = sweep_once(&repos, &db, &fetch, &tx, &mut state, 100).await;
        assert_eq!(
            stats,
            SweepStats {
                checked: 3,
                withdrawn: 2,
                merged: 1,
                errors: 1,
                rate_limited: false,
            }
        );
        // One request per PR, rows without an open proposal left out.
        assert_eq!(*asked.lock().unwrap(), [302, 400, 500, 600]);
        assert_eq!(rx.try_recv().unwrap(), "corepkgs");
        assert!(rx.try_recv().is_err());

        for attr in ["aws-c-common", "aws-c-io"] {
            let record = db
                .get_update_record("corepkgs", attr)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.status.as_str(), "failed", "{attr}");
            assert_eq!(record.proposed_version, None, "{attr}");
        }
        // Merges are left to the re-index; open PRs are untouched.
        for attr in ["zlib", "grpc"] {
            let record = db
                .get_update_record("corepkgs", attr)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.status.as_str(), "proposed", "{attr}");
        }

        // The merged PR is not announced again.
        let (fetch, asked) = fetcher(vec![(500, Ok(pr("closed", true)))]);
        let stats = sweep_once(&repos, &db, &fetch, &tx, &mut state, 100).await;
        assert_eq!(stats.merged, 0);
        assert!(rx.try_recv().is_err());
        assert_eq!(*asked.lock().unwrap(), [302, 500, 600]);
    }

    #[tokio::test]
    async fn sweep_stops_at_rate_limit_and_resumes_with_the_rest() {
        let db = database().await;
        let repos = [repo("corepkgs")];
        let limited = HttpStatusError::new(
            "GitHub pull request lookup",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        );
        let (fetch, asked) = fetcher(vec![(400, Err(anyhow::Error::new(limited)))]);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = SweepState::default();

        let stats = sweep_once(&repos, &db, &fetch, &tx, &mut state, 100).await;
        assert!(stats.rate_limited);
        assert_eq!(stats.checked, 1);
        assert_eq!(*asked.lock().unwrap(), [302, 400]);

        // The next round starts with the PRs not reached yet, the
        // rate-limited one first.
        let (fetch, asked) = fetcher(vec![]);
        let stats = sweep_once(&repos, &db, &fetch, &tx, &mut state, 2).await;
        assert_eq!(stats.checked, 2);
        assert_eq!(*asked.lock().unwrap(), [400, 500]);
    }

    #[tokio::test]
    async fn repos_sharing_an_upstream_share_one_request() {
        let db = database().await;
        sqlx::query(
            "INSERT INTO updates (repo_name, attr_path, status, current_version, \
             proposed_version, pr_number, pr_url) \
             VALUES ('corepkgs-next', 'grpc', 'proposed', '1.85.1', '1.85.3', 302, 'u')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let repos = [repo("corepkgs"), repo("corepkgs-next")];
        let (fetch, asked) = fetcher(vec![(302, Ok(pr("closed", false)))]);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = SweepState::default();

        let stats = sweep_once(&repos, &db, &fetch, &tx, &mut state, 1).await;
        assert_eq!(stats.withdrawn, 2);
        assert_eq!(*asked.lock().unwrap(), [302]);
        for name in ["corepkgs", "corepkgs-next"] {
            let record = db.get_update_record(name, "grpc").await.unwrap().unwrap();
            assert_eq!(record.status.as_str(), "failed", "{name}");
        }
    }
}
