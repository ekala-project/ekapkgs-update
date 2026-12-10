//! SQLite persistence for the CVE scan (`osv_vulnerabilities`,
//! `package_vulnerabilities` and the `updates.cve_*` scan state).

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::Utc;
use sqlx::{FromRow, SqlitePool};

use super::scan::{MergedVuln, SCANNABLE_UPSTREAMS, ScanTarget, VulnInfo, VulnSeverity};
use crate::vcs_sources::compare_version_components;

/// Packages due for a scan: never scanned, scanned before `stale_before`
/// (RFC 3339), or scanned at another version. `force` selects every
/// scannable package.
pub async fn due_targets(
    pool: &SqlitePool,
    repo: Option<&str>,
    stale_before: &str,
    force: bool,
) -> Result<Vec<ScanTarget>> {
    let upstreams = serde_json::to_string(&SCANNABLE_UPSTREAMS)?;
    sqlx::query_as::<_, ScanTarget>(
        "SELECT repo_name, attr_path, pname, upstream_type, upstream_key, upstream_instance, \
         current_version, latest_upstream_version FROM updates \
         WHERE current_version IS NOT NULL AND current_version != '' \
           AND upstream_type IN (SELECT value FROM json_each(?1)) \
           AND upstream_key IS NOT NULL \
           AND (?2 IS NULL OR repo_name = ?2) \
           AND (?3 = 1 OR cve_scanned_at IS NULL OR cve_scanned_at < ?4 \
                OR cve_scanned_version IS NOT current_version) \
         ORDER BY cve_scanned_at IS NOT NULL, cve_scanned_at, repo_name, attr_path",
    )
    .bind(upstreams)
    .bind(repo)
    .bind(i64::from(force))
    .bind(stale_before)
    .fetch_all(pool)
    .await
    .context("select packages due for a CVE scan")
}

#[derive(FromRow)]
struct VulnRow {
    id: String,
    modified: String,
    aliases: String,
    summary: Option<String>,
    severity: String,
    cvss_score: Option<f64>,
    cvss_vector: Option<String>,
    published: Option<String>,
    withdrawn: Option<String>,
}

impl From<VulnRow> for VulnInfo {
    fn from(row: VulnRow) -> Self {
        Self {
            id: row.id,
            modified: row.modified,
            aliases: serde_json::from_str(&row.aliases).unwrap_or_default(),
            summary: row.summary,
            severity: VulnSeverity::parse(&row.severity),
            cvss_score: row.cvss_score,
            cvss_vector: row.cvss_vector,
            published: row.published,
            withdrawn: row.withdrawn,
        }
    }
}

/// Cached OSV records for `ids`.
pub async fn load_vulns(pool: &SqlitePool, ids: &[String]) -> Result<HashMap<String, VulnInfo>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<VulnRow> = sqlx::query_as(
        "SELECT id, modified, aliases, summary, severity, cvss_score, cvss_vector, published, \
         withdrawn FROM osv_vulnerabilities WHERE id IN (SELECT value FROM json_each(?1))",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(pool)
    .await
    .context("load cached OSV records")?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id.clone(), VulnInfo::from(row)))
        .collect())
}

/// Cache fetched OSV records.
pub async fn store_vulns(pool: &SqlitePool, vulns: &[VulnInfo]) -> Result<()> {
    if vulns.is_empty() {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();
    let mut tx = pool.begin().await?;
    for v in vulns {
        sqlx::query(
            "INSERT INTO osv_vulnerabilities (id, modified, aliases, summary, severity, \
             cvss_score, cvss_vector, published, withdrawn, fetched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(id) DO UPDATE SET modified = excluded.modified, \
             aliases = excluded.aliases, summary = excluded.summary, \
             severity = excluded.severity, cvss_score = excluded.cvss_score, \
             cvss_vector = excluded.cvss_vector, published = excluded.published, \
             withdrawn = excluded.withdrawn, fetched_at = excluded.fetched_at",
        )
        .bind(&v.id)
        .bind(&v.modified)
        .bind(serde_json::to_string(&v.aliases)?)
        .bind(&v.summary)
        .bind(v.severity.as_str())
        .bind(v.cvss_score)
        .bind(&v.cvss_vector)
        .bind(&v.published)
        .bind(&v.withdrawn)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("cache OSV record {}", v.id))?;
    }
    tx.commit().await?;
    Ok(())
}

