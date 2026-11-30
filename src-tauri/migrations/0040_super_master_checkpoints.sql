ALTER TABLE super_sessions ADD COLUMN undo_snapshot_name TEXT;
ALTER TABLE super_sessions ADD COLUMN checkpoint_rolled_back INTEGER NOT NULL DEFAULT 0;

-- A direct-master session reserves writes to the master, while assignments to
-- immutable snapshots of that master can still be created and booted.
CREATE VIEW super_master_reservations AS
SELECT s.id, s.client_id, s.prior_image_id, i.name AS dataset
FROM super_sessions s JOIN images i ON i.id = s.prior_image_id
WHERE s.state != 'completed'
  AND s.working_origin_snapshot = i.name || '@pre-super-' || replace(s.id, '-', '');

CREATE TRIGGER super_master_client_insert
BEFORE INSERT ON clients
WHEN trim(coalesce(NEW.snapshot, '')) = '' AND EXISTS (
    SELECT 1 FROM super_master_reservations WHERE dataset = NEW.master
)
BEGIN
    SELECT raise(ABORT, 'Master image is reserved for Super Client');
END;

CREATE TRIGGER super_master_client_update
BEFORE UPDATE OF master, snapshot ON clients
WHEN trim(coalesce(NEW.snapshot, '')) = '' AND EXISTS (
    SELECT 1 FROM super_master_reservations
    WHERE dataset = NEW.master AND client_id != NEW.id
)
BEGIN
    SELECT raise(ABORT, 'Master image is reserved for Super Client');
END;
