//! The merge queue worker.
//!
//! A reviewer's Merge approves the PR (as the reviewer) and queues it. The
//! worker looks at due entries one at a time, oldest first: it merges a PR
//! (as the GitHub App, pinned to the reviewed commit) once it is mergeable
//! and its checks passed, keeps waiting while checks run (backing off up to
//! [`MAX_DELAY`]), and fails the entry, which puts the PR back in the review
//! list with the reason, when the PR moved, conflicts, its checks failed,
//! or it is still not mergeable after the configured wait.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use reqwest::StatusCode;
use tracing::{info, warn};

use super::checks::{self, CheckState, Checks, Overall};
use super::github::{self, ApiError};
use super::store::{self, QueueEntry, Transition};
use super::{Portal, short_sha};
use ekapkgs_update::database::Database;

/// First wait between looks at a waiting entry; doubles per look.
const FIRST_DELAY_SECS: i64 = 15;
/// Longest wait between looks.
pub const MAX_DELAY: Duration = Duration::minutes(5);
/// Pause after a merge, so GitHub settles the base branch before the next.
const AFTER_MERGE: std::time::Duration = std::time::Duration::from_secs(3);
/// The worker wakes at least this often.
const IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// What GitHub says about a queued PR.
#[derive(Debug, Clone)]
pub struct Observation<'a> {
    pub state: &'a str,
    pub merged: bool,
    pub draft: bool,
    pub head_sha: &'a str,
    pub mergeable: Option<bool>,
    pub mergeable_state: Option<&'a str>,
    /// `None`: the checks could not be read (the app lacks the Checks or
    /// Commit statuses permission); GitHub's mergeability decides alone.
    pub checks: Option<&'a Checks>,
}

/// What to do with a queue entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Already merged (by someone else, or before a restart).
    Merged,
    Merge,
    Wait(String),
    Fail(String),
}

/// Decide on an entry for `reviewed_sha` that has waited `waited` of at
/// most `max_wait`.
pub fn decide(
    reviewed_sha: &str,
    obs: &Observation<'_>,
    waited: Duration,
    max_wait: Duration,
) -> Step {
    if obs.merged {
        return Step::Merged;
    }
    if obs.state != "open" {
        return Step::Fail("the PR was closed without merging".to_owned());
    }
    if obs.head_sha != reviewed_sha {
        return Step::Fail(format!(
            "new commits were pushed after the review ({} → {}); review it again",
            short_sha(reviewed_sha),
            short_sha(obs.head_sha)
        ));
    }
    if obs.draft {
        return Step::Fail("the PR was turned into a draft".to_owned());
    }
    if obs.mergeable == Some(false) && obs.mergeable_state == Some("dirty") {
        return Step::Fail("it conflicts with the base branch".to_owned());
    }
    if let Some(checks) = obs.checks {
        if checks.state == Overall::Failure {
            return Step::Fail(format!(
                "checks failed: {}",
                checks.named(CheckState::Failure).join(", ")
            ));
        }
    }
    let waiting = match (obs.checks, obs.mergeable, obs.mergeable_state) {
        (Some(c), _, _) if c.state == Overall::Pending => Some(format!(
            "waiting for checks: {}",
            c.named(CheckState::Pending).join(", ")
        )),
        (_, None, _) | (_, _, Some("unknown")) => {
            Some("waiting for GitHub to compute mergeability".to_owned())
        },
        // Without the checks, `unstable` may be pending or failing checks.
        (None, _, Some("unstable")) => Some("waiting for checks to pass".to_owned()),
        _ => None,
    };
    match waiting {
        Some(why) if waited >= max_wait => {
            Step::Fail(format!("still {why} after {}", human_duration(max_wait)))
        },
        Some(why) => Step::Wait(why),
        None => Step::Merge,
    }
}

