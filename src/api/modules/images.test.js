import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { setAuthToken } from "../client";
import { createSnapshot, resizeImage } from "./images";

beforeEach(() => {
  setAuthToken("admin-token");
  vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response("{}")));
});

afterEach(() => vi.restoreAllMocks());

it("encodes a ZFS dataset path when creating a snapshot", async () => {
  await createSnapshot("diskless/image-disk/windows11", "save-1");

  expect(fetch).toHaveBeenCalledWith(
    "/api/images/diskless%2Fimage-disk%2Fwindows11/snapshots",
    expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ snapshot_name: "save-1" }),
    }),
  );
});

it("posts the new size when increasing an image", async () => {
  await resizeImage("diskless/image-disk/windows11", 120);

  expect(fetch).toHaveBeenCalledWith(
    "/api/images/diskless%2Fimage-disk%2Fwindows11/resize",
    expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ new_size_gb: 120 }),
    }),
  );
});
