//! `review --direct-referrers`: the packages that consume a PR's packages
//! directly, i.e. list one of their derivations among their own `inputDrvs`.
//!
//! The PR head (base merged) is evaluated once with `iets eval-jobs
//! --show-input-drvs`. The PR's packages are the *seeds*; every other job
//! whose direct `inputDrvs` contain a seed's derivation is a referrer and is
//! built too (mirrors eka-ci's `direct-referrers` rebuild strategy, with the
//! review's resolved attr paths as the seeds).

use std::collections::{HashMap, HashSet};

use futures::StreamExt;
use tracing::warn;

use crate::nix::nix_eval_jobs::{NixEvalDrv, NixEvalItem};
use crate::nix::run_eval::{EvalJobsOptions, run_eval_jobs_with_options};

/// A job selected for building: its attr path and derivation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferrerJob {
    pub attr: String,
    pub drv_path: String,
}

/// The result of [`select_direct_referrers`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReferrerSelection {
    /// Direct referrers of the seeds, one per derivation (the shortest attr
    /// path naming it), sorted by attr path.
    pub referrers: Vec<ReferrerJob>,
    /// Seeds the jobset does not list; the caller resolves their derivation
    /// another way (or cannot select their referrers).
    pub missing_seeds: Vec<String>,
}

/// `/nix/store/<hash>-<name>.drv` → `<hash>-<name>.drv`.
fn store_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Select the direct referrers of `seed_attrs` among `jobs`.
///
/// `extra_seed_drvs` are derivations of seeds the jobset does not list
/// (resolved by the caller). A job sharing a seed's derivation (an alias) is
/// not a referrer: it is the seed itself.
pub fn select_direct_referrers(
    jobs: &[NixEvalDrv],
    seed_attrs: &[String],
    extra_seed_drvs: &[String],
) -> ReferrerSelection {
    let by_attr: HashMap<&str, &NixEvalDrv> =
        jobs.iter().map(|job| (job.attr.as_str(), job)).collect();

    let mut missing_seeds = Vec::new();
    let mut seed_drvs: HashSet<&str> = extra_seed_drvs.iter().map(|d| store_name(d)).collect();
    for attr in seed_attrs {
        match by_attr.get(attr.as_str()) {
            Some(job) => {
                seed_drvs.insert(store_name(&job.drv_path));
            },
            None => missing_seeds.push(attr.clone()),
        }
    }

    // One job per derivation: the shortest, then lexically smallest attr.
    let mut by_drv: HashMap<&str, &NixEvalDrv> = HashMap::new();
    for job in jobs {
        let drv = store_name(&job.drv_path);
        if seed_drvs.contains(drv) {
            continue;
        }
        let refers = job
            .input_drvs
            .iter()
            .flat_map(|inputs| inputs.keys())
            .any(|input| seed_drvs.contains(store_name(input)));
        if !refers {
            continue;
        }
        by_drv
            .entry(drv)
            .and_modify(|current| {
                if (job.attr.len(), &job.attr) < (current.attr.len(), &current.attr) {
                    *current = job;
                }
            })
            .or_insert(job);
    }

    let mut referrers: Vec<ReferrerJob> = by_drv
        .into_values()
        .map(|job| ReferrerJob {
            attr: job.attr.clone(),
            drv_path: job.drv_path.clone(),
        })
        .collect();
    referrers.sort_by(|a, b| a.attr.cmp(&b.attr));
    ReferrerSelection {
        referrers,
        missing_seeds,
    }
}

