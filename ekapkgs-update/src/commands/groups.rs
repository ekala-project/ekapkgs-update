//! `groups`: show update groups (`passthru.ekapkgs-update.parent`).
//!
//! List mode prints one line per group (members, pending members, the open
//! group PR, the last group failure). Detail mode, given a root or any
//! member, prints the group's tree from `group_parent` with each member's
//! state. Loading is [`Database::grouped_packages`]; everything else here is
//! pure.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use anyhow::bail;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::commands::run::preservation::{repo_from_label, repo_label};
use crate::database::{Database, GroupedPackage};
use crate::groups::parse_failure_message;

/// Output format of `groups`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum GroupsFormat {
    #[default]
    Text,
    Json,
}

/// The last failure of a group, from the members' latest failure logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastGroupFailure {
    /// The member that failed the group.
    pub member: String,
    pub phase: String,
    pub at: Option<DateTime<Utc>>,
    /// The failing member's own `last_error`, while it is still `failed`.
    pub member_error: Option<String>,
}

/// One line of list mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupSummary {
    pub repo: String,
    pub root: String,
    pub members: usize,
    /// Members with a newer upstream release that the next group update
    /// includes ([`crate::database::GroupMember::pending_update`]).
    pub pending: usize,
    /// The open PR shared by most members.
    pub pr: Option<String>,
    /// Other open PRs of members (e.g. single-package PRs not yet superseded).
    pub other_prs: usize,
    pub last_failure: Option<LastGroupFailure>,
}

/// A node of the group tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeNode {
    pub attr: String,
    pub depth: usize,
    /// Whether `attr` has an `updates` row; a parent without one is only a
    /// group label.
    pub tracked: bool,
    /// Not reachable from the root through `group_parent`.
    pub detached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    pub pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_version: Option<String>,
    /// End of the backoff, while it is in the future.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_until: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Detail mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupDetail {
    #[serde(flatten)]
    pub summary: GroupSummary,
    pub tree: Vec<TreeNode>,
}

/// Show update groups (see the module docs).
pub async fn groups(
    database_path: String,
    repo: Option<String>,
    target: Option<String>,
    format: GroupsFormat,
) -> anyhow::Result<()> {
    let expanded = shellexpand::tilde(&database_path).to_string();
    let db = Database::new(&expanded).await?;
    let rows = db
        .grouped_packages(repo.as_deref().map(repo_from_label))
        .await?;
    let now = Utc::now();
    let groups = split_groups(&rows);

    let Some(target) = target else {
        let summaries: Vec<GroupSummary> = groups
            .iter()
            .map(|((repo, root), members)| summarize(repo, root, members, now))
            .collect();
        match format {
            GroupsFormat::Json => println!("{}", serde_json::to_string_pretty(&summaries)?),
            GroupsFormat::Text => print!("{}", render_list(&summaries)),
        }
        return Ok(());
    };

    let selected = select_groups(&groups, &target);
    if selected.is_empty() {
        bail!("{target} is not in any update group");
    }
    let details: Vec<GroupDetail> = selected
        .iter()
        .map(|(repo, root)| {
            let members = &groups[&(*repo, *root)];
            GroupDetail {
                summary: summarize(repo, root, members, now),
                tree: tree(root, members, now),
            }
        })
        .collect();
    match format {
        GroupsFormat::Json => println!("{}", serde_json::to_string_pretty(&details)?),
        GroupsFormat::Text => {
            let text: Vec<String> = details.iter().map(render_detail).collect();
            print!("{}", text.join("\n"));
        },
    }
    Ok(())
}

/// Rows by `(repo, root)`.
fn split_groups(rows: &[GroupedPackage]) -> BTreeMap<(&str, &str), Vec<&GroupedPackage>> {
    let mut groups: BTreeMap<(&str, &str), Vec<&GroupedPackage>> = BTreeMap::new();
    for row in rows {
        groups
            .entry((row.repo_name.as_str(), row.group_root.as_str()))
            .or_default()
            .push(row);
    }
    groups
}

