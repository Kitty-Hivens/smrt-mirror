-- Which shape of facts a build row holds.
--
-- The first reads kept the modids a manifest names and dropped the windows it
-- puts on them, and the version the build declares for itself. A loader checks
-- both: a dependant's window against the installed mod's own version, for an
-- optional dependency as much as a required one. A row from before is still
-- read until the jar is fetched once more and the row is replaced, so the check
-- is never left with nothing in between.
ALTER TABLE artifact_build ADD COLUMN facts_rev INTEGER NOT NULL DEFAULT 0;
