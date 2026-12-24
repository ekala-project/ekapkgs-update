//! The review list: ekapkgs-update's open PRs, one item per PR (a group PR
//! carries several packages), in the order reviewers get them.
//!
//! Order: PRs nobody has decided on first, then PRs needing attention
//! (changes requested, or a merge that failed or was taken off the queue,
//! for the proposal still open), then the PRs this reviewer skipped, in the
//! order skipped. Within each: the most severe known vulnerability the PR
//! fixes first (then the highest CVSS score), then the oldest proposal.
//!
//! PRs in the merge queue, merged by it, or seen closed on GitHub are left
//! out (the database catches up once the watch daemon notices).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use ekapkgs_update::cve::scan::VulnSeverity;
use ekapkgs_update::cve::store::SecurityFix;
use serde::Serialize;

use super::PrKey;
use super::store::{Action, FixRow, OpenProposal, QueueEntry};

/// A package proposed by a PR.
#[derive(Debug, Clone, Serialize)]
pub struct ItemPackage {
    pub attr_path: String,
    pub pname: Option<String>,
    pub current_version: Option<String>,
    pub proposed_version: String,
}

/// Why a PR is back in the list after a decision.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Attention {
    /// `changes_requested`, `merge_failed` or `cancelled`.
    pub kind: String,
    pub by: String,
    pub detail: Option<String>,
    pub at: String,
}

/// One PR to review.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewItem {
    #[serde(flatten)]
    pub key: PrKey,
    pub repo_name: String,
    pub url: String,
    pub title: String,
    pub packages: Vec<ItemPackage>,
    /// Most severe vulnerability the update fixes.
    pub severity: Option<String>,
    pub max_score: Option<f64>,
    /// Vulnerabilities fixed.
    pub fixes: usize,
    /// When the proposal was made (the oldest `last_attempted` of its
    /// packages).
    pub proposed_at: Option<String>,
    pub rebuild_count: Option<i64>,
    pub attention: Option<Attention>,
    pub skipped: bool,
    #[serde(skip)]
    severity_rank: u8,
}

/// `attr=version` lines, sorted: what a PR proposes. A different proposal
/// (the bot pushed a newer release) makes earlier decisions stale.
pub fn proposal<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut lines: Vec<String> = pairs
        .into_iter()
        .map(|(attr, version)| format!("{attr}={version}"))
        .collect();
    lines.sort();
    lines.join("\n")
}

/// The PR title the tool gives a proposal (`git::update_title`, or a
/// group's `<root> group: update N packages`).
pub fn title(packages: &[ItemPackage], group_root: Option<&str>) -> String {
    match packages {
        [only] => ekapkgs_update::git::update_title(
            &only.attr_path,
            only.current_version.as_deref().unwrap_or("?"),
            &only.proposed_version,
        ),
        _ => format!(
            "{} group: update {} packages",
            group_root.unwrap_or_else(|| packages.first().map_or("?", |p| p.attr_path.as_str())),
            packages.len()
        ),
    }
}

/// The fixes of `rows` the proposed versions resolve: most severe first,
/// one per vulnerability id.
pub fn fixes_for<'a>(rows: &[OpenProposalLike<'_>], fixes: &'a [FixRow]) -> Vec<&'a FixRow> {
    let mut out: Vec<&FixRow> = fixes
        .iter()
        .filter(|f| {
            rows.iter().any(|r| {
                r.repo_name == f.repo_name
                    && r.attr_path == f.attr_path
                    && r.current_version
                        .is_some_and(|current| as_fix(f).fixed_by(current, r.proposed_version))
            })
        })
        .collect();
    out.sort_by(|a, b| {
        VulnSeverity::parse(&b.severity)
            .cmp(&VulnSeverity::parse(&a.severity))
            .then(
                b.cvss_score
                    .unwrap_or(-1.0)
                    .total_cmp(&a.cvss_score.unwrap_or(-1.0)),
            )
            .then_with(|| a.vuln_id.cmp(&b.vuln_id))
    });
    let mut seen = HashSet::new();
    out.retain(|f| seen.insert(f.vuln_id.as_str()));
    out
}

/// The parts of a package row [`fixes_for`] needs.
pub struct OpenProposalLike<'a> {
    pub repo_name: &'a str,
    pub attr_path: &'a str,
    pub current_version: Option<&'a str>,
    pub proposed_version: &'a str,
}

fn as_fix(f: &FixRow) -> SecurityFix {
    SecurityFix {
        vuln_id: f.vuln_id.clone(),
        severity: VulnSeverity::parse(&f.severity),
        cvss_score: f.cvss_score,
        summary: f.summary.clone(),
        version: f.version.clone(),
        latest_version: f.latest_version.clone(),
    }
}

