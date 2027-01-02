import { fireEvent, render, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { updateClient } from "@/api/modules/clients";
import ClientBulkActions from "./ClientBulkActions";

vi.mock("@/api/modules/clients", () => ({ updateClient: vi.fn() }));

it("confirms only shown eligible clients and reports skipped and rejected requests", async () => {
  vi.mocked(updateClient).mockResolvedValue({ success: false, message: "Wake rejected" });
  render(<ClientBulkActions selection={[
    { id: "1", name: "Online PC", status: "Booted" },
    { id: "2", name: "Offline PC", status: "Offline" },
  ]} hiddenCount={1} memberships={new Map()} groups={[]} />);
  fireEvent.click(screen.getByRole("button", { name: "Wake" }));
  const dialog = screen.getByRole("dialog");
  expect(within(dialog).getByText("1 eligible · 1 skipped · 1 hidden and excluded")).toBeInTheDocument();
  expect(updateClient).not.toHaveBeenCalled();
  fireEvent.click(within(dialog).getByRole("button", { name: "Wake" }));
  const results = await within(dialog).findByRole("list", { name: "Bulk client results" });
  expect(updateClient).toHaveBeenCalledExactlyOnceWith("2", { action: "wake" });
  expect(results).toHaveTextContent("Online PC · Skipped · Already online");
  expect(results).toHaveTextContent("Offline PC · Failed · Wake rejected");
});

it("requires acknowledgment before moving persistent clients into a non-persistent group", () => {
  render(<ClientBulkActions selection={[
    { id: "1", name: "Persistent PC", keep_writeback: true },
    { id: "2", name: "Disposable PC", keep_writeback: false },
  ]} hiddenCount={0} memberships={new Map()} groups={[{ id: "lab", name: "Lab", keep_writeback: false }]} />);
  fireEvent.click(screen.getByRole("button", { name: "Change group" }));
  const dialog = within(screen.getByRole("dialog"));
  fireEvent.change(dialog.getByRole("combobox"), { target: { value: "lab" } });
  expect(dialog.getByText("Persistent PC")).toBeInTheDocument();
  expect(dialog.queryByText("Disposable PC")).toBeNull();
  const confirm = dialog.getByRole("button", { name: "Change group" });
  expect(confirm).toBeDisabled();
  fireEvent.click(dialog.getByRole("checkbox", { name: /I understand/ }));
  expect(confirm).toBeEnabled();
});
