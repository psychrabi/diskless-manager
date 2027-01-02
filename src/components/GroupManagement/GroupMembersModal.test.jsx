import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { setClientGroup } from "@/api/modules/groups";
import GroupMembersModal from "./GroupMembersModal";

vi.mock("@/api/modules/groups", () => ({ setClientGroup: vi.fn() }));
vi.mock("@/store/useToastStore", () => ({
  useToastStore: () => ({ success: vi.fn(), error: vi.fn() }),
}));

it("applies the remaining membership changes after a writeback refusal", async () => {
  const message = "Saved changes for Persistent PC. Reset the client writeback first.";
  vi.mocked(setClientGroup).mockRejectedValueOnce(new Error(message)).mockResolvedValueOnce({});
  const group = { id: "lab", name: "Lab", client_ids: ["remove"] };
  const clients = [{ id: "blocked", name: "Persistent PC" }, { id: "remove", name: "Leaving PC" }];
  const onNotes = vi.fn();
  render(<GroupMembersModal group={group} groups={[group]} clients={clients} isOpen
    onClose={vi.fn()} refresh={vi.fn()} onNotes={onNotes} />);

  fireEvent.click(screen.getByRole("checkbox", { name: "Persistent PC" }));
  fireEvent.click(screen.getByRole("checkbox", { name: "Leaving PC" }));
  fireEvent.click(screen.getByRole("button", { name: "Save members" }));

  await waitFor(() => expect(onNotes).toHaveBeenCalledExactlyOnceWith([message]));
  expect(setClientGroup).toHaveBeenNthCalledWith(1, "blocked", "lab");
  expect(setClientGroup).toHaveBeenNthCalledWith(2, "remove", null);
});

it("applies the group again to members that lack some of its settings", async () => {
  vi.mocked(setClientGroup).mockReset().mockResolvedValue({ note: null, needs_attention: false });
  const group = {
    id: "lab", name: "Lab", client_ids: ["done", "waiting", "own"],
    unapplied_client_ids: ["waiting", "own"], overriding_client_ids: ["own"],
  };
  const clients = [
    { id: "done", name: "Done PC" }, { id: "waiting", name: "Waiting PC" }, { id: "own", name: "Own image PC" },
  ];
  const onClose = vi.fn();
  render(<GroupMembersModal group={group} groups={[group]} clients={clients} isOpen
    onClose={onClose} refresh={vi.fn()} onNotes={vi.fn()} />);

  expect(screen.getAllByText(/lacks some group settings/i)).toHaveLength(2);
  fireEvent.click(screen.getByRole("button", { name: "Save members" }));

  await waitFor(() => expect(onClose).toHaveBeenCalled());
  expect(vi.mocked(setClientGroup).mock.calls).toEqual([["waiting", "lab", true], ["own", "lab", false]]);
});
