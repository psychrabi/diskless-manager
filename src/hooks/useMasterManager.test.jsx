import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { useMasterManager } from "./useMasterManager";

const mocks = vi.hoisted(() => ({
  confirm: vi.fn(), success: vi.fn(), error: vi.fn(), fetchMasters: vi.fn(),
  getStorageOrderedSnapshots: vi.fn(), deleteSnapshot: vi.fn(), rollbackImageSnapshot: vi.fn(), applySnapshot: vi.fn(),
  setDefaultImage: vi.fn(), deleteImage: vi.fn(),
}));
vi.mock("@/api/modules/images", () => ({
  getStorageOrderedSnapshots: mocks.getStorageOrderedSnapshots, deleteSnapshot: mocks.deleteSnapshot, rollbackImageSnapshot: mocks.rollbackImageSnapshot,
  applySnapshot: mocks.applySnapshot,
  setDefaultImage: mocks.setDefaultImage, deleteImage: mocks.deleteImage,
}));
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => mocks.confirm }));
vi.mock("@/store/useAppStore", () => ({ useAppStore: (selector) => selector({ fetchMasters: mocks.fetchMasters }) }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ success: mocks.success, error: mocks.error }) }));

beforeEach(() => {
  vi.resetAllMocks();
  mocks.confirm.mockResolvedValue(true);
  mocks.getStorageOrderedSnapshots.mockResolvedValue([{ name: "stable" }]);
  mocks.deleteSnapshot.mockResolvedValue({});
  mocks.applySnapshot.mockResolvedValue({ name: "pool/windows-restored" });
  mocks.fetchMasters.mockResolvedValue(undefined);
});

it("shows success after deleting snapshot even when API has no message", async () => {
  const { result } = renderHook(() => useMasterManager());
  await act(() => result.current.handleDeleteSnapshot("ready", "diskless/windows"));
  expect(mocks.deleteSnapshot).toHaveBeenCalledWith("diskless/windows", "ready");
  expect(mocks.fetchMasters).toHaveBeenCalledOnce();
  expect(mocks.success).toHaveBeenCalledWith("Image Management", "Snapshot deleted successfully");
});

it("requires the snapshot name and skips deletion when canceled", async () => {
  mocks.confirm.mockResolvedValue(false);
  const { result } = renderHook(() => useMasterManager());
  await act(() => result.current.handleDeleteSnapshot("ready", "diskless/windows"));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    confirmVariant: "destructive",
    showInput: true,
    requireTyping: true,
    typingValue: "ready",
  }));
  expect(mocks.deleteSnapshot).not.toHaveBeenCalled();
});

it("requires the image name to be retyped before an image is deleted", async () => {
  const { result } = renderHook(() => useMasterManager());
  await act(() => result.current.handleDeleteImage({ id: "img-1", name: "diskless/windows", snapshots: [{ name: "a" }, { name: "b" }] }));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    confirmVariant: "destructive",
    requireTyping: true,
    typingValue: "diskless/windows",
  }));
  expect(mocks.confirm.mock.calls[0][0].description).toContain("Delete this image's 2 snapshots first");
  expect(mocks.deleteImage).toHaveBeenCalledWith("img-1");
});

it("shows an error when snapshot deletion fails", async () => {
  mocks.deleteSnapshot.mockRejectedValue(new Error("delete denied"));
  const { result } = renderHook(() => useMasterManager());
  await act(() => result.current.handleDeleteSnapshot("ready", "diskless/windows"));
  expect(mocks.error).toHaveBeenCalledWith("delete denied");
});

it("lists the exact newer snapshots before approving pruning", async () => {
  mocks.rollbackImageSnapshot.mockResolvedValue({ message: "restored" });
  const { result } = renderHook(() => useMasterManager());
  mocks.getStorageOrderedSnapshots.mockResolvedValue([{ name: "stable" }, { name: "snap-b" }, { name: "snap-c" }]);

  await act(() =>
    result.current.handleRollbackSnapshot("stable", "pool/windows")
  );

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    description: expect.stringContaining("snap-b, snap-c"),
    confirmVariant: "destructive",
  }));
  expect(mocks.rollbackImageSnapshot).toHaveBeenCalledWith("pool/windows", "stable", ["snap-b", "snap-c"]);
  expect(mocks.fetchMasters).toHaveBeenCalledOnce();
});

