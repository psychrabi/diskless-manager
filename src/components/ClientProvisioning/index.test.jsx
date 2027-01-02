import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";

const { api, store, toast, confirm } = vi.hoisted(() => ({
  api: {
    list: vi.fn(),
    start: vi.fn(),
    preview: vi.fn(),
    cancel: vi.fn(),
    retry: vi.fn(),
    closeRecovery: vi.fn(),
    clear: vi.fn(),
    identity: vi.fn(),
    capture: vi.fn(),
    apply: vi.fn(),
    remove: vi.fn(),
    inventory: vi.fn(),
    serverBuild: vi.fn(),
    startServerBuild: vi.fn(),
    editions: vi.fn(),
    cards: vi.fn(),
  },
  store: { clients: [] },
  toast: { success: vi.fn(), error: vi.fn() },
  confirm: vi.fn(),
}));

vi.mock("@/api/modules/clientProvisioning", () => ({
  listInstallations: api.list,
  startInstallation: api.start,
  previewInstallation: api.preview,
  cancelInstallation: api.cancel,
  retryInstallation: api.retry,
  closeInstallationRecovery: api.closeRecovery,
  clearInstallations: api.clear,
  getHardwareIdentity: api.identity,
  captureHardwareIdentity: api.capture,
  applyHardwareIdentity: api.apply,
  removeHardwareIdentity: api.remove,
  requestHardwareInventory: api.inventory,
  getServerBuild: api.serverBuild,
  startServerBuild: api.startServerBuild,
}));
vi.mock("@/api/modules/networkCards", () => ({ listNetworkCards: api.cards }));
vi.mock("@/api/modules/images", () => ({ getStorageOrderedSnapshots: vi.fn().mockResolvedValue([{ name: "previous" }, { name: "gold" }]), listMasters: vi.fn().mockResolvedValue([
  { id: "source-other", name: "pool/other-windows", os_type: "windows", status: "ready", snapshots: [{ name: "gold" }, { name: "wrong-db-order" }] },
  { id: "not-ready", name: "pool/draft", os_type: "windows", status: "draft", snapshots: [] },
  { id: "linux", name: "pool/linux", os_type: "linux", status: "ready", snapshots: [] },
]) }));
vi.mock("@/api/modules/installerMedia", () => ({ listWindowsEditions: api.editions, listInstallerMedia: vi.fn().mockResolvedValue([{ id: "media-1", display_name: "Ubuntu ISO", media_type: "linux_iso", validation_state: "valid" }, { id: "media-win", display_name: "Windows ISO", media_type: "windows_iso", validation_state: "valid" }]) }));
// A stable fetchClients identity keeps the mount effect from re-running each render.
vi.mock("@/store/useAppStore", () => {
  const fetchClients = vi.fn().mockResolvedValue([]);
  return { useAppStore: (selector) => selector({ clients: store.clients, fetchClients }) };
});
vi.mock("@/store/useToastStore", () => {
  const useToastStore = () => toast;
  useToastStore.getState = () => toast;
  return { useToastStore };
});
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => confirm }));

import ClientProvisioning from "./index";

const client = {
  id: "client-1",
  name: "PC001",
  ip: "192.0.2.10",
  mac: "02:00:00:00:00:01",
  master: "pool/windows",
  pxe_mode: "uefi",
  status: "Offline",
  installer_media_id: "media-1",
};
const passwordHash = `$6$salt$${"a".repeat(86)}`;

function installation(state, progress = 40, overrides = {}) {
  return {
    session: {
      id: `session-${state}`,
      recipe: "interactive",
      state,
      progress,
      error: null,
      closed_at: null,
      cleanup_state: "pending",
      assignment_state: "not_requested",
      ...overrides,
    },
    events: [],
    actions: state === "installing" ? ["cancel"] : state === "cancelled" ? ["close"] : [],
  };
}

function renderPage() {
  return render(
    <MemoryRouter>
      <ClientProvisioning />
    </MemoryRouter>,
  );
}

async function selectClient(user) {
  await user.selectOptions(screen.getByLabelText("Client"), client.id);
  return screen.findByText(/Assigned image: pool\/windows/);
}

