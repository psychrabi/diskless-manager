-- At most one group is the default: newly enrolled clients join it. A
-- default group without an image of its own gives its members the default
-- image. Writeback is kept, as enrolled clients did before groups existed.
ALTER TABLE client_groups ADD COLUMN is_default INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX idx_client_groups_one_default ON client_groups(is_default) WHERE is_default = 1;

INSERT INTO client_groups (id, name, keep_writeback, use_game_disk, created_at, updated_at)
SELECT
    lower(hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4' || substr(hex(randomblob(2)), 2) || '-' ||
          substr('89ab', 1 + (abs(random()) % 4), 1) || substr(hex(randomblob(2)), 2) || '-' || hex(randomblob(6))),
    'Default', 1, 0,
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
WHERE NOT EXISTS (SELECT 1 FROM client_groups WHERE name = 'Default');

UPDATE client_groups SET is_default = 1 WHERE name = 'Default';
