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

## Build a Windows image without a client

In **Image factory**, choose **This server (temporary virtual machine)** instead of a client, select a Windows ISO and its **Windows edition**, and enter the image name and size. The server registers a temporary client, installs Windows on a private draft in a virtual machine, and boots the result once before publishing it. It switches the virtual machine on and off by itself, and removes it and the temporary client when the build closes. One build can run at a time.

The server needs:

- hardware virtualization (`/dev/kvm`), QEMU, libvirt and the OVMF UEFI firmware;
- its client address on a network bridge, such as `br0`, so that the virtual machine reaches the boot services like any client;
- the managed DHCP service, with a free address in its range;
- 5 GiB of available memory.

The check proves that the image boots on the virtual network card (Intel e1000e). PCs with other network cards may still need an adaptation on such a PC, as with any image. If the server restarts during the installation, clear the recovery and start again. Capturing or adapting a real PC still needs that PC.

## Maintain a shared Windows image

Assign the same ready snapshot to each client that should boot the shared image. Each client boots its own writable clone and iSCSI target. Keep direct access to the writable master exclusive to the maintenance client. Clients with different boot NICs still need matching drivers in the shared snapshot.

A writable Super session snapshots the master and exports a private ZFS clone to the maintenance client. **Save** publishes the clone's changes as a release snapshot on the same image and moves the maintenance client onto it. Other clients keep their current snapshot until you reassign them. **Discard** removes the private clone and restores the maintenance client's original assignment. The session reserves the master so other clients can continue booting from its published snapshots while maintenance is underway.

If the usual writeback dataset still contains an older clone when you save, the server creates a separate writeback for the new release and retains the old disk.

## Verify a Super Client update without WinPE

After shutting down the maintenance PC, open **Image Factory** and select the
first test PC. Choose **Verify Super Client update**, select the maintenance
client, and add any other PCs under **Recheck existing boot NICs**. Start
verification and cold-boot each test PC when the session names it. The first
PC and each additional PC boot Windows directly from separate clones of the
same frozen snapshot. The working disk stays private until **Super Save**.

Test PCs need a Windows boot reporter that recognizes verification targets.
Update the reporter once on older images that do not report these boots.
Use **Prepare and verify Super Client update** if you need WinPE to add or
repair a boot NIC driver.

If a release fails after publishing, assign the affected group or client the
previous known-good snapshot. Pin groups that follow the latest snapshot so
they stop selecting the failing release. A persistent writeback disk stays
on its existing snapshot until it is reset. Preserve any needed local data
before resetting it.

## Prepare and verify a Super Client update

1. Start a writable Super session, make the Windows or application updates, and
   shut down the maintenance PC.
2. In **Image Factory**, select the PC that will run WinPE. Choose **Prepare
   and verify Super Client update**, select Windows installer media and the
   maintenance client, and select any additional UEFI PCs to check. Select
   **Install Diskless Client tools on the working disk** to include the tools
   in the same release.
3. Boot the selected PC into WinPE and click **Connect and service Windows
   image**. WinPE prepares the boot NIC and Windows reporter on the existing
   Super working disk. When it finishes, cold-boot each test PC when
   the session names it, then shut it down. Each check uses a disposable clone
   of the same verification snapshot.
4. After all checks and cleanup finish, use **Super Save** on the maintenance
   client and name the release. Groups following the latest snapshot can take
   the update at their next boot.

If a boot fails, retry the current check. To return to editing, stop the
verification, shut down the test PC and clear recovery. This returns the
working disk to the maintenance PC with its changes intact. Use **Super
Discard** if you want to abandon those changes.

## Add a boot NIC to a shared Windows snapshot

In **Image Factory**, select **Adapt existing Windows image**, the source image,
and a powered-off client with the new NIC. Only the newest snapshot of an image can
be adapted. To use an older one, apply it as a new image on the **Images** page first. Name the release snapshot and select
up to eight powered-off clients under **Recheck existing boot NICs**. Choose
clients that already boot the source snapshot and represent the NICs you need
to keep working.

Boot the adaptation client into WinPE, then boot it again when the session
displays its normal verification target. After Windows verifies, shut the
client down. Boot each regression client when the session names it. Each
client boots a fresh writable clone of the same frozen draft snapshot. If a
verification fails, shut down that client and retry the current check. Expand
**Installation events** to see which clients and NICs passed.

The verified result is published after all selected checks pass. Use existing
group assignments to roll out the release. Groups that follow the latest
snapshot can pick it up on their next boot. If the source cannot accept the
release, for example because a newer snapshot exists, Image Factory keeps the
verified result as a separate image.

## Add saved network cards

A Windows image starts only on network cards it is prepared for. The server
keeps each prepared card, so you can add it to other images without its PC.

Cards are saved when Image Factory publishes an image adapted on a PC. To save
the cards of an image you already have, open **Network Drivers**, choose the
image and snapshot under **Saved network cards**, and select **Save cards from
image**.

To use them in Image Factory, tick the cards under **Add saved network cards**:

- For a new image, choose **Windows installation**.
- For an existing image, choose **This server (temporary virtual machine)** and
  **Adapt existing Windows image**. The cards are added as a new snapshot; the
  source snapshot does not change.

If a card cannot be added, the session fails and names the card. The
verification boot does not use the added cards, so start one PC with each card
before you roll the image out. A card is saved with its position in the PC. Some
models have a different position in another mainboard; if such a PC does not
boot, adapt it once on that PC.

## Rename and import recovery

Rename is available for images without client assignments or managed descendants. Move client assignments to another image before renaming. Renaming a dataset changes the paths clients and snapshots use to find it.

After an interruption, the server uses the saved rename record to reconcile ZFS with the catalog. It cleans up a failed import only when the volume still carries the matching import ID and is unmounted. Ambiguous cases stay in the recovery log. Inspect the named dataset and its ownership before making manual storage changes.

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