/// The groups `target` (a root or a member) is in.
fn select_groups<'a>(
    groups: &BTreeMap<(&'a str, &'a str), Vec<&GroupedPackage>>,
    target: &str,
) -> Vec<(&'a str, &'a str)> {
    groups
        .iter()
        .filter(|((_, root), members)| {
            *root == target || members.iter().any(|m| m.attr_path == target)
        })
        .map(|(key, _)| *key)
        .collect()
}

fn summarize(
    repo: &str,
    root: &str,
    members: &[&GroupedPackage],
    now: DateTime<Utc>,
) -> GroupSummary {
    let mut prs: HashMap<&str, usize> = HashMap::new();
    for pr in members.iter().filter_map(|m| m.open_pr()) {
        *prs.entry(pr).or_default() += 1;
    }
    let pr = prs
        .iter()
        .max_by(|(a, x), (b, y)| x.cmp(y).then_with(|| b.cmp(a)))
        .map(|(pr, _)| (*pr).to_owned());
    GroupSummary {
        repo: repo_label(repo).to_owned(),
        root: root.to_owned(),
        members: members.len(),
        pending: members
            .iter()
            .filter(|m| m.member().pending_update(now).is_some())
            .count(),
        pr,
        other_prs: prs.len().saturating_sub(1),
        last_failure: last_failure(root, members),
    }
}

/// The latest `group <root> failed: <attr> (<phase>)` among the members'
/// latest failure logs.
fn last_failure(root: &str, members: &[&GroupedPackage]) -> Option<LastGroupFailure> {
    let (at, cause) = members
        .iter()
        .filter_map(|m| {
            let cause = parse_failure_message(m.last_log_line.as_deref()?)?;
            (cause.root == root).then_some((m.last_log_at, cause))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))?;
    let member_error = members
        .iter()
        .find(|m| m.attr_path == cause.attr && m.status == "failed")
        .and_then(|m| m.last_error.clone());
    Some(LastGroupFailure {
        member: cause.attr,
        phase: cause.phase,
        at,
        member_error,
    })
}

/// The group's tree from `group_parent`, depth first from the root
/// (children alphabetical). Parents without a row are label nodes; members
/// the root doesn't reach are appended as `detached`.
fn tree<'a>(root: &'a str, members: &[&'a GroupedPackage], now: DateTime<Utc>) -> Vec<TreeNode> {
    let rows: HashMap<&str, &GroupedPackage> =
        members.iter().map(|&m| (m.attr_path.as_str(), m)).collect();
    let mut children: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for &m in members {
        if let Some(parent) = m.group_parent.as_deref().filter(|p| *p != m.attr_path) {
            children.entry(parent).or_default().insert(&m.attr_path);
        }
    }

    // The topmost unseen ancestor of a member the root doesn't reach (a
    // label parent included), so a detached subtree keeps its shape.
    let top_of = |start: &'a str, seen: &BTreeSet<&str>| {
        let mut cur = start;
        let mut path = BTreeSet::new();
        while path.insert(cur) {
            match rows.get(cur).and_then(|r| r.group_parent.as_deref()) {
                Some(parent) if !seen.contains(parent) => cur = parent,
                _ => break,
            }
        }
        cur
    };

    let mut nodes = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut start = Some((root, false));
    while let Some((top, detached)) = start.take() {
        let mut stack = vec![(top, 0)];
        while let Some((attr, depth)) = stack.pop() {
            if !seen.insert(attr) {
                continue;
            }
            nodes.push(node(attr, depth, detached, rows.get(attr).copied(), now));
            if let Some(kids) = children.get(attr) {
                stack.extend(kids.iter().rev().map(|k| (*k, depth + 1)));
            }
        }
        start = members
            .iter()
            .map(|&m| m.attr_path.as_str())
            .find(|a| !seen.contains(a))
            .map(|a| (top_of(a, &seen), true));
    }
    nodes
}

