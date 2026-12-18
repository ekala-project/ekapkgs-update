use std::collections::HashSet;
use std::sync::Arc;

use futures::{StreamExt, pin_mut};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tracing::{debug, error, info, warn};

use super::grouping::RunGroups;
use super::types::UpdateRequest;
use crate::database::{Database, PackageInfo};
use crate::nix;
use crate::nix::nix_eval_jobs::NixEvalItem;
use crate::package::PackageMetadata;

/// Repo scope of `run` rows in the database.
const RUN_REPO: &str = "";

/// How often (in checked packages) live progress is written to the session.
const PROGRESS_INTERVAL: usize = 250;

/// Service that monitors packages for new upstream releases, with optional
/// concurrency and eval-worker limits.
///
/// `file` is enumerated with iets eval-jobs (optionally through `select`);
/// `eval_file` is the entry point attr paths are evaluated against.
///
/// `preserve_attr_paths` keeps iets's attr paths through `select` (see
/// [`nix::run_eval::EvalJobsOptions`]; `run --attr`'s select). With
/// `ignore_backoff` every enumerated package is checked, whatever its
/// backoff (`run --attr`: the user named them).
///
/// Returns what was checked ([`CheckerCounts`]). When `session_id` is set,
/// progress is written to the session periodically.
pub async fn release_checker_service_with_limits(
    file: String,
    select: Option<String>,
    preserve_attr_paths: bool,
    ignore_backoff: bool,
    eval_file: String,
    db: Database,
    tx: mpsc::UnboundedSender<UpdateRequest>,
    groups: Arc<RunGroups>,
    skip_unstable: bool,
    skip_repology: bool,
    max_checker_concurrency: Option<usize>,
    max_eval_workers: Option<usize>,
    session_id: Option<String>,
) -> CheckerCounts {
    let file_desc = file.clone();
    let stream = nix::run_eval::run_eval_jobs_with_options(
        file,
        nix::run_eval::EvalJobsOptions {
            max_workers: max_eval_workers,
            select,
            apply: None,
            preserve_attr_paths,
        },
    );
    pin_mut!(stream);

    // Create Repology client for cross-distribution version checking
    let repology_client = crate::repology::RepologyClient::new();

    // Semaphore to limit concurrent checker tasks (unbounded if not set)
    let semaphore = max_checker_concurrency.map(|n| Arc::new(Semaphore::new(n)));

    // Track the aliases already queued for update (see `DedupKey`).
    let queued_updates: Arc<Mutex<HashSet<DedupKey>>> = Arc::new(Mutex::new(HashSet::new()));

    let mut error_count = 0;
    let mut skipped_count = 0;
    let mut checked_count = 0;
    let mut stream_failed = false;

    // Consume the stream, checking each package for updates
    while let Some(result) = stream.next().await {
        match result {
            Ok(NixEvalItem::Drv(drv)) => {
                let attr_path = &drv.attr;
                groups.note_known(attr_path);

                // Check backoff period
                let should_check = if ignore_backoff {
                    Ok(true)
                } else {
                    db.should_check_update(RUN_REPO, attr_path).await
                };
                match should_check {
                    Ok(false) => {
                        debug!("{}: Skipping (in backoff period)", attr_path);
                        skipped_count += 1;
                        continue;
                    },
                    Ok(true) => {
                        debug!("{}: Checking for updates", attr_path);
                    },
                    Err(e) => {
                        warn!(
                            "{}: Database error checking update status: {}",
                            attr_path, e
                        );
                        // Continue checking anyway
                    },
                }

                checked_count += 1;
                if let Some(ref id) = session_id {
                    if checked_count % PROGRESS_INTERVAL == 0 {
                        if let Err(e) = db
                            .set_session_progress(id, checked_count, skipped_count)
                            .await
                        {
                            debug!("Failed to record session progress: {}", e);
                        }
                    }
                }

                // Clone data for async task
                let db_clone = db.clone();
                let drv_clone = drv.clone();
                let attr_path_clone = attr_path.clone();
                let file_clone = eval_file.clone();
                let tx_clone = tx.clone();
                let repology_client_clone = repology_client.clone();
                let semaphore_clone = semaphore.clone();
                let queued_clone = Arc::clone(&queued_updates);
                let groups_clone = Arc::clone(&groups);

                // Spawn task to check this package
                tokio::spawn(async move {
                    // Acquire semaphore permit if concurrency is limited
                    let _permit = if let Some(ref sem) = semaphore_clone {
                        Some(sem.acquire().await.expect("semaphore closed"))
                    } else {
                        None
                    };

                    if let Err(e) = check_for_update(
                        &db_clone,
                        &file_clone,
                        &drv_clone,
                        &attr_path_clone,
                        tx_clone,
                        skip_unstable,
                        &repology_client_clone,
                        skip_repology,
                        &queued_clone,
                        &groups_clone,
                    )
                    .await
                    {
                        debug!("{}: Error checking for update: {}", attr_path_clone, e);
                    }
                });
            },
            Ok(NixEvalItem::Error(e)) => {
                if e.is_function_error() {
                    debug!("Skipping function attribute: {}", e.attr);
                } else if e.error.contains(super::attrs::NOT_FOUND_MARKER) {
                    error!("{}: no such attribute in {}", e.attr, file_desc);
                    error_count += 1;
                } else {
                    warn!(
                        "Evaluation error for {}: {}",
                        e.attr,
                        e.error.lines().last().unwrap_or(&e.error)
                    );
                    error_count += 1;
                }
            },
            Err(e) => {
                warn!("Stream error: {}", e);
                groups.note_incomplete();
                stream_failed = true;
                break;
            },
        }
    }

    info!("Release checker service complete");
    CheckerCounts {
        checked: checked_count,
        backoff: skipped_count,
        eval_errors: error_count,
        stream_failed,
    }
}

