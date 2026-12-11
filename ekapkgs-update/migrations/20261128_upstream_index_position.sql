-- meta.position of an indexed package ("<file>:<line>", the file inside the
-- repository's checkout), so `ekapkgs-update sources` can list and fix the
-- package files of problem sources without evaluating them. NULL until
-- watch's next index build.
ALTER TABLE upstream_index ADD COLUMN position TEXT;
