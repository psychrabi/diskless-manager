import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { expect, it, vi } from "vitest";
import { uploadImage } from "@/api/modules/images";
import UploadImageDialog from "./UploadImageDialog";

vi.mock("@/api/modules/images", () => ({ uploadImage: vi.fn() }));

it("shows conversion after the upload and refreshes when the server finishes", async () => {
  const onClose = vi.fn();
  const onUploaded = vi.fn();
  let complete;
  uploadImage.mockImplementation((_request, onProgress) => {
    onProgress(1);
    return new Promise((resolve) => { complete = resolve; });
  });
  const router = createMemoryRouter([{
    path: "/",
    element: <UploadImageDialog onClose={onClose} onUploaded={onUploaded} />,
  }]);
  render(<RouterProvider router={router} />);
  fireEvent.change(screen.getByLabelText("Image name"), { target: { value: "master" } });
  fireEvent.change(screen.getByLabelText("Disk image"), {
    target: { files: [new File(["data"], "disk.raw")] },
  });
  fireEvent.submit(screen.getByRole("button", { name: "Upload image" }).closest("form"));
  expect(screen.getByRole("status")).toHaveTextContent("Converting image");
  expect(onUploaded).not.toHaveBeenCalled();

  await act(async () => complete({ id: "new-image" }));
  await waitFor(() => expect(onUploaded).toHaveBeenCalledOnce());
  expect(onClose).toHaveBeenCalledOnce();
});
