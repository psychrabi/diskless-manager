import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";
import { useAuth } from "@/contexts/auth";
import {
  addClient,
  clearClientPersonalization,
  deleteClientWriteback,
  enterSuper,
  getClientNvmeOfStatus,
  getClientBootDiagnostics,
  getClientPersonalization,
  prepareClientNvmeOf,
  removeClientNvmeOf,
  rotateChapSecret,
  saveClientPersonalization,
  updateClient,
} from "@/api/modules/clients";
import { prepareWindowsAssignment } from "@/api/modules/windowsServicing";
import { useAppStore } from "@/store/useAppStore";
import { listGameDisks } from "@/api/modules/zfs";
import ClientFormModal from "./ClientFormModal";
import { listGroups, setClientGroup } from "@/api/modules/groups";
import { readConfig } from "@/api/modules/config";

vi.mock("@/api/modules/groups", () => ({ listGroups: vi.fn(async () => []), setClientGroup: vi.fn() }));

vi.mock("@/api/modules/config", () => ({ readConfig: vi.fn() }));

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const toast = vi.hoisted(() => ({ error: vi.fn(), success: vi.fn() }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => toast }));

vi.mock("@/contexts/auth", () => ({ useAuth: vi.fn(() => ({ user: { role: "admin" } })) }));

vi.mock("@/api/modules/clients", async (original) => ({
  ...await original(),
  addClient: vi.fn(),
  updateClient: vi.fn(),
  enterSuper: vi.fn(),
  getClientNvmeOfStatus: vi.fn(),
  prepareClientNvmeOf: vi.fn(),
  removeClientNvmeOf: vi.fn(),
  rotateChapSecret: vi.fn(),
  deleteClientWriteback: vi.fn(),
  getClientBootDiagnostics: vi.fn(),
  getClientHardware: vi.fn(async () => ({ hardware: null, reported_at: null })),
  getClientBootLoader: vi.fn(async () => ({ boot_loader: "default" })),
  getClientPersonalization: vi.fn(),
  saveClientPersonalization: vi.fn(),
  clearClientPersonalization: vi.fn(),
}));

vi.mock("@/api/modules/windowsServicing", () => ({
  prepareWindowsAssignment: vi.fn(),
}));

const confirm = vi.fn();
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => confirm }));

vi.mock("@/api/modules/zfs", () => ({
  listGameDisks: vi.fn().mockResolvedValue({ disks: [] }),
}));

const openTab = (name) =>
  fireEvent.click(screen.getByRole("tab", { name: new RegExp(`^${name}`) }));

beforeEach(() => {
  useAuth.mockReturnValue({ user: { role: "admin" } });
  // Live settings mirror the store unless a test overrides them, so the modal's
  // config refresh does not hide the store setup each test relies on.
  readConfig.mockImplementation(async () => ({
    settings: useAppStore.getState().appConfig?.settings ?? {},
  }));
  confirm.mockReset();
  deleteClientWriteback.mockReset();
  addClient.mockReset();
  updateClient.mockReset();  getClientBootDiagnostics.mockResolvedValue(null);
  enterSuper.mockReset();
  getClientPersonalization.mockResolvedValue({});
  saveClientPersonalization.mockResolvedValue({});
  clearClientPersonalization.mockResolvedValue({});
  prepareWindowsAssignment.mockReset();
  useAppStore.setState({ appConfig: { settings: {} } });
  toast.error.mockReset();
  toast.success.mockReset();
});

it("saves an unchecked keep-writeback setting as false", async () => {
  const user = userEvent.setup();
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  const client = {
    id: "six",
    name: "PC006",
    mac: "00:11:22:33:44:69",
    ip: "192.168.1.106",
    master: "windows",
    snapshot: "windows@ready",
    keep_writeback: true,
  };
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );

  openTab("Storage");
  await user.click(await screen.findByRole("checkbox", { name: /keep writeback/i }));
  await user.click(screen.getByRole("button", { name: "Save" }));

  expect(updateClient).toHaveBeenCalledWith("six", { keep_writeback: false });
});

it("shows the server refusal for a group-only move and keeps the form open", async () => {
  const refusal = new Error("Saved changes for PC006. Reset the client writeback first.");
  vi.mocked(listGroups).mockResolvedValueOnce([{ id: "lab", name: "Lab", client_ids: [], keep_writeback: false }]);
  vi.mocked(setClientGroup).mockRejectedValueOnce(refusal);
  const onClose = vi.fn();
  const client = {
    id: "six", name: "PC006", mac: "00:11:22:33:44:69", ip: "192.168.1.106",
    master: "windows", snapshot: "windows@ready", keep_writeback: true, writeback: "pool/pc6",
  };
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={[]} isOpen onClose={onClose} refresh={() => {}} />
    </MemoryRouter>,
  );

  fireEvent.change(await screen.findByLabelText("Group"), { target: { value: "lab" } });
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(toast.error).toHaveBeenCalledWith("Client Management", refusal));
  expect(setClientGroup).toHaveBeenCalledWith("six", "lab", true);
  expect(updateClient).not.toHaveBeenCalled();
  expect(toast.success).not.toHaveBeenCalled();
  expect(onClose).not.toHaveBeenCalled();
});

