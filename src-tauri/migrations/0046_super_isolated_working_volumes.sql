DROP VIEW super_master_reservations;

-- Keep the publication destination stable while the session edits a clone.
CREATE VIEW super_master_reservations AS
SELECT s.id, s.client_id, s.prior_image_id, i.name AS dataset, s.working_clone
FROM super_sessions s JOIN images i ON i.id = s.prior_image_id
WHERE s.state != 'completed'
  AND s.working_origin_snapshot IN (
      i.name || '@pre-super-' || replace(s.id, '-', ''),
      i.name || '@super-base-' || replace(s.id, '-', '')
  );