beforeEach(() => {
  vi.clearAllMocks();
  store.clients = [client];
  confirm.mockResolvedValue(true);
  api.list.mockResolvedValue([]);
  api.serverBuild.mockResolvedValue({ unavailable: null, client_id: null });
  api.editions.mockResolvedValue([{ index: 1, name: "Windows 11 Home" }, { index: 6, name: "Windows 11 Pro" }]);
  api.cards.mockResolvedValue([]);
  api.identity.mockResolvedValue({ profile: null, cache: null });
    api.start.mockResolvedValue({ id: "session-ready", state: "waiting", progress: 0 });
  api.preview.mockResolvedValue({ files: { "user-data": "hostname: preview-pc\n", "meta-data": "instance-id: preview\n" } });
  api.cancel.mockResolvedValue({ status: "cancelled" });
  api.closeRecovery.mockResolvedValue({ status: "completed" });
  api.clear.mockResolvedValue({ cleared: 1 });
});

afterEach(() => vi.restoreAllMocks());

describe("Building on this server", () => {
  const option = /This server \(temporary virtual machine\)/;

  it("installs Windows without choosing a client, then follows the build", async () => {
    const user = userEvent.setup();
    api.startServerBuild.mockResolvedValue({ client_id: "vm-1" });
    api.list.mockResolvedValue([installation("installing", 35, { recipe: "windows", kind: "factory", image_name: "win11-lab" })]);
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), screen.getByRole("option", { name: option }));
    expect(within(screen.getByLabelText("Installation method")).getAllByRole("option")).toHaveLength(2);
    expect(screen.queryByRole("option", { name: /Ubuntu ISO/ })).not.toBeInTheDocument();
    expect(screen.queryByText("Hardware identity")).not.toBeInTheDocument();
    const create = screen.getByRole("button", { name: "Create verified image" });
    await user.selectOptions(screen.getByLabelText("Installer media"), await screen.findByRole("option", { name: /Windows ISO/ }));
    await user.type(screen.getByLabelText("Published image name"), "win11-lab");
    expect(create).toBeDisabled();
    await user.type(screen.getByLabelText("Size in GiB"), "64");
    const editions = await screen.findByRole("option", { name: "Windows 11 Pro" });
    await user.selectOptions(screen.getByLabelText("Windows edition"), editions);
    await user.click(create);
    expect(api.editions).toHaveBeenCalledWith("media-win");
    expect(api.startServerBuild).toHaveBeenCalledWith({ media_id: "media-win", image_name: "win11-lab", size_gb: 64, windows_image_index: 6 });
    expect(api.start).not.toHaveBeenCalled();
    expect(await screen.findByText(/Windows installation: installing · 35%/)).toBeInTheDocument();
    expect(api.list).toHaveBeenCalledWith("vm-1");
    expect(screen.queryByLabelText("Published image name")).not.toBeInTheDocument();
  });

  it("adds saved network cards to an existing image without a client", async () => {
    const user = userEvent.setup();
    api.cards.mockResolvedValue([{ id: 7, name: "Realtek 2.5GbE", instance_id: "PCI\\VEN_10EC&DEV_8125\\01" }]);
    api.startServerBuild.mockResolvedValue({ client_id: "vm-1" });
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), screen.getByRole("option", { name: option }));
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_adapt");
    await user.selectOptions(screen.getByLabelText("Installer media"), await screen.findByRole("option", { name: /Windows ISO/ }));
    await user.selectOptions(screen.getByLabelText("Source Windows image"), "source-other");
    await waitFor(() => expect(screen.getByLabelText("Source snapshot")).toHaveValue("gold"));
    await user.type(screen.getByLabelText("New snapshot name"), "more-cards");
    const create = screen.getByRole("button", { name: "Create verified image" });
    expect(create).toBeDisabled();
    await user.click(screen.getByRole("checkbox", { name: /Realtek 2.5GbE/ }));
    await user.click(create);
    expect(api.startServerBuild).toHaveBeenCalledWith({
      media_id: "media-win", source_image_id: "source-other", source_snapshot: "gold",
      publish_snapshot: "more-cards", saved_network_cards: [7],
    });
  });

  it("installs the first edition when the ISO cannot be read", async () => {
    const user = userEvent.setup();
    api.editions.mockRejectedValue(new Error("unreadable"));
    api.startServerBuild.mockResolvedValue({ client_id: "vm-1" });
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), screen.getByRole("option", { name: option }));
    await user.selectOptions(screen.getByLabelText("Installer media"), await screen.findByRole("option", { name: /Windows ISO/ }));
    await user.type(screen.getByLabelText("Published image name"), "win11-lab");
    await user.type(screen.getByLabelText("Size in GiB"), "64");
    expect(await screen.findByText(/could not be read, so the first one is installed/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Create verified image" }));
    expect(api.startServerBuild).toHaveBeenCalledWith({ media_id: "media-win", image_name: "win11-lab", size_gb: 64 });
  });

  it("explains why this server cannot build", async () => {
    const user = userEvent.setup();
    api.serverBuild.mockResolvedValue({ unavailable: "eno1 is not a network bridge", client_id: null });
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), screen.getByRole("option", { name: option }));
    expect(await screen.findByRole("alert")).toHaveTextContent("eno1 is not a network bridge");
    expect(screen.getByRole("button", { name: "Create verified image" })).toBeDisabled();
  });

  it("reopens a build that is already running", async () => {
    const user = userEvent.setup();
    api.serverBuild.mockResolvedValue({ unavailable: null, client_id: "vm-1" });
    api.list.mockResolvedValue([installation("verifying", 90, { recipe: "windows", kind: "factory" })]);
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), await screen.findByRole("option", { name: /Building/ }));
    expect(await screen.findByText(/Windows installation: verifying/)).toBeInTheDocument();
    expect(screen.queryByText(/Power on/)).not.toBeInTheDocument();
  });
});

