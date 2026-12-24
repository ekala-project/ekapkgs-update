//! The CI state of a PR's head commit: check runs and commit statuses
//! folded into one list and one overall state.

use serde::Serialize;

use super::github::{CheckRun, CommitStatus};

/// One check's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Success,
    /// Finished without a verdict (`neutral`, `skipped`): never blocks.
    Neutral,
    Pending,
    Failure,
}

/// A check run or commit status, for display.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    /// GitHub's own words (`conclusion` / `status` / status description).
    pub detail: Option<String>,
    pub url: Option<String>,
    /// The app that ran it (check runs only).
    pub app: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

/// The overall state of a commit's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Overall {
    Success,
    Pending,
    Failure,
    /// No checks reported (yet).
    None,
}

#[derive(Debug, Clone, Serialize)]
pub struct Checks {
    pub state: Overall,
    pub checks: Vec<Check>,
}

impl Checks {
    /// Names of the checks in `state`.
    pub fn named(&self, state: CheckState) -> Vec<&str> {
        self.checks
            .iter()
            .filter(|c| c.state == state)
            .map(|c| c.name.as_str())
            .collect()
    }
}

fn run_state(status: &str, conclusion: Option<&str>) -> CheckState {
    if status != "completed" {
        return CheckState::Pending;
    }
    match conclusion {
        Some("success") => CheckState::Success,
        Some("neutral" | "skipped") => CheckState::Neutral,
        // failure, timed_out, cancelled, action_required, startup_failure,
        // stale, or no conclusion at all.
        _ => CheckState::Failure,
    }
}

fn status_state(state: &str) -> CheckState {
    match state {
        "success" => CheckState::Success,
        "pending" => CheckState::Pending,
        _ => CheckState::Failure,
    }
}

/// Fold check runs and statuses: any failure fails, else anything still
/// running is pending, else success (or none when nothing reported).
pub fn summarize(runs: &[CheckRun], statuses: &[CommitStatus]) -> Checks {
    let mut checks: Vec<Check> = runs
        .iter()
        .map(|r| Check {
            name: r.name.clone(),
            state: run_state(&r.status, r.conclusion.as_deref()),
            detail: Some(r.conclusion.clone().unwrap_or_else(|| r.status.clone())),
            url: r.html_url.clone().or_else(|| r.details_url.clone()),
            app: r.app.as_ref().and_then(|a| a.name.clone()),
            started_at: r.started_at.clone(),
            completed_at: r.completed_at.clone(),
        })
        .chain(statuses.iter().map(|s| Check {
            name: s.context.clone(),
            state: status_state(&s.state),
            detail: s.description.clone().or_else(|| Some(s.state.clone())),
            url: s.target_url.clone(),
            app: None,
            started_at: None,
            completed_at: s.updated_at.clone(),
        }))
        .collect();
    // Failures first, then pending, then the rest; by name within.
    let rank = |s: CheckState| match s {
        CheckState::Failure => 0,
        CheckState::Pending => 1,
        CheckState::Success => 2,
        CheckState::Neutral => 3,
    };
    checks.sort_by(|a, b| {
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| a.name.cmp(&b.name))
    });
    let state = if checks.iter().any(|c| c.state == CheckState::Failure) {
        Overall::Failure
    } else if checks.iter().any(|c| c.state == CheckState::Pending) {
        Overall::Pending
    } else if checks.is_empty() {
        Overall::None
    } else {
        Overall::Success
    };
    Checks { state, checks }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
        CheckRun {
            name: name.to_owned(),
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            html_url: None,
            details_url: None,
            started_at: None,
            completed_at: None,
            app: None,
        }
    }

    fn status(context: &str, state: &str) -> CommitStatus {
        CommitStatus {
            context: context.to_owned(),
            state: state.to_owned(),
            description: None,
            target_url: None,
            updated_at: None,
        }
    }

    #[test]
    fn run_and_status_states() {
        for (st, conclusion, expected) in [
            ("queued", None, CheckState::Pending),
            ("in_progress", None, CheckState::Pending),
            ("completed", Some("success"), CheckState::Success),
            ("completed", Some("neutral"), CheckState::Neutral),
            ("completed", Some("skipped"), CheckState::Neutral),
            ("completed", Some("failure"), CheckState::Failure),
            ("completed", Some("cancelled"), CheckState::Failure),
            ("completed", Some("timed_out"), CheckState::Failure),
            ("completed", Some("action_required"), CheckState::Failure),
            ("completed", None, CheckState::Failure),
        ] {
            assert_eq!(run_state(st, conclusion), expected, "{st} {conclusion:?}");
        }
        for (st, expected) in [
            ("success", CheckState::Success),
            ("pending", CheckState::Pending),
            ("failure", CheckState::Failure),
            ("error", CheckState::Failure),
        ] {
            assert_eq!(status_state(st), expected, "{st}");
        }
    }

    #[test]
    fn overall_state() {
        let cases: Vec<(Vec<CheckRun>, Vec<CommitStatus>, Overall)> = vec![
            (vec![], vec![], Overall::None),
            (
                vec![run("build", "completed", Some("success"))],
                vec![status("eka-ci", "success")],
                Overall::Success,
            ),
            (
                vec![run("lint", "completed", Some("skipped"))],
                vec![],
                Overall::Success,
            ),
            (
                vec![run("build", "in_progress", None)],
                vec![status("eka-ci", "success")],
                Overall::Pending,
            ),
            (
                vec![run("build", "in_progress", None)],
                vec![status("eka-ci", "failure")],
                Overall::Failure,
            ),
        ];
        for (runs, statuses, expected) in cases {
            assert_eq!(summarize(&runs, &statuses).state, expected);
        }
    }

    #[test]
    fn failures_are_listed_first() {
        let checks = summarize(
            &[
                run("b-ok", "completed", Some("success")),
                run("a-running", "queued", None),
            ],
            &[status("z-ci", "error")],
        );
        let names: Vec<&str> = checks.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["z-ci", "a-running", "b-ok"]);
        assert_eq!(checks.named(CheckState::Pending), ["a-running"]);
    }
}
