import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { useClientActions } from "./useClientActions.js";

const mocks = vi.hoisted(() => ({
  confirm: vi.fn(), success: vi.fn(), error: vi.fn(), info: vi.fn(),
  updateClient: vi.fn(), deleteClient: vi.fn(),
  requestInventoryBoot: vi.fn(),
  enterSuper: vi.fn(), saveSuper: vi.fn(), discardSuper: vi.fn(),
}));
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => mocks.confirm }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ success: mocks.success, error: mocks.error, info: mocks.info }) }));
vi.mock("../api/modules/clients", () => ({ updateClient: mocks.updateClient, deleteClient: mocks.deleteClient, enterSuper: mocks.enterSuper, saveSuper: mocks.saveSuper, discardSuper: mocks.discardSuper }));
vi.mock("@/api/modules/clientProvisioning", () => ({ requestInventoryBoot: mocks.requestInventoryBoot }));

beforeEach(() => {
  vi.resetAllMocks();
  mocks.confirm.mockResolvedValue("save-now");
  mocks.updateClient.mockResolvedValue({});
});

it("saves an active managed Super session through the lifecycle API", async () => {
  const fetchData = vi.fn();
  const { result } = renderHook(() => useClientActions({ refresh: fetchData }));

  await act(() => result.current.saveSuper(
    { id: "client-1", name: "PC001", status: "Offline" },
    { session: { state: "active", verification_only: false, isolated: true } },
  ));

  expect(mocks.saveSuper).toHaveBeenCalledWith("client-1", "save-now");
  expect(fetchData).toHaveBeenCalledOnce();
});

it("retries the recorded save without allowing it to be discarded", async () => {
  const { result } = renderHook(() => useClientActions());
  const client = { id: "client-1", name: "PC001", status: "Offline" };
  const status = { session: { state: "recoveryrequired", resume_state: "saving" } };

  await act(() => result.current.discardSuper(client, status));
  await act(() => result.current.saveSuper(client, status));

  expect(mocks.discardSuper).not.toHaveBeenCalled();
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({ title: "Retry Super Save" }));
  expect(mocks.saveSuper).toHaveBeenCalledWith("client-1");
});

it("shows a missing network boot flag before confirming Save", async () => {
  const { result } = renderHook(() => useClientActions());
  mocks.confirm.mockResolvedValue(false);

  await act(() => result.current.saveSuper(
    { id: "client-1", name: "PC001", status: "Offline" },
    {
      session: {
        state: "active",
        boot_nic_check: {
          service: "e2fexpress",
          network_boot_enabled: false,
          reported_at: "2026-12-10T08:00:00Z",
        },
      },
    },
  ));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    description: expect.stringContaining("e2fexpress reported its network boot flag missing"),
  }));
  expect(mocks.saveSuper).not.toHaveBeenCalled();
});

it("reports a passed boot verification instead of a missing NIC check before Save", async () => {
  const { result } = renderHook(() => useClientActions());
  const client = { id: "client-1", name: "PC001", status: "Offline" };
  const session = { state: "active", boot_nic_check: null };

  await act(() => result.current.saveSuper(client, { session }));
  expect(mocks.confirm.mock.calls[0][0].description).toContain("This session has no boot NIC check");

  await act(() => result.current.saveSuper(client, { session: { ...session, boot_verified_at: "2026-12-10T08:05:00Z" } }));
  const { description } = mocks.confirm.mock.calls[1][0];
  expect(description).toContain("Windows boot verification passed at");
  expect(description).toContain("Changes made after that are not verified.");
  expect(description).not.toContain("no boot NIC check");
});

it("blocks Super actions while an Image Factory session uses the disk", async () => {
  const { result } = renderHook(() => useClientActions());
  const client = { id: "client-1", name: "PC001", status: "Offline" };
  const active = { installation_pending: true, session: { state: "active" } };

  await act(() => result.current.saveSuper(client, active));
  await act(() => result.current.discardSuper(client, active));
  await act(() => result.current.startSuper(client, false, { installation_pending: true, session: null }));

  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledTimes(3);
  expect(mocks.error).toHaveBeenLastCalledWith("Client Management", expect.stringContaining("open Image Factory session"));
});

it("confirms discard and calls the lifecycle API", async () => {
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.discardSuper(
    { id: "client-1", name: "PC001", status: "Offline" },
    { session: { state: "active", verification_only: false } },
  ));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    title: "Discard Super Changes",
    description: expect.stringContaining("restore its prior image assignment"),
    confirmText: "Discard Changes",
  }));
  expect(mocks.discardSuper).toHaveBeenCalledWith("client-1");
});

