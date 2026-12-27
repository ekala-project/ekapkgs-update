//! Keep watched checkouts current with their upstream (fast-forward only).
//!
//! Before every index build, a managed checkout is fetched from the remote
//! pointing at its upstream repository and fast-forwarded to
//! `<remote>/<base_branch>`. Update worktrees are created from `HEAD`, so
//! this is what keeps proposed updates based on recent upstream state.
//!
//! The sync never rewrites local history: when the checkout has diverged
//! (e.g. branch-mode commits that upstream hasn't merged while upstream
//! moved on), a warning is logged, the stale tree is kept and the repo is
//! recorded as `diverged` for the dashboard.
//!
//! A managed checkout belongs to the tool, so before fetching the sync
//! repairs what an interrupted git command leaves behind: stale lock files
//! ([`remove_stale_locks`]), uncommitted changes (stashed,
//! [`stash_leftovers`]) and another branch checked out ([`return_to_base`]).
//! Otherwise one killed `merge --ff-only` blocks every later sync.

use std::path::Path;

use tracing::{debug, info, warn};

use super::{ResolvedRepo, run_git_in};
use crate::database::{Database, RepoSyncStatus};
use crate::github::parse_github_url;

/// Fetch and fast-forward a repository checkout, recording the result,
/// unless the checkout is busy: `None` when another task holds its lock
/// ([`crate::git::checkout_lock`]): a sync or index build (which syncs first
/// anyway), or a branch-mode update, which may run for hours. Poll cycles use
/// it before dispatching, so they never wait for an update.
///
/// Unmanaged (legacy single-repo) checkouts are never fetched or merged;
/// only their current `HEAD` is recorded.
pub async fn try_sync_repo(repo: &ResolvedRepo, db: &Database) -> Option<RepoSyncStatus> {
    let lock = crate::git::checkout_lock(&repo.repo_dir);
    let _checkout = lock.try_lock().ok()?;
    Some(sync_repo_locked(repo, db).await)
}

/// Fetch and fast-forward a checkout for a caller that holds its lock (see
/// [`try_sync_repo`]).
pub async fn sync_repo_locked(repo: &ResolvedRepo, db: &Database) -> RepoSyncStatus {
    if !repo.managed {
        record_unmanaged(repo, db).await;
        return RepoSyncStatus::Unmanaged;
    }

    let (status, error) = match fast_forward(repo).await {
        Ok(Synced::UpToDate) => {
            debug!("[{}] Checkout is up to date", repo.label());
            (RepoSyncStatus::Ok, None)
        },
        Ok(Synced::FastForwarded { from, to }) => {
            info!(
                "[{}] Fast-forwarded {} -> {}",
                repo.label(),
                short(&from),
                short(&to)
            );
            (RepoSyncStatus::Ok, None)
        },
        Ok(Synced::Ahead) => {
            info!(
                "[{}] Checkout has local commits not yet upstream; not fast-forwarding",
                repo.label()
            );
            (RepoSyncStatus::Ok, None)
        },
        Ok(Synced::Refused(reason)) => {
            warn!(
                "[{}] {}; keeping the current (possibly stale) tree",
                repo.label(),
                reason
            );
            (RepoSyncStatus::Diverged, Some(reason))
        },
        Err(e) => {
            let message = format!("{e:#}");
            warn!("[{}] Failed to sync checkout: {}", repo.label(), message);
            (RepoSyncStatus::Error, Some(message))
        },
    };

    let head = head_commit(&repo.repo_dir).await;
    if let Err(e) = db
        .record_repo_sync(
            &repo.name,
            status,
            error.as_deref(),
            head.as_ref().map(|(sha, _)| sha.as_str()),
            head.as_ref().map(|(_, subject)| subject.as_str()),
        )
        .await
    {
        warn!("[{}] Failed to record sync status: {:#}", repo.label(), e);
    }
    status
}

