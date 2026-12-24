-- NULL for an object a Project left on a previous track, which has no allocation in its config.
ALTER TABLE pending_cleanups ADD COLUMN allocation_name TEXT;
ALTER TABLE pending_cleanups ADD COLUMN project_path TEXT;
ALTER TABLE pending_cleanups ADD COLUMN reason TEXT NOT NULL DEFAULT 'worktree_removed'
    CHECK (reason IN ('worktree_removed', 'unlinked'));
ALTER TABLE pending_cleanups ADD COLUMN requested INTEGER NOT NULL DEFAULT 0;
ALTER TABLE pending_cleanups ADD COLUMN started INTEGER NOT NULL DEFAULT 0;
ALTER TABLE pending_cleanups ADD COLUMN last_failed_at TEXT;
UPDATE pending_cleanups SET last_failed_at = created_at WHERE last_error IS NOT NULL;

-- No row means the default period, and NULL minutes means never.
CREATE TABLE cleanup_delay (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    minutes INTEGER CHECK (minutes >= 0)
);
