import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import ResizeImageModal from "./ResizeImageModal";

const mocks = vi.hoisted(() => ({
  resizeImage: vi.fn(),
  fetchMasters: vi.fn(),
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("@/api/modules/images", () => ({ resizeImage: mocks.resizeImage }));
vi.mock("@/store/useAppStore", () => ({
  useAppStore: (selector) => selector({ fetchMasters: mocks.fetchMasters }),
}));
vi.mock("@/store/useToastStore", () => ({
  useToastStore: () => ({ success: mocks.success, error: mocks.error }),
}));

const image = { id: "image-1", name: "pool/win11", size_gb: 50, status: "ready" };

beforeEach(() => vi.clearAllMocks());

it("submits a larger size and refreshes the image list", async () => {
  mocks.resizeImage.mockResolvedValue({ ...image, size_gb: 100 });
  const setOpenResizeModal = vi.fn();

  render(
    <ResizeImageModal
      openResizeModal
      setOpenResizeModal={setOpenResizeModal}
      selectedImage={image}
    />
  );

  fireEvent.change(screen.getByLabelText("New size (GB)"), {
    target: { value: "100" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Increase Size" }));

  await waitFor(() =>
    expect(mocks.resizeImage).toHaveBeenCalledWith("image-1", 100)
  );
  expect(mocks.fetchMasters).toHaveBeenCalled();
  expect(setOpenResizeModal).toHaveBeenCalledWith(false);
});

it("rejects a size that is not larger than the current size", async () => {
  render(
    <ResizeImageModal
      openResizeModal
      setOpenResizeModal={vi.fn()}
      selectedImage={image}
    />
  );

  fireEvent.change(screen.getByLabelText("New size (GB)"), {
    target: { value: "50" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Increase Size" }));

  expect(
    await screen.findByText("Size must be greater than the current 50 GB")
  ).toBeInTheDocument();
  expect(mocks.resizeImage).not.toHaveBeenCalled();
});

it("keeps the form and entered size on failure, then allows retry", async () => {
  mocks.resizeImage.mockRejectedValueOnce(new Error("Storage unavailable"))
    .mockResolvedValueOnce({ ...image, size_gb: 100 });
  const setOpenResizeModal = vi.fn();
  render(<ResizeImageModal openResizeModal setOpenResizeModal={setOpenResizeModal} selectedImage={image} />);
  const input = screen.getByLabelText("New size (GB)");
  fireEvent.change(input, { target: { value: "100" } });
  fireEvent.click(screen.getByRole("button", { name: "Increase Size" }));
  await waitFor(() => expect(mocks.error).toHaveBeenCalledWith("Image Management", "Failed to resize image: Storage unavailable"));
  expect(input).toHaveValue(100);
  expect(mocks.fetchMasters).not.toHaveBeenCalled();
  expect(setOpenResizeModal).not.toHaveBeenCalled();

  fireEvent.click(screen.getByRole("button", { name: "Increase Size" }));
  await waitFor(() => expect(setOpenResizeModal).toHaveBeenCalledWith(false));
  expect(mocks.resizeImage.mock.calls).toEqual([["image-1", 100], ["image-1", 100]]);
  expect(mocks.fetchMasters).toHaveBeenCalledOnce();
});
