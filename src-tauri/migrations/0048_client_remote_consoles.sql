-- UltraVNC console registered by a booted Windows client. The client
-- generates the password and registers it over its own live iSCSI session.
CREATE TABLE client_remote_consoles (
    client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
    password TEXT NOT NULL,
    registered_ip TEXT NOT NULL,
    registered_at TEXT NOT NULL
);