it("requests an inventory boot after confirmation", async () => {
  mocks.confirm.mockResolvedValue(true);
  mocks.requestInventoryBoot.mockResolvedValue({ message: "Inventory boot requested for 'PC009'" });
  const fetchData = vi.fn();
  const { result } = renderHook(() => useClientActions({ refresh: fetchData }));

  await act(() => result.current.inventoryBoot({ id: "client-9", name: "PC009" }));

  expect(mocks.requestInventoryBoot).toHaveBeenCalledWith("client-9");
  expect(mocks.success).toHaveBeenCalledWith("Client Management", "Inventory boot requested for 'PC009'");
  expect(fetchData).toHaveBeenCalledOnce();
});

it("surfaces inventory boot failures without refreshing", async () => {
  mocks.confirm.mockResolvedValue(true);
  mocks.requestInventoryBoot.mockRejectedValue(new Error("already provisioned"));
  const fetchData = vi.fn();
  const { result } = renderHook(() => useClientActions({ refresh: fetchData }));

  await act(() => result.current.inventoryBoot({ id: "client-9", name: "PC009" }));

  expect(mocks.error).toHaveBeenCalledWith(
    "Client Management",
    "Failed to request inventory boot: already provisioned"
  );
  expect(fetchData).not.toHaveBeenCalled();
});

it("starts a confirmed disposable verification session through the Super API", async () => {
  mocks.confirm.mockResolvedValue(true);
  const fetchData = vi.fn();
  const { result } = renderHook(() => useClientActions({ refresh: fetchData }));

  await act(() => result.current.startSuper({ id: "client-1", name: "PC001", status: "Offline" }, true));

  expect(mocks.enterSuper).toHaveBeenCalledWith("client-1", { verification_only: true, confirmed: true });
  expect(fetchData).toHaveBeenCalledOnce();
});

it("does not save a verification-only session", async () => {
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.saveSuper({ id: "client-1", name: "PC001", status: "Offline" }, { session: { verification_only: true, state: "active" } }));

  expect(mocks.saveSuper).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledWith("Client Management", "Verification-only sessions cannot be saved.");
});

it("blocks starting or finishing Super sessions while the client is online or recovering", async () => {
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.startSuper({ id: "client-1", name: "PC001", status: "Online" }));
  await act(() => result.current.startSuper({ id: "client-1", name: "PC001", status: "Offline" }, false, { storage_recovery: true }));
  await act(() => result.current.discardSuper(
    { id: "client-1", name: "PC001", status: "Offline" },
    { session: { state: "active" }, storage_recovery: true },
  ));

  expect(mocks.enterSuper).not.toHaveBeenCalled();
  expect(mocks.discardSuper).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledTimes(3);
});

it("blocks Super actions when the API reports lowercase online status", async () => {
  const client = { id: "client-1", name: "PC001", status: "online" };
  const activeSession = { session: { state: "active", verification_only: false } };
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.startSuper(client));
  await act(() => result.current.saveSuper(client, activeSession));
  await act(() => result.current.discardSuper(client, activeSession));

  expect(mocks.enterSuper).not.toHaveBeenCalled();
  expect(mocks.saveSuper).not.toHaveBeenCalled();
  expect(mocks.discardSuper).not.toHaveBeenCalled();
  expect(mocks.confirm).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledTimes(3);
});

it("requires the client name to be retyped before a client is deleted", async () => {
  mocks.confirm.mockResolvedValue("PC001");
  mocks.deleteClient.mockResolvedValue({});
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.delete({ id: "client-1", name: "PC001", status: "Offline" }));

  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    confirmVariant: "destructive",
    requireTyping: true,
    typingValue: "PC001",
  }));
  expect(mocks.deleteClient).toHaveBeenCalledWith("client-1");
});

it("does not delete a client when the confirmation is declined", async () => {
  mocks.confirm.mockResolvedValue(false);
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.delete({ id: "client-1", name: "PC001", status: "Offline" }));

  expect(mocks.deleteClient).not.toHaveBeenCalled();
});