fn node(
    attr: &str,
    depth: usize,
    detached: bool,
    row: Option<&GroupedPackage>,
    now: DateTime<Utc>,
) -> TreeNode {
    let Some(row) = row else {
        return TreeNode {
            attr: attr.to_owned(),
            depth,
            tracked: false,
            detached,
            status: None,
            current_version: None,
            latest_version: None,
            pending: false,
            failed_version: None,
            skipped_version: None,
            backoff_until: None,
            pr: None,
            last_error: None,
        };
    };
    TreeNode {
        attr: attr.to_owned(),
        depth,
        tracked: true,
        detached,
        status: Some(row.status.clone()),
        current_version: row.current_version.clone(),
        latest_version: row.latest_upstream_version.clone(),
        pending: row.member().pending_update(now).is_some(),
        failed_version: row.failed_version.clone(),
        skipped_version: row.skipped_version.clone(),
        backoff_until: row.next_attempt.filter(|next| *next > now),
        pr: row.open_pr().map(str::to_owned),
        last_error: row
            .last_error
            .clone()
            .filter(|_| row.status == "failed" || row.status == "upstream_error"),
    }
}

fn time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn render_failure(failure: &LastGroupFailure) -> String {
    let mut text = format!("{} ({})", failure.member, failure.phase);
    if let Some(at) = failure.at {
        let _ = write!(text, " at {}", time(at));
    }
    text
}

fn render_pr(summary: &GroupSummary) -> String {
    match (&summary.pr, summary.other_prs) {
        (Some(pr), 0) => pr.clone(),
        (Some(pr), n) => format!("{pr} (+{n} other)"),
        (None, _) => "-".to_owned(),
    }
}

