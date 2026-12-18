import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { getMaintenanceStatus, startMaintenance, stopMaintenance } from "@/api/modules/system";
import StorageMaintenanceCard from "./StorageMaintenanceCard";

vi.mock("@/api/modules/system", () => ({
  getMaintenanceStatus: vi.fn(),
  startMaintenance: vi.fn(),
  stopMaintenance: vi.fn(),
}));

const status = (scan_in_progress) => ({ pool: { pool: "tank", state: "ONLINE", scan_in_progress } });

beforeEach(() => vi.resetAllMocks());

it("refreshes live status after starting and stopping a scan", async () => {
  getMaintenanceStatus.mockResolvedValueOnce(status(false))
    .mockResolvedValueOnce(status(true))
    .mockResolvedValueOnce(status(false));
  startMaintenance.mockResolvedValue(undefined);
  stopMaintenance.mockResolvedValue(undefined);
  render(<StorageMaintenanceCard />);

  await screen.findByText("ONLINE");
  fireEvent.click(screen.getByRole("button", { name: "Scrub" }));
  const stop = await screen.findByRole("button", { name: "Stop scan" });
  expect(startMaintenance).toHaveBeenCalledWith("scrub");
  fireEvent.click(stop);
  await screen.findByRole("button", { name: "TRIM" });
  expect(stopMaintenance).toHaveBeenCalledOnce();
  expect(getMaintenanceStatus.mock.calls).toEqual([[false], [true], [true]]);
});
