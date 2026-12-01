-- passthru.ekapkgs-update.allowed-suffixes of an indexed package, as a JSON
-- array of strings (e.g. ["lts-lgpl"]): words a release version may carry
-- besides single letters, `post`, prerelease markers (when
-- include_prereleases) and the words of current_version. A release with any
-- other word (`1.10-branchpoint`, `2.0.1-osx`) is not an update candidate.
-- NULL = none. Watch fills it at the next index build.
ALTER TABLE upstream_index ADD COLUMN allowed_suffixes TEXT;
