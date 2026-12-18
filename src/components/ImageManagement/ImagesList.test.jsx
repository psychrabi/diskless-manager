import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { ImagesList } from "./ImagesList";

vi.mock("@/hooks/useMasterManager", () => ({ useMasterManager: () => ({}) }));

it("shows and searches the ZFS origin of a dependent image", () => {
  render(<ImagesList masters={[
    { id: "base", name: "pool/base", path: "/dev/zvol/pool/base", status: "ready" },
    { id: "derived", name: "pool/derived", parent_id: "base", status: "ready", clone_origin: "pool/base@stable" },
  ]} />);

  const dependentRow = screen.getByRole("row", { name: /pool\/derived/ });
  expect(within(dependentRow).getByText("Depends on pool/base@stable")).toBeInTheDocument();

  expect(within(screen.getByRole("row", { name: /^pool\/base / })).queryByText(/Depends on/)).toBeNull();

  fireEvent.change(screen.getByRole("textbox", { name: "Search images" }), {
    target: { value: "base@stable" },
  });
  expect(screen.getByRole("row", { name: /pool\/derived/ })).toBeInTheDocument();
  expect(screen.getAllByRole("row")).toHaveLength(2);
});

it("opens each row action for its own image and closes the previous dialog", async () => {
  const user = userEvent.setup();
  render(<ImagesList masters={[
    { id: "first", name: "pool/first", status: "ready", snapshots: [] },
    { id: "second", name: "pool/second", status: "ready", snapshots: [] },
  ]} />);

  await user.click(screen.getByRole("button", { name: "More actions for pool/first" }));
  await user.click(await screen.findByRole("menuitem", { name: "New snapshot" }));
  expect(await screen.findByRole("dialog", { name: "Create Snapshot for pool/first" })).toBeInTheDocument();
  await user.keyboard("{Escape}");
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();

  await user.click(screen.getByTitle("Snapshots for pool/second"));
  expect(await screen.findByRole("dialog", { name: "Snapshots · pool/second" })).toBeInTheDocument();
  expect(screen.queryByText("Create Snapshot for pool/first")).not.toBeInTheDocument();
});
