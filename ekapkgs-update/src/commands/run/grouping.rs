//! Turning update requests into jobs: requests for members of an update
//! group become one [`GroupRequest`] per group (see [`crate::groups`]), the
//! rest stay single updates.
//!
//! Shared by `run` (after the checker finished, see [`RunGroups`]) and
//! `watch` (per poll cycle).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use tracing::{debug, info, warn};

use super::types::{GroupRequest, UpdateJob, UpdateRequest};
use crate::cve::scan::VulnSeverity;
use crate::database::Database;
use crate::groups::{resolve_parent, resolve_roots};

/// Group `requests` (all in `repo`) by their group root in `roots`
/// (attr → root, as stored by [`Database::replace_groups`]).
///
/// A group's job includes every member with a newer known upstream release
/// (from the database), not just the requested ones, so a regenerated group
/// PR keeps the members it proposed before. Members whose update to that
/// release failed and are still in backoff are left out unless requested
/// ([`crate::database::GroupMember::pending_update`]). Requested versions win over the
/// database's. Every tracked member and the root are verified.
pub async fn group_jobs(
    db: &Database,
    repo: &str,
    requests: Vec<UpdateRequest>,
    roots: &BTreeMap<String, String>,
) -> Vec<UpdateJob> {
    group_jobs_excluding(db, repo, requests, roots, &HashSet::new()).await
}

/// As [`group_jobs`], but members in `dispatched_alone` (already sent as
/// single jobs this run) are not added for their pending update: they are
/// still verified, but not edited and proposed a second time.
pub(super) async fn group_jobs_excluding(
    db: &Database,
    repo: &str,
    requests: Vec<UpdateRequest>,
    roots: &BTreeMap<String, String>,
    dispatched_alone: &HashSet<String>,
) -> Vec<UpdateJob> {
    let mut jobs = Vec::new();
    let mut grouped: BTreeMap<&str, Vec<UpdateRequest>> = BTreeMap::new();
    for req in requests {
        match roots.get(&req.attr_path) {
            Some(root) => grouped.entry(root.as_str()).or_default().push(req),
            None => jobs.push(UpdateJob::Single(req)),
        }
    }

    for (root, triggers) in grouped {
        let members = match db.group_members(repo, root).await {
            Ok(members) => members,
            Err(e) => {
                warn!(
                    "group {}: failed to load members ({e:#}); updating alone",
                    root
                );
                jobs.extend(triggers.into_iter().map(UpdateJob::Single));
                continue;
            },
        };
        let template = triggers[0].clone();
        let mut by_attr: HashMap<String, UpdateRequest> = triggers
            .into_iter()
            .map(|r| (r.attr_path.clone(), r))
            .collect();

        let now = chrono::Utc::now();
        let mut group_members = Vec::new();
        let mut verify = Vec::new();
        for member in &members {
            verify.push(member.attr_path.clone());
            if let Some(req) = by_attr.remove(&member.attr_path) {
                group_members.push(req);
            } else if dispatched_alone.contains(&member.attr_path) {
                debug!(
                    "group {root}: {} was already dispatched alone this run",
                    member.attr_path
                );
            } else if let Some((current, latest)) = member.pending_update(now) {
                group_members.push(UpdateRequest {
                    attr_path: member.attr_path.clone(),
                    drv_path: None,
                    current_version: current.to_owned(),
                    new_version: latest.to_owned(),
                    ..template.clone()
                });
            }
        }
        // Requested members the database does not list (not tracked yet).
        for (attr, req) in by_attr {
            verify.push(attr);
            group_members.push(req);
        }
        if !verify.iter().any(|a| a == root) {
            verify.push(root.to_owned());
        }
        group_members.sort_by(|a, b| a.attr_path.cmp(&b.attr_path));

        info!(
            "group {}: {} member(s) to update ({}), {} to verify",
            root,
            group_members.len(),
            group_members
                .iter()
                .map(|m| format!("{} {} -> {}", m.attr_path, m.current_version, m.new_version))
                .collect::<Vec<_>>()
                .join(", "),
            verify.len()
        );
        jobs.push(UpdateJob::Group(GroupRequest {
            root: root.to_owned(),
            members: group_members,
            verify,
        }));
    }

    jobs.sort_by_key(UpdateJob::label);
    jobs
}