it.each([{ direct_master: true }, { isolated: true }])("asks for a release name for snapshot-based Super saves (%o)", async (sessionType) => {
  const { result } = renderHook(() => useClientActions());
  mocks.confirm.mockResolvedValue(" driver-update ");
  await act(() => result.current.saveSuper(
    { id: "client-1", name: "PC001", status: "Offline" },
    { session: { state: "active", ...sessionType } },
  ));
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({
    showInput: true,
    inputLabel: "Snapshot name",
  }));
  expect(mocks.saveSuper).toHaveBeenCalledWith("client-1", "driver-update");
});

it.each([true, "other name"])("does not accept %j as the typed delete confirmation", async (answer) => {
  mocks.confirm.mockResolvedValue(answer);
  const { result } = renderHook(() => useClientActions());
  await act(() => result.current.delete({ id: "client-1", name: "PC001", status: "Offline" }));
  expect(mocks.deleteClient).not.toHaveBeenCalled();
});

it.each([true, "", "  "])("requires a nonempty snapshot name for a new snapshot-based Super save (%j)", async (answer) => {
  mocks.confirm.mockResolvedValue(answer);
  const { result } = renderHook(() => useClientActions());
  await act(() => result.current.saveSuper(
    { id: "client-1", status: "Offline" },
    { session: { state: "active", isolated: true } },
  ));
  expect(mocks.saveSuper).not.toHaveBeenCalled();
  expect(mocks.error).toHaveBeenCalledWith("Client Management", "Enter a snapshot name.");
});

it("retries a pending discard without calling Save or starting a new session", async () => {
  const { result } = renderHook(() => useClientActions());
  const client = { id: "client-1", status: "Offline" };
  const status = { session: { state: "recovery_required", resume_state: "discarding" } };
  await act(() => result.current.startSuper(client, false, status));
  await act(() => result.current.saveSuper(client, status));
  await act(() => result.current.discardSuper(client, status));
  expect(mocks.confirm).toHaveBeenCalledOnce();
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({ title: "Retry Super Discard" }));
  expect(mocks.enterSuper).not.toHaveBeenCalled();
  expect(mocks.saveSuper).not.toHaveBeenCalled();
  expect(mocks.discardSuper).toHaveBeenCalledWith("client-1");
});

it("waits for reset-to-clean refresh and reports a refresh failure separately", async () => {
  const pending = Promise.withResolvers();
  const refresh = vi.fn(() => pending.promise);
  const { result } = renderHook(() => useClientActions({ refresh }));
  const finished = vi.fn();
  const action = result.current.resetToClean({ id: "client-1", status: "Offline", keep_writeback: false }).then(finished);
  await waitFor(() => expect(refresh).toHaveBeenCalledOnce());
  expect(mocks.updateClient).toHaveBeenCalledWith("client-1", { action: "reset_clean" });
  expect(finished).not.toHaveBeenCalled();
  pending.reject(new Error("list unavailable"));
  await action;
  expect(mocks.success).toHaveBeenCalledOnce();
  expect(mocks.error).toHaveBeenCalledWith("Client Management", "Action completed, but client data could not be refreshed: list unavailable");
});

const fixedGroup = {
  session: {
    state: "active",
    verification_only: false,
    isolated: true,
    rollout: { group: { name: "Lab", reach: "fixed" }, latest_groups: ["Staff"] },
  },
};
const member = { id: "client-1", name: "PC001", status: "Offline", keep_writeback: false };

it("warns that a fixed group puts its snapshot back unless it takes the new one", async () => {
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.saveSuper(member, fixedGroup));

  const [{ description }] = mocks.confirm.mock.calls[0];
  expect(description).toContain('PC001 follows group "Lab"');
  expect(description).toContain("(Staff)");
  expect(mocks.saveSuper).toHaveBeenCalledWith("client-1", "save-now");
  expect(mocks.success).toHaveBeenCalledWith(
    "Client Management",
    "Super changes saved. PC001 returns to its group's image at its next boot.",
  );
});

it("moves the group to the saved snapshot when asked to", async () => {
  mocks.confirm.mockImplementation(async (prompt) => {
    prompt.onCheckboxChange(true);
    return "save-now";
  });
  mocks.saveSuper.mockResolvedValue({ warning: "Super changes saved, but the group could not be updated." });
  const { result } = renderHook(() => useClientActions());

  await act(() => result.current.saveSuper(member, fixedGroup));

  expect(mocks.saveSuper).toHaveBeenCalledWith("client-1", "save-now", true);
  expect(mocks.error).toHaveBeenCalledWith("Client Management", "Super changes saved, but the group could not be updated.");
  expect(mocks.success).not.toHaveBeenCalled();
});