fn severity_rank(s: VulnSeverity) -> u8 {
    match s {
        VulnSeverity::Critical => 4,
        VulnSeverity::High => 3,
        VulnSeverity::Medium => 2,
        VulnSeverity::Low => 1,
        VulnSeverity::Unknown => 0,
    }
}

/// Why a PR with this proposal needs attention, from its latest decision
/// and queue entry. Decisions on another proposal are stale.
pub fn attention(
    proposal: &str,
    decision: Option<&Action>,
    entry: Option<&QueueEntry>,
) -> Option<Attention> {
    let decision = decision.filter(|d| d.proposal.as_deref() == Some(proposal))?;
    let at = |e: &QueueEntry| {
        e.finished_at
            .clone()
            .unwrap_or_else(|| e.updated_at.clone())
    };
    match decision.action.as_str() {
        "request_changes" => Some(Attention {
            kind: "changes_requested".to_owned(),
            by: decision.login.clone(),
            detail: decision.body.clone(),
            at: decision.created_at.clone(),
        }),
        "merge" => entry.filter(|e| e.status == "failed").map(|e| Attention {
            kind: "merge_failed".to_owned(),
            by: e.requested_by.clone(),
            detail: e.detail.clone(),
            at: at(e),
        }),
        "cancel" => Some(Attention {
            kind: "cancelled".to_owned(),
            by: decision.login.clone(),
            detail: entry.and_then(|e| e.detail.clone()),
            at: decision.created_at.clone(),
        }),
        _ => None,
    }
}

/// The review items for `rows` (packages with open proposals), leaving out
/// PRs in `hidden` and PRs whose latest queue entry is live or merged.
pub fn build_items(
    rows: &[OpenProposal],
    fixes: &[FixRow],
    latest_entries: &[QueueEntry],
    decisions: &[Action],
    hidden: &HashSet<PrKey>,
    skipped: &[PrKey],
) -> Vec<ReviewItem> {
    let entries: HashMap<PrKey, &QueueEntry> =
        latest_entries.iter().map(|e| (e.key(), e)).collect();
    let decisions: HashMap<PrKey, &Action> = decisions.iter().map(|a| (a.key(), a)).collect();

    let mut by_pr: BTreeMap<&str, Vec<&OpenProposal>> = BTreeMap::new();
    for row in rows {
        by_pr.entry(row.pr_url.as_str()).or_default().push(row);
    }

    let mut items = Vec::new();
    for (url, group) in by_pr {
        let Some(key) = PrKey::from_url(url) else {
            continue;
        };
        let entry = entries.get(&key).copied();
        if hidden.contains(&key) || entry.is_some_and(|e| e.is_live() || e.status == "merged") {
            continue;
        }
        let packages: Vec<ItemPackage> = group
            .iter()
            .map(|r| ItemPackage {
                attr_path: r.attr_path.clone(),
                pname: r.pname.clone(),
                current_version: r.current_version.clone(),
                proposed_version: r.proposed_version.clone(),
            })
            .collect();
        let like: Vec<OpenProposalLike<'_>> = group
            .iter()
            .map(|r| OpenProposalLike {
                repo_name: &r.repo_name,
                attr_path: &r.attr_path,
                current_version: r.current_version.as_deref(),
                proposed_version: &r.proposed_version,
            })
            .collect();
        let fixed = fixes_for(&like, fixes);
        let top = fixed.first().map(|f| VulnSeverity::parse(&f.severity));
        let proposal = proposal(
            group
                .iter()
                .map(|r| (r.attr_path.as_str(), r.proposed_version.as_str())),
        );
        let group_root = group.iter().find_map(|r| r.group_root.as_deref());
        items.push(ReviewItem {
            title: title(&packages, group_root),
            attention: attention(&proposal, decisions.get(&key).copied(), entry),
            skipped: skipped.contains(&key),
            repo_name: group[0].repo_name.clone(),
            url: url.to_owned(),
            severity: top.map(|s| s.as_str().to_owned()),
            severity_rank: top.map_or(0, severity_rank),
            max_score: fixed.iter().filter_map(|f| f.cvss_score).reduce(f64::max),
            fixes: fixed.len(),
            proposed_at: group.iter().filter_map(|r| r.last_attempted.clone()).min(),
            rebuild_count: group.iter().filter_map(|r| r.rebuild_count).max(),
            packages,
            key,
        });
    }
    order(&mut items, skipped);
    items
}

