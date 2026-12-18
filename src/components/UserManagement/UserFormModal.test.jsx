import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import UserFormModal from "./UserFormModal";

const actions = vi.hoisted(() => ({ createUser: vi.fn(), updateUser: vi.fn() }));
vi.mock("@/hooks/useUserManagement", () => ({ useUserManagement: () => actions }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ success: vi.fn() }) }));

it("updates the selected account without password fields", async () => {
  const user = { id: 7, username: "alice", role: "admin" };
  render(<UserFormModal isOpen user={user} onClose={vi.fn()} />);
  expect(screen.queryByPlaceholderText("Enter password")).toBeNull();
  fireEvent.change(screen.getByDisplayValue("alice"), { target: { value: "alice2" } });
  fireEvent.click(screen.getByText("Update User"));
  await waitFor(() => expect(actions.updateUser).toHaveBeenCalledWith(7, {
    username: "alice2", role: "admin",
  }));
});

it("requires matching passwords and defaults new accounts to user", async () => {
  render(<UserFormModal isOpen onClose={vi.fn()} />);
  const fill = (placeholder, value) =>
    fireEvent.change(screen.getByPlaceholderText(placeholder), { target: { value } });
  const password = crypto.randomUUID();
  fill("Enter username", "alice");
  fill("Enter password", password);
  fill("Confirm password", `${password}-mismatch`);
  fireEvent.click(screen.getByText("Create User"));
  await screen.findByText("Passwords don't match");
  expect(actions.createUser).not.toHaveBeenCalled();
  fill("Confirm password", password);
  fireEvent.click(screen.getByText("Create User"));
  await waitFor(() => expect(actions.createUser).toHaveBeenCalledWith("alice", password, "user"));
});
