# Groups decide at boot; game disks are versioned

## Status

Accepted

## Context

Clients were configured one at a time: each stored its own image, writeback policy and game-disk selection. A game disk had a single fixed base snapshot (`diskless-game-base`) that every client clone depended on, so games installed on the master later never reached clients.

## Decision

**Groups.** A client group is the source of its members' image snapshot, writeback policy, game-disk selection and, through its IP range, address. A group names one snapshot, or only the image and then follows its newest published snapshot; publishing a change reaches such members at their next boot, untested or not. The group's settings are written into the member's own record through the ordinary client assignment path, which keeps every existing lock and safety check:

- at the start of the member's PXE boot, before its storage is made ready (never its IP address: the boot already holds a lease);
- when a client joins a group or a group is saved, for members with no active iSCSI session, including a move into the group's IP range.

A member may keep an image of its own (`clients.follow_group_image = 0`), for example a Windows revision prepared for its network adapter. A persistent member that already has a disk keeps its image until an administrator resets it; group changes never delete saved changes. Turning persistence off is stored with a marker (`clients.policy_unverified`) and confirmed only after the disks were measured again; a leftover marker turns persistence back on. A failed sync is logged and the client boots with the assignment it has.

**Game disks.** A game disk has versions. One client at a time is its update machine: its ordinary per-client clone becomes a working copy (`org.diskless:game-update=on`) that the offline cleanup and the boot-time refresh leave alone. Saving renames that clone to `<master>-gv-<unix time>`, tags it `game_version`, snapshots it as `diskless-game-base` and records it on the master as `org.diskless:game-current`. Discarding destroys the working copy. Any version can be made current again. New clones come from the current version; a non-persistent client whose clone comes from another version gets a fresh one at its next boot. The original base snapshot is version one, so existing game disks need no migration.

State lives in ZFS properties, not the database, because the storage service that creates clones has no database access and the properties travel with the datasets.

## Consequences

- Editing a group changes its clients without a per-client step. A member whose image was prepared per client must be marked as keeping its own image, or the group replaces it at the next boot.
- Versions form a chain of ZFS clones, so an older version cannot be deleted while a newer one or a client disk derives from it. No delete action is offered.
- Starting, saving and discarding an update require the update client to be powered off, and are administrator-only.
- If saving fails after the rename, the version exists but is not current; it can be made current from the versions list.
- A persistent client keeps the game-disk version it has until its disk is reset.

## Alternatives considered

- **Resolve the group at boot without writing the client record.** Rejected: provisioning, recovery journals and reconciliation all read the client's stored assignment.
- **Write to the game master directly and roll back on discard (as the `diskless` prototype does).** Rejected: `zfs rollback -r` destroys newer versions, and updates could only continue from the newest version rather than the active one.