describe("Windows first-run answers", () => {
  const question = "Answer the Windows first-run questions";
  const profile = {
    username: "lab", password: "synthetic secret", locale: "en-US", input_locale: "en-US",
    timezone: "UTC", autologon: false, administrator: true,
  };
  async function fillProfile(user) {
    await user.click(screen.getByLabelText(question));
    await user.type(screen.getByLabelText("Local account name"), profile.username);
    await user.type(screen.getByLabelText("Account password"), profile.password);
    await user.type(screen.getByLabelText("Windows time zone"), profile.timezone);
    await user.click(screen.getByLabelText("Make this account an administrator"));
  }
  async function prepareWindows(user) {
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows");
    await user.selectOptions(screen.getByLabelText("Installer media"), await screen.findByRole("option", { name: /Windows ISO/ }));
    await user.type(screen.getByLabelText("Published image name"), "win11");
    await user.type(screen.getByLabelText("Size in GiB"), "64");
    await screen.findByRole("option", { name: "Windows 11 Pro" });
  }

  it.each([["accepted", true], ["refused", false]])("sends the answers once and drops the password when %s", async (_, accepted) => {
    const user = userEvent.setup();
    if (!accepted) api.start.mockRejectedValue(new Error("client is online"));
    renderPage();
    await selectClient(user);
    await prepareWindows(user);
    const create = screen.getByRole("button", { name: "Create verified image" });
    expect(create).toBeEnabled();
    await user.click(screen.getByLabelText(question));
    expect(create).toBeDisabled();
    await user.click(screen.getByLabelText(question));
    expect(screen.getByText("Experimental")).toBeInTheDocument();
    expect(screen.getByText(/not been tested on a real Windows installation/)).toBeInTheDocument();
    expect(screen.queryByText(/shares one completed first boot/)).not.toBeInTheDocument();
    await fillProfile(user);
    expect(screen.getByText(/Every PC that uses this image shares one completed first boot/)).toBeInTheDocument();
    expect(screen.getByLabelText("Sign in automatically")).not.toBeChecked();
    expect(screen.getByText(/page file and free space are not checked.*even without automatic sign-in/)).toBeInTheDocument();
    await user.click(create);
    expect(api.start).toHaveBeenCalledWith(client.id, expect.objectContaining({ recipe: "windows", windows_profile: profile }));
    await waitFor(() => expect(screen.getByLabelText("Account password")).toHaveValue(""));
    expect(screen.getByLabelText("Local account name")).toHaveValue("lab");
    expect(create).toBeDisabled();
  });

  it("offers the answers only for a new Windows installation and forgets them on a change", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await prepareWindows(user);
    await fillProfile(user);
    for (const method of ["windows_adapt", "windows_capture", "windows_raw_capture", "windows_super", "ubuntu", "interactive"]) {
      await user.selectOptions(screen.getByLabelText("Installation method"), method);
      expect(screen.queryByLabelText(question)).not.toBeInTheDocument();
    }
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows");
    expect(screen.getByLabelText(question)).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "Create verified image" }));
    expect(api.start.mock.calls[0][1]).not.toHaveProperty("windows_profile");
  });

  it("previews the answer file without sending the password", async () => {
    const user = userEvent.setup();
    api.preview.mockResolvedValue({ files: { "unattend.xml": "<Value>[password hidden]</Value>" } });
    renderPage();
    await selectClient(user);
    await prepareWindows(user);
    await fillProfile(user);
    await user.click(screen.getByRole("button", { name: "Preview answer file" }));
    expect(await screen.findByText("<Value>[password hidden]</Value>")).toBeInTheDocument();
    expect(JSON.stringify(api.preview.mock.calls)).not.toContain(profile.password);
    expect(screen.getByLabelText("Account password")).toHaveValue(profile.password);
  });

  it("sends the answers with a build on this server", async () => {
    const user = userEvent.setup();
    api.startServerBuild.mockResolvedValue({ client_id: "vm-1" });
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), screen.getByRole("option", { name: /This server/ }));
    await prepareWindows(user);
    await fillProfile(user);
    await user.click(screen.getByRole("button", { name: "Create verified image" }));
    expect(api.startServerBuild).toHaveBeenCalledWith(expect.objectContaining({ image_name: "win11", windows_profile: profile }));
  });
});

