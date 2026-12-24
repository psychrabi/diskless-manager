-- The iPXE build a client's x86-64 UEFI firmware loads first. The patched
-- builds are for machines whose network firmware reports a packet as sent
-- before the adapter has read it, which stalls Windows at the logo.
ALTER TABLE clients ADD COLUMN boot_loader TEXT NOT NULL DEFAULT 'default'
    CHECK (boot_loader IN ('default', 'patched_snponly', 'patched_ipxe'));
