import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";
import { getClientBootDiagnostics, queueClientNetworkDiagnostics } from "@/api/modules/clients";
import BootDiagnosticsSection from "./BootDiagnosticsSection";

vi.mock("./BootHistory", () => ({ default: () => null }));
vi.mock("@/api/modules/clients", () => ({
  getClientBootDiagnostics: vi.fn(),
  queueClientNetworkDiagnostics: vi.fn(),
}));

const diagnostics = {
  read_only: true,
  client_id: "pc001",
  name: "PC001",
  enabled: true,
  firmware: "uefi",
  assigned_image: "pool/windows",
  os_type: "windows",
  target_iqn: "iqn.2026-01.client:pc001",
  initiator_iqn: "iqn.2026-01.client:client.pc001",
  keep_san: true,
  chap_enabled: false,
  ibft_gateway: "0.0.0.0",
  boot_nic_ids: ["PCI\\VEN_8086&DEV_1533"],
  boot_nic_instance_id: "PCI\\VEN_8086&DEV_1533\\3&11583659&0&FE",
  hardware_architecture: "x64",
  hardware_firmware: "uefi",
  handoff: {
    attempt_id: "attempt-7",
    phase: "script_served",
    age_seconds: 42,
    expires_in_seconds: 258,
    active: true,
  },
};

beforeEach(() => {
  getClientBootDiagnostics.mockReset();
  queueClientNetworkDiagnostics.mockReset();
});

it("queues the next PXE boot and shows measurements after refresh", async () => {
  const user = userEvent.setup();
  getClientBootDiagnostics
    .mockResolvedValueOnce(diagnostics)
    .mockResolvedValueOnce({ ...diagnostics, network_diagnostics: { status: "queued" } })
    .mockResolvedValueOnce({
      ...diagnostics,
      network_diagnostics: {
        status: "complete",
        echo_count: 20,
        link: { adapter: "Lab Ethernet", receive_bps: 2500000000, transmit_bps: 2500000000 },
        probe: { replies: 19, average_ms: 2, receive_errors: 1, transmit_errors: 0 },
      },
    });
  queueClientNetworkDiagnostics.mockResolvedValue("");
  render(<BootDiagnosticsSection clientId="pc001" />);
  const queue = await screen.findByRole("button", { name: "Queue diagnostics boot" });
  await user.click(queue);
  expect(queueClientNetworkDiagnostics).toHaveBeenCalledWith("pc001");
  expect(await screen.findByText("Queued for the next PXE boot")).toBeInTheDocument();
  expect(queue).toBeDisabled();
  await user.click(screen.getByRole("button", { name: "Refresh boot diagnostics" }));
  expect(await screen.findByText("19 of 20")).toBeInTheDocument();
  expect(screen.getByText("Lab Ethernet")).toBeInTheDocument();
  expect(screen.getByText("2500 Mbps receive / 2500 Mbps transmit")).toBeInTheDocument();
  expect(queue).toBeEnabled();
});

it("shows the gateway, target and live handoff", async () => {
  getClientBootDiagnostics.mockResolvedValue(diagnostics);
  render(<BootDiagnosticsSection clientId="pc001" />);

  expect(await screen.findByText("0.0.0.0")).toBeInTheDocument();
  expect(screen.getByText(/overrides the dhcp gateway/i)).toBeInTheDocument();
  expect(screen.getByText("iqn.2026-01.client:pc001")).toBeInTheDocument();
  expect(screen.getByText("iqn.2026-01.client:client.pc001")).toBeInTheDocument();
  expect(screen.getByText("Boot script served")).toBeInTheDocument();
  expect(screen.getByText(diagnostics.boot_nic_instance_id)).toBeInTheDocument();
  expect(screen.getByText("attempt-7")).toBeInTheDocument();
});

it("recovers after a failed load when refreshed", async () => {
  const user = userEvent.setup();
  getClientBootDiagnostics
    .mockRejectedValueOnce(new Error("Server unavailable"))
    .mockResolvedValueOnce({ ...diagnostics, ibft_gateway: "dhcp", handoff: null });
  render(<BootDiagnosticsSection clientId="pc001" />);

  expect(await screen.findByRole("alert")).toHaveTextContent("Server unavailable");
  await user.click(screen.getByRole("button", { name: "Retry" }));

  expect(await screen.findByText("dhcp")).toBeInTheDocument();
  expect(screen.getByText(/no ipxe boot attempt is recorded/i)).toBeInTheDocument();
  expect(getClientBootDiagnostics).toHaveBeenCalledTimes(2);
});
