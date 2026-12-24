-- When PV first saw the Project's folder missing. NULL while the folder exists or PV can't tell.
ALTER TABLE projects ADD COLUMN missing_since TEXT;
-- Where the drive holding the Project's folder was mounted when PV last saw the folder. NULL until PV
-- has seen it.
ALTER TABLE projects ADD COLUMN mount_point TEXT;