it("does not request pruning when the selected snapshot is already latest", async () => {
  mocks.rollbackImageSnapshot.mockResolvedValue({ message: "restored" });
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleRollbackSnapshot("stable", "pool/windows"));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    description: expect.stringContaining("No newer snapshots will be deleted"),
    confirmVariant: "primary",
  }));
  expect(mocks.rollbackImageSnapshot).toHaveBeenCalledWith("pool/windows", "stable", []);
});

it("does not rollback when snapshot confirmation is canceled", async () => {
  mocks.confirm.mockResolvedValue(false);
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleRollbackSnapshot("stable", "pool/windows"));

  expect(mocks.rollbackImageSnapshot).not.toHaveBeenCalled();
});

it("applies a snapshot to a new image and refreshes the list", async () => {
  mocks.confirm.mockResolvedValue("pool/windows-restored");
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleApplySnapshot("stable", "pool/windows"));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    showInput: true,
    defaultValue: expect.stringMatching(/^windows-stable-restore-\d{8}-\d{6}$/),
  }));
  expect(mocks.applySnapshot).toHaveBeenCalledWith(
    "pool/windows",
    "stable",
    "pool/windows-restored"
  );
  expect(mocks.fetchMasters).toHaveBeenCalledOnce();
  expect(mocks.success).toHaveBeenCalledWith(
    "Image Management",
    'Created pool/windows-restored from snapshot "stable"'
  );
});

it("does not apply when snapshot confirmation is canceled", async () => {
  mocks.confirm.mockResolvedValue(false);
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleApplySnapshot("stable", "pool/windows"));

  expect(mocks.applySnapshot).not.toHaveBeenCalled();
  expect(mocks.fetchMasters).not.toHaveBeenCalled();
});

it("rejects a blank new image name", async () => {
  mocks.confirm.mockResolvedValue("   ");
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleApplySnapshot("stable", "pool/windows"));

  expect(mocks.applySnapshot).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledWith(
    "Image Management",
    "Enter a name for the new image"
  );
});

it("shows an error when applying a snapshot fails", async () => {
  mocks.confirm.mockResolvedValue("pool/windows-restored");
  mocks.applySnapshot.mockRejectedValue({ error: "image already exists" });
  const { result } = renderHook(() => useMasterManager());

  await act(() => result.current.handleApplySnapshot("stable", "pool/windows"));

  expect(mocks.error).toHaveBeenCalledWith("image already exists");
  expect(mocks.fetchMasters).not.toHaveBeenCalled();
});

it.each([
  ["set default", "setDefaultImage", (manager) => manager.setDefaultMaster("pool/windows")],
  ["delete image", "deleteImage", (manager) => manager.handleDeleteImage({ id: "img-1", name: "pool/windows" })],
])("waits for the catalog refresh after %s", async (_label, endpoint, perform) => {
  const refresh = Promise.withResolvers();
  mocks[endpoint].mockResolvedValue({ message: "Saved" });
  mocks.fetchMasters.mockReturnValue(refresh.promise);
  const { result } = renderHook(() => useMasterManager());
  const finished = vi.fn();
  const action = perform(result.current).then(finished);
  await waitFor(() => expect(mocks.fetchMasters).toHaveBeenCalledOnce());
  expect(finished).not.toHaveBeenCalled();
  expect(mocks.success).not.toHaveBeenCalled();
  await act(async () => {
    refresh.resolve();
    await action;
  });
  expect(finished).toHaveBeenCalledOnce();
  expect(mocks.success).toHaveBeenCalledOnce();
});

it("does not mutate or refresh if image deletion is canceled", async () => {
  mocks.confirm.mockResolvedValue(false);
  const { result } = renderHook(() => useMasterManager());
  await act(() => result.current.handleDeleteImage({ id: "img-1", name: "pool/windows" }));
  expect(mocks.deleteImage).not.toHaveBeenCalled();
  expect(mocks.fetchMasters).not.toHaveBeenCalled();
});
