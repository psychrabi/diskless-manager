-- Identity and `written` size of the clone a reset made, measured before any
-- client could reach it. A persistent client without them counts as having
-- saved changes.
ALTER TABLE clients ADD COLUMN reset_clone_guid TEXT;
ALTER TABLE clients ADD COLUMN reset_clone_written INTEGER;
