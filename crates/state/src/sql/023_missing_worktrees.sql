-- When PV first saw a discovered worktree's checkout missing. NULL while the checkout exists or Git
-- keeps the worktree locked.
ALTER TABLE projects ADD COLUMN checkout_missing_since TEXT;