it("saves a per-client Windows identity plan only when it changed", async () => {
  const user = userEvent.setup();
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  const client = {
    id: "win", name: "PCWIN", mac: "00:11:22:33:44:70", ip: "192.168.1.107",
    master: "windows", snapshot: "windows@ready", keep_writeback: false,
  };
  const masters = [{ name: "windows", os_type: "windows", snapshots: [] }];

  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={masters} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  expect(await screen.findByTestId("windows-personalization")).toBeInTheDocument();

  // Any unrelated edit saves the client, but an unchanged plan is never
  // resubmitted.
  openTab("Storage");
  await user.click(screen.getByRole("checkbox", { name: /keep writeback/i }));
  await user.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(updateClient).toHaveBeenCalled());
  expect(saveClientPersonalization).not.toHaveBeenCalled();
});

it("submits the edited Windows identity and rejects an invalid name", async () => {
  const user = userEvent.setup();
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  getClientPersonalization.mockResolvedValue({
    client_id: "win",
    supported: true,
    computer_name: "PC-OLD",
    convert_static_ipv4_to_dhcp: false,
    clear_stale_drive_letters: false,
    last_applied_at: null,
    last_error: "worker unreachable",
  });
  const client = {
    id: "win", name: "PCWIN", mac: "00:11:22:33:44:70", ip: "192.168.1.107",
    master: "windows", snapshot: "windows@ready", keep_writeback: false,
  };
  const masters = [{ name: "windows", os_type: "windows", snapshots: [] }];
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={masters} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  expect(await screen.findByTestId("windows-personalization")).toBeInTheDocument();
  openTab("Advanced");
  const nameInput = await screen.findByLabelText("Computer name", { exact: false });
  expect(nameInput).toHaveValue("PC-OLD");
  expect(screen.getByRole("alert")).toHaveTextContent(/worker unreachable/);

  await user.clear(nameInput);
  await user.type(nameInput, "pc_lab");
  expect(screen.getByText(/letters, digits and hyphens/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(updateClient).toHaveBeenCalled());
  expect(saveClientPersonalization).not.toHaveBeenCalled();

  await user.clear(nameInput);
  await user.type(nameInput, "pc-lab-09");
  await user.click(screen.getByRole("checkbox", { name: /Switch static IPv4 interfaces to DHCP/ }));
  await user.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(updateClient).toHaveBeenCalled());
  expect(saveClientPersonalization).toHaveBeenCalledWith("win", {
    computer_name: "pc-lab-09",
    convert_static_ipv4_to_dhcp: true,
    clear_stale_drive_letters: false,
  });
  expect(updateClient).toHaveBeenCalledTimes(2);
});

it("clears the plan when every option is removed", async () => {
  const user = userEvent.setup();
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  getClientPersonalization.mockResolvedValue({
    client_id: "win", supported: true, computer_name: "PC-OLD",
    convert_static_ipv4_to_dhcp: true, clear_stale_drive_letters: true,
  });
  const client = {
    id: "win", name: "PCWIN", mac: "00:11:22:33:44:70", ip: "192.168.1.107",
    master: "windows", snapshot: "windows@ready", keep_writeback: false,
  };
  const masters = [{ name: "windows", os_type: "windows", snapshots: [] }];
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={masters} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  openTab("Advanced");
  const nameInput = await screen.findByLabelText("Computer name", { exact: false });
  await user.clear(nameInput);
  await user.click(screen.getByRole("checkbox", { name: /Switch static IPv4 interfaces to DHCP/ }));
  await user.click(screen.getByRole("checkbox", { name: /Clear inherited drive letters/ }));
  await user.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(clearClientPersonalization).toHaveBeenCalledWith("win"));
  expect(saveClientPersonalization).not.toHaveBeenCalled();
});

it("does not offer the legacy in-place installation mode", async () => {
  const user = userEvent.setup();
  const client = {
    id: "pc002", name: "pc002", mac: "52:54:00:11:00:02", ip: "192.168.123.10",
    master: "linux", installer_media_id: "live-iso", snapshot: null,
  };
  render(<ClientFormModal client={client} masters={[
    { name: "linux", os_type: "linux", snapshots: [] },
  ]} isOpen onClose={() => {}} refresh={() => {}} />);
  expect(screen.queryByText("Client boot mode")).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Installation Completed" })).not.toBeInTheDocument();
  openTab("Storage");
  await user.click(screen.getByRole("checkbox", { name: /Keep Writeback/ }));
  await user.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc002", expect.not.objectContaining({ installer_media_id: expect.anything() })));
});