/// Replace a package's vulnerabilities with the result of a scan at `now`
/// (keeping `first_seen` of those already known) and mark it scanned.
pub async fn record_scan(
    pool: &SqlitePool,
    target: &ScanTarget,
    vulns: &[MergedVuln],
    now: &str,
) -> Result<()> {
    let latest = target
        .latest_upstream_version
        .as_deref()
        .filter(|v| *v != target.current_version);
    let mut tx = pool.begin().await?;
    for v in vulns {
        sqlx::query(
            "INSERT INTO package_vulnerabilities (repo_name, attr_path, vuln_id, osv_ids, \
             version, severity, cvss_score, summary, fixed_in_latest, latest_version, \
             first_seen, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
             ON CONFLICT(repo_name, attr_path, vuln_id) DO UPDATE SET \
             osv_ids = excluded.osv_ids, version = excluded.version, \
             severity = excluded.severity, cvss_score = excluded.cvss_score, \
             summary = excluded.summary, fixed_in_latest = excluded.fixed_in_latest, \
             latest_version = excluded.latest_version, last_seen = excluded.last_seen",
        )
        .bind(&target.repo_name)
        .bind(&target.attr_path)
        .bind(&v.vuln_id)
        .bind(serde_json::to_string(&v.osv_ids)?)
        .bind(&target.current_version)
        .bind(v.severity.as_str())
        .bind(v.cvss_score)
        .bind(&v.summary)
        .bind(v.fixed_in_latest)
        .bind(latest)
        .bind(now)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("record {} for {}", v.vuln_id, target.attr_path))?;
    }
    sqlx::query(
        "DELETE FROM package_vulnerabilities \
         WHERE repo_name = ?1 AND attr_path = ?2 AND last_seen != ?3",
    )
    .bind(&target.repo_name)
    .bind(&target.attr_path)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE updates SET cve_scanned_at = ?3, cve_scanned_version = ?4, cve_scan_error = NULL \
         WHERE repo_name = ?1 AND attr_path = ?2",
    )
    .bind(&target.repo_name)
    .bind(&target.attr_path)
    .bind(now)
    .bind(&target.current_version)
    .execute(&mut *tx)
    .await?;
    tx.commit()
        .await
        .with_context(|| format!("record CVE scan of {}", target.attr_path))
}

/// Record a failed scan. Earlier results and the scan time are kept, so the
/// package is retried by the next scan.
pub async fn record_scan_error(pool: &SqlitePool, target: &ScanTarget, error: &str) -> Result<()> {
    sqlx::query("UPDATE updates SET cve_scan_error = ?3 WHERE repo_name = ?1 AND attr_path = ?2")
        .bind(&target.repo_name)
        .bind(&target.attr_path)
        .bind(error)
        .execute(pool)
        .await
        .with_context(|| format!("record CVE scan error for {}", target.attr_path))?;
    Ok(())
}

/// A package with high or critical vulnerabilities at its current version.
#[derive(Debug, Clone, FromRow)]
pub struct VulnerablePackage {
    pub repo_name: String,
    pub attr_path: String,
    pub current_version: String,
    pub latest_upstream_version: Option<String>,
    pub critical: i64,
    pub high: i64,
    pub fixed_by_update: i64,
    pub max_score: Option<f64>,
}

/// Packages with high or critical vulnerabilities, most severe first.
pub async fn high_severity_packages(
    pool: &SqlitePool,
    repo: Option<&str>,
) -> Result<Vec<VulnerablePackage>> {
    sqlx::query_as(
        "SELECT u.repo_name, u.attr_path, u.current_version, u.latest_upstream_version, \
         SUM(v.severity = 'critical') AS critical, SUM(v.severity = 'high') AS high, \
         SUM(COALESCE(v.fixed_in_latest, 0)) AS fixed_by_update, MAX(v.cvss_score) AS max_score \
         FROM package_vulnerabilities v JOIN updates u \
           ON u.repo_name = v.repo_name AND u.attr_path = v.attr_path \
          AND u.current_version = v.version \
         WHERE v.severity IN ('critical', 'high') AND (?1 IS NULL OR u.repo_name = ?1) \
         GROUP BY u.repo_name, u.attr_path \
         ORDER BY critical DESC, high DESC, max_score DESC, u.attr_path",
    )
    .bind(repo)
    .fetch_all(pool)
    .await
    .context("select packages with high-severity vulnerabilities")
}

