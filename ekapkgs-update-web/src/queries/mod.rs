//! Read-only SQL against the shared ekapkgs-update database.
//!
//! Every query here is a `SELECT`; the web portal never writes. Row structs
//! are defined locally (not imported from the CLI crate) so the dashboard
//! only depends on the table schema, not on the CLI's Rust types.

/// SQL predicate selecting backlog packages on `updates` aliased as `u`:
/// outdated, but only because of a release watch saw during its
/// observe-only bootstrap (left for `run`).
macro_rules! backlog_sql {
    () => {
        "(u.status = 'outdated' AND u.baseline_version IS NOT NULL \
         AND u.latest_upstream_version = u.baseline_version)"
    };
}

/// Columns of `updates u` decoded by [`packages::PackageRow`].
/// 1 when the package's recorded PR is still open: `pr_url` is kept as
/// history after a merge, but the proposal (`proposed_version`) is cleared
/// when the tree catches up with it or the PR is closed. The status is not
/// enough: a newer release (`outdated`) or a failed attempt at it (`failed`)
/// leaves the older proposal's PR open.
macro_rules! pr_open_sql {
    () => {
        "(CASE WHEN u.pr_url IS NOT NULL AND u.proposed_version IS NOT NULL THEN 1 ELSE 0 END)"
    };
}

macro_rules! package_columns {
    () => {
        concat!(
            "u.repo_name, u.attr_path, u.status, u.current_version, \
             u.latest_upstream_version, u.proposed_version, u.baseline_version, \
             u.failed_version, COALESCE(u.failure_count, 0) AS failure_count, u.last_error, \
             u.last_failure_category, u.last_session_id, u.last_checked, u.last_attempted, u.next_attempt, u.pr_url, \
             u.pr_number, u.rebuild_count, COALESCE(u.cve_resolved_count, 0) AS \
             cve_resolved_count, COALESCE(u.cve_introduced_count, 0) AS cve_introduced_count, \
             u.pname, u.description, u.homepage, u.upstream_type, u.upstream_key, \
             u.upstream_instance, u.semver_strategy, u.cve_scanned_at, \
             u.cve_scanned_version, u.cve_scan_error, ",
            pr_open_sql!(),
            " AS pr_open, CASE WHEN ",
            backlog_sql!(),
            " THEN 1 ELSE 0 END AS is_backlog"
        )
    };
}

/// `package_vulnerabilities.severity` as a number (critical = 4 … unknown
/// = 0), for sorting.
macro_rules! severity_rank_sql {
    ($col:literal) => {
        concat!(
            "(CASE ",
            $col,
            " WHEN 'critical' THEN 4 WHEN 'high' THEN 3 WHEN 'medium' THEN 2 \
             WHEN 'low' THEN 1 ELSE 0 END)"
        )
    };
}

/// The tail (4,000 characters) of a long string field of
/// `p.error_details`; for `json_replace`, which leaves absent fields out.
macro_rules! error_field_tail {
    ($field:literal) => {
        concat!(
            "'$.",
            $field,
            "', CASE WHEN length(json_extract(p.error_details, '$.",
            $field,
            "')) > 4000 THEN '…' || substr(json_extract(p.error_details, '$.",
            $field,
            "'), -4000) ELSE json_extract(p.error_details, '$.",
            $field,
            "') END"
        )
    };
}

/// `p.error_details` for lists: the serialized `UpdateError` embeds whole
/// build logs (`stderr`, `details`, …), which every live refresh would
/// re-download. Long ones keep the tail of each log field (still valid
/// JSON); invalid JSON keeps its tail. The full log is in `update_logs`.
macro_rules! error_details_sql {
    () => {
        concat!(
            "CASE WHEN length(p.error_details) <= 8000 THEN p.error_details \
             WHEN json_valid(p.error_details) THEN json_replace(p.error_details, ",
            error_field_tail!("details"),
            ", ",
            error_field_tail!("nix_error"),
            ", ",
            error_field_tail!("stderr"),
            ", ",
            error_field_tail!("output"),
            ") ELSE substr(p.error_details, -8000) END"
        )
    };
}