describe("Client provisioning page", () => {
  it("starts a raw capture for a specific whole disk using Ubuntu live media", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_raw_capture");
    await user.selectOptions(screen.getByLabelText("Ubuntu Server 24.04 live ISO"), "media-1");
    await user.type(screen.getByLabelText("Published image name"), "whole-windows");
    await user.type(screen.getByLabelText("Size in GiB"), "256");
    const prepare = screen.getByRole("button", { name: "Prepare PXE capture" });
    expect(prepare).toBeDisabled();
    await user.type(screen.getByLabelText("Source disk ID"), "nvme-eui.0025380000000000");
    await user.click(prepare);
    expect(api.start).toHaveBeenCalledWith(client.id, {
      recipe: "windows", media_id: "media-1", raw_capture_source: "nvme-eui.0025380000000000",
      image_name: "whole-windows", size_gb: 256, assign_on_ready: false, confirm_erase: true,
    });
  });

  it("offers saved network cards for Windows only and sends the chosen ones", async () => {
    const user = userEvent.setup();
    api.cards.mockResolvedValue([{ id: 7, name: "Realtek 2.5GbE", instance_id: "PCI\\A\\1" }, { id: 8, name: "Intel I225", instance_id: "PCI\\B\\1" }]);
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows");
    await user.click(await screen.findByRole("checkbox", { name: /Intel I225/ }));
    await user.selectOptions(screen.getByLabelText("Installation method"), "ubuntu");
    expect(screen.queryByText("Add saved network cards")).not.toBeInTheDocument();
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows");
    await user.selectOptions(screen.getByLabelText("Installer media"), await screen.findByRole("option", { name: /Windows ISO/ }));
    await user.type(screen.getByLabelText("Published image name"), "win11");
    await screen.findByRole("option", { name: "Windows 11 Pro" });
    await user.click(screen.getByRole("button", { name: "Create verified image" }));
    expect(api.start).toHaveBeenCalledWith(client.id, expect.objectContaining({ recipe: "windows", saved_network_cards: [8] }));
  });

  it("requests a sparse NTFS copy only when the administrator opts in", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_raw_capture");
    await user.selectOptions(screen.getByLabelText("Ubuntu Server 24.04 live ISO"), "media-1");
    await user.type(screen.getByLabelText("Published image name"), "whole-windows");
    await user.type(screen.getByLabelText("Source disk ID"), "nvme-eui.0025380000000000");
    await user.type(screen.getByLabelText("Size in GiB"), "256");
    await user.click(screen.getByLabelText("Skip unused NTFS clusters"));
    await user.click(screen.getByRole("button", { name: "Prepare PXE capture" }));
    expect(api.start).toHaveBeenCalledWith(client.id, expect.objectContaining({ raw_capture_sparse: true }));
  });

  it("starts a Windows capture with an explicit draft size and no installer media", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_capture");
    expect(screen.queryByLabelText("Installer media")).not.toBeInTheDocument();
    const prepare = screen.getByRole("button", { name: "Prepare PXE capture" });
    expect(prepare).toBeDisabled();
    await user.type(screen.getByLabelText("Published image name"), "windows-reference");
    await user.type(screen.getByLabelText("Size in GiB"), "80");
    await user.click(prepare);
    expect(api.start).toHaveBeenCalledWith(client.id, {
      recipe: "windows", capture_windows: true, image_name: "windows-reference",
      size_gb: 80, assign_on_ready: false, confirm_erase: true,
    });
  });

  it("requires a valid draft size for interactive installation on an unassigned client", async () => {
    store.clients = [{ ...client, master: "pending" }];
    const user = userEvent.setup();
    renderPage();
    await user.selectOptions(screen.getByLabelText("Client"), client.id);
    await user.selectOptions(screen.getByLabelText("Installer media"), "media-1");
    const prepare = screen.getByRole("button", { name: /Start|Prepare/ });
    expect(prepare).toBeDisabled();
    const size = screen.getByLabelText("Size in GiB");
    await user.type(size, "7");
    expect(prepare).toBeDisabled();
    await user.clear(size);
    await user.type(size, "8");
    expect(prepare).toBeEnabled();
  });

  it("drops a hidden draft-size override when switching to interactive boot", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installer media"), "media-1");
    const method = screen.getByLabelText("Installation method");
    await user.selectOptions(method, "windows");
    await user.type(screen.getByLabelText("Size in GiB"), "7");
    await user.selectOptions(method, "interactive");
    expect(screen.queryByLabelText("Size in GiB")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Start manual boot" }));
    expect(api.start).toHaveBeenCalledWith(client.id, {
      recipe: "interactive", media_id: "media-1", assign_on_ready: false, confirm_erase: true,
    });
  });

  it("adapts only the newest source snapshot, without using the assignment or size", async () => {
    const user = userEvent.setup();
    store.clients = [client, { ...client, id: "client-regression", name: "Existing NIC PC" }];
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installer media"), "media-1");
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows");
    await user.type(screen.getByLabelText("Size in GiB"), "80");
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_adapt");
    const prepare = screen.getByRole("button", { name: "Create verified image" });
    expect(prepare).toBeDisabled();
    expect(screen.getByLabelText("Size in GiB")).toBeDisabled();
    expect(screen.getByLabelText("Size in GiB")).toHaveValue(null);
    const source = screen.getByLabelText("Source Windows image");
    expect(within(source).queryByText("pool/draft")).not.toBeInTheDocument();
    expect(within(source).queryByText("pool/linux")).not.toBeInTheDocument();
    await user.selectOptions(source, "source-other");
    expect(screen.getByLabelText("Source snapshot")).toHaveValue("gold");
    expect(within(screen.getByLabelText("Source snapshot")).queryByText("previous")).not.toBeInTheDocument();
    expect(screen.getByText(/Only the newest snapshot can be adapted/)).toBeInTheDocument();
    expect(prepare).toBeDisabled();
    await user.type(screen.getByLabelText("New snapshot name"), "windows-adapted");
    expect(prepare).toBeEnabled();
    confirm.mockResolvedValueOnce(false);
    await user.click(prepare);
    expect(api.start).not.toHaveBeenCalled();
    await user.click(prepare);
    await waitFor(() => expect(api.start).toHaveBeenCalledWith("client-1", {
      recipe: "windows", media_id: "media-1", source_image_id: "source-other", source_snapshot: "gold",
      publish_snapshot: "windows-adapted", assign_on_ready: false, confirm_erase: true,
    }));
    expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ description: expect.stringMatching(/private copy.*After all selected clients verify a normal boot.*added to the source image.*explicitly opt in/) }));
    await user.click(screen.getByLabelText("Assign to this client after verification"));
    await user.click(prepare);
    await waitFor(() => expect(api.start).toHaveBeenLastCalledWith("client-1", expect.objectContaining({ assign_on_ready: true })));
    await user.click(screen.getByLabelText("Existing NIC PC"));
    expect(screen.getByLabelText("Assign to this client after verification")).toBeDisabled();
    await user.click(prepare);
    await waitFor(() => expect(api.start).toHaveBeenLastCalledWith("client-1", expect.objectContaining({
      regression_clients: ["client-regression"],
      assign_on_ready: false,
    })));
    await user.selectOptions(source, "");
    expect(screen.getByLabelText("Source snapshot")).toHaveValue("");
    expect(prepare).toBeDisabled();
  });

  it("hands the existing Super working disk to WinPE with a regression client", async () => {
    const user = userEvent.setup();
    store.clients = [client, { ...client, id: "super-owner", name: "Maintenance PC", mode: "super" }];
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installer media"), "media-1");
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_super");
    await user.selectOptions(screen.getByLabelText("Maintenance client"), "super-owner");
    await user.click(screen.getByRole("checkbox", { name: "Maintenance PC" }));
    await user.click(screen.getByRole("checkbox", { name: "Install Diskless Client tools on the working disk" }));
    await user.click(screen.getByRole("button", { name: "Prepare Super update" }));
    expect(api.start).toHaveBeenCalledWith(client.id, {
      recipe: "windows", media_id: "media-1", super_client_id: "super-owner",
      regression_clients: ["super-owner"], super_client_tools: true, assign_on_ready: false, confirm_erase: true,
    });
  });

  it("starts direct Super verification without selecting installer media", async () => {
    const user = userEvent.setup();
    store.clients = [client, { ...client, id: "super-owner", name: "Maintenance PC", mode: "super" }];
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installation method"), "windows_super_verify");
    expect(screen.queryByLabelText("Installer media")).not.toBeInTheDocument();
    await user.selectOptions(screen.getByLabelText("Maintenance client"), "super-owner");
    await user.click(screen.getByRole("button", { name: "Start verification" }));
    expect(api.start).toHaveBeenCalledWith(client.id, {
      recipe: "windows", media_id: "", super_client_id: "super-owner",
      super_verify_only: true, assign_on_ready: false, confirm_erase: true,
    });
  });

  it("prepares an unattended installation only after confirmed credentials", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);

    const method = screen.getByLabelText("Installation method");
    const media = screen.getByLabelText("Installer media");
    await user.selectOptions(media, "media-1");
    await user.selectOptions(method, "ubuntu");
    const prepare = screen.getByRole("button", { name: "Create verified image" });

    // Unattended Linux needs an explicit username and a password hash.
    await user.type(screen.getByLabelText("Published image name"), "ubuntu-workstations");
    expect(prepare).toBeDisabled();
    await user.type(screen.getByLabelText("Linux username"), "operator");
    const passwordInput = screen.getByLabelText("SHA-512 password hash");
    await user.click(passwordInput);
    await user.paste(passwordHash);
    expect(prepare).toBeEnabled();

    // Declining the erase confirmation sends nothing.
    confirm.mockResolvedValueOnce(false);
    await user.click(prepare);
    expect(api.start).not.toHaveBeenCalled();

    await user.click(prepare);
    await waitFor(() =>
      expect(api.start).toHaveBeenCalledWith("client-1", {
        recipe: "ubuntu",
        media_id: "media-1",
        image_name: "ubuntu-workstations",
        size_gb: undefined,
        assign_on_ready: false,
        confirm_erase: true,
        username: "operator",
        password_hash: passwordHash,
      }),
    );
    expect(confirm).toHaveBeenCalledWith(
      expect.objectContaining({
        title: "Prepare client installation",
        confirmVariant: "destructive",
      }),
    );
    await waitFor(() =>
      expect(toast.success).toHaveBeenCalledWith(
        "Client provisioning",
        "Installation prepared. Boot the selected client to continue.",
      ),
    );
  });

  it("previews and sends a bounded Linux installer profile", async () => {
    const user = userEvent.setup();
    renderPage();
    await selectClient(user);
    await user.selectOptions(screen.getByLabelText("Installer media"), "media-1");
    await user.selectOptions(screen.getByLabelText("Installation method"), "ubuntu");
    await user.type(screen.getByLabelText("Published image name"), "ubuntu-profile");
    await user.type(screen.getByLabelText("Linux username"), "operator");
    const passwordInput = screen.getByLabelText("SHA-512 password hash");
    await user.click(passwordInput);
    await user.paste(passwordHash);
    await user.click(screen.getByText("Installer profile (optional)"));
    await user.type(screen.getByLabelText("Hostname"), "preview-pc");
    await user.type(screen.getByLabelText("Extra packages"), "htop, git");
    await user.type(screen.getByLabelText("Post-install commands (one per line)"), "systemctl enable --now sshd");
    await user.click(screen.getByRole("button", { name: "Preview generated files" }));
    await waitFor(() =>
      expect(api.preview).toHaveBeenCalledWith("client-1", expect.objectContaining({
        recipe: "ubuntu",
        profile: { hostname: "preview-pc", packages: ["htop", "git"], post_install_commands: ["systemctl enable --now sshd"] },
      })),
    );
    expect(await screen.findByText("user-data")).toBeInTheDocument();
    expect(screen.getByText(/hostname: preview-pc/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Create verified image" }));
    await waitFor(() =>
      expect(api.start).toHaveBeenCalledWith("client-1", expect.objectContaining({
        profile: { hostname: "preview-pc", packages: ["htop", "git"], post_install_commands: ["systemctl enable --now sshd"] },
      })),
    );
  });

  it("cancels a running session and leaves recovery to a separate confirmation", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([installation("installing")]);
    renderPage();
    await selectClient(user);

    const cancel = await screen.findByRole("button", { name: "Cancel session" });
    expect(screen.getByText(/Interactive ISO boot: installing · 40%/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Clear recovery" })).not.toBeInTheDocument();

    await user.click(cancel);
    await waitFor(() => expect(api.cancel).toHaveBeenCalledWith("session-installing"));
    expect(api.closeRecovery).not.toHaveBeenCalled();
    expect(confirm).toHaveBeenCalledWith(
      expect.objectContaining({
        title: "Cancel installation session",
        confirmVariant: "destructive",
      }),
    );
    await waitFor(() =>
      expect(toast.success).toHaveBeenCalledWith(
        "Client provisioning",
        "New installer requests stopped. Shut down the client before clearing recovery.",
      ),
    );
  });

  it("discards a status response that started before an action refresh", async () => {
    const user = userEvent.setup();
    const older = Promise.withResolvers();
    api.list
      .mockResolvedValueOnce([installation("installing")])
      .mockReturnValueOnce(older.promise)
      .mockResolvedValue([installation("cancelled")]);
    renderPage();
    await selectClient(user);
    const cancel = await screen.findByRole("button", { name: "Cancel session" });
    await waitFor(() => expect(api.list).toHaveBeenCalledTimes(2));
    await user.click(cancel);
    await screen.findByRole("button", { name: "Clear recovery" });

    await act(async () => { older.resolve([installation("installing")]); });

    expect(screen.getByRole("button", { name: "Clear recovery" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Cancel session" })).not.toBeInTheDocument();
  });

  it("clears recovery for a stopped session without offering cancel", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([installation("cancelled", 30)]);
    renderPage();
    await selectClient(user);

    const clear = await screen.findByRole("button", { name: "Clear recovery" });
    expect(screen.queryByRole("button", { name: "Cancel session" })).not.toBeInTheDocument();

    await user.click(clear);
    await waitFor(() => expect(api.closeRecovery).toHaveBeenCalledWith("session-cancelled"));
    expect(api.cancel).not.toHaveBeenCalled();
    expect(confirm).toHaveBeenCalledWith(
      expect.objectContaining({ title: "Close installation recovery" }),
    );
    await waitFor(() =>
      expect(toast.success).toHaveBeenCalledWith("Client provisioning", "Installation recovery closed."),
    );
  });

  it("does not show a verified first boot as published before it has shut down", async () => {
    const user = userEvent.setup();
    const message = "PC001 finished the first Windows boot. Its disk becomes the image once it has shut down; do not power it on again.";
    api.list.mockResolvedValue([{
      session: {
        id: "session-first-boot", kind: "factory", recipe: "windows", state: "saving", first_boot_state: "shutting_down",
        progress: 95, attempt: 1, image_name: "pool/windows-new", cleanup_state: "pending", assignment_state: "not_requested", error: null,
      },
      events: [{ sequence: 1, state: "saving", actor: "verification", message }],
      actions: ["retry"],
    }]);
    renderPage();
    await selectClient(user);
    const article = await screen.findByRole("article");
    expect(within(article).getByText("5. Verify")).toHaveAttribute("aria-current", "step");
    expect(within(article).getByText(message)).toBeInTheDocument();
    expect(within(article).queryByText(/Published image/)).not.toBeInTheDocument();
  });

  it("drops the message of an earlier check once a retry has started", async () => {
    const user = userEvent.setup();
    const old = "PC001 finished the first Windows boot; do not power it on again.";
    const retried = installation("saving", 88, { kind: "factory", attempt: 2 });
    retried.events = [
      { sequence: 3, state: "saving", actor: "admin", message: "Administrator started a new verification attempt" },
      { sequence: 2, state: "verification_failed", actor: "server", message: "refused" },
      { sequence: 1, state: "saving", actor: "verification", message: old },
    ];
    api.list.mockResolvedValue([retried]);
    renderPage();
    await selectClient(user);

    const article = await screen.findByRole("article");
    expect(within(article).getByText(/Preparing the verification disk. Do not power on PC001 yet./)).toBeInTheDocument();
    expect(within(article).queryByText(old)).not.toBeInTheDocument();
  });

  it("shows the factory phase and prompts for the verification boot", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([
      {
        session: {
          id: "session-verifying",
          kind: "factory",
          recipe: "windows",
          state: "verifying",
          progress: 90,
          attempt: 1,
          image_name: "pool/windows-new",
          cleanup_state: "pending",
          assignment_state: "not_requested",
          error: null,
        },
        events: [],
        actions: ["cancel"],
      },
    ]);
    renderPage();
    await selectClient(user);

    const article = await screen.findByRole("article");
    const stepper = within(article).getByRole("list", { name: "Image factory phase" });
    expect(within(stepper).getByText("5. Verify")).toHaveAttribute("aria-current", "step");
    expect(within(article).getByRole("status")).toHaveTextContent(
      "Power on PC001 so it can PXE boot and report the verification result.",
    );

    await user.click(within(article).getByRole("button", { name: "Stop verification" }));
    await waitFor(() => expect(api.cancel).toHaveBeenCalledWith("session-verifying"));
  });

  it("keeps polling while a wrapped installation session is still active", async () => {
    vi.useFakeTimers();
    try {
      api.list.mockResolvedValue([installation("installing")]);
      renderPage();
      await act(async () => {
        fireEvent.change(screen.getByLabelText("Client"), { target: { value: client.id } });
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      const loads = api.list.mock.calls.length;
      await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
      expect(api.list.mock.calls.length).toBeGreaterThan(loads);
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not ask for power on until the verification disk is ready", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([installation("saving", 88, { kind: "factory", recipe: "windows" })]);
    renderPage();
    await selectClient(user);

    expect(await screen.findByText("Preparing the verification disk. Do not power on PC001 yet.")).toBeInTheDocument();
    expect(screen.queryByText(/^Power on PC001/)).not.toBeInTheDocument();
  });

  it("follows recovery cleanup until the session closes, then stops polling", async () => {
    vi.useFakeTimers();
    try {
      api.list.mockResolvedValue([installation("verification_failed")]);
      renderPage();
      await act(async () => {
        fireEvent.change(screen.getByLabelText("Client"), { target: { value: client.id } });
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      api.list.mockResolvedValue([installation("completed", 100, { closed_at: "now", cleanup_state: "complete" })]);
      await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
      expect(screen.getByText(/completed · 100%/)).toBeInTheDocument();
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      const loads = api.list.mock.calls.length;
      await act(async () => { await vi.advanceTimersByTimeAsync(15000); });
      expect(api.list.mock.calls.length).toBe(loads);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps clear history disabled until a closed session has complete cleanup and no pending assignment", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([
      installation("failed"),
      installation("published", 100, {
        closed_at: "now",
        cleanup_state: "complete",
        assignment_state: "pending",
      }),
      installation("cancelled", 30, {
        closed_at: "now",
        cleanup_state: "failed",
      }),
    ]);
    renderPage();
    await selectClient(user);

    const clear = await screen.findByRole("button", { name: "Clear history" });
    expect(clear).toBeDisabled();
  });

  it("clears history for closed cleanup-complete sessions with settled assignment", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([
      installation("completed", 100, {
        closed_at: "now",
        cleanup_state: "complete",
        assignment_state: "applied",
      }),
    ]);
    renderPage();
    await selectClient(user);

    const clear = await screen.findByRole("button", { name: "Clear history" });
    expect(clear).toBeEnabled();
    await user.click(clear);
    await waitFor(() => expect(api.clear).toHaveBeenCalledWith("client-1"));
    expect(confirm).toHaveBeenCalledWith(
      expect.objectContaining({
        title: "Clear installation history",
        description: expect.stringContaining(
          "closed sessions whose cleanup is complete and that have no pending image assignment",
        ),
      }),
    );
  });

  it("shows how far a running installation is and what it is doing", async () => {
    const user = userEvent.setup();
    const running = installation("installing", 63);
    running.events = [
      { sequence: 2, state: "installing", message: "Copying Windows to the disk", created_at: "2026-10-25T08:05:00Z" },
      { sequence: 1, state: "installing", message: "Downloading the Windows image", created_at: "2026-10-25T08:00:00Z" },
    ];
    api.list.mockResolvedValue([running, installation("cancelled", 40)]);
    renderPage();
    await selectClient(user);

    const [active, cancelled] = await screen.findAllByRole("article");
    expect(within(active).getByRole("progressbar", { name: "Installation progress" })).toHaveAttribute("aria-valuenow", "63");
    expect(within(active).getByRole("status")).toHaveTextContent("Copying Windows to the disk");
    expect(within(cancelled).queryByRole("progressbar")).not.toBeInTheDocument();
  });

  it("shows recorded session errors and its events", async () => {
    const user = userEvent.setup();
    api.list.mockResolvedValue([
      {
        session: {
          id: "session-failed",
          recipe: "rhel",
          state: "failed",
          progress: 10,
          error: "RHEL 9 x86_64 full DVD is required",
        },
        events: [
          { id: 2, state: "failed", message: "Installer failed; inspect console", created_at: "2026-10-25T08:00:00Z" },
        ],
        actions: ["close"],
      },
    ]);
    renderPage();
    await selectClient(user);

    const article = await screen.findByRole("article");
    expect(within(article).getByText("RHEL 9 x86_64 full DVD is required")).toBeInTheDocument();
    expect(within(article).getByText(/Installer failed; inspect console/)).toBeInTheDocument();
    expect(within(article).getByRole("button", { name: "Clear recovery" })).toBeInTheDocument();
  });
});
