-- Boot this client's Windows image over NVMe/TCP instead of iSCSI. Kept here
-- because the kernel's NVMe exports do not survive a server restart.
ALTER TABLE clients ADD COLUMN nvme_boot INTEGER NOT NULL DEFAULT 0
    CHECK (nvme_boot IN (0, 1));
