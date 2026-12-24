-- Review portal (ekapkgs-update-web `/review`): reviewers log in with GitHub,
-- look at ekapkgs-update's open PRs and queue them for merging. Written by
-- the web server only; the CLI never reads these tables.

-- The merge queue. A reviewer's Merge posts an APPROVE review as the
-- reviewer, then adds a row here; the web server's queue worker merges it
-- (as the GitHub App) once the PR is mergeable and its checks passed, and
-- only at `head_sha`.
CREATE TABLE IF NOT EXISTS review_queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_name TEXT NOT NULL,        -- updates.repo_name of the PR's packages
    owner TEXT NOT NULL,            -- GitHub repository of the PR
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    title TEXT NOT NULL,            -- PR title when queued
    head_sha TEXT NOT NULL,         -- the reviewed commit; a PR that moved is not merged
    requested_by TEXT NOT NULL,     -- GitHub login that clicked Merge
    status TEXT NOT NULL,           -- 'queued' (not checked yet) | 'waiting' (checks pending, not mergeable yet)
                                    -- | 'merging' | 'merged' | 'failed' | 'cancelled'
    detail TEXT,                    -- what it waits on, or why it failed / was cancelled
    checks INTEGER NOT NULL DEFAULT 0,  -- times the worker looked at it
    queued_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    next_check_at TEXT,             -- when the worker looks again (queued/waiting)
    finished_at TEXT,               -- merged, failed or cancelled
    merge_sha TEXT                  -- the merge commit
);

CREATE INDEX IF NOT EXISTS idx_review_queue_due ON review_queue(status, next_check_at);
CREATE INDEX IF NOT EXISTS idx_review_queue_pr ON review_queue(owner, repo, pr_number);
-- At most one live entry per PR.
CREATE UNIQUE INDEX IF NOT EXISTS idx_review_queue_live
    ON review_queue(owner, repo, pr_number) WHERE status IN ('queued', 'waiting', 'merging');

-- What reviewers did in the portal (also visible on GitHub as reviews,
-- comments and closures).
CREATE TABLE IF NOT EXISTS review_actions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_name TEXT NOT NULL,
    owner TEXT NOT NULL,
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT,                  -- the commit reviewed
    proposal TEXT,                  -- the PR's proposed versions then ('attr=version' lines): a newer
                                    -- proposal (the bot pushed another release) makes the action stale
    login TEXT NOT NULL,
    action TEXT NOT NULL,           -- 'merge' (approved + queued) | 'request_changes' | 'comment' | 'close' | 'cancel'
    body TEXT,                      -- review/comment text or close reason
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_review_actions_pr ON review_actions(owner, repo, pr_number, id);