/// A known vulnerability at a package's current version that its newer
/// upstream release does not have (`fixed_in_latest`), from the last scan.
#[derive(Debug, Clone, PartialEq)]
pub struct SecurityFix {
    pub vuln_id: String,
    pub severity: VulnSeverity,
    pub cvss_score: Option<f64>,
    pub summary: Option<String>,
    /// The scanned version (the package's `current_version`).
    pub version: String,
    /// The newer version the scan compared against.
    pub latest_version: Option<String>,
}

impl SecurityFix {
    /// Whether updating `current` to `target` fixes it, as far as the scan
    /// knows: the scan was of `current`, and `target` is the version it
    /// compared against or a newer one. A scan of another version, or a
    /// target older than the scanned release (a `minor` strategy proposing
    /// a lower version than the newest one), proves nothing.
    pub fn fixed_by(&self, current: &str, target: &str) -> bool {
        self.version == current
            && self.latest_version.as_deref().is_some_and(|latest| {
                target == latest || compare_version_components(target, latest).is_ge()
            })
    }
}

#[derive(FromRow)]
struct SecurityFixRow {
    vuln_id: String,
    severity: String,
    cvss_score: Option<f64>,
    summary: Option<String>,
    version: String,
    latest_version: Option<String>,
}

/// Vulnerabilities of `attr`'s current version that its newer upstream
/// release fixes (`fixed_in_latest`), most severe first. Rows of another
/// version (scanned before the package was updated) are left out.
pub async fn security_fixes(pool: &SqlitePool, repo: &str, attr: &str) -> Result<Vec<SecurityFix>> {
    let rows: Vec<SecurityFixRow> = sqlx::query_as(
        "SELECT v.vuln_id, v.severity, v.cvss_score, v.summary, v.version, v.latest_version \
         FROM package_vulnerabilities v JOIN updates u \
           ON u.repo_name = v.repo_name AND u.attr_path = v.attr_path \
          AND u.current_version = v.version \
         WHERE v.repo_name = ?1 AND v.attr_path = ?2 AND v.fixed_in_latest = 1",
    )
    .bind(repo)
    .bind(attr)
    .fetch_all(pool)
    .await
    .with_context(|| format!("select security fixes of {attr}"))?;
    let mut fixes: Vec<SecurityFix> = rows
        .into_iter()
        .map(|r| SecurityFix {
            vuln_id: r.vuln_id,
            severity: VulnSeverity::parse(&r.severity),
            cvss_score: r.cvss_score,
            summary: r.summary,
            version: r.version,
            latest_version: r.latest_version,
        })
        .collect();
    fixes.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then(
                b.cvss_score
                    .unwrap_or(-1.0)
                    .total_cmp(&a.cvss_score.unwrap_or(-1.0)),
            )
            .then_with(|| a.vuln_id.cmp(&b.vuln_id))
    });
    Ok(fixes)
}

/// The [`security_fixes`] that updating `attr` from `current` to `target`
/// fixes ([`SecurityFix::fixed_by`]).
pub async fn security_fixes_for_update(
    pool: &SqlitePool,
    repo: &str,
    attr: &str,
    current: &str,
    target: &str,
) -> Result<Vec<SecurityFix>> {
    let mut fixes = security_fixes(pool, repo, attr).await?;
    fixes.retain(|f| f.fixed_by(current, target));
    Ok(fixes)
}

/// The most severe of `fixes`.
pub fn max_severity(fixes: &[SecurityFix]) -> Option<VulnSeverity> {
    fixes.iter().map(|f| f.severity).max()
}