/// Evaluate every job of `file` (after `select`) with its `inputDrvs`.
///
/// Jobs that fail to evaluate are skipped with a warning (they cannot be
/// built either way); a failed `iets` run is an error, since referrers would
/// silently be missed.
pub async fn evaluate_jobs(file: &str, select: Option<String>) -> anyhow::Result<Vec<NixEvalDrv>> {
    let options = EvalJobsOptions {
        select,
        ..EvalJobsOptions::default()
    };
    let mut stream = Box::pin(run_eval_jobs_with_options(file.to_owned(), options));
    let mut jobs = Vec::new();
    let mut errors = 0usize;
    while let Some(item) = stream.next().await {
        let mut item = item?;
        item.flatten_dotted_attrs();
        match item {
            NixEvalItem::Drv(drv) => jobs.push(*drv),
            NixEvalItem::Error(e) if e.is_function_error() => {},
            NixEvalItem::Error(_) => errors += 1,
        }
    }
    if errors > 0 {
        warn!("{errors} job(s) of {file} failed to evaluate; their referrers are not checked");
    }
    if !jobs.is_empty() && jobs.iter().all(|job| job.input_drvs.is_none()) {
        anyhow::bail!("iets eval-jobs did not report inputDrvs for {file}");
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(attr: &str, drv: &str, inputs: &[&str]) -> NixEvalDrv {
        NixEvalDrv {
            attr: attr.to_owned(),
            attr_path: attr.split('.').map(str::to_owned).collect(),
            drv_path: format!("/nix/store/{drv}.drv"),
            input_drvs: Some(
                inputs
                    .iter()
                    .map(|i| (format!("/nix/store/{i}.drv"), vec!["out".to_owned()]))
                    .collect(),
            ),
            name: attr.to_owned(),
            outputs: HashMap::new(),
            system: "x86_64-linux".to_owned(),
            meta: None,
            extra_value: None,
        }
    }

    fn attrs(selection: &ReferrerSelection) -> Vec<&str> {
        selection
            .referrers
            .iter()
            .map(|r| r.attr.as_str())
            .collect()
    }

    #[test]
    fn selects_only_direct_referrers() {
        let jobs = [
            job("xz", "a-xz", &["s-stdenv"]),
            job("libarchive", "b-libarchive", &["a-xz", "s-stdenv"]),
            job("cmake", "c-cmake", &["b-libarchive"]),
            job("hello", "d-hello", &["s-stdenv"]),
        ];
        let selection = select_direct_referrers(&jobs, &["xz".to_owned()], &[]);
        assert_eq!(attrs(&selection), ["libarchive"]);
        assert!(selection.missing_seeds.is_empty());
    }

    #[test]
    fn aliases_of_a_seed_are_not_referrers_and_referrers_are_deduplicated() {
        let jobs = [
            job("xz", "a-xz", &[]),
            job("lzma", "a-xz", &[]),
            job("python3Packages.foo", "b-foo", &["a-xz"]),
            job("python313Packages.foo", "b-foo", &["a-xz"]),
            job("zeta", "z-zeta", &["a-xz"]),
        ];
        let selection = select_direct_referrers(&jobs, &["xz".to_owned()], &[]);
        assert_eq!(attrs(&selection), ["python3Packages.foo", "zeta"]);
    }

    #[test]
    fn seeds_missing_from_the_jobset_use_resolved_derivations() {
        let jobs = [job("user", "u-user", &["m-hidden"])];
        let selection = select_direct_referrers(
            &jobs,
            &["hidden".to_owned()],
            &["/nix/store/m-hidden.drv".to_owned()],
        );
        assert_eq!(attrs(&selection), ["user"]);
        assert_eq!(selection.missing_seeds, ["hidden"]);
    }

    #[test]
    fn several_seeds_select_the_union_without_each_other() {
        let jobs = [
            job("aws-c-common", "a-common", &[]),
            job("aws-c-s3", "b-s3", &["a-common"]),
            job("aws-crt-cpp", "c-crt", &["a-common", "b-s3"]),
        ];
        let seeds = ["aws-c-common".to_owned(), "aws-c-s3".to_owned()];
        let selection = select_direct_referrers(&jobs, &seeds, &[]);
        assert_eq!(attrs(&selection), ["aws-crt-cpp"]);
    }
}