/// Record an unmanaged checkout's `HEAD` (no fetch / merge).
async fn record_unmanaged(repo: &ResolvedRepo, db: &Database) {
    let head = head_commit(&repo.repo_dir).await;
    if let Err(e) = db
        .record_repo_sync(
            &repo.name,
            RepoSyncStatus::Unmanaged,
            None,
            head.as_ref().map(|(sha, _)| sha.as_str()),
            head.as_ref().map(|(_, subject)| subject.as_str()),
        )
        .await
    {
        warn!(
            "[{}] Failed to record checkout state: {:#}",
            repo.label(),
            e
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Synced {
    UpToDate,
    FastForwarded {
        from: String,
        to: String,
    },
    /// Local commits on top of upstream; nothing to do.
    Ahead,
    /// Not fast-forwardable; carries the reason.
    Refused(String),
}

/// The branch a managed checkout follows.
fn base_branch(repo: &ResolvedRepo) -> &str {
    repo.pr_config
        .as_ref()
        .map_or("master", |c| c.base_branch.as_str())
}

/// The commit the upstream base branch points at, asked from the remote
/// (`git ls-remote`, no fetch). `None` for unmanaged checkouts, which follow
/// no upstream.
pub async fn remote_head(repo: &ResolvedRepo) -> anyhow::Result<Option<String>> {
    if !repo.managed {
        return Ok(None);
    }
    let remote = upstream_remote(repo).await;
    let refname = format!("refs/heads/{}", base_branch(repo));
    let out = run_git_in(&repo.repo_dir, &["ls-remote", &remote, &refname]).await?;
    let sha = parse_ls_remote(&out, &refname)
        .ok_or_else(|| anyhow::anyhow!("{remote} has no {refname}"))?;
    Ok(Some(sha))
}

/// The sha `ls-remote` output lists for exactly `refname`.
fn parse_ls_remote(output: &str, refname: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name.trim() == refname && !sha.is_empty()).then(|| sha.to_owned())
    })
}

/// The checkout's `HEAD` commit.
pub async fn local_head(dir: &Path) -> Option<String> {
    run_git_in(dir, &["rev-parse", "HEAD"]).await.ok()
}

async fn fast_forward(repo: &ResolvedRepo) -> anyhow::Result<Synced> {
    let dir = repo.repo_dir.as_path();
    let base = base_branch(repo);

    // Undo what an interrupted git command left behind before anything else,
    // so a checkout heals even while the network is down.
    remove_stale_locks(repo).await;
    stash_leftovers(repo).await?;
    if let Some(refused) = return_to_base(repo, base).await {
        return Ok(refused);
    }

    let remote = upstream_remote(repo).await;
    fetch_with_retry(repo, &remote).await?;

    let target = format!("{remote}/{base}");
    let target_sha = run_git_in(
        dir,
        &["rev-parse", "--verify", &format!("{target}^{{commit}}")],
    )
    .await
    .map_err(|e| anyhow::anyhow!("upstream branch {target} not found: {e:#}"))?;
    let head_sha = run_git_in(dir, &["rev-parse", "HEAD"]).await?;

    if head_sha == target_sha {
        return Ok(Synced::UpToDate);
    }
    if is_ancestor(dir, &head_sha, &target_sha).await? {
        run_git_in(dir, &["merge", "--ff-only", "--quiet", &target_sha]).await?;
        return Ok(Synced::FastForwarded {
            from: head_sha,
            to: target_sha,
        });
    }
    if is_ancestor(dir, &target_sha, &head_sha).await? {
        return Ok(Synced::Ahead);
    }
    Ok(Synced::Refused(format!(
        "local {base} has diverged from {target}"
    )))
}

/// Lock files older than this are left over from a git process that was
/// killed: no git command on a managed checkout runs this long while the
/// checkout lock is held (index builds don't run git).
const STALE_LOCK_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Remove `index.lock` / `HEAD.lock` / ref locks of the base branch that a
/// killed git process left behind. While one exists, every later `git
/// merge`, `stash` or `worktree add` fails with "Unable to create
/// '…/index.lock': File exists", so the checkout would never heal. Only
/// locks older than [`STALE_LOCK_AGE`] are removed, in case a git command
/// outside this process is running in the checkout right now.
async fn remove_stale_locks(repo: &ResolvedRepo) {
    let dir = repo.repo_dir.as_path();
    let base_ref = format!("refs/heads/{}.lock", base_branch(repo));
    for lock in ["index.lock", "HEAD.lock", base_ref.as_str()] {
        let Ok(path) = run_git_in(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", lock],
        )
        .await
        else {
            continue;
        };
        let path = Path::new(&path);
        let Some(age) = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
        else {
            continue;
        };
        if age < STALE_LOCK_AGE {
            debug!(
                "[{}] {} is recent ({}s); leaving it",
                repo.label(),
                path.display(),
                age.as_secs()
            );
            continue;
        }
        match tokio::fs::remove_file(path).await {
            Ok(()) => warn!(
                "[{}] Removed stale git lock {} ({} min old)",
                repo.label(),
                path.display(),
                age.as_secs() / 60
            ),
            Err(e) => warn!(
                "[{}] Failed to remove stale git lock {}: {e}",
                repo.label(),
                path.display()
            ),
        }
    }
}

