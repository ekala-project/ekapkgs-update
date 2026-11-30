-- A built update that was not proposed: there is no PR configuration, or
-- the PR was declined in --interactive. skipped_version is its target and
-- skipped_reason says why; next_attempt (2 days) holds it back, so neither
-- run nor watch rebuilds the same version on every pass. A newer release is
-- dispatched by watch at once. Cleared by the next success or failure.
ALTER TABLE updates ADD COLUMN skipped_version TEXT;
ALTER TABLE updates ADD COLUMN skipped_reason TEXT;
