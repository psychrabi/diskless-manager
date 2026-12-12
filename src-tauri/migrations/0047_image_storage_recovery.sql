CREATE TABLE image_storage_recovery (
    dataset TEXT PRIMARY KEY,
    image_id TEXT NOT NULL,
    old_dataset TEXT UNIQUE,
    old_os TEXT
);

-- Pending image storage cannot acquire a new client assignment.
CREATE TRIGGER image_rename_client_insert BEFORE INSERT ON clients
WHEN EXISTS (
    SELECT 1 FROM image_storage_recovery
    WHERE (
        NEW.master IN (dataset, old_dataset)
        OR NEW.writeback IN (dataset, old_dataset)
        OR substr(NEW.snapshot, 1, length(dataset) + 1) = dataset || '@'
        OR substr(NEW.snapshot, 1, length(old_dataset) + 1) = old_dataset || '@'
    )
)
BEGIN
    SELECT raise(ABORT, 'Image storage recovery is pending');
END;

CREATE TRIGGER image_rename_client_update BEFORE UPDATE OF master, snapshot, writeback ON clients
WHEN EXISTS (
    SELECT 1 FROM image_storage_recovery
    WHERE (
        NEW.master IN (dataset, old_dataset)
        OR NEW.writeback IN (dataset, old_dataset)
        OR substr(NEW.snapshot, 1, length(dataset) + 1) = dataset || '@'
        OR substr(NEW.snapshot, 1, length(old_dataset) + 1) = old_dataset || '@'
    )
)
BEGIN
    SELECT raise(ABORT, 'Image storage recovery is pending');
END;
