# Client workflow, step by step

This guide follows one complete run through the web UI: prepare a Windows
image, add PCs, boot them, update the image with a Super session, move the
other PCs to the update, and clean up. Every step was performed on a live
server with two test PCs, and the screenshots come from that run.

Names used here: image `windows11-guide`, group `Lab guide`, PCs `guide-pc-1`
and `guide-pc-2`. Replace them with your own.

| Term | Meaning |
|---|---|
| Image | The shared master disk, for example `windows11`. |
| Snapshot | A fixed version of an image, for example `v1`. PCs boot a snapshot. |
| Writeback | A PC's own disk, holding only its changes to the snapshot. |
| Persistent | The PC keeps its writeback between boots. |
| Non-persistent | The writeback is discarded after the PC has been off for the reset delay. |

## Contents

1. [Make a test copy of an image](#1-make-a-test-copy-of-an-image)
2. [Adapt the image to a PC's network card](#2-adapt-the-image-to-a-pcs-network-card)
3. [Add the Diskless Client tools](#3-add-the-diskless-client-tools)
4. [Create a group](#4-create-a-group)
5. [Add a PC](#5-add-a-pc)
6. [Boot the PC and check it](#6-boot-the-pc-and-check-it)
7. [Update the image with a Super session](#7-update-the-image-with-a-super-session)
8. [Move the other PCs to the new snapshot](#8-move-the-other-pcs-to-the-new-snapshot)
9. [Choose whether a PC keeps its changes](#9-choose-whether-a-pc-keeps-its-changes)
10. [Delete PCs, groups and images](#10-delete-pcs-groups-and-images)
11. [Troubleshooting](#11-troubleshooting)

## 1. Make a test copy of an image

Skip this step to work on the real image. A copy is independent, so nothing
you do to it affects the original or its PCs. It needs as much free space as
the original uses; 24 GB took about two minutes.

1. Open **Images**, find the image, and choose **More actions > Copy image**.
2. Enter a name and select **Start copy**.

   ![Copy image dialog](images/client-workflow/01-copy-image.png)

3. When the copy is finished, choose **More actions > New snapshot** on it. A
   copy starts without snapshots, and PCs need one to boot.

   ![New snapshot dialog](images/client-workflow/02-new-snapshot.png)

## 2. Adapt the image to a PC's network card

Windows can only boot over the network if the image already has the driver for
that PC's network card. Do this once per network card model. Without it, the PC
stalls while Windows starts.

You need validated Windows installation media (**Installer Media**), and the PC
must be registered (step 5) and powered off.

1. Open **Image factory** and select the PC.
2. Set **Installation method** to **Adapt existing Windows image**. Then select
   the media, the source image and the source snapshot.
3. Enter a name for the new snapshot. Tick **Assign to this client after
   verification** if this PC should use the result.

   ![Image factory form](images/client-workflow/21-adapt-form.png)

   (The list of other PCs that can be rechecked is blanked out here.)

4. Select **Create verified image**, then **Continue**. Preparation takes a
   minute or two. The session then shows **waiting**.
5. Power the PC on. It boots into WinPE, and the session changes to
   **installing**.

   ![Session progress](images/client-workflow/22-session.png)

6. On the PC, select **Connect and service Windows image**, then **Yes**.
   Nothing happens until you do this.

   ![WinPE window](images/client-workflow/23-winpe.png)
   ![WinPE confirmation](images/client-workflow/24-winpe-confirm.png)

7. Leave the PC alone. It installs the driver, restarts, and boots Windows
   normally to prove the image works. The report can arrive a few minutes after
   the desktop appears. The PC then shuts itself down and the snapshot is
   published.

   ![Published session](images/client-workflow/26-published.png)

Earlier snapshots are never changed. If the new one causes trouble, assign the
previous one again.

Snapshots are listed under **Images > Snapshots**, oldest first:

![Snapshot list](images/client-workflow/27-snapshots.png)

**Rollback** in this list resets the image itself. You do not need it to move PCs
back; assigning the earlier snapshot is enough.

## 3. Add the Diskless Client tools

The tools report the PC's status and provide remote control, reboot and shut
down. They are added as a new snapshot.

1. Open **Images** and choose **More actions > Add Diskless Client**.
2. Leave **Set the computer name at boot** ticked so that each PC gets its own
   name, then select **Add snapshot**.

   ![Add Diskless Client dialog](images/client-workflow/25-client-tools.png)

## 4. Create a group

A group gives its members the same image, writeback policy and address range.

1. Open **Groups** and select **Add Group**.
2. Select the image, then the snapshot:
   - **Latest**: members take each new snapshot at their next boot, tested or
     not.
   - A named snapshot: members stay on it until you change the group. This is
     the safer choice for PCs people depend on.
3. Tick **Keep changes between boots** only if members should be persistent.

   ![Add group dialog](images/client-workflow/03-add-group.png)

## 5. Add a PC

1. Open **Clients** and select **Add Client**.
2. On **General**, enter the name, the MAC address and a free IP address.
   Select the group, or **No group**.

   ![Add Client, General tab](images/client-workflow/04-add-client-general.png)

   A name, MAC or IP address that is already used is refused, and the message
   says which one.

   ![Duplicate IP message](images/client-workflow/05-duplicate-ip.png)

3. A PC in a group takes its image from the group. For a PC without a group,
   select the image and the snapshot on the **Boot** tab.

   ![Add Client, Boot tab](images/client-workflow/06-add-client-boot.png)

4. Select **Save**.

## 6. Boot the PC and check it

1. Set the PC to UEFI network boot (PXE) and power it on. A healthy boot ends
   with `Booting from SAN device 0x80`, and Windows follows.

   ![PXE boot screen](images/client-workflow/07-pxe-boot.png)

2. In **Clients**, the PC shows **Online** while Windows starts and **Booted**
   once the tools report in.

   ![Both PCs booted](images/client-workflow/08-clients-booted.png)

3. Use **Power & remote** for remote control, reboot and shut down.

   ![Power menu](images/client-workflow/09-power-menu.png)

## 7. Update the image with a Super session

A Super session gives one PC a private working copy of the image. Other PCs
keep running on their own snapshots.

1. Power the PC off. Select its name, then **Start Super session**, and confirm.

   ![Manage menu](images/client-workflow/10-manage-menu.png)
   ![Start Super session](images/client-workflow/11-start-super.png)

2. Power the PC on. Its mode shows **Super**. Install updates or programs. This
   run created the folder `C:\guide-v2` as an easily recognised change.

   ![A change made in the Super session](images/client-workflow/12-super-change.png)

3. Shut Windows down fully and wait until the PC itself is off. The page can
   show **Offline** a little before that.
4. Select the PC's name, then **Save Super Changes**. Name the snapshot and
   select **Save Changes**. To throw the work away, choose **Discard Super
   Changes** instead.

   ![Save Super Changes dialog](images/client-workflow/13-save-super.png)

5. The PC is now on the new snapshot, here `v2`. The other PC is still on `v1`.

   ![guide-pc-2 on v2](images/client-workflow/14-saved-v2.png)

Read the save dialog before confirming. It lists the groups that follow the
latest snapshot and will therefore take this one.

## 8. Move the other PCs to the new snapshot

| PC | What to do |
|---|---|
| Non-persistent, in a group set to **Latest** | Restart it. |
| Persistent, in a group | Reset it, as described below. |
| Not in a group | Power it off and select the snapshot under **Edit Client > Boot**. |

A persistent PC stays on its old snapshot because its changes belong to that
snapshot. **Resetting deletes everything saved on that PC, so copy anything you
need first.**

1. Power the PC off. Select its name, then **Reset Writeback**.

   ![Reset Writeback menu](images/client-workflow/15-reset-menu.png)

2. Confirm with **Reset Client**.

   ![Reset confirmation](images/client-workflow/16-reset-confirm.png)

3. Wait until the list shows the new snapshot, then power the PC on. In this
   run the PC's own folder `C:\old-change` was gone and `C:\guide-v2` was there.

   ![After the reset](images/client-workflow/17-after-reset.png)

## 9. Choose whether a PC keeps its changes

- One PC: power it off, then set **Keep Writeback (Persistent Mode)** under
  **Edit Client > Storage**. For a PC in a group, change the group instead.

  ![Persistent mode](images/client-workflow/19-persistent-mode.png)

- The delay for non-persistent PCs: **System Settings > Client reset**. It is
  5 minutes by default; the server in the picture uses 1 minute. A quick restart
  keeps the changes, because the PC is not off for long enough.

  ![Client reset settings](images/client-workflow/18-reset-delay.png)

## 10. Delete PCs, groups and images

Work in this order, because each item can only go once nothing uses it.

1. **PCs:** power the PC off, select its name, then **Delete Client**. Type the
   name to confirm. Its disk is deleted with it.

   ![Delete Client dialog](images/client-workflow/20-delete-client.png)

2. **Groups:** open **Groups** and select **Delete**.
3. **Snapshots:** open **Images**, select **Snapshots** on the image, and delete
   each one.
4. **Image:** choose **More actions > Delete image**. The server refuses while
   any snapshot remains.

## 11. Troubleshooting

| Problem | What to do |
|---|---|
| Windows stalls while starting on a new PC | The image has no driver for its network card. Do step 2. |
| The Image factory session stays on **installing** | Select **Connect and service Windows image** on the PC itself. |
| **Verify** seems stuck although the desktop is showing | Wait. The report took about three minutes in testing. |
| "This machine is disabled by an administrator" at boot | Tick **Enabled** under **Edit Client > General**. |
| **Edit Client** is missing from the menu | The PC is running. Power it off first. |
| A persistent PC does not take the new snapshot | Reset it (step 8). |
| **Queue diagnostics boot** reports a missing file | `boot-network-diagnostics.wim` has not been published on the server. |

See also [Verified image factory](install-and-adapt.md) and
[Boot diagnostics](boot-diagnostics.md).
