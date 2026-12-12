import { expect, it } from "vitest";
import { liveBootEntrySchema } from "./index";

const legacy = { label: "Live", kernel: "http://mirror/kernel", initrd: "", cmdline: "" };

it("preserves existing live entries and requires an architecture for a shim", () => {
  expect(liveBootEntrySchema.parse(legacy)).toEqual({ ...legacy, architecture: "any", shim: "" });
  const entry = { ...legacy, shim: "https://mirror/bootaa64.efi" };
  expect(liveBootEntrySchema.safeParse(entry).success).toBe(false);
  expect(liveBootEntrySchema.safeParse({ ...entry, architecture: "arm64" }).success).toBe(true);
  expect(liveBootEntrySchema.safeParse({ ...entry, architecture: "arm64", shim: "file:///boot" }).success).toBe(false);
});
