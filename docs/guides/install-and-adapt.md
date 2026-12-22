# Verified image factory

The administrator-only **Image factory** page builds a new image without writing to a client's assigned image. Factory sessions create a private draft, install and adapt an OS onto it, snapshot it, then boot a disposable verification clone. The draft becomes assignable only after its normal boot reporter is accepted by the server.

## Prepare a factory image

1. Add and validate installer media in **Installer Media**.
2. In **Image factory**, select an enabled, powered-off client and validated media.
3. Choose Windows, Ubuntu, RHEL, Fedora, or Debian, then set the final image name and size. Linux recipes also need an administrator username and SHA-512 password hash.
4. Optionally fill the Linux **Installer profile**: hostname, timezone, locale, keyboard layout, one SSH public key, extra packages, and up to 16 single-line post-install commands. Empty fields keep the defaults. The disk gate and finalize steps are always kept.
5. Confirm. The server checks the media, client ownership, firmware, size, and storage state before creating the draft and its isolated installer target.
6. PXE boot the client. The installer writes only to the new draft. Windows WinPE boots without the firmware iSCSI disk, then the scoped installer script sets the client's initiator name and logs in to the session target itself, so startup does not wait for a slow firmware SAN boot; it identifies the boot NIC from the firmware iBFT table when present, otherwise from the server-bound client MAC or the assigned iSCSI session, verifies that MAC against the client binding, reports the adapter hardware IDs, receives a bounded driver bundle selected from the imported network-driver catalog, and runs the shared offline adaptation. Linux finalize writes client-agnostic iBFT boot configuration and installs the verification reporter. The installer acknowledges the server when adaptation finishes.
7. The server waits for the installer target to disconnect, saves a snapshot, and boots a disposable verification candidate. A successful normal OS report publishes the draft. A failed or timed-out attempt can be retried; it cannot be overridden. **Stop verification** ends the wait early, for example when the client crashes while booting.

Publishing leaves the client's existing assignment in place by default. If **Assign to this client after verification** was selected, the server waits for the client to power off, cleans up the verification resources, then takes an `installed` snapshot of the published image if it has none, assigns that snapshot through the normal storage reconciliation path and records the result in the session. If assignment fails, the image stays published and the failure is shown for administrator action; it is not rolled back.

## Maintain a shared Windows image

Assign the same ready snapshot to each client that should boot the shared image. Each client boots its own writable clone and iSCSI target. Keep direct access to the writable master exclusive to the maintenance client. Clients with different boot NICs still need matching drivers in the shared snapshot.

A writable Super session snapshots the master and exports a private ZFS clone to the maintenance client. **Save** publishes the clone's changes as a release snapshot on the same image and moves the maintenance client onto it. Other clients keep their current snapshot until you reassign them. **Discard** removes the private clone and restores the maintenance client's original assignment. The session reserves the master so other clients can continue booting from its published snapshots while maintenance is underway.

If the usual writeback dataset still contains an older clone when you save, the server creates a separate writeback for the new release and retains the old disk.

## Rename and import recovery

Rename is available for images without client assignments or managed descendants. Move client assignments to another image before renaming. Renaming a dataset changes the paths clients and snapshots use to find it.

After an interruption, the server uses the saved rename record to reconcile ZFS with the catalog. It cleans up a failed import only when the volume still carries the matching import ID and is unmounted. Ambiguous cases stay in the recovery log. Inspect the named dataset and its ownership before making manual storage changes.

## Publishing image versions

Committing a Windows servicing clone and publishing it are separate steps. After a run commits, **Publish version** posts the clone's asset id and a version name to `/api/image-versions/post-commit`. The clone becomes a `ready` master and a version record keeps the base name, version label, OS type, provenance and the authenticated administrator who published it. The source image, its snapshots and every client assignment are left untouched.

- Version identity is `(base_name, version)`. Publishing the same pair twice is refused with `409 state_conflict` and the existing row is kept. Omitting `base_name` groups the version under the asset name.
- Only a committed Windows servicing clone can be published: kind `clone`, status `preparing`, with a snapshot. Other assets, non-Windows images and unknown ids are refused with `409` or `404`.
- A locked version refuses deletion with `409`; an unknown version returns `404`. Deleting a version never deletes its image asset or snapshots.
- Listing returns the newest version per base name; `?all=true` returns every version.

## Preview a Linux answer file

`POST /api/clients/{id}/installation-preview` accepts the same body as starting a factory session and returns the rendered `user-data` and `meta-data` (Ubuntu), `ks.cfg` (RHEL or Fedora), or `preseed.cfg` (Debian). It creates no session, writes no storage, and needs no powered-off client. The Image factory page exposes the profile fields and the same preview, so an administrator can inspect the exact answer file before confirming an erase.

Post-install commands run as root in the installed system: through `curtin in-target` for Ubuntu, a target `%post` for RHEL and Fedora, and `in-target` for Debian. On Debian they run before the finalize step, and any failed step marks the session failed. They are administrator-supplied shell, not a sandbox.

## Manual ISO boot

Choose **Interactive ISO boot** to access an installer or recovery tool. The server attaches a new scratch disk at LUN 0 and the selected ISO read-only at LUN 1. Manual sessions never publish an image. Close the session after powering off the client; the scratch disk is discarded.

## Recovery

The session card shows progress, phase deadline, verification attempt, published image, assignment result, and event history. Cancel revokes the boot credential but cannot stop an installer already running. Power off the client before closing recovery or retrying cleanup. The server checks active iSCSI sessions and mounted storage before removing session-owned resources. A cleanup failure keeps the session reserved and exposes a retry action.

After a server restart, interrupted preparation/installer sessions require administrator recovery. Saving resumes automatically. Published cleanup resumes after restart and waits for the verification client to shut down.

## Limits

- Unattended recipes require UEFI amd64 and the documented supported Windows, Ubuntu, RHEL, Fedora, or Debian media.
- Debian installs from the public `deb.debian.org` mirror by default and needs an installer environment that provides `open-iscsi`; the preseed attempts `anna-install open-iscsi-udeb` and powers off rather than partitioning if the disk gate fails. Validate it with your Debian media before production use. Fedora uses the same dracut/iBFT finalize path as RHEL.
- Windows adaptation injects only boot NIC drivers that exist in the imported catalog. When nothing matches, adaptation continues with in-box drivers and verification is the gate.
- Live WinPE, ZFS, LIO, and firmware behavior requires an explicitly opted-in hardware test; automated checks use fakes.
