-- Client groups: shared defaults for a set of clients.
--
-- A group never changes a client's provisioned storage by itself. Its image,
-- writeback policy and game disks are applied through the ordinary client
-- update path, and its IP range only supplies the next free address.
CREATE TABLE client_groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    master TEXT,
    snapshot TEXT,
    ip_start TEXT,
    ip_end TEXT,
    keep_writeback INTEGER NOT NULL DEFAULT 0,
    use_game_disk INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE client_group_game_disks (
    group_id TEXT NOT NULL REFERENCES client_groups(id) ON DELETE CASCADE,
    master_dataset TEXT NOT NULL,
    PRIMARY KEY (group_id, master_dataset)
);

ALTER TABLE clients ADD COLUMN group_id TEXT REFERENCES client_groups(id) ON DELETE SET NULL;
CREATE INDEX idx_clients_group_id ON clients(group_id);
