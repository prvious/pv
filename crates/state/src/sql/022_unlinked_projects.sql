-- Set for a discovered worktree Project, so its data never goes to another worktree at its path.
ALTER TABLE pending_cleanups ADD COLUMN worktree_id TEXT;

-- When the last linked Project using the folder was unlinked. NULL means the approval doesn't expire.
ALTER TABLE hook_approvals ADD COLUMN unlinked_at TEXT;