it("confirms and starts a Super session when a master-only assignment is saved", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  enterSuper.mockResolvedValue({ state: "active" });
  confirm.mockResolvedValueOnce(true);
  const client = {
    id: "master-only", name: "PC020", mac: "52:54:00:11:00:20", ip: "192.168.123.20",
    master: "linux", snapshot: null, keep_writeback: false,
  };
  render(
    <MemoryRouter>
      <ClientFormModal
        client={client}
        masters={[
          { name: "linux", os_type: "linux", snapshots: [] },
          { name: "windows", os_type: "linux", snapshots: [] },
        ]}
        isOpen
        onClose={() => {}}
        refresh={() => {}}
      />
    </MemoryRouter>,
  );

  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: "Boot in Super Session Mode",
    confirmText: "Save and Start Super",
  })));
  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("master-only", {
    master: "windows",
    snapshot: null,
  }));
  expect(enterSuper).toHaveBeenCalledWith("master-only", {
    verification_only: false,
    confirmed: true,
  });
});

it("does not start Super when the master-only assignment is declined", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  confirm.mockResolvedValueOnce(false);
  const client = {
    id: "master-only", name: "PC020", mac: "52:54:00:11:00:20", ip: "192.168.123.20",
    master: "linux", snapshot: null, keep_writeback: false,
  };
  render(
    <MemoryRouter>
      <ClientFormModal
        client={client}
        masters={[
          { name: "linux", os_type: "linux", snapshots: [] },
          { name: "windows", os_type: "linux", snapshots: [] },
        ]}
        isOpen
        onClose={() => {}}
        refresh={() => {}}
      />
    </MemoryRouter>,
  );

  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(confirm).toHaveBeenCalled());
  expect(updateClient).not.toHaveBeenCalled();
  expect(enterSuper).not.toHaveBeenCalled();
});

it("boots snapshot assignments normally without starting Super", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  const client = {
    id: "snapshot-client", name: "PC021", mac: "52:54:00:11:00:21", ip: "192.168.123.21",
    master: "linux", snapshot: null, keep_writeback: false,
  };
  render(
    <MemoryRouter>
      <ClientFormModal
        client={client}
        masters={[{ name: "linux", os_type: "linux", snapshots: [{ name: "linux@ready" }] }]}
        isOpen
        onClose={() => {}}
        refresh={() => {}}
      />
    </MemoryRouter>,
  );

  fireEvent.change(screen.getByLabelText("Select Snapshot"), { target: { value: "linux@ready" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("snapshot-client", {
    master: "linux",
    snapshot: "linux@ready",
  }));
  expect(confirm).not.toHaveBeenCalled();
  expect(enterSuper).not.toHaveBeenCalled();
});

it("ignores an earlier client's status response after switching clients", async () => {
  useAppStore.setState({
    appConfig: { settings: { client_features: { enable_experimental_nvme_target: true } } },
  });
  let finishFirst;
  getClientNvmeOfStatus.mockImplementation((id) => id === "one"
    ? new Promise((resolve) => { finishFirst = resolve; })
    : Promise.resolve({ nqn: "second-client", allow_any_host: true, subsystem_present: true, namespace_enabled: true, port_attached: true }));
  const client = { id: "one", name: "PC001", mac: "00:11:22:33:44:55", ip: "192.168.1.101", master: "windows", snapshot: "windows@ready", keep_writeback: false };
  const props = { client, masters: [], isOpen: true, onClose: () => {}, refresh: () => {} };
  const { rerender } = render(<ClientFormModal {...props} />);
  rerender(<ClientFormModal {...props} client={{ ...client, id: "two", name: "PC002" }} />);
  expect(await screen.findByText("second-client")).toBeInTheDocument();
  expect(screen.getByText("Access:").parentElement).toHaveTextContent("Open to any host");
  await act(async () => finishFirst({ nqn: "first-client", subsystem_present: false }));
  expect(screen.getByText("second-client")).toBeInTheDocument();
  expect(screen.queryByText("first-client")).not.toBeInTheDocument();
  expect(screen.getByDisplayValue("PC002")).toBeInTheDocument();
});

it("prepares and removes an NVMe export through the client dialog", async () => {
  const user = userEvent.setup();
  useAppStore.setState({
    appConfig: {
      settings: {
        client_features: { enable_experimental_nvme_target: true },
        dhcp: { next_server_ip: "192.0.2.10" },
      },
    },
  });
  getClientNvmeOfStatus.mockReset().mockResolvedValue(null);
  prepareClientNvmeOf.mockResolvedValue({
    export: { subsystem_present: true, namespace_enabled: true, port_attached: true, allow_any_host: false },
  });
  removeClientNvmeOf.mockResolvedValue(undefined);

  const client = { id: "nvme-client", name: "PC001" };
  render(<ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} />);
  await screen.findByText("Not ready");
  openTab("Advanced");
  await user.click(screen.getByRole("button", { name: "Prepare NVMe/TCP Target" }));
  await screen.findByText("Ready");
  expect(prepareClientNvmeOf).toHaveBeenCalledWith("nvme-client", "192.0.2.10");

  expect(screen.getByText("Next boot:").parentElement).toHaveTextContent("NVMe/TCP");
  expect(screen.getByText("Access:").parentElement).toHaveTextContent("Restricted to this client");
  await user.click(screen.getByRole("button", { name: "Remove NVMe Target" }));
  await screen.findByText("Not ready");
  expect(removeClientNvmeOf).toHaveBeenCalledWith("nvme-client");
  expect(getClientNvmeOfStatus).toHaveBeenCalledTimes(2);
});