/// Stash uncommitted changes in a managed checkout.
///
/// Nothing edits a managed checkout on purpose: updates run in worktrees,
/// and a branch-mode update commits or reverts what it touched while holding
/// the checkout lock, which the sync holds too. Changes found here are
/// leftovers: most often a fast-forward that was killed after git rewrote
/// some files but before it moved the index and `HEAD` (the files then show
/// as modified, containing upstream's new content). Every later `merge
/// --ff-only` refuses to overwrite them, so the checkout, its index and every
/// worktree created from it would stay stale forever. They are stashed
/// (`git stash list` in the checkout recovers them), not discarded.
async fn stash_leftovers(repo: &ResolvedRepo) -> anyhow::Result<()> {
    let dir = repo.repo_dir.as_path();
    let status = run_git_in(dir, &["status", "--porcelain", "--untracked-files=all"]).await?;
    if status.is_empty() {
        return Ok(());
    }
    let paths: Vec<&str> = status.lines().map(str::trim).collect();
    let message = format!(
        "ekapkgs-update: leftover changes in managed checkout {}",
        repo.label()
    );
    run_git_in(
        dir,
        &[
            "-c",
            "user.name=ekapkgs-update",
            "-c",
            "user.email=noreply@ekapkgs.org",
            "stash",
            "push",
            "--include-untracked",
            "--quiet",
            "-m",
            &message,
        ],
    )
    .await
    .map_err(|e| {
        anyhow::anyhow!(
            "managed checkout has uncommitted changes ({}) that could not be stashed: {e:#}",
            paths.join(", ")
        )
    })?;
    warn!(
        "[{}] Managed checkout had uncommitted changes, stashed them (`git stash list` in {}): {}",
        repo.label(),
        dir.display(),
        paths.join(", ")
    );
    Ok(())
}

/// Check the base branch out again when a managed checkout is on another
/// branch (an interrupted command, someone working in it by hand). That
/// branch and its commits are kept; only `HEAD` moves. A detached `HEAD` is
/// left alone (it is fast-forwarded like the branch). Returns the refusal
/// when the base branch cannot be checked out.
async fn return_to_base(repo: &ResolvedRepo, base: &str) -> Option<Synced> {
    let dir = repo.repo_dir.as_path();
    let branch = run_git_in(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()?;
    if branch == base {
        return None;
    }
    match run_git_in(dir, &["checkout", "--quiet", base]).await {
        Ok(_) => {
            warn!(
                "[{}] Managed checkout was on branch '{branch}'; checked out '{base}' again",
                repo.label()
            );
            None
        },
        Err(e) => Some(Synced::Refused(format!(
            "checkout is on branch '{branch}', expected '{base}', and '{base}' cannot be checked out: {e:#}"
        ))),
    }
}

/// Delays between `git fetch` attempts. At boot the service can start before
/// the network is routable even after `network-online.target`; a failed
/// startup sync would otherwise leave the checkout stale until the next
/// re-index.
const FETCH_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(45),
];

async fn fetch_with_retry(repo: &ResolvedRepo, remote: &str) -> anyhow::Result<()> {
    let dir = repo.repo_dir.as_path();
    let mut delays = FETCH_RETRY_DELAYS.iter();
    loop {
        match run_git_in(dir, &["fetch", "--prune", remote]).await {
            Ok(_) => return Ok(()),
            Err(e) => match delays.next() {
                Some(delay) => {
                    warn!(
                        "[{}] git fetch {} failed ({:#}); retrying in {}s",
                        repo.label(),
                        remote,
                        e,
                        delay.as_secs()
                    );
                    tokio::time::sleep(*delay).await;
                },
                None => return Err(e),
            },
        }
    }
}

/// The remote whose URL points at the configured upstream (falls back to
/// `origin`).
async fn upstream_remote(repo: &ResolvedRepo) -> String {
    let fallback = || "origin".to_owned();
    let Some(cfg) = repo.pr_config.as_ref() else {
        return fallback();
    };
    let Ok(remotes) = run_git_in(&repo.repo_dir, &["remote"]).await else {
        return fallback();
    };
    for name in remotes.lines().map(str::trim).filter(|n| !n.is_empty()) {
        let Ok(url) = run_git_in(&repo.repo_dir, &["remote", "get-url", name]).await else {
            continue;
        };
        if parse_github_url(&url).is_some_and(|gh| {
            gh.owner.eq_ignore_ascii_case(&cfg.owner) && gh.repo.eq_ignore_ascii_case(&cfg.repo)
        }) {
            return name.to_owned();
        }
    }
    fallback()
}