/// What a failed request means: retry (`Wait`) or give up (`Fail`).
/// Network trouble and GitHub's own errors are retried until the entry has
/// waited `max_wait`.
pub fn after_refusal(err: &anyhow::Error, waited: Duration, max_wait: Duration) -> Step {
    let api = ApiError::find(err);
    if github::is_transient(err) {
        let why = api.map_or_else(|| format!("{err:#}"), |a| a.message.clone());
        return if waited >= max_wait {
            Step::Fail(format!(
                "GitHub kept failing for {}: {why}",
                human_duration(max_wait)
            ))
        } else {
            Step::Wait(format!("GitHub request failed ({why}); retrying"))
        };
    }
    let Some(api) = api else {
        return Step::Fail(format!("{err:#}"));
    };
    match api.status {
        // `sha` no longer the head.
        StatusCode::CONFLICT => Step::Fail(format!(
            "GitHub refused the merge: {} (the PR changed; review it again)",
            api.message
        )),
        // Not mergeable yet: required checks or reviews outstanding.
        StatusCode::METHOD_NOT_ALLOWED if waited < max_wait => {
            Step::Wait(format!("not mergeable yet: {}", api.message))
        },
        _ => Step::Fail(format!("GitHub refused the merge: {}", api.message)),
    }
}

/// The wait before the next look at an entry looked at `checks` times.
pub fn check_delay(checks: i64) -> Duration {
    let exp = u32::try_from(checks.clamp(0, 10)).unwrap_or(10);
    (Duration::seconds(FIRST_DELAY_SECS) * 2_i32.pow(exp)).min(MAX_DELAY)
}

fn human_duration(d: Duration) -> String {
    if d.num_minutes() < 120 {
        format!("{} minutes", d.num_minutes())
    } else {
        format!("{} hours", d.num_hours())
    }
}

/// Run the queue until the process ends.
pub async fn run(portal: Arc<Portal>, db: Database) {
    match store::recover_merging(db.pool()).await {
        Ok(0) => {},
        Ok(n) => info!("Review queue: re-checking {n} entries left merging by a restart"),
        Err(e) => warn!("Review queue: could not recover merging entries: {e}"),
    }
    loop {
        match store::due_entries(db.pool(), Utc::now()).await {
            Ok(due) => {
                for entry in due {
                    if process(&portal, &db, &entry).await {
                        tokio::time::sleep(AFTER_MERGE).await;
                    }
                }
            },
            Err(e) => warn!("Review queue: could not read the queue: {e}"),
        }
        let wait = match store::next_due(db.pool()).await {
            Ok(Some(at)) => DateTime::parse_from_rfc3339(&at)
                .ok()
                .and_then(|at| (at.with_timezone(&Utc) - Utc::now()).to_std().ok())
                .map_or(std::time::Duration::from_millis(250), |d| d.min(IDLE)),
            Ok(None) => IDLE,
            Err(e) => {
                warn!("Review queue: could not read the queue: {e}");
                IDLE
            },
        };
        tokio::select! {
            () = portal.queue_wake.notified() => {},
            () = tokio::time::sleep(wait) => {},
        }
    }
}

/// Look at one entry. `true` when a merge was made.
async fn process(portal: &Portal, db: &Database, entry: &QueueEntry) -> bool {
    let key = entry.key();
    let now = Utc::now();
    let waited = DateTime::parse_from_rfc3339(&entry.queued_at)
        .map_or(Duration::zero(), |t| now - t.with_timezone(&Utc));
    let max_wait = portal.config.merge_wait;

    let mut merged_sha = None;
    let step = match observe(entry).await {
        Ok((pr, checks)) => {
            merged_sha.clone_from(&pr.merge_commit_sha);
            decide(
                &entry.head_sha,
                &Observation {
                    state: &pr.state,
                    merged: pr.merged,
                    draft: pr.draft,
                    head_sha: &pr.head.sha,
                    mergeable: pr.mergeable,
                    mergeable_state: pr.mergeable_state.as_deref(),
                    checks: checks.as_ref(),
                },
                waited,
                max_wait,
            )
        },
        Err(e) => after_refusal(&e, waited, max_wait),
    };
    let step = if step == Step::Merge {
        let merging = Transition {
            status: "merging",
            detail: Some("merging"),
            next_check_at: None,
            merge_sha: None,
        };
        match store::transition(db.pool(), entry.id, &merging).await {
            Ok(true) => {},
            // Cancelled meanwhile.
            Ok(false) => return false,
            Err(e) => {
                warn!("Review queue: {key}: {e}");
                return false;
            },
        }
        info!("Review queue: merging {key} at {}", entry.head_sha);
        match merge(portal, entry).await {
            Ok(sha) => {
                finish(db, entry, "merged", None, sha.as_deref()).await;
                portal.forget(&key);
                info!("Review queue: merged {key}");
                return true;
            },
            Err(e) => after_refusal(&e, waited, max_wait),
        }
    } else {
        step
    };

    match step {
        Step::Merged => {
            let detail = "merged on GitHub";
            finish(db, entry, "merged", Some(detail), merged_sha.as_deref()).await;
            portal.forget(&key);
        },
        Step::Fail(why) => {
            info!("Review queue: {key} not merged: {why}");
            finish(db, entry, "failed", Some(&why), None).await;
            portal.invalidate(&key);
        },
        Step::Wait(why) => {
            let next = Utc::now() + check_delay(entry.checks);
            let waiting = Transition {
                status: "waiting",
                detail: Some(&why),
                next_check_at: Some(next),
                merge_sha: None,
            };
            if let Err(e) = store::transition(db.pool(), entry.id, &waiting).await {
                warn!("Review queue: {key}: {e}");
            }
        },
        Step::Merge => unreachable!("merges are handled above"),
    }
    false
}

