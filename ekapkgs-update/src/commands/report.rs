//! Report command for generating categorized failure summaries
//!
//! Queries the `update_logs` table for packages that are still failing (their
//! `updates` row is `failed`), keeps the newest log per (repo, attr), groups
//! them by failure category (the stored `failure_category`, see
//! [`crate::failure_category`]) and renders a markdown report.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Context;
use chrono::Utc;

use crate::database::{Database, UpdateLog};
use crate::failure_category::{self, FailureCategory, FailureInput};

/// The failure category of a log: the stored `failure_category`, else (a
/// row not classified yet, or a name this build doesn't know) the classifier
/// run on the stored log.
fn log_category(log: &UpdateLog) -> FailureCategory {
    log.failure_category
        .as_deref()
        .and_then(FailureCategory::parse)
        .unwrap_or_else(|| {
            failure_category::classify(&FailureInput {
                log: &log.error_log,
                error_type: log.error_type.as_deref(),
                phase: log.phase.as_deref(),
                attr_path: &log.attr_path,
                pname: None,
                drv_path: Some(&log.drv_path),
                new_version: log.new_version.as_deref(),
            })
            .category
        })
}

/// Generate a categorized failure report
pub async fn report(
    database_path: String,
    repo: Option<String>,
    package_pattern: Option<String>,
    since_days: Option<u32>,
    output: Option<PathBuf>,
) -> anyhow::Result<()> {
    let expanded_path = shellexpand::tilde(&database_path).to_string();
    let db = Database::new(&expanded_path).await?;

    let since = since_days.map(|days| Utc::now() - chrono::Duration::days(days as i64));

    let repo_name = repo
        .as_deref()
        .map(crate::commands::run::preservation::repo_from_label);
    let logs = db
        .query_failed_logs(repo_name, package_pattern.as_deref(), since, None, true)
        .await
        .context("Failed to query failed update logs")?;

    let deduped = newest_per_package(logs);

    if deduped.is_empty() {
        println!("No failed updates found.");
        return Ok(());
    }

    let markdown = render_markdown(&deduped);

    if let Some(path) = output {
        tokio::fs::write(&path, &markdown)
            .await
            .with_context(|| format!("write report to {}", path.display()))?;
        println!("Report written to {}", path.display());
    } else {
        print!("{markdown}");
    }

    Ok(())
}

/// Keep the newest log of each (repo, attr) package. `logs` must be ordered
/// newest first (as `query_failed_logs` returns them).
fn newest_per_package(logs: Vec<UpdateLog>) -> Vec<UpdateLog> {
    let mut seen = HashSet::new();
    logs.into_iter()
        .filter(|log| seen.insert((log.repo_name.clone(), log.attr_path.clone())))
        .collect()
}

/// `repo:attr` in multi-repo mode, plain `attr` otherwise.
fn package_name(log: &UpdateLog) -> String {
    if log.repo_name.is_empty() {
        log.attr_path.clone()
    } else {
        format!("{}:{}", log.repo_name, log.attr_path)
    }
}