/// `git merge-base --is-ancestor a b`: exit 0 = yes, 1 = no, else error.
async fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> anyhow::Result<bool> {
    let output = tokio::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(dir)
        .output()
        .await?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base --is-ancestor failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// `HEAD` commit sha and subject.
async fn head_commit(dir: &Path) -> Option<(String, String)> {
    let out = run_git_in(dir, &["log", "-1", "--format=%H%x00%s"])
        .await
        .ok()?;
    let (sha, subject) = out.split_once('\0')?;
    Some((sha.to_owned(), subject.to_owned()))
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::PrConfig;

    async fn git(dir: &Path, args: &[&str]) -> String {
        run_git_in(dir, args).await.unwrap()
    }

    async fn commit(dir: &Path, file: &str, msg: &str) {
        tokio::fs::write(dir.join(file), msg).await.unwrap();
        git(dir, &["add", file]).await;
        git(dir, &["commit", "--quiet", "-m", msg]).await;
    }

    async fn configure(dir: &Path) {
        git(dir, &["config", "user.email", "t@example.com"]).await;
        git(dir, &["config", "user.name", "t"]).await;
        git(dir, &["config", "commit.gpgsign", "false"]).await;
    }

    fn resolved(dir: PathBuf) -> ResolvedRepo {
        ResolvedRepo {
            name: "core".into(),
            enumerate_entry_point: dir.join("default.nix").to_string_lossy().to_string(),
            select: None,
            eval_entry_point: dir.join("default.nix").to_string_lossy().to_string(),
            repo_dir: dir,
            pr_config: Some(PrConfig {
                owner: "o".into(),
                repo: "r".into(),
                base_branch: "master".into(),
            }),
            fork: "origin".into(),
            upstream_url: Some("https://github.com/o/r".into()),
            managed: true,
        }
    }

    /// Creates an "upstream" repo and a clone of it.
    async fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream");
        let clone = tmp.path().join("clone");
        tokio::fs::create_dir_all(&upstream).await.unwrap();
        git(&upstream, &["init", "--quiet", "-b", "master"]).await;
        configure(&upstream).await;
        commit(&upstream, "a", "one").await;
        git(
            tmp.path(),
            &[
                "clone",
                "--quiet",
                &upstream.to_string_lossy(),
                &clone.to_string_lossy(),
            ],
        )
        .await;
        configure(&clone).await;
        (tmp, upstream, clone)
    }

    #[tokio::test]
    async fn fast_forward_outcomes() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let (_tmp, upstream, clone) = setup().await;
        let repo = resolved(clone.clone());

        assert_eq!(fast_forward(&repo).await.unwrap(), Synced::UpToDate);

        commit(&upstream, "b", "two").await;
        assert!(matches!(
            fast_forward(&repo).await.unwrap(),
            Synced::FastForwarded { .. }
        ));
        assert_eq!(
            git(&clone, &["rev-parse", "HEAD"]).await,
            git(&upstream, &["rev-parse", "HEAD"]).await
        );

        commit(&clone, "c", "local").await;
        assert_eq!(fast_forward(&repo).await.unwrap(), Synced::Ahead);

        commit(&upstream, "d", "upstream moved").await;
        let local_head = git(&clone, &["rev-parse", "HEAD"]).await;
        assert!(matches!(
            fast_forward(&repo).await.unwrap(),
            Synced::Refused(_)
        ));
        // The stale tree is kept.
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]).await, local_head);

        let (sha, subject) = head_commit(&clone).await.unwrap();
        assert_eq!(sha, local_head);
        assert_eq!(subject, "local");
    }

    fn has_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// The corepkgs incident: a fast-forward killed after git rewrote a file
    /// but before it moved the index and `HEAD` left the file "modified"
    /// (with upstream's content), and every later `merge --ff-only` refused
    /// to overwrite it. The sync stashes the leftovers and fast-forwards.
    #[tokio::test]
    async fn interrupted_fast_forward_heals() {
        if !has_git() {
            return;
        }
        let (_tmp, upstream, clone) = setup().await;
        let repo = resolved(clone.clone());

        commit(&upstream, "a", "two").await;
        commit(&upstream, "b", "new file").await;
        // What the killed merge wrote: `a` updated, `b` created, HEAD and
        // index untouched.
        tokio::fs::write(clone.join("a"), "two").await.unwrap();
        tokio::fs::write(clone.join("b"), "new file").await.unwrap();
        // Reproduce the refusal the plain fast-forward used to hit forever.
        git(&clone, &["fetch", "--quiet"]).await;
        let refused = run_git_in(&clone, &["merge", "--ff-only", "origin/master"])
            .await
            .expect_err("a dirty tree blocks the fast-forward");
        assert!(format!("{refused:#}").contains("would be overwritten"));

        assert!(matches!(
            fast_forward(&repo).await.unwrap(),
            Synced::FastForwarded { .. }
        ));
        assert_eq!(
            git(&clone, &["rev-parse", "HEAD"]).await,
            git(&upstream, &["rev-parse", "HEAD"]).await
        );
        assert_eq!(git(&clone, &["status", "--porcelain"]).await, "");
        // Kept, not discarded.
        let stashes = git(&clone, &["stash", "list"]).await;
        assert_eq!(stashes.lines().count(), 1, "{stashes}");
        assert!(stashes.contains("leftover changes"), "{stashes}");

        // A clean checkout stashes nothing.
        commit(&upstream, "c", "three").await;
        fast_forward(&repo).await.unwrap();
        assert_eq!(git(&clone, &["stash", "list"]).await.lines().count(), 1);
    }

    /// A lock file left by a killed git process is removed once it is old;
    /// a recent one (a git command running right now) is kept.
    #[tokio::test]
    async fn stale_locks_are_removed() {
        if !has_git() {
            return;
        }
        let (_tmp, upstream, clone) = setup().await;
        let repo = resolved(clone.clone());
        let lock = clone.join(".git/index.lock");

        std::fs::write(&lock, "").unwrap();
        remove_stale_locks(&repo).await;
        assert!(lock.exists(), "a fresh lock is kept");

        let old = std::time::SystemTime::now() - STALE_LOCK_AGE * 2;
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        commit(&upstream, "b", "two").await;
        assert!(matches!(
            fast_forward(&repo).await.unwrap(),
            Synced::FastForwarded { .. }
        ));
        assert!(!lock.exists());
    }

    /// A managed checkout left on another branch goes back to the base
    /// branch (the other branch is kept) and is fast-forwarded.
    #[tokio::test]
    async fn other_branch_returns_to_base() {
        if !has_git() {
            return;
        }
        let (_tmp, upstream, clone) = setup().await;
        let repo = resolved(clone.clone());
        git(&clone, &["checkout", "--quiet", "-b", "update/foo/1.0"]).await;
        commit(&clone, "x", "stray").await;
        commit(&upstream, "b", "two").await;

        assert!(matches!(
            fast_forward(&repo).await.unwrap(),
            Synced::FastForwarded { .. }
        ));
        assert_eq!(
            git(&clone, &["symbolic-ref", "--short", "HEAD"]).await,
            "master"
        );
        assert_eq!(
            git(&clone, &["rev-parse", "HEAD"]).await,
            git(&upstream, &["rev-parse", "HEAD"]).await
        );
        git(&clone, &["rev-parse", "--verify", "update/foo/1.0"]).await;
    }

    #[test]
    fn ls_remote_parsing() {
        let out = "abc\trefs/heads/master\ndef\trefs/heads/master-old\n";
        assert_eq!(
            parse_ls_remote(out, "refs/heads/master").as_deref(),
            Some("abc")
        );
        assert_eq!(
            parse_ls_remote(out, "refs/heads/master-old").as_deref(),
            Some("def")
        );
        assert_eq!(parse_ls_remote(out, "refs/heads/main"), None);
        assert_eq!(parse_ls_remote("", "refs/heads/master"), None);
    }

    #[tokio::test]
    async fn remote_head_reads_upstream_without_fetching() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let (_tmp, upstream, clone) = setup().await;
        let repo = resolved(clone.clone());
        let first = git(&upstream, &["rev-parse", "HEAD"]).await;
        assert_eq!(
            remote_head(&repo).await.unwrap().as_deref(),
            Some(first.as_str())
        );

        commit(&upstream, "b", "two").await;
        let second = git(&upstream, &["rev-parse", "HEAD"]).await;
        assert_eq!(
            remote_head(&repo).await.unwrap().as_deref(),
            Some(second.as_str())
        );
        // The checkout itself only moves when synced.
        assert_eq!(local_head(&clone).await.as_deref(), Some(first.as_str()));

        let unmanaged = ResolvedRepo {
            managed: false,
            ..resolved(clone)
        };
        assert_eq!(remote_head(&unmanaged).await.unwrap(), None);
    }
}
