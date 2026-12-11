-- Indexes for repository lookups that filtered or joined on unindexed columns.
-- Each one backs a query in src-tauri/src/persistence/repositories.

-- clients: target lookup on boot, image ownership checks, snapshot references.
CREATE INDEX idx_clients_master ON clients(master);
CREATE INDEX idx_clients_target_iqn ON clients(target_iqn);
CREATE INDEX idx_clients_snapshot ON clients(snapshot);

-- `mac` is UNIQUE, so its automatic index already serves every lookup; the
-- explicit duplicate only adds write cost.
DROP INDEX IF EXISTS idx_clients_mac;

-- Installation history: per-client session lists and bounded event reads.
CREATE INDEX idx_installation_sessions_client ON installation_sessions(client_id, created_at);
CREATE INDEX idx_installation_events_session ON installation_events(session_id, sequence);

-- Super sessions are looked up and deleted by the image they came from.
CREATE INDEX idx_super_sessions_prior_image ON super_sessions(prior_image_id);

-- A master dataset is resolved back to the clients using it as a game disk.
CREATE INDEX idx_client_game_disks_master ON client_game_disks(master_dataset);

-- Image deletion clears the candidate reference on boot tests.
CREATE INDEX idx_boot_tests_candidate_image ON windows_revision_boot_tests(candidate_image_id);