/// Resolve raw `passthru.ekapkgs-update.parent` declarations against the
/// known attr paths, warning about parents that match no package (they
/// still group their children, as a label).
pub fn resolve_declarations<'a>(
    declared: impl IntoIterator<Item = (&'a str, &'a str)>,
    known: &HashSet<String>,
    repo_label: &str,
) -> BTreeMap<String, String> {
    declared
        .into_iter()
        .map(|(child, parent)| {
            let resolved = resolve_parent(child, parent, known);
            if !resolved.found {
                warn!(
                    "[{}] {}: update-group parent '{}' is not a package; grouping by label '{}'",
                    repo_label, child, parent, resolved.attr_path
                );
            }
            (child.to_owned(), resolved.attr_path)
        })
        .collect()
}

/// Update-group bookkeeping for one `run`.
///
/// The checker only evaluates packages that are out of backoff, so group
/// declarations are the previous run's (from the database) updated with the
/// ones evaluated now. Requests for packages that are (or may be) in a group
/// are held back until the checker finished, then dispatched per group;
/// everything else is dispatched immediately.
#[derive(Default)]
pub(super) struct RunGroups {
    /// Every attr path the enumeration produced.
    known: Mutex<HashSet<String>>,
    /// Declarations evaluated by this run: attr → raw parent (`None`: the
    /// package declares no parent any more).
    declared: Mutex<HashMap<String, Option<String>>>,
    /// Group roots stored by previous runs (attr → root).
    previous_roots: BTreeMap<String, String>,
    /// Declared parents stored by previous runs (child → parent).
    previous_parents: BTreeMap<String, String>,
    /// The enumeration stopped early (stream error, failed `iets`): `known`
    /// is partial, so the stored groups must not be replaced from it.
    incomplete: std::sync::atomic::AtomicBool,
    /// The enumeration was limited to named attrs (`run --attr`): `known`
    /// is a subset by design, so stored groups of packages not evaluated
    /// are kept, and parents are resolved against every tracked attr path.
    partial: bool,
    /// Requests passed through as single jobs (a root checked before any
    /// child declared it): not to be proposed again by a group job.
    dispatched_alone: Mutex<HashSet<String>>,
}

impl RunGroups {
    pub(super) async fn load(db: &Database, repo: &str) -> Self {
        let previous_roots = db.group_roots(repo).await.unwrap_or_else(|e| {
            warn!("Failed to load update groups: {e:#}");
            BTreeMap::new()
        });
        let previous_parents = db.group_parents(repo).await.unwrap_or_default();
        Self {
            previous_roots,
            previous_parents,
            ..Self::default()
        }
    }

    /// Limit the bookkeeping to an attr-limited run (see `partial`).
    pub(super) fn set_partial(&mut self) {
        self.partial = true;
    }

    /// Every attr path the enumeration produced so far.
    pub(super) fn known(&self) -> HashSet<String> {
        lock(&self.known).clone()
    }

    /// The stored update groups `named` (attr path components) belong to:
    /// root → every stored member (the root included), for the named attrs
    /// that are in a group.
    pub(super) fn stored_groups_of(&self, named: &[Vec<String>]) -> BTreeMap<String, Vec<String>> {
        let same = |attr: &str| {
            super::attrs::parse_attr_path(attr).is_ok_and(|path| named.contains(&path))
        };
        let roots: HashSet<&str> = self
            .previous_roots
            .iter()
            .filter(|(attr, root)| same(attr) || same(root))
            .map(|(_, root)| root.as_str())
            .collect();
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (attr, root) in &self.previous_roots {
            if roots.contains(root.as_str()) {
                groups.entry(root.clone()).or_default().push(attr.clone());
            }
        }
        for (root, members) in &mut groups {
            if !members.contains(root) {
                members.push(root.clone());
            }
        }
        groups
    }

