import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { setAuthToken } from "../client";
import { createSnapshot, resizeImage, uploadImage } from "./images";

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

it("sends upload metadata before the image file and forwards progress", async () => {
  const onProgress = vi.fn();
  const file = new File(["contents"], "disk.img");
  const xhr = {
    open: vi.fn(),
    setRequestHeader: vi.fn(),
    getResponseHeader: () => "application/json",
    upload: {},
    status: 201,
    responseText: '{"id":"new-image"}',
    send: vi.fn(),
  };
  vi.stubGlobal("XMLHttpRequest", class { constructor() { return xhr; } });
  try {
    const result = uploadImage({ name: "boot", osType: "linux", file }, onProgress);
    expect(xhr.open).toHaveBeenCalledWith("POST", "/api/images/upload");
    expect(Array.from(xhr.send.mock.calls[0][0].entries())).toEqual([
      ["name", "boot"],
      ["os_type", "linux"],
      ["file", file],
    ]);
    xhr.upload.onload();
    expect(onProgress).toHaveBeenCalledWith(1);
    await xhr.onload();
    await expect(result).resolves.toEqual({ id: "new-image" });
  } finally {
    vi.unstubAllGlobals();
  }
});
