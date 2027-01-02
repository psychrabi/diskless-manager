import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { addClient } from "@/api/modules/clients";
import { setClientGroup } from "@/api/modules/groups";
import { exportClientCsv } from "@/lib/clientCsv";
import ClientCsvImport from "./ClientCsvImport";

vi.mock("@/api/modules/clients", () => ({ addClient: vi.fn() }));
vi.mock("@/api/modules/groups", () => ({ setClientGroup: vi.fn() }));

it("previews rows, creates only valid rows and reports partial group failures", async () => {
  vi.mocked(addClient).mockResolvedValue({ id: "created" });
  vi.mocked(setClientGroup).mockRejectedValue(new Error("Group removed"));
  const groups = [{ id: "lab", name: "Lab", client_ids: ["first"], keep_writeback: false, ip_start: "192.0.2.2", ip_end: "192.0.2.5" }];
  const client = { id: "first", name: "PC1", ip: "192.0.2.1", mac: "00:11:22:33:44:55", master: "tank/base", snapshot: "tank/base@ready" };
  const [csv] = exportClientCsv([
    client,
    { ...client, id: "second", name: "PC2", ip: "192.0.2.2", mac: "00:11:22:33:44:56" },
    { ...client, id: "third", name: "PC3", ip: "192.0.2.3", mac: "bad" },
  ], groups);
  const refresh = vi.fn();
  render(<ClientCsvImport clients={[]} groups={groups} images={[{ id: "base", name: "tank/base", status: "ready", snapshots: [{ name: "ready" }] }]}
    imageRecords={[{ parent_id: "base", name: "ready", kind: "snapshot", status: "ready" }]}
    targetPrefix="iqn.2024-01.com.diskless" refresh={refresh} />);
  const fileInput = screen.getByLabelText("Clients CSV file");
  Object.defineProperty(fileInput, "value", { configurable: true, writable: true, value: "clients.csv" });
  fireEvent.change(fileInput, {
    target: { files: [{ name: "clients.csv", size: csv.length, text: async () => csv }] },
  });
  const confirm = await screen.findByRole("button", { name: "Import 2 clients" });
  expect(screen.getByText(/2 ready · 1 invalid/)).toBeInTheDocument();
  expect(addClient).not.toHaveBeenCalled();
  expect(fileInput.value).toBe("");
  expect(confirm).toBeEnabled();
  expect(screen.queryByRole("checkbox")).toBeNull();
  expect(screen.getByText("Row 2 · PC1")).toBeInTheDocument();
  fireEvent.click(confirm);
  const results = await screen.findByRole("list", { name: "CSV import results" });
  expect(addClient).toHaveBeenNthCalledWith(1, expect.objectContaining({
    name: "PC1", master: "tank/base", snapshot: "tank/base@ready", enabled: true,
  }));
  expect(addClient).toHaveBeenNthCalledWith(2, expect.objectContaining({ name: "PC2" }));
  expect(addClient.mock.invocationCallOrder[1]).toBeLessThan(setClientGroup.mock.invocationCallOrder[0]);
  expect(setClientGroup).toHaveBeenCalledWith("created", "lab", false);
  expect(results).toHaveTextContent("Client created, but group assignment failed: Group removed");
  expect(results).toHaveTextContent("PC3 · Skipped");
  expect(refresh).toHaveBeenCalledOnce();
});