it("shows a link to Disks when the game switch is on but no game disks exist", async () => {
  listGameDisks.mockResolvedValue({ disks: [] });
  getClientNvmeOfStatus.mockResolvedValue(null);
  const client = { id: "three", name: "PC003", mac: "00:11:22:33:44:66", ip: "192.168.1.103", master: "windows", snapshot: "windows@ready", keep_writeback: false, use_game_disk: true, game_disks: [] };
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  expect(await screen.findByText(/No game disks yet/)).toBeInTheDocument();
  openTab("Storage");
  expect(screen.getByRole("link", { name: /create one in disks/i })).toHaveAttribute("href", "/disks");
});

it("lists discovered game disks for selection", async () => {
  listGameDisks.mockResolvedValue({
    disks: [
      { dataset: "diskless/games/steam-games", disk_type: "game", size_bytes: 53687091200, used_by: [], clones: [] },
    ],
  });
  getClientNvmeOfStatus.mockResolvedValue(null);
  const client = { id: "four", name: "PC004", mac: "00:11:22:33:44:67", ip: "192.168.1.104", master: "windows", snapshot: "windows@ready", keep_writeback: false, use_game_disk: true, game_disks: [] };
  render(
    <MemoryRouter>
      <ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  expect(await screen.findByText("steam-games")).toBeInTheDocument();
  expect(screen.getByText(/50.0 GB/)).toBeInTheDocument();
});

it("shows credentials only from an administrator's rotation response", async () => {
  useAppStore.setState({
    appConfig: { settings: { client_features: { enable_chap_authentication: true } } },
  });
  getClientNvmeOfStatus.mockResolvedValue(null);
  rotateChapSecret.mockResolvedValue({ username: "rotated-user", password: "rotated-secret" });
  const client = { id: "five", name: "PC005", mac: "00:11:22:33:44:68", ip: "192.168.1.105", master: "windows", chap_secret: "old-secret" };
  await act(async () => {
    render(<ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  });
  expect(screen.queryByText("old-secret")).not.toBeInTheDocument();
  openTab("Advanced");
  fireEvent.click(screen.getByRole("button", { name: "Rotate secret" }));
  expect(await screen.findByText("rotated-secret")).toBeInTheDocument();
  expect(screen.getByText("rotated-user")).toBeInTheDocument();
});

it("disables credential rotation for regular users", async () => {
  useAppStore.setState({
    appConfig: { settings: { client_features: { enable_chap_authentication: true } } },
  });
  useAuth.mockReturnValue({ user: { role: "user" } });
  getClientNvmeOfStatus.mockResolvedValue(null);
  const client = { id: "six", name: "PC006", mac: "00:11:22:33:44:69", ip: "192.168.1.106", master: "windows" };
  await act(async () => {
    render(<ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  });
  openTab("Advanced");
  expect(screen.getByRole("button", { name: "Rotate secret" })).toBeDisabled();
});

it("shows driver guidance without requiring inventory or a boot test", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  const masters = [
    { name: "linux", os_type: "linux", snapshots: [] },
    { name: "windows11", os_type: "windows", snapshots: [] },
  ];
  render(
    <MemoryRouter>
      <ClientFormModal client={null} masters={masters} isOpen onClose={() => {}} refresh={() => {}} />
    </MemoryRouter>,
  );
  expect(screen.queryByTestId("windows-driver-hint")).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows11" } });
  expect(await screen.findByTestId("windows-driver-hint")).toHaveTextContent(/Boot tests do not block assignment/);
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "linux" } });
  expect(screen.queryByTestId("windows-driver-hint")).not.toBeInTheDocument();
});

