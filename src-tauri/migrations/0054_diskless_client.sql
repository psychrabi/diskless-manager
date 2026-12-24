-- Diskless Client, the service inside a running Linux client. The row appears
-- with its first check-in and holds its latest report plus what an
-- administrator chose for it.
CREATE TABLE client_agents (
    client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    details TEXT NOT NULL,
    problems TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    -- NULL leaves SSH the way the image has it.
    ssh_enabled INTEGER,
    remote_access INTEGER NOT NULL DEFAULT 1,
    -- A power action waiting for the next check-in, which removes it.
    power_action TEXT,
    power_force INTEGER NOT NULL DEFAULT 0,
    power_requested_at INTEGER
);
