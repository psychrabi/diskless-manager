import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import NetworkDrivers from ".";
import { apiRequest } from "@/api/client";

const mocks = vi.hoisted(() => ({
  confirm: vi.fn(),
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("./SavedNetworkCards", () => ({ default: () => null }));
vi.mock("@/api/client", () => ({ apiRequest: vi.fn() }));
vi.mock("@/contexts/auth", () => ({ useAuth: () => ({ user: { role: "admin" } }) }));
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => mocks.confirm }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => mocks }));

beforeEach(() => {
  vi.resetAllMocks();
  apiRequest.mockResolvedValueOnce([{ id: "nic/1", name: "Example NIC" }]);
});

async function clickDelete() {
  render(<NetworkDrivers />);
  fireEvent.click(await screen.findByRole("button", { name: "Delete Example NIC" }));
}

it("deletes the selected package after confirmation", async () => {
  mocks.confirm.mockResolvedValue(true);
  await clickDelete();
  await waitFor(() => expect(screen.queryByText("Example NIC")).not.toBeInTheDocument());
  expect(apiRequest).toHaveBeenCalledWith("/api/pxe/network-drivers/nic%2F1", { method: "DELETE" });
});

it("keeps the package when deletion is cancelled", async () => {
  mocks.confirm.mockResolvedValue(false);
  await clickDelete();
  await waitFor(() => expect(mocks.confirm).toHaveBeenCalled());
  expect(apiRequest).toHaveBeenCalledTimes(1);
  expect(screen.getByText("Example NIC")).toBeInTheDocument();
});

it("reports a failed deletion and keeps the package visible", async () => {
  mocks.confirm.mockResolvedValue(true);
  apiRequest.mockRejectedValueOnce(new Error("Driver media could not be updated"));
  await clickDelete();
  expect(await screen.findByRole("alert")).toHaveTextContent("Driver media could not be updated");
  expect(screen.getByText("Example NIC")).toBeInTheDocument();
});

it("refreshes the catalog and shows failures from a partial Microsoft import", async () => {
  apiRequest
    .mockResolvedValueOnce({ packages: [{ id: "intel" }], failures: ["Realtek: unavailable"] })
    .mockResolvedValueOnce([{ id: "intel", name: "Intel" }]);
  render(<NetworkDrivers />);
  await screen.findByText("Example NIC");
  fireEvent.click(screen.getByRole("button", { name: "Import from Microsoft" }));
  expect(await screen.findByText("Intel")).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("Realtek: unavailable");
  expect(apiRequest).toHaveBeenCalledWith("/api/pxe/network-drivers/common", { method: "POST" });
});