/// What the release checker went through.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckerCounts {
    /// Packages checked for a new release.
    pub checked: usize,
    /// Packages skipped because they are in their backoff period.
    pub backoff: usize,
    /// Attributes that failed to evaluate.
    pub eval_errors: usize,
    /// The `iets eval-jobs` stream failed: the evaluation is incomplete.
    pub stream_failed: bool,
}

impl CheckerCounts {
    /// Why the evaluation failed as a whole, if it did: its stream broke, or
    /// it produced no package at all (checked or in backoff). Evaluation
    /// errors of single attributes don't count.
    pub fn eval_failure(&self) -> Option<&'static str> {
        if self.stream_failed {
            Some("the evaluation stream failed")
        } else if self.checked + self.backoff == 0 {
            Some("the evaluation produced no packages")
        } else {
            None
        }
    }
}

/// Check a single package for upstream updates
async fn check_for_update(
    db: &Database,
    eval_entry_point: &str,
    drv: &crate::nix::nix_eval_jobs::NixEvalDrv,
    attr_path: &str,
    tx: mpsc::UnboundedSender<UpdateRequest>,
    skip_unstable: bool,
    repology_client: &crate::repology::RepologyClient,
    skip_repology: bool,
    queued_updates: &Mutex<HashSet<DedupKey>>,
    groups: &RunGroups,
) -> anyhow::Result<()> {
    // Extract package metadata
    let metadata = match PackageMetadata::from_attr_path(eval_entry_point, attr_path).await {
        Ok(m) => m,
        Err(e) => {
            debug!("{}: Failed to extract metadata: {}", attr_path, e);
            return Ok(());
        },
    };

    let current_version = &metadata.version;
    debug!("{}: Current version: {}", attr_path, current_version);

    // Update-group declaration (resolved once the checker finished).
    let parent = crate::package::PackageQuery::new(eval_entry_point, attr_path)
        .get_attr("passthru.ekapkgs-update.parent or null")
        .await
        .map(|s| s.trim().trim_matches('"').to_owned())
        .filter(|s| !s.is_empty() && s != "null");
    groups.note_declaration(attr_path, parent);

    // Skip packages with passthru.ekapkgs-update.skip = true
    if metadata.skip == Some(true) {
        debug!(
            "{}: Skipping due to passthru.ekapkgs-update.skip = true",
            attr_path
        );
        return Ok(());
    }

    // Skip packages with 'unstable' in version if flag is set
    if skip_unstable && current_version.contains("unstable") {
        debug!(
            "{}: Skipping due to --skip-unstable flag (version: {})",
            attr_path, current_version
        );
        return Ok(());
    }

    // Determine upstream source. Guessing a PyPI project from the pname is
    // only allowed for Python packages with a fetched `src` (checked lazily:
    // it costs an eval).
    let needs_pypi_guess = metadata.src_url.is_none()
        && metadata.github_repo.is_none()
        && metadata.update_script.is_none();
    let allow_pypi_fallback =
        !needs_pypi_guess || crate::nix::may_guess_pypi_project(eval_entry_point, attr_path).await;
    let upstream_source = match metadata.resolve_upstream_source_with(allow_pypi_fallback) {
        Ok(source) => source,
        Err(e) => {
            debug!("{}: {}", attr_path, e);
            return Ok(());
        },
    };

    // Use semver strategy from passthru, or infer from attr_path suffix
    // (e.g. "flex_2_5_39" is pinned, "libffi_3_3" tracks 3.3.x), or Minor for
    // mkManyVariants packages, or Latest.
    let Some(semver_strategy) = crate::variant_strategy::effective_strategy(
        eval_entry_point,
        attr_path,
        current_version,
        metadata.semver_strategy,
    )
    .await
    else {
        debug!(
            "{}: Skipping - attr_path version suffix indicates pinned package",
            attr_path
        );
        return Ok(());
    };
    debug!("{}: Using semver strategy: {}", attr_path, semver_strategy);

    // Register the package (and refresh its cached metadata) for the dashboard.
    if let Err(e) = db
        .upsert_package_info(
            RUN_REPO,
            attr_path,
            current_version,
            &PackageInfo::from_metadata(&metadata, Some(&upstream_source), Some(semver_strategy)),
        )
        .await
    {
        warn!("{}: Failed to record package info: {}", attr_path, e);
    }

    // include-prereleases, version-regex and allowed-suffixes from passthru
    let policy = metadata.version_policy(semver_strategy);
    if policy.include_prereleases {
        debug!("{}: Including prerelease versions", attr_path);
    }
    if let Some(regex) = &policy.version_regex {
        debug!("{}: Using version regex: {}", attr_path, regex);
    }
    if !policy.allowed_suffixes.is_empty() {
        debug!(
            "{}: Allowing version suffixes: {:?}",
            attr_path, policy.allowed_suffixes
        );
    }

    // Fetch latest compatible release
    let best_release = match upstream_source
        .get_compatible_release(current_version, &policy, None, None)
        .await
    {
        Ok(release) => release,
        Err(e) => {
            debug!("{}: Failed to fetch upstream release: {}", attr_path, e);

            // Try Repology as fallback (if enabled and pname available)
            if !skip_repology {
                if let Some(pname) = metadata.pname.as_ref() {
                    match crate::repology::check_repology_version(
                        db.pool(),
                        repology_client,
                        pname,
                        false,
                    )
                    .await
                    {
                        Ok(Some(repology_info)) => {
                            if let Some(repology_version) = repology_info.get_newest_version() {
                                if repology_version != *current_version {
                                    info!(
                                        "{}: Upstream check failed, but Repology suggests update \
                                         to {}",
                                        attr_path, repology_version
                                    );
                                    // Note: We still don't update since we can't verify the release
                                    // This is just informational
                                }
                            }
                        },
                        Ok(None) => {
                            debug!("{}: Package not found in Repology (fallback)", attr_path);
                        },
                        Err(rep_err) => {
                            debug!("{}: Repology fallback also failed: {}", attr_path, rep_err);
                        },
                    }
                }
            }

            // Record the upstream error (keeps the last known latest version)
            if let Err(db_err) = db
                .record_no_update(
                    RUN_REPO,
                    attr_path,
                    current_version,
                    None,
                    Some(&format!("{e:#}")),
                )
                .await
            {
                warn!("{}: Failed to record no update: {}", attr_path, db_err);
            }
            return Ok(());
        },
    };

    // The version `version-regex` captures, as the update workflow writes it.
    let latest_version = best_release
        .resolved_version(policy.version_regex.as_deref(), current_version)
        .unwrap_or_else(|_| best_release.version_like(current_version).into_owned());
    debug!("{}: Latest version: {}", attr_path, latest_version);

    // Cross-check with Repology for validation (if enabled)
    if !skip_repology {
        if let Some(pname) = metadata.pname.as_ref() {
            match crate::repology::check_repology_version(db.pool(), repology_client, pname, false)
                .await
            {
                Ok(Some(repology_info)) => {
                    if let Some(repology_newest) = repology_info.get_newest_version() {
                        if repology_newest != latest_version {
                            info!(
                                "{}: Repology reports {} as newest (upstream says {})",
                                attr_path, repology_newest, latest_version
                            );
                        } else {
                            debug!(
                                "{}: Repology confirms {} is newest across distributions",
                                attr_path, latest_version
                            );
                        }
                    }
                },
                Ok(None) => {
                    debug!("{}: Package not found in Repology", attr_path);
                },
                Err(e) => {
                    debug!("{}: Repology check failed: {}", attr_path, e);
                },
            }
        }
    }

    // Check if update is needed
    if current_version == &latest_version {
        // No update needed - record in database
        if let Err(e) = db
            .record_no_update(
                RUN_REPO,
                attr_path,
                current_version,
                Some(&latest_version),
                None,
            )
            .await
        {
            warn!(
                "{}: Failed to record no update in database: {}",
                attr_path, e
            );
        }
        return Ok(());
    }

    // Check if there's a proposed version that differs from latest
    let record = db.get_update_record(RUN_REPO, attr_path).await?;
    if let Some(ref rec) = record {
        if let Some(ref proposed) = rec.proposed_version {
            if proposed == &latest_version {
                // Already proposed this version, still waiting for merge
                debug!(
                    "{}: Already proposed version {}, waiting for merge",
                    attr_path, proposed
                );
                if let Err(e) = db
                    .record_no_update(
                        RUN_REPO,
                        attr_path,
                        current_version,
                        Some(&latest_version),
                        None,
                    )
                    .await
                {
                    warn!("{}: Failed to update database: {}", attr_path, e);
                }
                // The proposal covers this package's aliases too: keep them
                // from being dispatched as a duplicate PR.
                if let Some(ref pname) = metadata.pname {
                    let key = DedupKey::new(pname, current_version, &upstream_source);
                    claim_dedup_slot(queued_updates, key).await;
                }
                return Ok(());
            } else {
                // Proposed version differs from latest - attempt new update
                info!(
                    "{}: New version {} available (previously proposed {})",
                    attr_path, latest_version, proposed
                );
            }
        }
    }

    if let Err(e) = db
        .record_update_available(RUN_REPO, attr_path, current_version, &latest_version)
        .await
    {
        warn!("{}: Failed to record available update: {}", attr_path, e);
    }

    // Deduplicate aliases (see `DedupKey`): updating one updates all.
    if let Some(ref pname) = metadata.pname {
        let key = DedupKey::new(pname, current_version, &upstream_source);
        // An alias proposed in an earlier run (and now in its success
        // backoff, so not checked this run) already covers this update.
        match db
            .proposed_alias(
                RUN_REPO,
                attr_path,
                pname,
                current_version,
                &latest_version,
                &upstream_source,
            )
            .await
        {
            Ok(Some(alias)) => {
                debug!(
                    "{}: Skipping - {} already proposed via alias {}",
                    attr_path, latest_version, alias
                );
                claim_dedup_slot(queued_updates, key).await;
                return Ok(());
            },
            Ok(None) => {},
            Err(e) => warn!("{}: Failed to look up proposed aliases: {:#}", attr_path, e),
        }
        if !claim_dedup_slot(queued_updates, key).await {
            debug!(
                "{}: Skipping - update already queued for {} {}",
                attr_path, pname, current_version
            );
            return Ok(());
        }
    }

    // Update is available - send to updater service
    info!(
        "{}: Update available: {} -> {}",
        attr_path, current_version, latest_version
    );

    let update_req = UpdateRequest {
        attr_path: attr_path.to_owned(),
        drv_path: Some(drv.drv_path.clone()),
        current_version: current_version.clone(),
        new_version: latest_version.clone(),
        repo_name: None,
        eval_entry_point: None,
        pr_config: None,
        fork: None,
    };

    if let Err(e) = tx.send(update_req) {
        warn!("{}: Failed to send update request: {}", attr_path, e);
    }

    Ok(())
}