it("prepares Windows NIC drivers before assigning a Windows image", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  prepareWindowsAssignment.mockResolvedValue({
    master: "windows11-serviced",
    snapshot: "windows11-serviced@serviced-1",
    prepared: true,
    reused: false,
    already_covered: false,
  });
  addClient.mockResolvedValue({ id: "new-client" });
  useAppStore.setState({
    appConfig: {
      settings: {
        windows_servicing: {
          worker_host: "192.0.2.50",
          worker_username: "Administrator",
          iscsi_portal: "192.0.2.1",
          report_server_url: "http://192.0.2.1:8080",
        },
      },
    },
  });
  render(
    <MemoryRouter>
      <ClientFormModal
        client={null}
        masters={[{ name: "windows11", os_type: "windows", snapshots: [{ name: "windows11@installed" }] }]}
        isOpen
        onClose={() => {}}
        refresh={() => {}}
      />
    </MemoryRouter>,
  );

  fireEvent.change(screen.getByLabelText("Client Name"), { target: { value: "PC011" } });
  fireEvent.change(screen.getByLabelText("MAC Address"), { target: { value: "02:00:00:00:00:11" } });
  fireEvent.change(screen.getByLabelText("IP Address"), { target: { value: "192.0.2.11" } });
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows11" } });
  fireEvent.change(screen.getByLabelText("Select Snapshot"), { target: { value: "windows11@installed" } });
  openTab("Boot");
  fireEvent.click(
    await screen.findByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(addClient).toHaveBeenCalled());
  await waitFor(() => expect(prepareWindowsAssignment).toHaveBeenCalledWith({
    image_name: "windows11",
    snapshot: "windows11@installed",
    mac: "02:00:00:00:00:11",
  }));
  expect(addClient).toHaveBeenCalledWith(expect.objectContaining({
    master: "windows11-serviced",
    snapshot: "windows11-serviced@serviced-1",
  }));
});

const windowsServicingConfigured = {
  appConfig: {
    settings: {
      windows_servicing: {
        worker_host: "192.0.2.50",
        worker_username: "Administrator",
        iscsi_portal: "192.0.2.1",
        report_server_url: "http://192.0.2.1:8080",
      },
    },
  },
};

const windowsMasters = [
  { name: "windows11", os_type: "windows", snapshots: [{ name: "windows11@installed" }] },
];

it("explains that driver preparation is optional when NexBoot mode has no worker", async () => {
  useAppStore.setState({
    appConfig: { settings: { windows_servicing: { driver_install_strategy: "nexboot_boot_time" } } },
  });
  render(<ClientFormModal client={null} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows11" } });
  await waitFor(() => expect(screen.getByTestId("windows-driver-hint")).toHaveTextContent(
    "The image is assigned as it is. Tick the option below if this client's network adapter needs drivers the image does not have.",
  ));
  expect(prepareWindowsAssignment).not.toHaveBeenCalled();
});

it("checks existing image drivers in NexBoot mode without a Windows worker", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState({
    appConfig: { settings: { windows_servicing: { driver_install_strategy: "nexboot_boot_time" } } },
  });
  prepareWindowsAssignment.mockResolvedValue({
    master: "windows11", snapshot: "windows11@installed",
    prepared: false, reused: false, already_covered: true,
  });
  const client = {
    id: "pc017", name: "PC017", mac: "02:00:00:00:00:17", ip: "192.0.2.17",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);
  fireEvent.change(screen.getByLabelText("MAC Address"), { target: { value: "02:00:00:00:00:99" } });
  openTab("Boot");
  fireEvent.click(
    await screen.findByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(prepareWindowsAssignment).toHaveBeenCalledWith({
    image_name: "windows11", snapshot: "windows11@installed", mac: "02:00:00:00:00:99",
  }));
  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc017", { mac: "02:00:00:00:00:99" }));
  await waitFor(() => expect(toast.success).toHaveBeenCalledWith(
    "Client Management",
    expect.stringContaining("matching Boot NIC driver files. A real SAN boot test is still required."),
  ));
  expect(confirm).not.toHaveBeenCalled();
});

it("assigns a Windows image without preparing drivers unless asked to", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  const masters = [
    ...windowsMasters,
    { name: "windows10", os_type: "windows", snapshots: [{ name: "windows10@installed" }] },
  ];
  const client = {
    id: "pc019", name: "PC019", mac: "02:00:00:00:00:19", ip: "192.0.2.19",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={masters} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows10" } });
  fireEvent.change(screen.getByLabelText("Select Snapshot"), { target: { value: "windows10@installed" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc019", {
    master: "windows10",
    snapshot: "windows10@installed",
  }));
  expect(prepareWindowsAssignment).not.toHaveBeenCalled();
});

