-- Indexes for `ekapkgs-update gc` (database/retention.rs): a session may only
-- be deleted once nothing references it, and those reference checks would
-- otherwise scan these tables once per session.
CREATE INDEX IF NOT EXISTS idx_updates_last_session ON updates(last_session_id);
CREATE INDEX IF NOT EXISTS idx_watch_cycles_session ON watch_cycles(session_id);
CREATE INDEX IF NOT EXISTS idx_autofix_queue_session ON autofix_queue(session_id);