/// Sort `items` into review order (see the module docs).
pub fn order(items: &mut [ReviewItem], skipped: &[PrKey]) {
    let bucket = |i: &ReviewItem| -> (u8, usize) {
        if let Some(pos) = skipped.iter().position(|k| *k == i.key) {
            (2, pos)
        } else if i.attention.is_some() {
            (1, 0)
        } else {
            (0, 0)
        }
    };
    items.sort_by(|a, b| {
        bucket(a)
            .cmp(&bucket(b))
            .then(b.severity_rank.cmp(&a.severity_rank))
            .then(
                b.max_score
                    .unwrap_or(-1.0)
                    .total_cmp(&a.max_score.unwrap_or(-1.0)),
            )
            .then_with(|| match (&a.proposed_at, &b.proposed_at) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// The PR after `current` in `items` (the first one when `current` is not
/// listed). `None` at the end of the list.
pub fn next_after<'a>(items: &'a [ReviewItem], current: &PrKey) -> Option<&'a ReviewItem> {
    match items.iter().position(|i| i.key == *current) {
        Some(pos) => items.get(pos + 1),
        None => items.first(),
    }
}

/// The first PR other than `current`: where a reviewer goes after deciding
/// on `current`.
pub fn first_other<'a>(items: &'a [ReviewItem], current: &PrKey) -> Option<&'a ReviewItem> {
    items.iter().find(|i| i.key != *current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pr: i64, attr: &str, current: &str, proposed: &str, at: &str) -> OpenProposal {
        OpenProposal {
            repo_name: String::new(),
            attr_path: attr.to_owned(),
            pname: None,
            current_version: Some(current.to_owned()),
            proposed_version: proposed.to_owned(),
            pr_url: format!("https://github.com/o/r/pull/{pr}"),
            pr_number: pr,
            rebuild_count: Some(1),
            last_attempted: Some(at.to_owned()),
            group_root: None,
        }
    }

    fn fix(
        attr: &str,
        id: &str,
        severity: &str,
        score: f64,
        version: &str,
        latest: &str,
    ) -> FixRow {
        FixRow {
            repo_name: String::new(),
            attr_path: attr.to_owned(),
            vuln_id: id.to_owned(),
            severity: severity.to_owned(),
            cvss_score: Some(score),
            summary: None,
            version: version.to_owned(),
            latest_version: Some(latest.to_owned()),
        }
    }

    fn entry(pr: i64, status: &str) -> QueueEntry {
        QueueEntry {
            id: pr,
            repo_name: String::new(),
            owner: "o".to_owned(),
            repo: "r".to_owned(),
            pr_number: pr,
            title: String::new(),
            head_sha: "abc".to_owned(),
            requested_by: "alice".to_owned(),
            status: status.to_owned(),
            detail: Some("checks failed: build".to_owned()),
            checks: 1,
            queued_at: "2026-12-01T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-01T00:00:00.000Z".to_owned(),
            next_check_at: None,
            finished_at: None,
            merge_sha: None,
        }
    }

    fn decision(pr: i64, action: &str, proposal: &str) -> Action {
        Action {
            id: pr,
            repo_name: String::new(),
            owner: "o".to_owned(),
            repo: "r".to_owned(),
            pr_number: pr,
            head_sha: None,
            proposal: Some(proposal.to_owned()),
            login: "bob".to_owned(),
            action: action.to_owned(),
            body: Some("please fix".to_owned()),
            created_at: "2026-12-02T00:00:00.000Z".to_owned(),
        }
    }

    fn numbers(items: &[ReviewItem]) -> Vec<i64> {
        items.iter().map(|i| i.key.number).collect()
    }

    #[test]
    fn security_fixes_first_then_oldest() {
        let rows = vec![
            row(1, "a", "1", "2", "2026-12-01"),
            row(2, "b", "1", "2", "2026-11-01"),
            row(3, "c", "1", "2", "2026-12-05"),
            row(4, "d", "1", "2", "2026-12-06"),
            row(5, "e", "1", "2", "2026-10-01"),
        ];
        let fixes = vec![
            fix("c", "CVE-1", "high", 7.5, "1", "2"),
            fix("d", "CVE-2", "critical", 9.8, "1", "2"),
            fix("d", "CVE-3", "low", 2.0, "1", "2"),
            // Scanned at another version: proves nothing.
            fix("a", "CVE-4", "critical", 9.9, "0.9", "2"),
            // Fixed only by a newer release than the one proposed.
            fix("e", "CVE-5", "critical", 9.9, "1", "3"),
        ];
        let items = build_items(&rows, &fixes, &[], &[], &HashSet::new(), &[]);
        assert_eq!(numbers(&items), [4, 3, 5, 2, 1]);
        assert_eq!(items[0].severity.as_deref(), Some("critical"));
        assert_eq!(items[0].fixes, 2);
        assert_eq!(items[0].max_score, Some(9.8));
        assert_eq!(items[2].severity, None);
        assert_eq!(items[0].title, "d: 1 -> 2");
    }

    #[test]
    fn group_prs_are_one_item() {
        let mut a = row(7, "aws-c-common", "0.1", "0.2", "2026-12-03");
        let mut b = row(7, "aws-c-io", "0.5", "0.6", "2026-12-02");
        a.group_root = Some("aws-crt-cpp".to_owned());
        b.group_root = Some("aws-crt-cpp".to_owned());
        b.rebuild_count = Some(40);
        let items = build_items(&[a, b], &[], &[], &[], &HashSet::new(), &[]);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.title, "aws-crt-cpp group: update 2 packages");
        assert_eq!(item.packages.len(), 2);
        assert_eq!(item.proposed_at.as_deref(), Some("2026-12-02"));
        assert_eq!(item.rebuild_count, Some(40));
    }

    #[test]
    fn queued_merged_and_hidden_prs_are_left_out() {
        let rows = vec![
            row(1, "a", "1", "2", "2026-12-01"),
            row(2, "b", "1", "2", "2026-12-02"),
            row(3, "c", "1", "2", "2026-12-03"),
            row(4, "d", "1", "2", "2026-12-04"),
            row(5, "e", "1", "2", "2026-12-05"),
            row(6, "f", "1", "2", "2026-12-06"),
        ];
        let entries = vec![
            entry(1, "queued"),
            entry(2, "waiting"),
            entry(3, "merging"),
            entry(4, "merged"),
            entry(5, "failed"),
        ];
        let hidden = HashSet::from([PrKey::new("o", "r", 6)]);
        let items = build_items(&rows, &[], &entries, &[], &hidden, &[]);
        assert_eq!(numbers(&items), [5]);
        // A failed merge without the decision behind it needs no attention.
        assert_eq!(items[0].attention, None);
    }

    #[test]
    fn decisions_on_the_current_proposal_need_attention() {
        let rows = vec![
            row(1, "a", "1", "2", "2026-12-01"),
            row(2, "b", "1", "2", "2026-12-02"),
            row(3, "c", "1", "2", "2026-12-03"),
            row(4, "d", "1", "3", "2026-12-04"),
            row(5, "e", "1", "2", "2026-12-05"),
        ];
        let entries = vec![entry(2, "failed"), entry(3, "cancelled")];
        let decisions = vec![
            decision(1, "request_changes", "a=2"),
            decision(2, "merge", "b=2"),
            decision(3, "cancel", "c=2"),
            // The bot proposed 3 since: stale.
            decision(4, "request_changes", "d=2"),
        ];
        let items = build_items(&rows, &[], &entries, &decisions, &HashSet::new(), &[]);
        assert_eq!(numbers(&items), [4, 5, 1, 2, 3]);
        let kinds: Vec<Option<&str>> = items
            .iter()
            .map(|i| i.attention.as_ref().map(|a| a.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                None,
                None,
                Some("changes_requested"),
                Some("merge_failed"),
                Some("cancelled")
            ]
        );
        assert_eq!(items[3].attention.as_ref().unwrap().by, "alice");
        assert_eq!(
            items[3].attention.as_ref().unwrap().detail.as_deref(),
            Some("checks failed: build")
        );
    }

    #[test]
    fn skipped_prs_go_last_in_skip_order() {
        let rows = vec![
            row(1, "a", "1", "2", "2026-12-01"),
            row(2, "b", "1", "2", "2026-12-02"),
            row(3, "c", "1", "2", "2026-12-03"),
        ];
        let skipped = [PrKey::new("o", "r", 2), PrKey::new("o", "r", 1)];
        let items = build_items(&rows, &[], &[], &[], &HashSet::new(), &skipped);
        assert_eq!(numbers(&items), [3, 2, 1]);
        assert!(items[1].skipped && items[2].skipped && !items[0].skipped);
    }

    #[test]
    fn next_and_first_other() {
        let rows = vec![
            row(1, "a", "1", "2", "2026-12-01"),
            row(2, "b", "1", "2", "2026-12-02"),
        ];
        let items = build_items(&rows, &[], &[], &[], &HashSet::new(), &[]);
        let one = PrKey::new("o", "r", 1);
        let two = PrKey::new("o", "r", 2);
        let unknown = PrKey::new("o", "r", 9);
        assert_eq!(next_after(&items, &one).map(|i| i.key.number), Some(2));
        assert!(next_after(&items, &two).is_none());
        assert_eq!(next_after(&items, &unknown).map(|i| i.key.number), Some(1));
        assert_eq!(first_other(&items, &one).map(|i| i.key.number), Some(2));
        assert_eq!(first_other(&items, &two).map(|i| i.key.number), Some(1));
        assert!(first_other(&items[..1], &one).is_none());
    }

    #[test]
    fn proposals_are_sorted_lines() {
        assert_eq!(proposal([("b", "2"), ("a", "1")]), "a=1\nb=2");
        assert_eq!(proposal(std::iter::empty()), "");
    }
}