it("renames a Windows client without asking the servicing worker to prepare drivers", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  const client = {
    id: "pc012", name: "PC012", mac: "02:00:00:00:00:12", ip: "192.0.2.12",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("Client Name"), { target: { value: "PC012-renamed" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc012", { name: "PC012-renamed" }));
  expect(prepareWindowsAssignment).not.toHaveBeenCalled();
  expect(confirm).not.toHaveBeenCalled();
});

// A client that reported a new Boot NIC keeps its image name and snapshot, so
// no field is dirty. The explicit tick must still run preparation and apply
// the widened revision that the server hands back.
it("re-prepares Boot NIC drivers for an unchanged Windows assignment", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  prepareWindowsAssignment.mockResolvedValue({
    master: "auto-serviced-4",
    snapshot: "auto-serviced-4@serviced-4",
    prepared: true,
    reused: true,
    already_covered: false,
  });
  const client = {
    id: "pc018", name: "PC018", mac: "02:00:00:00:00:18", ip: "192.0.2.18",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);

  expect(prepareWindowsAssignment).not.toHaveBeenCalled();
  openTab("Boot");
  fireEvent.click(
    screen.getByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(prepareWindowsAssignment).toHaveBeenCalledWith({
    image_name: "windows11",
    snapshot: "windows11@installed",
    mac: "02:00:00:00:00:18",
  }));
  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc018", {
    master: "auto-serviced-4",
    snapshot: "auto-serviced-4@serviced-4",
  }));
  expect(confirm).not.toHaveBeenCalled();
  // The tick is consumed by this save, so a later unrelated edit must not
  // silently prepare the drivers again.
  expect(
    screen.getByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  ).not.toBeChecked();
});

it("keeps a client's current image when only its IP address changes", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  const client = {
    id: "pc016", name: "PC016", mac: "02:00:00:00:00:16", ip: "192.0.2.16",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("IP Address"), { target: { value: "192.0.2.96" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc016", { ip: "192.0.2.96" }));
  expect(prepareWindowsAssignment).not.toHaveBeenCalled();
});

it("keeps the prepared image when driver preparation reuses an existing revision", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  prepareWindowsAssignment.mockResolvedValue({
    master: "auto-serviced-2",
    snapshot: "auto-serviced-2@serviced-2",
    prepared: true,
    reused: true,
    already_covered: false,
  });
  const client = {
    id: "pc013", name: "PC013", mac: "02:00:00:00:00:13", ip: "192.0.2.13",
    master: "windows11", snapshot: "windows11@installed", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("MAC Address"), { target: { value: "02:00:00:00:00:98" } });
  openTab("Boot");
  fireEvent.click(
    await screen.findByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc013", expect.objectContaining({
    master: "auto-serviced-2",
    snapshot: "auto-serviced-2@serviced-2",
  })));
});

it("prepares drivers when only the live server settings know the worker", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  addClient.mockResolvedValue({ id: "new-client" });
  useAppStore.setState({ appConfig: { settings: {} } });
  readConfig.mockResolvedValue({ settings: windowsServicingConfigured.appConfig.settings });
  prepareWindowsAssignment.mockResolvedValue({
    master: "auto-serviced-3",
    snapshot: "auto-serviced-3@serviced-3",
    prepared: true,
    reused: false,
    already_covered: false,
  });
  render(<ClientFormModal client={null} masters={windowsMasters} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("Client Name"), { target: { value: "PC015" } });
  fireEvent.change(screen.getByLabelText("MAC Address"), { target: { value: "02:00:00:00:00:15" } });
  fireEvent.change(screen.getByLabelText("IP Address"), { target: { value: "192.0.2.15" } });
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "windows11" } });
  fireEvent.change(screen.getByLabelText("Select Snapshot"), { target: { value: "windows11@installed" } });
  openTab("Boot");
  fireEvent.click(
    await screen.findByRole("checkbox", { name: /prepare windows boot nic drivers for this client/i }),
  );
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(prepareWindowsAssignment).toHaveBeenCalledWith({
    image_name: "windows11",
    snapshot: "windows11@installed",
    mac: "02:00:00:00:00:15",
  }));
  await waitFor(() => expect(addClient).toHaveBeenCalledWith(expect.objectContaining({
    master: "auto-serviced-3",
    snapshot: "auto-serviced-3@serviced-3",
  })));
});

