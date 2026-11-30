-- update_logs was keyed by drv_path alone: the derivation of the package
-- *before* the update. `run` (repo '') and multi-repo watch on the same
-- checkout produce the same drv, so one's failure overwrote the other's row
-- (including its repo_name), and failures of different target versions
-- (1.1, later 1.2) replaced each other.
--
-- Rebuild the table with a surrogate key. A row is one failed attempt:
-- (repo_name, drv_path, new_version) is unique, so a retry of the same
-- update replaces its row, while other repos and versions get their own.

CREATE TABLE update_logs_new (
    id INTEGER PRIMARY KEY,
    drv_path TEXT NOT NULL,                  -- pre-update drv, or `<repo>:<attr>@<version>` without one
    attr_path TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    status TEXT NOT NULL,
    error_log TEXT NOT NULL,
    old_version TEXT,
    new_version TEXT,                        -- target version of the attempt
    session_id TEXT,
    repo_name TEXT NOT NULL DEFAULT '',
    phase TEXT,
    error_type TEXT
);

INSERT INTO update_logs_new (drv_path, attr_path, timestamp, status, error_log, old_version,
                             new_version, session_id, repo_name, phase, error_type)
SELECT drv_path, attr_path, timestamp, status, error_log, old_version,
       new_version, session_id, repo_name, phase, error_type
FROM update_logs;

DROP TABLE update_logs;
ALTER TABLE update_logs_new RENAME TO update_logs;

CREATE UNIQUE INDEX idx_update_logs_attempt
    ON update_logs(repo_name, drv_path, COALESCE(new_version, ''));
CREATE INDEX idx_update_logs_attr_path ON update_logs(attr_path);
CREATE INDEX idx_update_logs_timestamp ON update_logs(timestamp DESC);
CREATE INDEX idx_logs_session ON update_logs(session_id);
CREATE INDEX idx_logs_repo_attr ON update_logs(repo_name, attr_path);
