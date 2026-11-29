import { beforeEach, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";

const mocks = vi.hoisted(() => ({
  role: "admin",
  confirm: vi.fn(),
  restart: vi.fn(),
  info: vi.fn(),
  error: vi.fn(),
}));

vi.mock("@/contexts/auth", () => ({ useAuth: () => ({ user: { role: mocks.role } }) }));
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => mocks.confirm }));
vi.mock("@/api/modules/services", () => ({ restartManager: mocks.restart }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: (selector) => selector(mocks) }));

import RestartManagerButton from "./RestartManagerButton";

beforeEach(() => {
  vi.resetAllMocks();
  mocks.role = "admin";
});

it("only offers the restart to admins", () => {
  mocks.role = "user";
  render(<RestartManagerButton />);
  expect(screen.queryByRole("button", { name: "Restart Diskless Manager" })).toBeNull();
});

it.each([false, true])("requests restart only if confirmed (%s)", async (confirmed) => {
  mocks.confirm.mockResolvedValue(confirmed);
  render(<RestartManagerButton />);
  fireEvent.click(screen.getByRole("button", { name: "Restart Diskless Manager" }));
  await waitFor(() => expect(mocks.confirm).toHaveBeenCalledOnce());
  expect(mocks.restart).toHaveBeenCalledTimes(confirmed ? 1 : 0);
});

it("reports a rejected restart", async () => {
  mocks.confirm.mockResolvedValue(true);
  mocks.restart.mockRejectedValue(new Error("Client storage is busy"));
  render(<RestartManagerButton />);
  fireEvent.click(screen.getByRole("button", { name: "Restart Diskless Manager" }));
  await waitFor(() => expect(mocks.error).toHaveBeenCalledWith("Diskless Manager", "Client storage is busy"));
  expect(screen.getByRole("button", { name: "Restart Diskless Manager" })).toBeEnabled();
});

it("disables the button while the restart request is pending", async () => {
  mocks.confirm.mockResolvedValue(true);
  let finish;
  mocks.restart.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
  render(<RestartManagerButton />);
  fireEvent.click(screen.getByRole("button", { name: "Restart Diskless Manager" }));

  expect(await screen.findByRole("button", { name: /Requesting restart…/ })).toBeDisabled();
  await act(async () => finish());
  expect(mocks.info).toHaveBeenCalledWith("Restart requested", expect.any(String));
});