/// What makes two attr paths aliases of one package: several attr paths can
/// share one expression (`python312Packages.foo` and `python313Packages.foo`),
/// and updating one updates all, so only the first is dispatched. The
/// version keeps mkManyVariants' variants (one file, several versions)
/// apart, and the upstream keeps unrelated packages that merely share a
/// pname and version (`nodePackages.foo` / `python3Packages.foo`) apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DedupKey {
    pname: String,
    version: String,
    upstream: String,
}

impl DedupKey {
    fn new(pname: &str, version: &str, upstream: &crate::vcs_sources::UpstreamSource) -> Self {
        Self {
            pname: pname.to_owned(),
            version: version.to_owned(),
            upstream: format!(
                "{}:{}:{}",
                upstream.source_type(),
                upstream.instance().unwrap_or_default(),
                upstream.source_key()
            ),
        }
    }
}

/// Claim an alias dedup slot. Returns `false` when an alias already holds it
/// (queued for update, or already proposed).
async fn claim_dedup_slot(queued: &Mutex<HashSet<DedupKey>>, key: DedupKey) -> bool {
    queued.lock().await.insert(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github(repo: &str) -> crate::vcs_sources::UpstreamSource {
        crate::vcs_sources::UpstreamSource::GitHub {
            owner: "o".to_owned(),
            repo: repo.to_owned(),
        }
    }

    #[tokio::test]
    async fn dedup_slot_is_claimed_once_per_alias() {
        let queued = Mutex::new(HashSet::new());
        let cases = [
            ("foo", "1.0", "foo", true),
            ("foo", "1.0", "foo", false),
            ("foo", "2.0", "foo", true),
            ("bar", "1.0", "foo", true),
            // Same pname and version, another project: not an alias.
            ("foo", "1.0", "foo-js", true),
        ];
        for (pname, version, repo, expected) in cases {
            let key = DedupKey::new(pname, version, &github(repo));
            assert_eq!(
                claim_dedup_slot(&queued, key).await,
                expected,
                "{pname} {version} {repo}"
            );
        }
    }

    /// Run 2: the alias proposed in run 1 is in its success backoff, so only
    /// the database shows the update is already proposed.
    #[tokio::test]
    async fn proposed_alias_survives_across_runs() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let db = Database::from(pool);
        let info_for = |upstream: &crate::vcs_sources::UpstreamSource| PackageInfo {
            pname: Some("foo".to_owned()),
            upstream_type: Some(upstream.source_type().to_owned()),
            upstream_key: Some(upstream.source_key()),
            ..PackageInfo::default()
        };
        let info = info_for(&github("foo"));
        for attr in ["python312Packages.foo", "python313Packages.foo"] {
            db.upsert_package_info(RUN_REPO, attr, "1.0", &info)
                .await
                .unwrap();
        }
        // Same pname and version, another project.
        let other = info_for(&github("foo-js"));
        db.upsert_package_info(RUN_REPO, "nodePackages.foo", "1.0", &other)
            .await
            .unwrap();
        let alias = |attr: &'static str, target: &'static str| {
            let db = db.clone();
            let upstream = github(if attr.starts_with("node") {
                "foo-js"
            } else {
                "foo"
            });
            async move {
                db.proposed_alias(RUN_REPO, attr, "foo", "1.0", target, &upstream)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(alias("python313Packages.foo", "1.1").await, None);

        db.record_successful_update(RUN_REPO, "python312Packages.foo", "1.0", "1.1", None, None)
            .await
            .unwrap();
        assert_eq!(
            alias("python313Packages.foo", "1.1").await.as_deref(),
            Some("python312Packages.foo")
        );
        // Not its own alias, not another project's, and a newer release is
        // a new update.
        assert_eq!(alias("python312Packages.foo", "1.1").await, None);
        assert_eq!(alias("nodePackages.foo", "1.1").await, None);
        assert_eq!(alias("python313Packages.foo", "1.2").await, None);
    }
}
