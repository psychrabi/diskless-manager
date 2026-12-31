-- Network cards that already boot a Windows image, kept so that they can be
-- added to other images without starting a PC that has the card. `registry` is
-- the card's own part of the SYSTEM hive as `.reg` text; see windows_saved_nic.rs.
CREATE TABLE saved_network_cards (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    instance_id TEXT NOT NULL UNIQUE COLLATE NOCASE,
    name TEXT NOT NULL,
    hardware_ids TEXT NOT NULL,
    inf_sha256 TEXT NOT NULL,
    registry TEXT NOT NULL,
    source TEXT NOT NULL,
    saved_at TEXT NOT NULL
);
