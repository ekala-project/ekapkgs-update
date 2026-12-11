-- Failure categories (`failure_category.rs`): what kind of problem each
-- recorded failure ran into, derived from `error_log`, `phase` and
-- `error_type` by `failure_category::classify`.
--
-- Written by `record_failed_update`. Rows with no category, or one from an
-- older classifier (failure_category_version < CLASSIFIER_VERSION), are
-- (re)classified at startup by `repair_derived_state`, in chunks; so these
-- columns are NULL until the first start after this migration.
-- `categorize-failures` recomputes them (optionally with an LLM fallback).

ALTER TABLE update_logs ADD COLUMN failure_category TEXT;         -- FailureCategory::as_str(): 'patch', 'missing_dependency', 'source_not_found', …
ALTER TABLE update_logs ADD COLUMN failure_phase TEXT;            -- stdenv phase the failing derivation was in ('buildPhase'), from its own log tail
ALTER TABLE update_logs ADD COLUMN failure_detail TEXT;           -- what failed: dependency, patch file, symbol, test id, URL, …
ALTER TABLE update_logs ADD COLUMN failed_drv TEXT;               -- first failing derivation (`Cannot build '<drv>'`)
ALTER TABLE update_logs ADD COLUMN failure_dependency INTEGER;    -- 1: the failing derivation is a dependency, not the package's own
ALTER TABLE update_logs ADD COLUMN failure_category_source TEXT;  -- layer that decided: 'structured', 'rule', 'phase', 'fallback', 'llm'
ALTER TABLE update_logs ADD COLUMN failure_category_version INTEGER; -- CLASSIFIER_VERSION of the rules that classified the row

-- Category of the package's last failure, for the package list. Written
-- with last_error; kept like it when the package moves on.
ALTER TABLE updates ADD COLUMN last_failure_category TEXT;

CREATE INDEX idx_update_logs_failure_category ON update_logs(failure_category);
-- The startup backfill looks for unclassified or outdated rows.
CREATE INDEX idx_update_logs_failure_category_version ON update_logs(failure_category_version);
