-- All approvals before this migration ran under /bin/sh.
ALTER TABLE hook_approvals ADD COLUMN shell TEXT NOT NULL DEFAULT '/bin/sh';
