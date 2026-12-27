#!/bin/sh
# Runs in the Ubuntu live environment. The source is opened read-only.
set -eu
umask 077
export LC_ALL=C
BASE='@@URL@@'
SOURCE='/dev/disk/by-id/@@SOURCE@@'
SPARSE='@@SPARSE@@'
IQN='@@IQN@@'
PORTAL='@@PORTAL@@:3260'
TARGET="/dev/disk/by-path/ip-${PORTAL}-iscsi-${IQN}-lun-0"

report() {
    curl -fsS --max-time 30 -H 'Content-Type: application/json' -d "$1" "$BASE/report" >/dev/null
}
fail() {
    show "$1"
    report '{"state":"failed","progress":10,"message":"Raw disk capture failed; see the capture console"}' || :
    exit 1
}
show() {
    printf '%s\n' "$1"
    if [ -w /dev/tty1 ]; then printf '%s\n' "$1" >/dev/tty1; fi
}
copy_range() {
    [ "$2" -gt 0 ] || return 0
    dd if="$SOURCE_DISK" of="$TARGET_DISK" bs=4M skip="$1" seek="$1" count="$2" \
        iflag=fullblock,skip_bytes,count_bytes oflag=seek_bytes conv=notrunc,fsync status=progress ||
        fail 'Raw disk range copy failed'
}
read_partition_plan() {
    for entry in "$SOURCE_SYS"/*; do
        [ -f "$entry/partition" ] || continue
        number=$(cat "$entry/partition") || return 1
        start=$(cat "$entry/start") || return 1
        sectors=$(cat "$entry/size") || return 1
        part="/dev/${entry##*/}"
        [ -b "$part" ] || return 1
        type=$(blkid -p -o value -s TYPE "$part") || {
            [ "$?" = 2 ] || return 1
            type=''
        }
        case "$type" in
            ntfs) mode=ntfs ;;
            BitLocker|bitlocker) return 1 ;;
            *) mode=raw ;;
        esac
        printf '%s %s %s %s %s\n' "$((start * 512))" "$((sectors * 512))" "$number" "$mode" "$part"
    done
}
copy_sparse_ranges() {
    cursor=0
    while read -r offset length number mode part; do
        end=$((offset + length))
        [ "$offset" -ge "$cursor" ] && [ "$length" -gt 0 ] && [ "$end" -le "$BYTES" ] ||
            fail 'Source partitions overlap or extend beyond the disk'
        if [ "$mode" = ntfs ]; then
            copy_range "$cursor" "$((offset - cursor))"
            cursor=$end
        fi
    done < "$PLAN"
    copy_range "$cursor" "$((BYTES - cursor))"
}
clone_ntfs_partitions() {
    blockdev --rereadpt "$TARGET_DISK" || fail 'Could not make the draft partitions available'
    udevadm settle --timeout=30 || fail 'Draft partition inventory did not settle'
    [ "$(readlink -f "$TARGET")" = "$TARGET_DISK" ] ||
        fail 'Private draft identity changed during capture'
    [ -z "$(lsblk -nro MOUNTPOINTS "$TARGET_DISK" | tr -d '[:space:]')" ] ||
        fail 'A draft partition was mounted during capture'
    target_sys="/sys/class/block/${TARGET_DISK##*/}"
    while read -r offset length number mode part; do
        [ "$mode" = ntfs ] || continue
        destination=''
        for entry in "$target_sys"/*; do
            [ -f "$entry/partition" ] || continue
            [ "$(cat "$entry/partition")" = "$number" ] || continue
            [ "$(cat "$entry/start")" = "$((offset / 512))" ] &&
                [ "$(cat "$entry/size")" = "$((length / 512))" ] ||
                fail 'Draft NTFS partition geometry differs from the source'
            destination="/dev/${entry##*/}"
            break
        done
        [ -n "$destination" ] && [ -b "$destination" ] ||
            fail 'The matching private draft partition is missing'
        ntfsclone --overwrite "$destination" "$part" ||
            fail 'NTFS cloning failed. Fully shut down Windows and start a new capture draft.'
    done < "$PLAN"
}
for tool in blockdev curl dd iscsiadm lsblk readlink sgdisk udevadm; do
    command -v "$tool" >/dev/null || fail "The capture environment needs $tool"
done
udevadm settle --timeout=30 || fail 'Disk inventory did not settle'
[ -L "$SOURCE" ] && [ -b "$SOURCE" ] || fail 'The selected internal disk was not found'
SOURCE_DISK=$(readlink -f "$SOURCE")
[ "$(lsblk -dnro TYPE "$SOURCE_DISK")" = disk ] || fail 'Select a whole disk, not a partition'
case "$(lsblk -dnro TRAN "$SOURCE_DISK")" in
    ata|sata|nvme|sas) ;;
    *) fail 'Capture supports internal SATA, NVMe and SAS disks' ;;
