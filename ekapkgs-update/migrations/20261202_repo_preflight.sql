-- Pre-flight check of a watched repository's update credentials (can the
-- update branches be pushed to the fork, and PRs opened on the upstream?).
-- Watch runs it at startup and again before poll cycles (failed repos every
-- cycle, healthy ones hourly); `ekapkgs-update preflight` runs it on demand.
-- A push refused during an update records 'failed' too. Updates of a repo
-- whose check failed are not dispatched until it passes again. NULL when the
-- check does not apply (branch mode, no GitHub upstream) or never ran.
ALTER TABLE watched_repos ADD COLUMN preflight_status TEXT;      -- 'ok' | 'warn' | 'failed'
ALTER TABLE watched_repos ADD COLUMN preflight_error TEXT;       -- failures, then warnings ('<check>: <detail>; …')
ALTER TABLE watched_repos ADD COLUMN preflight_report TEXT;      -- JSON array of {name, status, detail}
ALTER TABLE watched_repos ADD COLUMN preflight_checked_at TEXT;
