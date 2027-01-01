-- The ID a client's NVMe/TCP connection must present. Random, created when the
-- export is first prepared, and a credential: never log or return it.
ALTER TABLE clients ADD COLUMN nvme_host_id TEXT;