/// Columns of `update_phases p` decoded by [`sessions::PhaseRow`].
macro_rules! phase_columns {
    () => {
        concat!(
            "p.id, p.session_id, p.repo_name, p.attr_path, p.phase, p.started_at, \
             p.completed_at, p.duration_ms, p.status, p.error_type, ",
            error_details_sql!(),
            " AS error_details, p.artifacts_path"
        )
    };
}

/// Columns of `update_sessions s` decoded by [`sessions::SessionRow`].
macro_rules! session_columns {
    () => {
        "s.id, s.mode, s.status, s.started_at, s.completed_at, s.updated_at, \
         COALESCE(s.packages_attempted, 0) AS packages_attempted, \
         COALESCE(s.packages_succeeded, 0) AS packages_succeeded, \
         COALESCE(s.packages_failed, 0) AS packages_failed, \
         COALESCE(s.packages_skipped, 0) AS packages_skipped, \
         COALESCE(s.packages_evaluated, 0) AS packages_evaluated, \
         COALESCE(s.packages_backoff, 0) AS packages_backoff"
    };
}

/// Columns of `update_logs l` decoded by [`failures::LogRow`]. Only the tail
/// of `error_log` is fetched (the frontend's log view says so).
macro_rules! log_columns {
    () => {
        "l.drv_path, l.repo_name, l.attr_path, l.timestamp, l.status, l.old_version, \
         l.new_version, l.session_id, l.phase, l.error_type, \
         CASE WHEN length(l.error_log) > 6000 THEN substr(l.error_log, -6000) \
         ELSE l.error_log END AS log_tail, length(l.error_log) AS log_len, \
         l.failure_category, l.failure_phase, l.failure_detail, l.failure_dependency"
    };
}

/// Columns of `upstream_sources s` decoded by [`watch::SourceRow`].
macro_rules! source_columns {
    () => {
        "s.upstream_type, s.upstream_key, s.instance, s.latest_version, s.latest_tag, \
         s.release_count, s.latest_changed_at, s.first_seen_at, s.last_polled_at, \
         s.last_success_at, s.last_error, s.consecutive_failures, s.health, s.moved_to, \
         (SELECT COUNT(DISTINCT i.attr_path) FROM upstream_index i \
          WHERE i.upstream_type = s.upstream_type AND i.upstream_key = s.upstream_key \
            AND COALESCE(i.instance, '') = s.instance) AS package_count"
    };
}

/// Columns of `watch_cycles c` decoded by [`watch::CycleRow`].
macro_rules! cycle_columns {
    () => {
        "c.id, c.kind, c.repo_name, c.started_at, c.completed_at, c.duration_ms, c.status, \
         c.bootstrap, c.sources_polled, c.sources_failed, c.packages_observed, c.new_releases, \
         c.dispatched, c.updated, c.failed, c.session_id, c.error"
    };
}

pub mod analytics;
pub mod failures;
pub mod live;
pub mod packages;
pub mod sessions;
pub mod stats;
pub mod watch;

/// Every `updates.status` value, in display order.
pub const PACKAGE_STATUSES: [&str; 6] = [
    "pending",
    "up_to_date",
    "outdated",
    "proposed",
    "failed",
    "upstream_error",
];

/// Build a `LIKE` pattern matching `q` anywhere, escaping wildcards.
/// Use with `ESCAPE '\'`.
pub fn like_pattern(q: &str) -> String {
    let mut escaped = String::with_capacity(q.len() + 2);
    escaped.push('%');
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped.push('%');
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern("foo"), "%foo%");
        assert_eq!(like_pattern("50%_off\\"), "%50\\%\\_off\\\\%");
    }
}
