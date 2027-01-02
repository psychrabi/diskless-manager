-- Set while a client's persistence has just been turned off and its disks still
-- have to be measured once more. Left over after a crash or a failed undo, it
-- makes the server turn persistence back on before anything is deleted.
ALTER TABLE clients ADD COLUMN policy_unverified INTEGER NOT NULL DEFAULT 0;
