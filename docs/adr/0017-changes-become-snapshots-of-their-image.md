# ADR 0017: Changes to an image become its next snapshot

- **Status:** Accepted
- **Date:** 2026-12-25
- **Related:** ADR 0005 (verified image factory), ADR 0009 (publishing never alters source snapshots)

## Context

Super saves already added a snapshot to the image they started from, but every Windows adaptation and every "Add Diskless Client" created another image. A lab ended up with many near-identical images to tell apart, assign and delete.

## Decision

Super save, Windows adaptation and Add Diskless Client all work on a private clone and add only its changes to the source image, as a new snapshot. The clone is snapshotted, promoted with `zfs promote`, and renamed over the image; the old volume is destroyed. A fresh installation and applying an old snapshot (ADR 0004) still create images.

- The work is never done on the image itself. A failed or unfinished change is removed by deleting the clone; an adaptation reaches the image only after its verification boot.
- Existing snapshots, and the clients on them, are not changed.
- `zfs send -i image@origin clone@name | zfs receive image`, used at first, never works: ZFS marks a stream based on another dataset as a clone and only creates a new dataset from it.
- The two renames are not atomic. A retry finishes an interrupted publication; until then the image dataset may be missing. An image with data that no snapshot holds is refused.
- ZFS only takes changes made on top of an image's newest snapshot, so adaptation and Add Diskless Client refuse older ones up front. Apply an older snapshot as a new image to build from it.
- If the image gains a snapshot, enters Super mode or refuses the data while an adaptation is running, the verified draft is published as a separate image instead. Verified work is never discarded.
- Add Diskless Client has no verification boot; its changes are added as soon as the tools are written.
- A Super save refuses a hibernated or damaged Windows disk before publishing and reopens the session.
- After a Super save, a client that resets on each boot has its previous disk deleted. A client that keeps changes keeps that disk, since it holds data found nowhere else.

## Consequences

- An image accumulates snapshots, including the boot setup of several clients' network adapters. Old ones are removed with the existing retention tools.
- A second adaptation of the same image must start from the newest snapshot, including when it starts automatically from an image assignment.
- A driver revision is identified by its `serviced-<revision>` snapshot, not by having an image to itself. Deleting that snapshot retires the revision.
- Kept client disks from persistent clients still depend on their old snapshot.
- Sessions from versions that saved into a new image can only be discarded. Adaptations already running publish their draft as before.
- Automated tests use fake storage. The promote and rename have an opt-in test against a throwaway pool; the Windows disk check is not exercised on live hardware.
