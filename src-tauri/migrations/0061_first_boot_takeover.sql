-- A Windows installation with first-run answers publishes the disk that
-- finished its first boot. Until that disk has replaced the saved draft, and
-- the draft with the answer file is destroyed, the session stays in 'saving'.
-- retired_* identify the replaced draft volume, which the session must destroy.
ALTER TABLE installation_sessions ADD COLUMN first_boot_state TEXT
    CHECK (first_boot_state IS NULL OR first_boot_state IN ('shutting_down', 'adopting', 'discarding'));
ALTER TABLE installation_sessions ADD COLUMN retired_volume TEXT;
ALTER TABLE installation_sessions ADD COLUMN retired_volume_guid TEXT;