/// `CVE-1 (critical, 9.8), GHSA-x (high)`: the fixes, for a PR body.
pub fn fixes_list(fixes: &[SecurityFix]) -> String {
    fixes
        .iter()
        .map(|f| match f.cvss_score {
            Some(score) => format!("{} ({}, {score:.1})", f.vuln_id, f.severity.as_str()),
            None => format!("{} ({})", f.vuln_id, f.severity.as_str()),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        for (attr, kind, version, latest) in [
            ("curl", "github", "8.4.0", Some("8.5.0")),
            ("hello", "directory", "2.12", None),
            ("python3Packages.django", "pypi", "4.2.0", None),
            ("unversioned", "github", "", None),
        ] {
            sqlx::query(
                "INSERT INTO updates (repo_name, attr_path, status, current_version, \
                 latest_upstream_version, upstream_type, upstream_key) \
                 VALUES ('', ?1, 'up_to_date', ?2, ?3, ?4, 'k')",
            )
            .bind(attr)
            .bind(version)
            .bind(latest)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    fn merged(id: &str, severity: VulnSeverity, fixed: Option<bool>) -> MergedVuln {
        MergedVuln {
            vuln_id: id.to_owned(),
            osv_ids: vec![id.to_owned()],
            severity,
            cvss_score: Some(7.5),
            summary: Some("s".to_owned()),
            fixed_in_latest: fixed,
        }
    }

    fn attrs(targets: &[ScanTarget]) -> Vec<&str> {
        targets.iter().map(|t| t.attr_path.as_str()).collect()
    }

    #[tokio::test]
    async fn due_targets_selects_scannable_unscanned_packages() {
        let pool = setup().await;
        let later = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let due = due_targets(&pool, None, &past, false).await.unwrap();
        assert_eq!(attrs(&due), vec!["curl", "python3Packages.django"]);

        let now = Utc::now().to_rfc3339();
        record_scan(&pool, &due[0], &[], &now).await.unwrap();
        let due2 = due_targets(&pool, None, &past, false).await.unwrap();
        assert_eq!(attrs(&due2), vec!["python3Packages.django"]);
        // Too old.
        let due3 = due_targets(&pool, None, &later, false).await.unwrap();
        assert_eq!(attrs(&due3), vec!["python3Packages.django", "curl"]);
        // Forced.
        assert_eq!(
            due_targets(&pool, None, &past, true).await.unwrap().len(),
            2
        );
        // Version changed since the scan.
        sqlx::query("UPDATE updates SET current_version = '8.5.0' WHERE attr_path = 'curl'")
            .execute(&pool)
            .await
            .unwrap();
        let due4 = due_targets(&pool, None, &past, false).await.unwrap();
        assert_eq!(attrs(&due4), vec!["python3Packages.django", "curl"]);
        // Other repo.
        assert!(
            due_targets(&pool, Some("other"), &past, true)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn record_scan_replaces_rows_and_keeps_first_seen() {
        let pool = setup().await;
        let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let curl = due_targets(&pool, None, &past, false)
            .await
            .unwrap()
            .remove(0);

        record_scan(
            &pool,
            &curl,
            &[
                merged("CVE-1", VulnSeverity::Critical, Some(true)),
                merged("CVE-2", VulnSeverity::High, Some(false)),
                merged("CVE-3", VulnSeverity::Medium, Some(true)),
            ],
            "2026-11-01T00:00:00+00:00",
        )
        .await
        .unwrap();
        let high = high_severity_packages(&pool, None).await.unwrap();
        assert_eq!(high.len(), 1);
        assert_eq!(
            (high[0].critical, high[0].high, high[0].fixed_by_update),
            (1, 1, 1)
        );

        record_scan(
            &pool,
            &curl,
            &[merged("CVE-2", VulnSeverity::High, Some(false))],
            "2026-11-02T00:00:00+00:00",
        )
        .await
        .unwrap();
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT vuln_id, first_seen, last_seen FROM package_vulnerabilities ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "CVE-2".to_owned(),
                "2026-11-01T00:00:00+00:00".to_owned(),
                "2026-11-02T00:00:00+00:00".to_owned()
            )]
        );

        // Rows of an older version are not reported.
        sqlx::query("UPDATE updates SET current_version = '8.5.0' WHERE attr_path = 'curl'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            high_severity_packages(&pool, None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn security_fixes_lists_fixed_current_rows() {
        let pool = setup().await;
        let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let curl = due_targets(&pool, None, &past, false)
            .await
            .unwrap()
            .remove(0);
        let mut critical = merged("CVE-1", VulnSeverity::Critical, Some(true));
        critical.cvss_score = Some(9.8);
        let mut unscored = merged("CVE-4", VulnSeverity::High, Some(true));
        unscored.cvss_score = None;
        record_scan(
            &pool,
            &curl,
            &[
                merged("CVE-2", VulnSeverity::High, Some(false)),
                merged("CVE-3", VulnSeverity::Medium, Some(true)),
                unscored,
                critical,
            ],
            "2026-11-01T00:00:00+00:00",
        )
        .await
        .unwrap();

        let fixes = security_fixes(&pool, "", "curl").await.unwrap();
        let ids: Vec<&str> = fixes.iter().map(|f| f.vuln_id.as_str()).collect();
        assert_eq!(ids, ["CVE-1", "CVE-4", "CVE-3"]);
        assert_eq!(max_severity(&fixes), Some(VulnSeverity::Critical));
        assert_eq!(
            fixes_list(&fixes),
            "CVE-1 (critical, 9.8), CVE-4 (high), CVE-3 (medium, 7.5)"
        );
        assert_eq!(fixes[0].latest_version.as_deref(), Some("8.5.0"));

        // Only for the scanned current version and a target at or past the
        // scanned latest one.
        let count = |current: &'static str, target: &'static str| {
            let pool = pool.clone();
            async move {
                security_fixes_for_update(&pool, "", "curl", current, target)
                    .await
                    .unwrap()
                    .len()
            }
        };
        assert_eq!(count("8.4.0", "8.5.0").await, 3);
        assert_eq!(count("8.4.0", "8.6.1").await, 3);
        assert_eq!(count("8.4.0", "8.4.1").await, 0);
        assert_eq!(count("8.3.0", "8.5.0").await, 0);

        // Other repos and packages have none.
        assert!(
            security_fixes(&pool, "other", "curl")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(security_fixes(&pool, "", "hello").await.unwrap().is_empty());

        // Stale once the package moved on.
        sqlx::query("UPDATE updates SET current_version = '8.5.0' WHERE attr_path = 'curl'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(security_fixes(&pool, "", "curl").await.unwrap().is_empty());
    }

    #[test]
    fn fixed_by_cases() {
        let fix = |version: &str, latest: Option<&str>| SecurityFix {
            vuln_id: "CVE-1".to_owned(),
            severity: VulnSeverity::High,
            cvss_score: None,
            summary: None,
            version: version.to_owned(),
            latest_version: latest.map(str::to_owned),
        };
        for (version, latest, current, target, expected) in [
            ("1.0", Some("1.2"), "1.0", "1.2", true),
            ("1.0", Some("1.2"), "1.0", "1.3", true),
            ("1.0", Some("1.2"), "1.0", "1.2.0", true),
            ("1.0", Some("1.2"), "1.0", "1.1", false),
            ("1.0", Some("1.2"), "1.0", "1.2rc1", false),
            ("1.0", Some("1.2"), "0.9", "1.2", false),
            ("1.0", None, "1.0", "1.2", false),
        ] {
            assert_eq!(
                fix(version, latest).fixed_by(current, target),
                expected,
                "{version} -> {latest:?}: {current} -> {target}"
            );
        }
    }

    #[tokio::test]
    async fn record_scan_error_keeps_results() {
        let pool = setup().await;
        let past = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let curl = due_targets(&pool, None, &past, false)
            .await
            .unwrap()
            .remove(0);
        record_scan_error(&pool, &curl, "HTTP 503").await.unwrap();
        let (at, err): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT cve_scanned_at, cve_scan_error FROM updates WHERE attr_path = 'curl'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((at, err.as_deref()), (None, Some("HTTP 503")));
    }

    #[tokio::test]
    async fn vuln_cache_round_trip() {
        let pool = setup().await;
        let v = VulnInfo {
            id: "GHSA-x".to_owned(),
            modified: "m1".to_owned(),
            aliases: vec!["CVE-9".to_owned()],
            summary: Some("s".to_owned()),
            severity: VulnSeverity::High,
            cvss_score: Some(8.1),
            cvss_vector: Some("CVSS:3.1/…".to_owned()),
            published: None,
            withdrawn: None,
        };
        store_vulns(&pool, std::slice::from_ref(&v)).await.unwrap();
        let loaded = load_vulns(&pool, &["GHSA-x".to_owned(), "nope".to_owned()])
            .await
            .unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["GHSA-x"], v);
    }
}
