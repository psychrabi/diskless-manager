-- Older Super saves changed the writeback dataset without updating its device path.
UPDATE clients
SET block_device = '/dev/zvol/' || writeback
WHERE mode = 'normal'
  AND NOT EXISTS (SELECT 1 FROM installation_sessions WHERE client_id = clients.id AND closed_at IS NULL)
  AND block_device IS NOT '/dev/zvol/' || writeback
  AND EXISTS (
    SELECT 1
    FROM super_sessions AS session
    WHERE session.client_id = clients.id
      AND session.state = 'completed'
      AND clients.block_store = 'super_saved_' || replace(session.id, '-', '')
      AND substr(clients.writeback, -(7 + length(replace(session.id, '-', ''))))
          = '/super-' || replace(session.id, '-', '')
      AND substr(clients.master, -(16 + length(replace(session.id, '-', ''))))
          = '/super-revision-' || replace(session.id, '-', '')
      AND clients.snapshot = clients.master || '@published-' || replace(session.id, '-', '')
  );
