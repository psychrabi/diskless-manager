import { expect, it, vi } from "vitest";
import { listBootTests } from "@/api/modules/networkDrivers";
import { windowsBuildReport } from "./windowsBuildReport";

vi.mock("@/api/modules/networkDrivers", () => ({ listBootTests: vi.fn() }));

it("exports only matching boot evidence and excludes raw registry and connection data", async () => {
  const test = { revision_id: "rev", candidate_image_id: "copy", candidate_snapshot: "windows@saved", status: "passed" };
  listBootTests.mockResolvedValue([test, { ...test, candidate_snapshot: "different" }]);
  const result = {
    revision: { id: "rev", revision_image_id: "copy" }, image: { id: "copy", name: "windows" }, snapshot: { name: "saved" },
    preparation: { committed: true, password: "secret", boot_arm: { plan: { changes: [
      { key: "ControlSet001\\Services\\nic", name: "Start", value: { type: "dword", value: 0 } },
      { key: "key", name: "raw", value: { type: "string", value: "secret" } },
    ] } } },
  };
  const report = await windowsBuildReport(result);
  expect(report.tests).toHaveLength(1);
  expect(report.registry.service_starts).toEqual([{ service: "nic", start: 0 }]);
  expect(report.cold_boot_validated).toBe(false);
  expect(JSON.stringify(report)).not.toContain("secret");
  listBootTests.mockRejectedValueOnce(new Error("offline"));
  expect((await windowsBuildReport(result)).boot_test_evidence).toBe("unavailable");
});