    pub(super) fn note_known(&self, attr: &str) {
        lock(&self.known).insert(attr.to_owned());
    }

    /// The enumeration did not finish: keep the stored groups (as watch's
    /// `prune_decision` keeps the index).
    pub(super) fn note_incomplete(&self) {
        self.incomplete
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// `attr` was sent on as a single job.
    pub(super) fn note_dispatched_alone(&self, attr: &str) {
        lock(&self.dispatched_alone).insert(attr.to_owned());
    }

    pub(super) fn note_declaration(&self, attr: &str, parent: Option<String>) {
        lock(&self.declared).insert(attr.to_owned(), parent);
    }

    /// Whether a request for `attr` must wait for the groups to be resolved:
    /// it declares a parent, was grouped before, or is named as a parent.
    pub(super) fn should_hold(&self, attr: &str) -> bool {
        let declared = lock(&self.declared);
        if let Some(parent) = declared.get(attr) {
            if parent.is_some() {
                return true;
            }
        } else if self.previous_roots.contains_key(attr) {
            return true;
        }
        if self.previous_roots.values().any(|root| root == attr) {
            return true;
        }
        let tail = crate::groups::split_attr_path(attr)
            .last()
            .copied()
            .unwrap_or(attr);
        declared
            .values()
            .flatten()
            .any(|p| p == attr || p.as_str() == tail)
    }

    /// Resolve and store the groups, then turn the held requests into jobs.
    pub(super) async fn finish(
        &self,
        db: &Database,
        repo: &str,
        held: Vec<UpdateRequest>,
    ) -> Vec<UpdateJob> {
        let mut known = lock(&self.known).clone();
        let declared = lock(&self.declared).clone();
        let incomplete = self.incomplete.load(std::sync::atomic::Ordering::Relaxed);

        let mut parents = self.previous_parents.clone();
        let fresh: Vec<(&str, &str)> = declared
            .iter()
            .filter_map(|(attr, parent)| parent.as_deref().map(|p| (attr.as_str(), p)))
            .collect();
        for (attr, parent) in &declared {
            if parent.is_none() {
                parents.remove(attr);
            }
        }
        // Packages gone from the repo leave their groups (only known when
        // the whole set was enumerated, completely).
        if self.partial {
            // Resolve parents (`a.b.p`, `a.p`, `p`) against every package,
            // not just the few evaluated.
            match db.attr_paths(repo).await {
                Ok(tracked) => known.extend(tracked),
                Err(e) => warn!("Failed to load tracked packages: {e:#}"),
            }
            known.extend(self.previous_roots.keys().cloned());
        } else if !incomplete {
            parents.retain(|attr, _| known.is_empty() || known.contains(attr));
        }
        parents.extend(resolve_declarations(fresh, &known, "run"));

        let roots = resolve_roots(&parents);
        if incomplete {
            warn!("Evaluation incomplete: keeping the stored update groups");
        } else if let Err(e) = db.replace_groups(repo, &parents, &roots).await {
            warn!("Failed to store update groups: {e:#}");
        }
        let dispatched_alone = lock(&self.dispatched_alone).clone();
        group_jobs_excluding(db, repo, held, &roots, &dispatched_alone).await
    }
}

/// `jobs` with those fixing the most severe known vulnerabilities (from the
/// last CVE scan) first; the order is kept otherwise. `run` dispatches its
/// held group jobs this way once the checker finished.
pub(super) async fn security_first(db: &Database, jobs: Vec<UpdateJob>) -> Vec<UpdateJob> {
    let mut keyed = Vec::with_capacity(jobs.len());
    for job in jobs {
        let mut severity = None;
        for req in job.requests() {
            match crate::cve::store::security_fixes_for_update(
                db.pool(),
                req.repo(),
                &req.attr_path,
                &req.current_version,
                &req.new_version,
            )
            .await
            {
                Ok(fixes) => severity = severity.max(crate::cve::store::max_severity(&fixes)),
                Err(e) => debug!("{}: security fix lookup failed: {e:#}", req.attr_path),
            }
        }
        keyed.push((severity, job));
    }
    order_by_severity(keyed)
}

/// Most severe first, stable among equals (`None`, fixing nothing, last).
fn order_by_severity<T>(mut keyed: Vec<(Option<VulnSeverity>, T)>) -> Vec<T> {
    keyed.sort_by_key(|(severity, _)| std::cmp::Reverse(*severity));
    keyed.into_iter().map(|(_, job)| job).collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::PackageInfo;

    async fn setup_db() -> Database {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        Database::from(pool)
    }

    #[test]
    fn security_fixes_go_first_in_stable_order() {
        use VulnSeverity::{Critical, High, Low};
        let ordered = order_by_severity(vec![
            (None, "a"),
            (Some(Low), "b"),
            (Some(Critical), "c"),
            (None, "d"),
            (Some(High), "e"),
            (Some(Critical), "f"),
        ]);
        assert_eq!(ordered, ["c", "f", "e", "b", "a", "d"]);
    }

    #[tokio::test]
    async fn incomplete_evaluation_keeps_stored_groups() {
        let db = setup_db().await;
        for attr in ["aws-c-io", "aws-crt-cpp", "hello"] {
            db.upsert_package_info("", attr, "1.0", &PackageInfo::default())
                .await
                .unwrap();
        }
        let parents = BTreeMap::from([("aws-c-io".to_owned(), "aws-crt-cpp".to_owned())]);
        let roots = resolve_roots(&parents);
        db.replace_groups("", &parents, &roots).await.unwrap();

        // The enumeration broke off after `hello`: aws-c-io was never seen.
        let groups = RunGroups::load(&db, "").await;
        groups.note_known("hello");
        groups.note_incomplete();
        groups.finish(&db, "", Vec::new()).await;
        assert_eq!(db.group_roots("").await.unwrap(), roots);

        // A complete enumeration without the child drops the group.
        let groups = RunGroups::load(&db, "").await;
        groups.note_known("hello");
        groups.note_known("aws-crt-cpp");
        groups.finish(&db, "", Vec::new()).await;
        assert!(db.group_roots("").await.unwrap().is_empty());
    }

    /// `run --attr`: evaluating a few packages keeps the other stored
    /// groups, and resolves new declarations against every tracked package.
    #[tokio::test]
    async fn attr_limited_run_keeps_stored_groups() {
        let db = setup_db().await;
        for attr in ["aws-c-io", "aws-crt-cpp", "hello", "scope.aws-c-s3"] {
            db.upsert_package_info("", attr, "1.0", &PackageInfo::default())
                .await
                .unwrap();
        }
        let parents = BTreeMap::from([("aws-c-io".to_owned(), "aws-crt-cpp".to_owned())]);
        db.replace_groups("", &parents, &resolve_roots(&parents))
            .await
            .unwrap();

        let mut groups = RunGroups::load(&db, "").await;
        groups.set_partial();
        groups.note_known("hello");
        groups.note_declaration("hello", None);
        // A scoped child naming a top-level parent that wasn't evaluated.
        groups.note_known("scope.aws-c-s3");
        groups.note_declaration("scope.aws-c-s3", Some("aws-crt-cpp".to_owned()));
        groups.finish(&db, "", Vec::new()).await;

        let roots = db.group_roots("").await.unwrap();
        assert_eq!(
            roots.get("aws-c-io").map(String::as_str),
            Some("aws-crt-cpp")
        );
        assert_eq!(
            roots.get("scope.aws-c-s3").map(String::as_str),
            Some("aws-crt-cpp")
        );
        assert_eq!(roots.get("hello"), None);
    }

    #[tokio::test]
    async fn stored_groups_of_named_attrs() {
        let db = setup_db().await;
        for attr in [
            "aws-c-io",
            "aws-c-s3",
            "aws-crt-cpp",
            "\"389-ds-base\"",
            "hello",
        ] {
            db.upsert_package_info("", attr, "1.0", &PackageInfo::default())
                .await
                .unwrap();
        }
        let parents = BTreeMap::from([
            ("aws-c-io".to_owned(), "aws-crt-cpp".to_owned()),
            ("aws-c-s3".to_owned(), "aws-crt-cpp".to_owned()),
            ("\"389-ds-base\"".to_owned(), "ds-label".to_owned()),
        ]);
        db.replace_groups("", &parents, &resolve_roots(&parents))
            .await
            .unwrap();
        let groups = RunGroups::load(&db, "").await;
        let named = |attrs: &[&str]| -> Vec<Vec<String>> {
            attrs
                .iter()
                .map(|a| crate::commands::run::attrs::parse_attr_path(a).unwrap())
                .collect()
        };
        let aws = (
            "aws-crt-cpp".to_owned(),
            vec![
                "aws-c-io".to_owned(),
                "aws-c-s3".to_owned(),
                "aws-crt-cpp".to_owned(),
            ],
        );
        type Groups = BTreeMap<String, Vec<String>>;
        let cases: Vec<(Vec<Vec<String>>, Groups)> = vec![
            (named(&["hello"]), BTreeMap::new()),
            (named(&["aws-c-io"]), BTreeMap::from([aws.clone()])),
            // Naming the root brings its members.
            (named(&["aws-crt-cpp"]), BTreeMap::from([aws])),
            // Quoting doesn't matter; a label root is listed (and then
            // skipped by the select when it is not a package).
            (
                named(&["389-ds-base"]),
                BTreeMap::from([(
                    "ds-label".to_owned(),
                    vec!["\"389-ds-base\"".to_owned(), "ds-label".to_owned()],
                )]),
            ),
        ];
        for (named, expected) in cases {
            assert_eq!(groups.stored_groups_of(&named), expected, "{named:?}");
        }
    }

    #[tokio::test]
    async fn a_root_dispatched_alone_is_not_proposed_again_by_its_group() {
        let db = setup_db().await;
        for attr in ["aws-c-io", "aws-crt-cpp"] {
            db.upsert_package_info("", attr, "1.0", &PackageInfo::default())
                .await
                .unwrap();
            db.record_update_available("", attr, "1.0", "1.1")
                .await
                .unwrap();
        }
        let request = |attr: &str| UpdateRequest {
            attr_path: attr.to_owned(),
            drv_path: None,
            current_version: "1.0".to_owned(),
            new_version: "1.1".to_owned(),
            repo_name: None,
            eval_entry_point: None,
            pr_config: None,
            fork: None,
        };

        // First run: the root is evaluated before its child declares it,
        // so it goes out as a single job.
        let groups = RunGroups::load(&db, "").await;
        groups.note_known("aws-crt-cpp");
        groups.note_declaration("aws-crt-cpp", None);
        assert!(!groups.should_hold("aws-crt-cpp"));
        groups.note_dispatched_alone("aws-crt-cpp");
        groups.note_known("aws-c-io");
        groups.note_declaration("aws-c-io", Some("aws-crt-cpp".to_owned()));
        assert!(groups.should_hold("aws-c-io"));

        let jobs = groups.finish(&db, "", vec![request("aws-c-io")]).await;
        let [UpdateJob::Group(group)] = jobs.as_slice() else {
            panic!("expected one group job: {jobs:?}");
        };
        let members: Vec<&str> = group.members.iter().map(|m| m.attr_path.as_str()).collect();
        assert_eq!(members, ["aws-c-io"]);
        assert!(group.verify.iter().any(|a| a == "aws-crt-cpp"));
    }
}
