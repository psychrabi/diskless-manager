import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";
import { getClientHardware } from "@/api/modules/clients";
import HardwareSection from "./HardwareSection";

vi.mock("@/api/modules/clients", () => ({ getClientHardware: vi.fn() }));

const hardware = {
  firmware: "efi",
  boot_mac: "02:00:00:00:00:01",
  board_manufacturer: "Example",
  board_product: "Z1 Pro",
  processors: [{ model: "Example CPU 9000", socket: "AM5", cores: 8, threads: 16 }],
  memory_slots: 4,
  memory: [
    { slot: "DIMM A1", size_mb: 16384, kind: "DDR5", speed_mts: 5600, manufacturer: "Acme", part_number: "M1" },
    { slot: "DIMM B1", size_mb: 16384, kind: "DDR5", speed_mts: 5600, manufacturer: "Acme", part_number: "M1" },
  ],
  devices: [
    { kind: "display", address: "0000:01:00.0", vendor_id: "10de", device_id: "2684", boot: false, vendor: "NVIDIA", name: "RTX" },
    { kind: "network", address: "0000:02:00.0", vendor_id: "10ec", device_id: "8125", boot: true, vendor: null, name: null },
  ],
};

beforeEach(() => getClientHardware.mockReset());

it("shows the reported hardware and marks the boot adapter", async () => {
  getClientHardware.mockResolvedValue({ hardware, reported_at: "2026-12-24T12:00:00Z" });
  render(<HardwareSection clientId="pc1" />);
  expect(await screen.findByText("Example CPU 9000")).toBeInTheDocument();
  expect(screen.getByText("8 / 16")).toBeInTheDocument();
  expect(screen.getByText("32 GB")).toBeInTheDocument();
  expect(screen.getByText("2 of 4")).toBeInTheDocument();
  expect(screen.getAllByText("16 GB DDR5 5600 MT/s Acme M1")).toHaveLength(2);
  expect(screen.getByText("Example Z1 Pro")).toBeInTheDocument();
  expect(screen.getByText(/NVIDIA RTX/)).toBeInTheDocument();
  expect(screen.getByText("NIC (boot)")).toBeInTheDocument();
  expect(screen.getByText(/Unknown device 10ec:8125/)).toBeInTheDocument();
  expect(screen.getByText(/02:00:00:00:00:01/)).toBeInTheDocument();
  expect(screen.getByRole("group", { name: "Storage controllers" })).toHaveTextContent("Not reported");
});

it("explains how to collect hardware and refreshes on request", async () => {
  const user = userEvent.setup();
  getClientHardware
    .mockResolvedValueOnce({ hardware: null, reported_at: null })
    .mockRejectedValueOnce(new Error("offline"));
  render(<HardwareSection clientId="pc1" />);
  expect(await screen.findByText(/Restart this client from the network/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Refresh hardware details" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("offline");
});
