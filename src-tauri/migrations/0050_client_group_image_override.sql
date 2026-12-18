-- A group member boots its group's image unless it has one of its own.
-- `follow_group_image = 0` marks a client-level image that the group must
-- not replace, for example a Windows revision prepared for that client.
ALTER TABLE clients ADD COLUMN follow_group_image INTEGER NOT NULL DEFAULT 1;