/// List mode as an aligned table.
pub fn render_list(summaries: &[GroupSummary]) -> String {
    if summaries.is_empty() {
        return "No update groups.\n".to_owned();
    }
    let header = [
        "REPO",
        "ROOT",
        "MEMBERS",
        "PENDING",
        "PR",
        "LAST GROUP FAILURE",
    ];
    let rows: Vec<[String; 6]> = summaries
        .iter()
        .map(|s| {
            [
                s.repo.clone(),
                s.root.clone(),
                s.members.to_string(),
                s.pending.to_string(),
                render_pr(s),
                s.last_failure
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), render_failure),
            ]
        })
        .collect();
    let mut widths = header.map(str::len);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &[&str]| {
        let mut text = String::new();
        for (i, (cell, w)) in cells.iter().zip(widths).enumerate() {
            if i + 1 == cells.len() {
                text.push_str(cell);
            } else {
                let _ = write!(text, "{cell:w$}  ");
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(&header);
    for row in &rows {
        line(&row.each_ref().map(String::as_str));
    }
    out
}

/// Detail mode: summary, then the tree, two spaces per level.
pub fn render_detail(detail: &GroupDetail) -> String {
    let s = &detail.summary;
    let mut out = String::new();
    let _ = writeln!(out, "Group {} (repo {})", s.root, s.repo);
    let _ = writeln!(out, "Members: {} ({} pending)", s.members, s.pending);
    let _ = writeln!(out, "PR:      {}", render_pr(s));
    match &s.last_failure {
        Some(f) => {
            let _ = writeln!(out, "Last group failure: caused by {}", render_failure(f));
            if let Some(error) = &f.member_error {
                let _ = writeln!(out, "  {}: {error}", f.member);
            }
        },
        None => {
            let _ = writeln!(out, "Last group failure: -");
        },
    }
    out.push('\n');
    for n in &detail.tree {
        let indent = "  ".repeat(n.depth);
        let mut line = format!("{indent}{}", n.attr);
        if !n.tracked {
            line.push_str("  (label: no tracked package)");
        } else {
            let _ = write!(line, "  [{}]", n.status.as_deref().unwrap_or("?"));
            let current = n.current_version.as_deref().unwrap_or("?");
            match n.latest_version.as_deref() {
                Some(latest) if latest != current => {
                    let _ = write!(line, " {current} -> {latest}");
                },
                _ => {
                    let _ = write!(line, " {current}");
                },
            }
            if n.pending {
                line.push_str(" (pending)");
            }
            let mut notes = Vec::new();
            if let Some(v) = &n.failed_version {
                notes.push(format!("failed {v}"));
            }
            if let Some(v) = &n.skipped_version {
                notes.push(format!("skipped {v}"));
            }
            if let Some(until) = n.backoff_until {
                notes.push(format!("backoff until {}", time(until)));
            }
            if let Some(pr) = &n.pr {
                notes.push(format!("PR {pr}"));
            }
            if !notes.is_empty() {
                let _ = write!(line, "  {}", notes.join(", "));
            }
        }
        if n.detached {
            line.push_str("  (not reachable from the root)");
        }
        out.push_str(&line);
        out.push('\n');
        if let Some(error) = &n.last_error {
            let _ = writeln!(out, "{indent}    error: {error}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::database::{FailedUpdate, PackageInfo};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn row(attr: &str, parent: Option<&str>, current: &str, latest: &str) -> GroupedPackage {
        GroupedPackage {
            repo_name: "core".to_owned(),
            attr_path: attr.to_owned(),
            group_parent: parent.map(str::to_owned),
            group_root: "aws-crt-cpp".to_owned(),
            status: if current == latest {
                "up_to_date"
            } else {
                "outdated"
            }
            .to_owned(),
            current_version: Some(current.to_owned()),
            latest_upstream_version: Some(latest.to_owned()),
            proposed_version: None,
            pr_url: None,
            failed_version: None,
            skipped_version: None,
            next_attempt: None,
            last_error: None,
            last_log_line: None,
            last_log_at: None,
        }
    }

    fn failed(
        mut r: GroupedPackage,
        version: &str,
        log: &str,
        at: DateTime<Utc>,
    ) -> GroupedPackage {
        r.status = "failed".to_owned();
        r.failed_version = Some(version.to_owned());
        r.next_attempt = Some(at + Duration::days(2));
        r.last_error = Some(format!("build: {log}"));
        r.last_log_line = Some(log.to_owned());
        r.last_log_at = Some(at);
        r
    }

    /// aws-crt-cpp (root) ← aws-c-io ← aws-c-cal; aws-c-common → label
    /// `aws-c-base` (no row) → root.
    fn fixture() -> Vec<GroupedPackage> {
        let t = now() - Duration::hours(3);
        vec![
            row("aws-c-cal", Some("aws-c-io"), "0.7.0", "0.7.0"),
            row("aws-c-common", Some("aws-c-base"), "0.9.0", "0.10.0"),
            failed(
                row("aws-c-io", Some("aws-crt-cpp"), "0.14.0", "0.15.0"),
                "0.15.0",
                "error: boom",
                t,
            ),
            failed(
                row("aws-crt-cpp", None, "0.29.0", "0.30.0"),
                "0.30.0",
                "group aws-crt-cpp failed: aws-c-io (build): error: boom",
                t,
            ),
        ]
    }

    #[test]
    fn summary_counts_pending_members_and_finds_the_culprit() {
        let rows = fixture();
        let groups = split_groups(&rows);
        let members = &groups[&("core", "aws-crt-cpp")];
        let summary = summarize("core", "aws-crt-cpp", members, now());
        assert_eq!(summary.members, 4);
        // aws-c-common is pending; aws-c-io and the root back off for the
        // version that failed; aws-c-cal is up to date.
        assert_eq!(summary.pending, 1);
        let failure = summary.last_failure.unwrap();
        assert_eq!(failure.member, "aws-c-io");
        assert_eq!(failure.phase, "build");
        assert_eq!(failure.member_error.as_deref(), Some("build: error: boom"));
    }

    #[test]
    fn group_pr_is_the_one_most_members_share() {
        let mut rows = fixture();
        for (r, pr) in rows.iter_mut().zip(["a", "b", "b", "c"]) {
            r.proposed_version = Some("x".to_owned());
            r.pr_url = Some(format!("https://example.org/pull/{pr}"));
        }
        // A merged PR (no proposed_version) is not open.
        rows[3].proposed_version = None;
        let groups = split_groups(&rows);
        let summary = summarize(
            "core",
            "aws-crt-cpp",
            &groups[&("core", "aws-crt-cpp")],
            now(),
        );
        assert_eq!(summary.pr.as_deref(), Some("https://example.org/pull/b"));
        assert_eq!(summary.other_prs, 1);
    }

    #[test]
    fn tree_follows_group_parent_and_shows_labels() {
        let rows = fixture();
        let groups = split_groups(&rows);
        let nodes = tree("aws-crt-cpp", &groups[&("core", "aws-crt-cpp")], now());
        let shape: Vec<(&str, usize, bool, bool)> = nodes
            .iter()
            .map(|n| (n.attr.as_str(), n.depth, n.tracked, n.detached))
            .collect();
        // The label `aws-c-base` has no row and no parent of its own, so its
        // subtree is not reachable from the root; it is shown below it.
        assert_eq!(
            shape,
            [
                ("aws-crt-cpp", 0, true, false),
                ("aws-c-io", 1, true, false),
                ("aws-c-cal", 2, true, false),
                ("aws-c-base", 0, false, true),
                ("aws-c-common", 1, true, true),
            ]
        );

        // With the label as root (all members point to it), it is shown as a
        // label node.
        let mut rows = fixture();
        for r in &mut rows {
            r.group_root = "aws-c-base".to_owned();
            if r.attr_path == "aws-crt-cpp" {
                r.group_parent = Some("aws-c-base".to_owned());
            }
        }
        let groups = split_groups(&rows);
        let nodes = tree("aws-c-base", &groups[&("core", "aws-c-base")], now());
        let shape: Vec<(&str, usize, bool)> = nodes
            .iter()
            .map(|n| (n.attr.as_str(), n.depth, n.tracked))
            .collect();
        assert_eq!(
            shape,
            [
                ("aws-c-base", 0, false),
                ("aws-c-common", 1, true),
                ("aws-crt-cpp", 1, true),
                ("aws-c-io", 2, true),
                ("aws-c-cal", 3, true),
            ]
        );
    }

    #[test]
    fn tree_survives_cycles() {
        let mut a = row("a", Some("b"), "1", "1");
        let mut b = row("b", Some("a"), "1", "1");
        a.group_root = "a".to_owned();
        b.group_root = "a".to_owned();
        let rows = [a, b];
        let groups = split_groups(&rows);
        let nodes = tree("a", &groups[&("core", "a")], now());
        let shape: Vec<(&str, usize)> = nodes.iter().map(|n| (n.attr.as_str(), n.depth)).collect();
        assert_eq!(shape, [("a", 0), ("b", 1)]);
    }

    #[test]
    fn select_groups_by_root_or_member() {
        let rows = fixture();
        let groups = split_groups(&rows);
        for (target, expected) in [
            ("aws-crt-cpp", vec![("core", "aws-crt-cpp")]),
            ("aws-c-cal", vec![("core", "aws-crt-cpp")]),
            ("hello", vec![]),
        ] {
            assert_eq!(select_groups(&groups, target), expected, "{target}");
        }
    }

    #[test]
    fn renders_list_and_detail() {
        let rows = fixture();
        let groups = split_groups(&rows);
        let members = &groups[&("core", "aws-crt-cpp")];
        let summary = summarize("core", "aws-crt-cpp", members, now());
        assert_eq!(
            render_list(std::slice::from_ref(&summary)),
            "REPO  ROOT         MEMBERS  PENDING  PR  LAST GROUP FAILURE\n\
             core  aws-crt-cpp  4        1        -   aws-c-io (build) at 2026-12-09 09:00 UTC\n"
        );
        assert_eq!(render_list(&[]), "No update groups.\n");

        let detail = GroupDetail {
            summary,
            tree: tree("aws-crt-cpp", members, now()),
        };
        assert_eq!(
            render_detail(&detail),
            "Group aws-crt-cpp (repo core)\n\
             Members: 4 (1 pending)\n\
             PR:      -\n\
             Last group failure: caused by aws-c-io (build) at 2026-12-09 09:00 UTC\n\
             \x20 aws-c-io: build: error: boom\n\
             \n\
             aws-crt-cpp  [failed] 0.29.0 -> 0.30.0  failed 0.30.0, backoff until 2026-12-11 09:00 UTC\n\
             \x20   error: build: group aws-crt-cpp failed: aws-c-io (build): error: boom\n\
             \x20 aws-c-io  [failed] 0.14.0 -> 0.15.0  failed 0.15.0, backoff until 2026-12-11 09:00 UTC\n\
             \x20     error: build: error: boom\n\
             \x20   aws-c-cal  [up_to_date] 0.7.0\n\
             aws-c-base  (label: no tracked package)  (not reachable from the root)\n\
             \x20 aws-c-common  [outdated] 0.9.0 -> 0.10.0 (pending)  (not reachable from the root)\n"
        );
    }

    #[tokio::test]
    async fn loads_groups_and_the_latest_failure_log() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let db = Database::from(pool);
        for (attr, current, latest) in [
            ("aws-c-io", "0.14.0", "0.15.0"),
            ("aws-crt-cpp", "0.29.0", "0.30.0"),
            ("hello", "2.12", "2.13"),
        ] {
            db.upsert_package_info("core", attr, current, &PackageInfo::default())
                .await
                .unwrap();
            db.record_update_available("core", attr, current, latest)
                .await
                .unwrap();
        }
        let parents = BTreeMap::from([("aws-c-io".to_owned(), "aws-crt-cpp".to_owned())]);
        let roots = crate::groups::resolve_roots(&parents);
        db.replace_groups("core", &parents, &roots).await.unwrap();
        let message = crate::groups::failure_message("aws-crt-cpp", "aws-c-io", "build");
        for (attr, log) in [
            ("aws-c-io", "error: boom".to_owned()),
            ("aws-crt-cpp", format!("{message}: boom\n\nerror: boom")),
        ] {
            db.record_failed_update(&FailedUpdate {
                repo_name: "core",
                attr_path: attr,
                drv_path: None,
                session_id: None,
                old_version: None,
                new_version: Some("x"),
                error_log: &log,
                phase: Some("build"),
                error_type: None,
            })
            .await
            .unwrap();
        }

        let rows = db.grouped_packages(Some("core")).await.unwrap();
        let attrs: Vec<&str> = rows.iter().map(|r| r.attr_path.as_str()).collect();
        assert_eq!(attrs, ["aws-c-io", "aws-crt-cpp"]);
        assert!(db.grouped_packages(Some("")).await.unwrap().is_empty());
        assert_eq!(db.grouped_packages(None).await.unwrap(), rows);
        assert_eq!(
            rows[1].last_log_line.as_deref(),
            Some(format!("{message}: boom").as_str())
        );
        let groups = split_groups(&rows);
        let failure = last_failure("aws-crt-cpp", &groups[&("core", "aws-crt-cpp")]).unwrap();
        assert_eq!(failure.member, "aws-c-io");

        assert_eq!(
            db.group_of(None, "aws-c-io").await.unwrap(),
            [("core".to_owned(), "aws-crt-cpp".to_owned())]
        );
        assert!(db.group_of(None, "hello").await.unwrap().is_empty());
        assert!(db.group_of(Some(""), "aws-c-io").await.unwrap().is_empty());
    }
}
