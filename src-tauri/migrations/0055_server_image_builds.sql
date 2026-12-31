-- Temporary clients that are virtual machines on this server, used to build an
-- image without a real PC. The row and its client are removed after the build.
CREATE TABLE server_image_builds (
    client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
    machine TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL
);
