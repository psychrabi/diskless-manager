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
  os_type: "windows",
  // Listed by name, as the server sends them: "updated" is the newest, not the last.
  snapshots: [
    { name: "installed", created: "2026-01-01T00:00:00+00:00" },
    { name: "updated", created: "2026-02-01T00:00:00+00:00" },
    { name: "zeroed", created: "2026-01-15T00:00:00+00:00" },
  ],
};

beforeEach(() => vi.clearAllMocks());

it("adds a snapshot built on the newest one with the chosen setup", async () => {
  mocks.addClientTools.mockResolvedValue({ id: "image-2" });
  const onClose = vi.fn();
  render(<ClientToolsModal image={image} onClose={onClose} />);

  expect(screen.getByLabelText("New snapshot name")).toHaveValue("client-tools");
  fireEvent.click(screen.getByLabelText("Use the DHCP address as a static address"));
  fireEvent.click(screen.getByRole("button", { name: "Add snapshot" }));

  await waitFor(() => expect(onClose).toHaveBeenCalled());
  expect(mocks.addClientTools).toHaveBeenCalledWith("image-1", {
    source_snapshot: "updated",
    snapshot_name: "client-tools",
    set_computer_name: true,
    static_address: true,
  });
  expect(mocks.fetchMasters).toHaveBeenCalled();
});

it("keeps the dialog open and shows why the server refused", async () => {
  mocks.addClientTools.mockRejectedValue(new Error("Windows was not shut down cleanly"));
  const onClose = vi.fn();
  render(<ClientToolsModal image={image} onClose={onClose} />);
  fireEvent.click(screen.getByRole("button", { name: "Add snapshot" }));
  await waitFor(() =>
    expect(mocks.error).toHaveBeenCalledWith(
      "Image Management",
      "Could not add Diskless Client: Windows was not shut down cleanly"
    )
  );
  expect(onClose).not.toHaveBeenCalled();
});

it("offers no Windows options for a Linux image", async () => {
  mocks.addClientTools.mockResolvedValue({ id: "image-3" });
  const onClose = vi.fn();
  render(<ClientToolsModal image={{ ...image, name: "pool/images/kubuntu", os_type: "linux" }} onClose={onClose} />);
  expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Add snapshot" }));
  await waitFor(() => expect(onClose).toHaveBeenCalled());
  expect(mocks.addClientTools).toHaveBeenCalledWith("image-1", {
    source_snapshot: "updated",
    snapshot_name: "client-tools",
    set_computer_name: false,
    static_address: false,
  });
});
