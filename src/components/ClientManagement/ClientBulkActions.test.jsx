import { fireEvent, render, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { updateClient } from "@/api/modules/clients";
import { setClientGroup } from "@/api/modules/groups";
import ClientBulkActions from "./ClientBulkActions";

vi.mock("@/api/modules/clients", () => ({ updateClient: vi.fn() }));
vi.mock("@/api/modules/groups", () => ({ setClientGroup: vi.fn() }));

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

it("reports the refusal and still moves eligible clients", async () => {
  vi.mocked(setClientGroup).mockRejectedValueOnce(new Error("Saved changes for Persistent PC. Reset the client writeback first.")).mockResolvedValueOnce({});
  render(<ClientBulkActions selection={[
    { id: "1", name: "Persistent PC", keep_writeback: true, writeback: "pool/pc" },
    { id: "2", name: "Disposable PC", keep_writeback: false },
  ]} hiddenCount={0} memberships={new Map()} groups={[{ id: "lab", name: "Lab", keep_writeback: false }]} />);
  fireEvent.click(screen.getByRole("button", { name: "Change group" }));
  const dialog = within(screen.getByRole("dialog"));
  fireEvent.change(dialog.getByRole("combobox"), { target: { value: "lab" } });
  expect(dialog.getByText("Persistent PC")).toBeInTheDocument();
  expect(dialog.queryByText("Disposable PC")).toBeNull();
  const confirm = dialog.getByRole("button", { name: "Change group" });
  expect(dialog.queryByRole("checkbox")).toBeNull();
  expect(confirm).toBeEnabled();
  fireEvent.click(confirm);
  const results = await dialog.findByRole("list", { name: "Bulk client results" });
  expect(setClientGroup).toHaveBeenCalledWith("1", "lab");
  expect(setClientGroup).toHaveBeenCalledWith("2", "lab");
  expect(results).toHaveTextContent("Persistent PC · Failed · Saved changes for Persistent PC. Reset the client writeback first.");
  expect(results).toHaveTextContent("Disposable PC · Succeeded");
});
