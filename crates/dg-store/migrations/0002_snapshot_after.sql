-- Migration 2 (§8.3, §4.4): the hash a turn produced for a path.
--
-- `after_sha256` is written once the write of that turn completed, so `revert_turn` compares
-- the disk against the hash *this turn* produced instead of the newest one of the session.
-- `after_set = 1` with `after_sha256 IS NULL` means "the turn removed the file".
ALTER TABLE snapshots ADD COLUMN after_sha256 TEXT;
ALTER TABLE snapshots ADD COLUMN after_set INTEGER NOT NULL DEFAULT 0;
