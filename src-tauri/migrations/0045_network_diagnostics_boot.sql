CREATE TABLE network_diagnostics_boots (
    client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
    id TEXT NOT NULL UNIQUE,
    client_ip TEXT NOT NULL,
    requested_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    boot_served_at INTEGER,
    link TEXT,
    probe TEXT
);