/// The PR and, while it is open at the reviewed commit, its checks
/// (`None` when the app may not read them).
async fn observe(entry: &QueueEntry) -> anyhow::Result<(github::PullRequest, Option<Checks>)> {
    let key = entry.key();
    let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo).await?;
    let pr = github::pull_request(&key, &token).await?;
    if pr.merged || pr.state != "open" || pr.head.sha != entry.head_sha {
        return Ok((pr, None));
    }
    let checks = match github::checks(&key, &pr.head.sha, &token).await {
        Ok((runs, statuses)) => Some(checks::summarize(&runs, &statuses)),
        Err(e) if github::is_transient(&e) => return Err(e),
        Err(e) => {
            warn!("Review queue: {key}: checks unavailable, relying on mergeability: {e:#}");
            None
        },
    };
    Ok((pr, checks))
}

async fn merge(portal: &Portal, entry: &QueueEntry) -> anyhow::Result<Option<String>> {
    let key = entry.key();
    let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo).await?;
    let result = github::merge(&key, &entry.head_sha, &portal.config.merge_method, &token).await?;
    Ok(result.sha)
}

async fn finish(
    db: &Database,
    entry: &QueueEntry,
    status: &str,
    detail: Option<&str>,
    merge_sha: Option<&str>,
) {
    let done = Transition {
        status,
        detail,
        next_check_at: None,
        merge_sha,
    };
    if let Err(e) = store::transition(db.pool(), entry.id, &done).await {
        warn!("Review queue: {}: {e}", entry.key());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::checks::Check;

    fn obs<'a>(checks: Option<&'a Checks>) -> Observation<'a> {
        Observation {
            state: "open",
            merged: false,
            draft: false,
            head_sha: "aaaaaaaaaaaa",
            mergeable: Some(true),
            mergeable_state: Some("clean"),
            checks,
        }
    }

    fn checks(state: Overall, names: &[(&str, CheckState)]) -> Checks {
        Checks {
            state,
            checks: names
                .iter()
                .map(|(name, state)| Check {
                    name: (*name).to_owned(),
                    state: *state,
                    detail: None,
                    url: None,
                    app: None,
                    started_at: None,
                    completed_at: None,
                })
                .collect(),
        }
    }

    const SHA: &str = "aaaaaaaaaaaa";

    fn hours(h: i64) -> Duration {
        Duration::hours(h)
    }

    #[test]
    fn decisions() {
        let green = checks(Overall::Success, &[("build", CheckState::Success)]);
        let running = checks(Overall::Pending, &[("build", CheckState::Pending)]);
        let red = checks(
            Overall::Failure,
            &[
                ("build", CheckState::Failure),
                ("lint", CheckState::Success),
            ],
        );
        let none = checks(Overall::None, &[]);

        let wait = |s: &str| Step::Wait(s.to_owned());
        let fail = |s: &str| Step::Fail(s.to_owned());
        let cases: Vec<(Observation<'_>, Duration, Step)> = vec![
            (obs(Some(&green)), hours(0), Step::Merge),
            (obs(Some(&none)), hours(0), Step::Merge),
            (
                Observation {
                    merged: true,
                    state: "closed",
                    ..obs(Some(&green))
                },
                hours(0),
                Step::Merged,
            ),
            (
                Observation {
                    state: "closed",
                    ..obs(Some(&green))
                },
                hours(0),
                fail("the PR was closed without merging"),
            ),
            (
                Observation {
                    head_sha: "bbbbbbbbbbbb",
                    ..obs(Some(&green))
                },
                hours(0),
                fail(
                    "new commits were pushed after the review (aaaaaaa → bbbbbbb); review it again",
                ),
            ),
            (
                Observation {
                    draft: true,
                    ..obs(Some(&green))
                },
                hours(0),
                fail("the PR was turned into a draft"),
            ),
            (
                Observation {
                    mergeable: Some(false),
                    mergeable_state: Some("dirty"),
                    ..obs(Some(&green))
                },
                hours(0),
                fail("it conflicts with the base branch"),
            ),
            (obs(Some(&red)), hours(0), fail("checks failed: build")),
            (
                obs(Some(&running)),
                hours(1),
                wait("waiting for checks: build"),
            ),
            (
                obs(Some(&running)),
                hours(12),
                fail("still waiting for checks: build after 12 hours"),
            ),
            (
                Observation {
                    mergeable: None,
                    mergeable_state: Some("unknown"),
                    ..obs(Some(&green))
                },
                hours(0),
                wait("waiting for GitHub to compute mergeability"),
            ),
            // Branch protection decides at merge time.
            (
                Observation {
                    mergeable_state: Some("blocked"),
                    ..obs(Some(&green))
                },
                hours(0),
                Step::Merge,
            ),
            (
                Observation {
                    mergeable_state: Some("unstable"),
                    ..obs(None)
                },
                hours(0),
                wait("waiting for checks to pass"),
            ),
            (obs(None), hours(0), Step::Merge),
        ];
        for (observation, waited, expected) in cases {
            assert_eq!(
                decide(SHA, &observation, waited, hours(12)),
                expected,
                "{observation:?}"
            );
        }
    }

    fn refusal(status: u16, rate_limited: bool) -> anyhow::Error {
        anyhow::Error::new(ApiError {
            status: StatusCode::from_u16(status).unwrap(),
            message: "msg".to_owned(),
            rate_limited,
        })
    }

    #[test]
    fn refusals() {
        let max = hours(12);
        assert!(matches!(
            after_refusal(&refusal(405, false), hours(1), max),
            Step::Wait(_)
        ));
        assert!(matches!(
            after_refusal(&refusal(405, false), hours(13), max),
            Step::Fail(_)
        ));
        assert!(matches!(
            after_refusal(&refusal(409, false), hours(1), max),
            Step::Fail(m) if m.contains("review it again")
        ));
        assert!(matches!(
            after_refusal(&refusal(403, false), hours(1), max),
            Step::Fail(_)
        ));
        assert!(matches!(
            after_refusal(&refusal(403, true), hours(1), max),
            Step::Wait(_)
        ));
        assert!(matches!(
            after_refusal(&refusal(502, false), hours(1), max),
            Step::Wait(_)
        ));
        assert!(matches!(
            after_refusal(&anyhow::anyhow!("timed out"), hours(1), max),
            Step::Wait(_)
        ));
        assert!(matches!(
            after_refusal(&anyhow::anyhow!("timed out"), hours(12), max),
            Step::Fail(m) if m.contains("kept failing for 12 hours")
        ));
    }

    #[test]
    fn delays_back_off_to_the_maximum() {
        assert_eq!(check_delay(0), Duration::seconds(15));
        assert_eq!(check_delay(1), Duration::seconds(30));
        assert_eq!(check_delay(3), Duration::seconds(120));
        assert_eq!(check_delay(5), MAX_DELAY);
        assert_eq!(check_delay(1000), MAX_DELAY);
        assert_eq!(check_delay(-3), Duration::seconds(15));
    }
}
