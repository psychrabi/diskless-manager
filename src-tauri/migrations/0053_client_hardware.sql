-- Hardware the client's iPXE read from its firmware and PCI bus at its latest
-- network boot. `report` is the parsed description as JSON.
CREATE TABLE client_hardware (
    client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
    report TEXT NOT NULL,
    reported_at TEXT NOT NULL
);
