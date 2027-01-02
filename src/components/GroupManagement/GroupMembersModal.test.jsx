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