it("leaves an already covered image assignment untouched", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  useAppStore.setState(windowsServicingConfigured);
  prepareWindowsAssignment.mockResolvedValue({
    master: "auto-serviced-1",
    snapshot: "auto-serviced-1@serviced-1",
    prepared: false,
    reused: false,
    already_covered: true,
  });
  const client = {
    id: "pc014", name: "PC014", mac: "02:00:00:00:00:14", ip: "192.0.2.14",
    master: "auto-serviced-1", snapshot: "auto-serviced-1@serviced-1", keep_writeback: false,
  };
  render(<ClientFormModal client={client} masters={[{ name: "auto-serviced-1", os_type: "windows", snapshots: [{ name: "auto-serviced-1@serviced-1" }] }]} isOpen onClose={() => {}} refresh={() => {}} />);

  fireEvent.change(screen.getByLabelText("IP Address"), { target: { value: "192.0.2.97" } });
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("pc014", { ip: "192.0.2.97" }));
  expect(confirm).not.toHaveBeenCalled();
});

const deletableClient = { id: "writeback-1", name: "PC010", mac: "00:11:22:33:44:70", ip: "192.168.1.110", master: "windows", snapshot: "windows@ready", writeback: "diskless/clients/PC010/writeback", status: "Offline" };

it("confirms Delete Writeback and leaves storage alone when cancelled", async () => {
  confirm.mockResolvedValueOnce(false);
  getClientNvmeOfStatus.mockResolvedValue(null);
  render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  openTab("Storage");
  fireEvent.click(await screen.findByRole("button", { name: "Delete Writeback" }));
  expect(confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: "Delete Writeback",
    description: expect.stringMatching(/boot and game clones.*next PXE boot/),
    confirmVariant: "destructive",
  }));
  expect(deleteClientWriteback).not.toHaveBeenCalled();
});

it("deletes writeback, reports success, and refreshes clients", async () => {
  confirm.mockResolvedValueOnce(true);
  deleteClientWriteback.mockResolvedValueOnce({ message: "Deleted" });
  getClientNvmeOfStatus.mockResolvedValue(null);
  const refresh = vi.fn();
  render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={refresh} />);
  openTab("Storage");
  fireEvent.click(await screen.findByRole("button", { name: "Delete Writeback" }));
  await screen.findByRole("button", { name: "Delete Writeback" });
  expect(screen.getByRole("button", { name: "Delete Writeback" })).toBeInTheDocument();
  expect(deleteClientWriteback).toHaveBeenCalledWith("writeback-1");
  expect(refresh).toHaveBeenCalledOnce();
});

it("shows a server error without refreshing after deletion fails", async () => {
  const failure = new Error("Client is online");
  confirm.mockResolvedValueOnce(true);
  deleteClientWriteback.mockRejectedValueOnce(failure);
  getClientNvmeOfStatus.mockResolvedValue(null);
  const refresh = vi.fn();
  render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={refresh} />);
  openTab("Storage");
  fireEvent.click(await screen.findByRole("button", { name: "Delete Writeback" }));
  await screen.findByRole("button", { name: "Delete Writeback" });
  expect(refresh).not.toHaveBeenCalled();
  expect(toast.error).toHaveBeenCalledWith("Client Management", failure);
});

it("keeps the dialog open when Escape is pressed during deletion", async () => {
  let finishDeletion;
  confirm.mockResolvedValueOnce(true);
  deleteClientWriteback.mockReturnValueOnce(new Promise((resolve) => { finishDeletion = resolve; }));
  getClientNvmeOfStatus.mockResolvedValue(null);
  const onClose = vi.fn();
  render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={onClose} refresh={() => {}} />);
  openTab("Storage");
  fireEvent.click(await screen.findByRole("button", { name: "Delete Writeback" }));
  await vi.waitFor(() => expect(deleteClientWriteback).toHaveBeenCalledWith("writeback-1"));

  fireEvent.keyDown(document, { key: "Escape" });
  expect(screen.getByRole("dialog")).toBeInTheDocument();
  expect(onClose).not.toHaveBeenCalled();
  fireEvent.click(document.querySelector('[data-slot="dialog-overlay"]'));
  expect(screen.getByRole("dialog")).toBeInTheDocument();
  expect(onClose).not.toHaveBeenCalled();

  await act(async () => finishDeletion({ message: "Deleted" }));
});

