import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  list: vi.fn(), save: vi.fn(), remove: vi.fn(), confirm: vi.fn(),
  toast: { success: vi.fn(), error: vi.fn() },
}));
vi.mock("@/api/modules/networkCards", () => ({ listNetworkCards: mocks.list, saveNetworkCards: mocks.save, removeNetworkCard: mocks.remove }));
vi.mock("@/api/modules/images", () => ({
  listMasters: vi.fn().mockResolvedValue([
    { id: "win", name: "pool/windows", os_type: "windows", status: "ready" },
    { id: "linux", name: "pool/linux", os_type: "linux", status: "ready" },
  ]),
  getStorageOrderedSnapshots: vi.fn().mockResolvedValue([{ name: "installed" }, { name: "tools" }]),
}));
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => mocks.confirm }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => mocks.toast }));

import SavedNetworkCards from "./SavedNetworkCards";

const card = { id: 3, name: "Realtek 2.5GbE", instance_id: "PCI\\VEN_10EC&DEV_8125\\01", source: "pool/windows@tools" };

beforeEach(() => {
  for (const mock of [mocks.list, mocks.save, mocks.remove, mocks.confirm, mocks.toast.success, mocks.toast.error]) mock.mockReset();
});

it("saves the cards of the newest snapshot of a Windows image", async () => {
  const user = userEvent.setup();
  mocks.list.mockResolvedValueOnce([]).mockResolvedValueOnce([card]);
  mocks.save.mockResolvedValue({ cards: [card.name] });
  render(<SavedNetworkCards />);
  expect(await screen.findByText(/No cards are saved yet/)).toBeInTheDocument();
  await screen.findByRole("option", { name: "pool/windows" });
  expect(screen.queryByRole("option", { name: "pool/linux" })).not.toBeInTheDocument();
  const save = screen.getByRole("button", { name: "Save cards from image" });
  expect(save).toBeDisabled();
  await user.selectOptions(screen.getByLabelText("Windows image"), "win");
  await waitFor(() => expect(save).toBeEnabled());
  await user.click(save);
  expect(mocks.save).toHaveBeenCalledWith("win", "tools");
  expect(await screen.findByText(card.instance_id)).toBeInTheDocument();
});

it("removes a card only after confirmation", async () => {
  const user = userEvent.setup();
  mocks.list.mockResolvedValue([card]);
  mocks.confirm.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  render(<SavedNetworkCards />);
  const remove = await screen.findByRole("button", { name: /Remove Realtek/ });
  await user.click(remove);
  expect(mocks.remove).not.toHaveBeenCalled();
  mocks.list.mockResolvedValue([]);
  await user.click(remove);
  expect(mocks.remove).toHaveBeenCalledWith(3);
  expect(await screen.findByText(/No cards are saved yet/)).toBeInTheDocument();
});

it("shows why saving failed and keeps the list", async () => {
  const user = userEvent.setup();
  mocks.list.mockResolvedValue([card]);
  mocks.save.mockRejectedValue(new Error("no prepared card"));
  render(<SavedNetworkCards />);
  await screen.findByRole("option", { name: "pool/windows" });
  await user.selectOptions(screen.getByLabelText("Windows image"), "win");
  await waitFor(() => expect(screen.getByRole("button", { name: "Save cards from image" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Save cards from image" }));
  expect(mocks.toast.error).toHaveBeenCalledWith("Saved network cards", "no prepared card");
  expect(screen.getByText(card.name)).toBeInTheDocument();
});
