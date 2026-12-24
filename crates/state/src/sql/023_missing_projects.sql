-- When PV first saw the Project's folder missing. NULL while the folder exists or PV can't tell.
ALTER TABLE projects ADD COLUMN missing_since TEXT;
