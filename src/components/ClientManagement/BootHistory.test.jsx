import { render, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { getClientBootHistory } from "@/api/modules/clients";
import BootHistory from "./BootHistory";

vi.mock("@/api/modules/clients", () => ({ getClientBootHistory: vi.fn() }));

const entry = (id, extra) => ({ id, boot_time: "2027-01-02T08:00:00Z", image_name: null, duration_ms: null, message: null, ...extra });

it("separates confirmed, failed and unconfirmed boots", async () => {
  getClientBootHistory.mockResolvedValue([
    entry("a", { success: true, duration_ms: 42000, image_name: "pool/windows" }),
    entry("b", { success: false, message: "sanboot failed" }),
    entry("c", { success: null }),
  ]);
  render(<BootHistory clientId="pc" />);
  const items = within(await screen.findByRole("list", { name: "Boot history" })).getAllByRole("listitem");
  expect(items[0]).toHaveTextContent("Started");
  expect(items[0]).toHaveTextContent("windows · ready in 42 s");
  expect(items[1]).toHaveTextContent("Failed");
  expect(items[1]).toHaveTextContent("sanboot failed");
  expect(items[2]).toHaveTextContent("Unconfirmed");
});

it("shows an empty history and a failed load", async () => {
  getClientBootHistory.mockResolvedValueOnce([]);
  const { rerender } = render(<BootHistory clientId="pc" reloadKey={0} />);
  expect(await screen.findByText("No boots recorded yet.")).toBeVisible();
  getClientBootHistory.mockRejectedValueOnce(new Error("Server unavailable"));
  rerender(<BootHistory clientId="pc" reloadKey={1} />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Server unavailable");
});
