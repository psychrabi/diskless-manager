import { getStorageOrderedSnapshots, applySnapshot, deleteSnapshot, rollbackImageSnapshot, setDefaultImage, deleteImage } from "@/api/modules/images";
import { useConfirm } from "@/contexts/confirmDialog";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { useCallback } from "react";

const restoreImageName = (imageName, snapshotName) => {
  const leaf = String(imageName || "image").split("/").pop();
  const stamp = new Date()
    .toISOString()
    .replace(/[-:]/g, "")
    .replace("T", "-")
    .slice(0, 15);
  return `${leaf}-${snapshotName}-restore-${stamp}`.replace(
    /[^a-zA-Z0-9_-]/g,
    "-"
  );
};

export const useMasterManager = () => {
  const { success, error } = useToastStore();
  const confirm = useConfirm();
  const fetchMasters = useAppStore((state) => state.fetchMasters);

  const runAction = useCallback(async (action) => {
    try {
      await action();
    } catch (err) {
      error(err?.error || err?.message || String(err));
    }
  }, [error]);

  const mutateAndRefresh = useCallback(async (mutate) => {
    const response = await mutate();
    await fetchMasters();
    return response;
  }, [fetchMasters]);

  const handleDeleteSnapshot = useCallback(async (snapshot, image) => {
    if (!snapshot || !image) return;
    return runAction(async () => {
      const ok = await confirm({
        title: "Delete Snapshot",
        description: `This permanently deletes the snapshot "${snapshot}" for image "${image}". Any clone restored from it loses that path back. This cannot be undone.`,
        confirmText: "Delete Snapshot",
        cancelText: "Cancel",
        confirmVariant: "destructive",
        size: "2xl",
        showInput: true,
        inputLabel: "Snapshot name",
        requireTyping: true,
        typingValue: snapshot,
      });
      if (!ok) return;

      const response = await mutateAndRefresh(() => deleteSnapshot(image, snapshot));
      success(
        "Image Management",
        response?.message || "Snapshot deleted successfully"
      );
    });
  }, [confirm, mutateAndRefresh, runAction, success]);

  const handleRollbackSnapshot = useCallback(async (snapshot, image) => {
    if (!snapshot || !image) return;
    return runAction(async () => {
      const snapshots = await getStorageOrderedSnapshots(image);
      const index = snapshots.findIndex((entry) => entry.name === snapshot);
      if (index < 0) throw new Error("The snapshot no longer exists in ZFS.");
      const newerNames = snapshots.slice(index + 1).map((entry) => entry.name);
      const newerSummary = newerNames.length
        ? `This permanently deletes ${newerNames.length} newer snapshot${
            newerNames.length === 1 ? "" : "s"
          }: ${newerNames.join(", ")}.`
        : "No newer snapshots will be deleted.";
      const ok = await confirm({
        title: "Rollback Snapshot",
        description: `Restore image "${image}" to snapshot "${snapshot}"? ${newerSummary} Clients assigned to newer snapshots must be reassigned first. This cannot be undone.`,
        confirmText: "Rollback Snapshot",
        cancelText: "Cancel",
        confirmVariant: newerNames.length ? "destructive" : "primary",
        size: "2xl",
      });
      if (!ok) return;
      const response = await mutateAndRefresh(() => rollbackImageSnapshot(image, snapshot, newerNames));
      if (response?.message) success(response.message);
    });
  }, [confirm, mutateAndRefresh, runAction, success]);

  const handleApplySnapshot = useCallback(async (snapshot, image) => {
    if (!snapshot || !image) return;
    return runAction(async () => {
      const answer = await confirm({
        title: "Apply Snapshot",
        description: `Create a new master image from snapshot "${snapshot}" of "${image}"? The current image, newer snapshots, and all client assignments are left unchanged. Assign clients to the new image afterwards.`,
        confirmText: "Create Image",
        cancelText: "Cancel",
        confirmVariant: "primary",
        size: "2xl",
        showInput: true,
        inputLabel: "New image name",
        defaultValue: restoreImageName(image, snapshot),
      });
      if (typeof answer !== "string") return;
      const newName = answer.trim();
      if (!newName) {
        error("Image Management", "Enter a name for the new image");
        return;
      }

      const created = await mutateAndRefresh(() => applySnapshot(image, snapshot, newName));
      success(
        "Image Management",
        `Created ${created?.name || newName} from snapshot "${snapshot}"`
      );
    });
  }, [confirm, error, mutateAndRefresh, runAction, success]);

  const setDefaultMaster = useCallback((masterName) => runAction(async () => {
    const response = await mutateAndRefresh(() => setDefaultImage(masterName));
    if (response?.message) success(response.message);
  }), [mutateAndRefresh, runAction, success]);

  const handleDeleteImage = useCallback(async (image) => {
    if (!image) return;
    const recoveryPoints = image.snapshots?.length ?? 0;
    return runAction(async () => {
      const ok = await confirm({
        title: "Delete Image",
        description: `${
          recoveryPoints
            ? `Delete this image's ${recoveryPoints} snapshot${recoveryPoints === 1 ? "" : "s"} first; the server refuses to delete an image that still has any. `
            : ""
        }This permanently deletes the image "${image.name}" and its ZFS storage. Clients assigned to it must be reassigned before they can boot. This cannot be undone.`,
        confirmText: "Delete Image",
        cancelText: "Cancel",
        confirmVariant: "destructive",
        size: "2xl",
        showInput: true,
        inputLabel: "Image name",
        requireTyping: true,
        typingValue: image.name,
      });
      if (!ok) return;

      await mutateAndRefresh(() => deleteImage(image.id));
      success("Image Management", "Image deleted successfully");
    });
  }, [confirm, mutateAndRefresh, runAction, success]);

  return {
    handleDeleteSnapshot,
    handleRollbackSnapshot,
    handleApplySnapshot,
    setDefaultMaster,
    handleDeleteImage,
  };
};