esac
[ -z "$(lsblk -nro MOUNTPOINTS "$SOURCE_DISK" | tr -d '[:space:]')" ] ||
    fail 'The source disk has a mounted partition or active swap'
[ "$(blockdev --getss "$SOURCE_DISK")" = 512 ] || fail 'Capture requires 512-byte logical sectors'
[ "$(lsblk -dnro PTTYPE "$SOURCE_DISK")" = gpt ] || fail 'Capture requires a UEFI/GPT source disk'
if lsblk -nro FSTYPE "$SOURCE_DISK" | grep -qi bitlocker; then
    fail 'Fully decrypt BitLocker partitions before capture'
fi
blockdev --setro "$SOURCE_DISK" || fail 'Could not mark the source read-only in the live environment'
sgdisk --verify "$SOURCE_DISK" | grep -q 'No problems found' || fail 'Source GPT did not pass verification'
BYTES=$(blockdev --getsize64 "$SOURCE_DISK")
[ "$BYTES" -gt 0 ] || fail 'The source disk is empty'

if [ "$SPARSE" = 1 ]; then
    for tool in blkid ntfsclone ntfsresize sort; do
        command -v "$tool" >/dev/null || fail "Sparse capture needs $tool"
    done
    SOURCE_SYS="/sys/class/block/${SOURCE_DISK##*/}"
    PLAN=$(mktemp /run/diskless-partitions.XXXXXX)
    trap 'rm -f "$PLAN"' EXIT
    read_partition_plan > "$PLAN" && [ -s "$PLAN" ] &&
        sort -n -k1,1 -o "$PLAN" "$PLAN" ||
        fail 'Could not read the source partition layout'
    # Reject an unclean volume before the draft is claimed or written.
    while read -r offset length number mode part; do
        [ "$mode" = ntfs ] || continue
        ntfsresize --info --no-progress-bar "$part" >/dev/null </dev/null ||
            fail 'A source NTFS volume did not pass its check. Run chkdsk, then shut Windows down fully.'
    done < "$PLAN"
fi

curl -fsS --max-time 30 "$BASE/disk-gate.sh" -o /run/diskless-gate.sh || fail 'Could not fetch the target identity check'
sh /run/diskless-gate.sh || fail 'The private iSCSI target did not pass its identity checks'
rm -f /run/diskless-gate.sh
TARGET_DISK=$(readlink -f "$TARGET")
[ "$SOURCE_DISK" != "$TARGET_DISK" ] &&
    [ "$(blockdev --getro "$SOURCE_DISK")" = 1 ] &&
    [ "$(blockdev --getss "$TARGET_DISK")" = 512 ] ||
    fail 'Source and target geometry or access mode is invalid'
[ "$(blockdev --getsize64 "$TARGET_DISK")" -ge "$BYTES" ] ||
    fail 'The draft must be at least as large as the entire physical disk'
if [ "$SPARSE" = 1 ]; then
    # A prior copy may have left data in NTFS blocks this attempt would skip.
    report '{"state":"sparse_capture_started","progress":10,"message":"Claiming fresh sparse capture draft"}' ||
        { show 'The sparse draft could not be claimed. An interrupted copy requires a new draft.'; exit 1; }
    show 'Copying disk ranges outside NTFS filesystems.'
    copy_sparse_ranges
else
    show 'Copying the entire source disk to the private iSCSI draft.'
    copy_range 0 "$BYTES"
fi
# The physical disk stays connected. Unique draft IDs avoid Windows disk
# signature collisions. Move the backup GPT to the end of a larger ZVOL.
sgdisk --move-second-header --randomize-guids "$TARGET_DISK" ||
    fail 'Could not update GPT identities on the draft'
sgdisk --verify "$TARGET_DISK" | grep -q 'No problems found' || fail 'Draft GPT did not pass verification'
if [ "$SPARSE" = 1 ]; then
    show 'Copying allocated NTFS clusters.'
    clone_ntfs_partitions
fi
blockdev --flushbufs "$TARGET_DISK" || fail 'Could not flush the captured disk'
iscsiadm -m node -T "$IQN" -p "$PORTAL" --logout || fail 'Could not close the draft iSCSI session'
curl -fsS --retry 2 --max-time 30 -H 'Content-Type: application/json' \
    -d '{"state":"raw_captured","progress":10,"message":"Raw disk copy complete"}' "$BASE/report" >/dev/null ||
    { show 'The server did not acknowledge the completed copy; capture will not advance automatically.'; exit 1; }
show 'Raw capture complete. Restarting into WinPE for Windows preparation.'
systemctl reboot
