import { fireEvent, render, screen, within } from "@testing-library/react";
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
