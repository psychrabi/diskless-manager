import { act, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { getSuperStatus } from "@/api/modules/clients";
import { getPendingClientRecoveries } from "@/api/modules/reconciliation";
import { AuthContext } from "@/contexts/auth";
import ClientActionsMenu from "./ClientActionsMenu";

vi.mock("@/api/modules/clients", () => ({ getSuperStatus: vi.fn() }));
vi.mock("@/api/modules/reconciliation", () => ({ getPendingClientRecoveries: vi.fn() }));

function menu(id, { role = "admin", opening = id } = {}) {
  return (
    <AuthContext.Provider value={{ user: { role } }}>
      <ClientActionsMenu
        key={opening}
        targetClient={{ id, name: id, status: "offline", master: "tank/image", snapshot: "tank/image@stable" }}
        targetImage={{ status: "ready" }}
        onClose={() => {}}
        actions={{}}
        xPos={0}
        yPos={0}
      />
    </AuthContext.Provider>
  );
}

beforeEach(() => {
  vi.resetAllMocks();
  getSuperStatus.mockResolvedValue({ session: null });
  getPendingClientRecoveries.mockResolvedValue({ recoveries: [] });
});

it("does not request privileged status for non-admins", async () => {
  render(menu("PC001", { role: "user" }));
  await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
  expect(screen.getByRole("button", { name: "Manage Super session" })).toBeDisabled();
  expect(getSuperStatus).not.toHaveBeenCalled();
  expect(getPendingClientRecoveries).not.toHaveBeenCalled();
});

it("ignores boot failures and other clients' storage recovery, but reloads on reopening", async () => {
  getPendingClientRecoveries.mockResolvedValueOnce({ recoveries: [
    { client_id: "PC001", kind: "boot_failure" },
    { client_id: "PC002", kind: "storage_recovery" },
  ] }).mockResolvedValueOnce({ recoveries: [{ client_id: "PC001", kind: "storage_recovery" }] });
  const { rerender } = render(menu("PC001"));
  expect(await screen.findByRole("button", { name: "Start Super session" })).toBeEnabled();
  rerender(menu("PC001", { opening: "reopened" }));
  expect(screen.getByRole("button", { name: /checking super-session/i })).toBeDisabled();
  expect(await screen.findByRole("button", { name: "Super session unavailable" })).toBeDisabled();
  expect(getSuperStatus.mock.calls).toEqual([["PC001"], ["PC001"]]);
});

it("does not apply a late maintenance response to the next client", async () => {
  const old = Promise.withResolvers();
  getSuperStatus.mockReturnValueOnce(old.promise);
  const { rerender } = render(menu("PC001"));
  await waitFor(() => expect(getSuperStatus).toHaveBeenCalledWith("PC001"));
  rerender(menu("PC002"));
  expect(await screen.findByRole("button", { name: "Start Super session" })).toBeEnabled();
  await act(async () => old.resolve({ session: { state: "active" } }));
  expect(screen.queryByRole("button", { name: "Save Super Changes" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Start Super session" })).toBeEnabled();
});
