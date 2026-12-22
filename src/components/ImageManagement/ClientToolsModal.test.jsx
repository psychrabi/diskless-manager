import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import ClientToolsModal from "./ClientToolsModal";

const mocks = vi.hoisted(() => ({
  addClientTools: vi.fn(),
  fetchMasters: vi.fn(),
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("@/api/modules/images", () => ({ addClientTools: mocks.addClientTools }));
vi.mock("@/store/useAppStore", () => ({
  useAppStore: (selector) => selector({ fetchMasters: mocks.fetchMasters }),
}));
vi.mock("@/store/useToastStore", () => ({
  useToastStore: () => ({ success: mocks.success, error: mocks.error }),
}));

const image = {
  id: "image-1",
  name: "pool/images/win11",
  snapshots: [{ name: "installed" }, { name: "updated" }],
};

beforeEach(() => vi.clearAllMocks());

it("creates a new image from the newest snapshot with the chosen setup", async () => {
  mocks.addClientTools.mockResolvedValue({ id: "image-2" });
  const onClose = vi.fn();
  render(<ClientToolsModal image={image} onClose={onClose} />);

  expect(screen.getByLabelText("New image name")).toHaveValue("win11-vnc");
  fireEvent.click(screen.getByLabelText("Use the DHCP address as a static address"));
  fireEvent.click(screen.getByRole("button", { name: "Create image" }));

  await waitFor(() => expect(onClose).toHaveBeenCalled());
  expect(mocks.addClientTools).toHaveBeenCalledWith("image-1", {
    source_snapshot: "updated",
    new_name: "win11-vnc",
    set_computer_name: true,
    static_address: true,
  });
  expect(mocks.fetchMasters).toHaveBeenCalled();
});

it("keeps the dialog open and shows why the server refused", async () => {
  mocks.addClientTools.mockRejectedValue(new Error("Windows was not shut down cleanly"));
  const onClose = vi.fn();
  render(<ClientToolsModal image={image} onClose={onClose} />);
  fireEvent.click(screen.getByRole("button", { name: "Create image" }));
  await waitFor(() =>
    expect(mocks.error).toHaveBeenCalledWith(
      "Image Management",
      "Could not add UltraVNC: Windows was not shut down cleanly"
    )
  );
  expect(onClose).not.toHaveBeenCalled();
});
