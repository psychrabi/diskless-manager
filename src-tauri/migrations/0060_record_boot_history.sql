-- Nothing wrote boot history before this. `success` becomes nullable: a client
-- without Diskless Client shows a disk session, which iPXE opens too, so the
-- server cannot tell whether its system started.
CREATE TABLE boot_logs_new (
    id TEXT PRIMARY KEY,
    client_id TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
    image_id TEXT,
    boot_time TEXT NOT NULL,
    success INTEGER,
    duration_ms INTEGER,
    message TEXT
);
INSERT INTO boot_logs_new (id, client_id, image_id, boot_time, success, duration_ms, message)
    SELECT id, client_id, image_id, boot_time, success, duration_ms, message FROM boot_logs
    WHERE client_id IN (SELECT id FROM clients);
DROP TABLE boot_logs;
ALTER TABLE boot_logs_new RENAME TO boot_logs;
CREATE INDEX idx_boot_logs_client_time ON boot_logs(client_id, boot_time);