it("limits Delete Writeback to admins and configured offline clients", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  const { rerender } = render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  openTab("Storage");
  expect(await screen.findByRole("button", { name: "Delete Writeback" })).toBeEnabled();
  rerender(<ClientFormModal client={{ ...deletableClient, status: "Online" }} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  openTab("Storage");
  expect(screen.getByRole("button", { name: "Delete Writeback" })).toBeDisabled();
  useAuth.mockReturnValue({ user: { role: "user" } });
  rerender(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  expect(screen.queryByRole("button", { name: "Delete Writeback" })).not.toBeInTheDocument();
  useAuth.mockReturnValue({ user: { role: "admin" } });
  rerender(<ClientFormModal client={{ ...deletableClient, writeback: null }} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  expect(screen.queryByRole("button", { name: "Delete Writeback" })).not.toBeInTheDocument();
  rerender(<ClientFormModal client={null} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  expect(screen.queryByRole("button", { name: "Delete Writeback" })).not.toBeInTheDocument();
});

it("labels the CHAP secret controls and reports the reveal state", async () => {
  useAppStore.setState({
    appConfig: { settings: { client_features: { enable_chap_authentication: true } } },
  });
  getClientNvmeOfStatus.mockResolvedValue(null);
  rotateChapSecret.mockResolvedValue({ username: "rotated-user", password: "rotated-secret" });
  const client = { id: "seven", name: "PC007", mac: "00:11:22:33:44:71", ip: "192.168.1.107", master: "windows" };
  await act(async () => {
    render(<ClientFormModal client={client} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  });
  openTab("Advanced");
  fireEvent.click(screen.getByRole("button", { name: "Rotate secret" }));
  const reveal = await screen.findByRole("button", { name: "Show secret" });
  expect(reveal).toHaveAttribute("aria-pressed", "true");
  fireEvent.click(reveal);
  expect(reveal).toHaveAttribute("aria-pressed", "false");
  expect(screen.queryByText("rotated-secret")).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Copy secret" })).toBeInTheDocument();
});

it("keeps Delete Writeback in a separate danger zone and explains why it is disabled", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  render(<ClientFormModal client={{ ...deletableClient, status: "Online" }} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  openTab("Storage");
  const button = await screen.findByRole("button", { name: "Delete Writeback" });
  const dangerZone = screen.getByRole("region", { name: "Danger zone" });
  expect(dangerZone).toContainElement(button);
  expect(dangerZone).not.toContainElement(screen.getByRole("button", { name: "Save" }));
  expect(button).toBeDisabled();
  expect(button).toHaveAccessibleDescription("Take the client offline before deleting its writeback.");
});

it("groups the fields into tabs and keeps edits when switching", async () => {
  getClientNvmeOfStatus.mockResolvedValue(null);
  updateClient.mockResolvedValue({});
  render(<ClientFormModal client={deletableClient} masters={[]} isOpen onClose={() => {}} refresh={() => {}} />);
  expect(screen.getAllByRole("tab").map((tab) => tab.textContent)).toEqual([
    "General", "Boot", "Storage", "Advanced", "System", "Hardware", "Diagnostics",
  ]);
  fireEvent.change(screen.getByRole("textbox", { name: "Client Name" }), { target: { value: "PC099" } });

  openTab("Boot");
  expect(screen.queryByRole("textbox", { name: "Client Name" })).not.toBeInTheDocument();
  expect(screen.getByRole("combobox", { name: "Select Image" })).toBeVisible();
  openTab("Hardware");
  expect(await screen.findByText(/No hardware details yet/)).toBeVisible();
  openTab("Diagnostics");
  expect(screen.getByTestId("boot-diagnostics")).toBeVisible();
  openTab("Storage");
  fireEvent.click(screen.getByRole("checkbox", { name: /keep writeback/i }));
  openTab("General");
  expect(screen.getByRole("textbox", { name: "Client Name" })).toHaveValue("PC099");

  const save = screen.getByRole("button", { name: "Save" });
  await waitFor(() => expect(save).toBeEnabled());
  fireEvent.click(save);
  await waitFor(() => expect(updateClient).toHaveBeenCalledWith("writeback-1", {
    name: "PC099", keep_writeback: true,
  }));
});

it("marks the tabs that still need input for a new client", async () => {
  render(<ClientFormModal client={null} masters={[{ name: "linux", os_type: "linux", snapshots: [] }]} isOpen onClose={() => {}} refresh={() => {}} />);
  const needsAttention = () => screen.getAllByRole("tab")
    .filter((tab) => tab.textContent.includes("needs attention"))
    .map((tab) => tab.textContent.replace("(needs attention)", ""));
  expect(needsAttention()).toEqual(["General", "Boot"]);
  // The machine's own pages need a saved client.
  expect(screen.getAllByRole("tab")).toHaveLength(4);

  fireEvent.change(screen.getByLabelText("Client Name"), { target: { value: "PC030" } });
  fireEvent.change(screen.getByLabelText("MAC Address"), { target: { value: "02:00:00:00:00:30" } });
  fireEvent.change(screen.getByLabelText("IP Address"), { target: { value: "192.0.2.30" } });
  await waitFor(() => expect(needsAttention()).toEqual(["Boot"]));
  expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();

  openTab("Boot");
  fireEvent.change(screen.getByLabelText("Select Image"), { target: { value: "linux" } });
  await waitFor(() => expect(needsAttention()).toEqual([]));
  await waitFor(() => expect(screen.getByRole("button", { name: "Save" })).toBeEnabled());
  openTab("Advanced");
  expect(screen.getByText(/No advanced settings apply/)).toBeVisible();
});