/// Render a categorized markdown report from deduplicated failure logs
fn render_markdown(logs: &[UpdateLog]) -> String {
    // Categories in `FailureCategory::ALL` order.
    let mut categories: Vec<(FailureCategory, Vec<&UpdateLog>)> = FailureCategory::ALL
        .iter()
        .map(|&cat| (cat, Vec::new()))
        .collect();

    for log in logs {
        let cat = log_category(log);
        if let Some(entry) = categories.iter_mut().find(|(name, _)| *name == cat) {
            entry.1.push(log);
        }
    }

    // Sort entries within each category by attr_path
    for (_, entries) in &mut categories {
        entries.sort_by(|a, b| (&a.attr_path, &a.repo_name).cmp(&(&b.attr_path, &b.repo_name)));
    }

    let mut out = String::new();
    out.push_str("# Failed Updates\n\n");
    out.push_str(&format!("Total: {} packages failed\n", logs.len()));

    for (category, entries) in &categories {
        if entries.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "\n## {} ({})\n\n{}\n\n",
            category.as_str(),
            entries.len(),
            category.description()
        ));
        out.push_str("| Package | Old | New |\n");
        out.push_str("|---------|-----|-----|\n");
        for log in entries {
            let old = log.old_version.as_deref().unwrap_or("?");
            let new = log.new_version.as_deref().unwrap_or("?");
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                package_name(log),
                old,
                new
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed_log(attr: &str, error_log: &str, category: Option<&str>) -> UpdateLog {
        UpdateLog {
            drv_path: format!("/nix/store/{attr}.drv"),
            attr_path: attr.to_owned(),
            timestamp: "2026-07-08T00:00:00Z".to_owned(),
            status: "failed".to_owned(),
            error_log: error_log.to_owned(),
            old_version: Some("1.0".to_owned()),
            new_version: Some("2.0".to_owned()),
            repo_name: String::new(),
            session_id: None,
            phase: None,
            error_type: None,
            failure_category: category.map(str::to_owned),
        }
    }

    /// The stored category wins; unclassified rows (and names this build
    /// doesn't know) are classified from their log.
    #[test]
    fn log_category_prefers_the_stored_column() {
        let timeout = "nix-build timed out after 600 seconds (build timeout) and was killed";
        let cases: &[(&str, Option<&str>, FailureCategory)] = &[
            ("anything", Some("patch"), FailureCategory::Patch),
            (timeout, Some("compile"), FailureCategory::Compile),
            (timeout, None, FailureCategory::Timeout),
            (timeout, Some("no-such-category"), FailureCategory::Timeout),
        ];
        for &(error_log, stored, expected) in cases {
            assert_eq!(
                log_category(&failed_log("hello", error_log, stored)),
                expected,
                "{error_log} / {stored:?}"
            );
        }
    }

    #[test]
    fn test_render_markdown() {
        let mut world = failed_log("world", "something unexpected", Some("upstream_api"));
        world.old_version = Some("3.0".to_owned());
        world.new_version = Some("4.0".to_owned());
        let logs = vec![
            failed_log("hello", "error: builder failed", Some("compile")),
            world,
            failed_log("zlib", "error: builder failed", Some("compile")),
        ];

        let md = render_markdown(&logs);
        assert!(md.contains("Total: 3 packages failed"));
        assert!(md.contains(&format!(
            "## compile (2)\n\n{}\n\n",
            FailureCategory::Compile.description()
        )));
        assert!(md.contains("| `hello` | 1.0 | 2.0 |\n| `zlib` | 1.0 | 2.0 |"));
        assert!(md.contains("## upstream_api (1)"));
        assert!(md.contains("| `world` | 3.0 | 4.0 |"));
        // `FailureCategory::ALL` order: upstream_api before compile.
        assert!(md.find("## upstream_api").unwrap() < md.find("## compile").unwrap());
        // Empty categories should not appear
        assert!(!md.contains("## patch"));
    }

    #[test]
    fn newest_per_package_keys_by_repo_and_attr() {
        let log = |repo: &str, attr: &str, new: &str| UpdateLog {
            drv_path: format!("{repo}:{attr}@{new}"),
            attr_path: attr.to_owned(),
            timestamp: "2026-07-08T00:00:00Z".to_owned(),
            status: "failed".to_owned(),
            error_log: "Package build failed".to_owned(),
            old_version: Some("1.0".to_owned()),
            new_version: Some(new.to_owned()),
            repo_name: repo.to_owned(),
            session_id: None,
            phase: None,
            error_type: None,
            failure_category: None,
        };
        let kept = newest_per_package(vec![
            log("", "hello", "1.2"),
            log("corepkgs", "hello", "1.2"),
            log("", "hello", "1.1"),
        ]);
        let kept: Vec<_> = kept
            .iter()
            .map(|l| (package_name(l), l.new_version.clone().unwrap()))
            .collect();
        assert_eq!(
            kept,
            [
                ("hello".to_owned(), "1.2".to_owned()),
                ("corepkgs:hello".to_owned(), "1.2".to_owned()),
            ]
        );
    }
}
