import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import ImageSshModal from "./ImageSshModal";
import { getImageSshSettings, saveImageSshSettings } from "@/api/modules/images";

vi.mock("@/api/modules/images", () => ({
  getImageSshSettings: vi.fn(),
  saveImageSshSettings: vi.fn(),
}));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ success: vi.fn() }) }));

it("shows saved settings without filling the password and can remove it", async () => {
  getImageSshSettings.mockResolvedValue({ username: "lab-user", password_configured: true });
  saveImageSshSettings.mockResolvedValue("");
  render(<ImageSshModal image={{ id: "image", name: "Windows image" }} onClose={vi.fn()} />);
  expect(await screen.findByLabelText("SSH username")).toHaveValue("lab-user");
  expect(screen.getByLabelText("SSH password")).toHaveValue("");
  fireEvent.click(screen.getByLabelText("Remove saved password"));
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(saveImageSshSettings).toHaveBeenCalledWith("image", {
    username: "lab-user",
    password: undefined,
    clear_password: true,
  }));
});
