import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import ImageManagement from "./index";
const state = vi.hoisted(() => ({
  imageCatalog: [], datasets: [], zpools: ["diskless"],
  mastersError: null, mastersLoaded: true, role: "admin",
  fetchMasters: vi.fn(), fetchImages: vi.fn(), fetchDatasets: vi.fn(),
}));
vi.mock("../../store/useAppStore", () => ({ useAppStore: (selector) => selector(state) }));
vi.mock("@/contexts/auth", () => ({ useAuth: () => ({ user: { role: state.role } }) }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ error: vi.fn(), success: vi.fn() }) }));
vi.mock("react-router-dom", () => ({ Link: ({ children }) => <a>{children}</a> }));
vi.mock("./ImagesList", () => ({ ImagesList: () => null }));
vi.mock("./CreateImageModal", () => ({ default: () => null }));
vi.mock("./WindowsServicingModal", () => ({ default: () => null }));
it("loads image datasets when opened directly", async () => {
  render(<ImageManagement />);
  await waitFor(() => expect(state.fetchDatasets).toHaveBeenCalledWith("diskless"));
  expect(screen.getByRole("button", { name: "Create Image" })).toBeDisabled();
});

it("keeps the image page actions inside a responsive action group", () => {
  const originalCatalog = state.imageCatalog;
  state.imageCatalog = [{ id: "image-1", name: "ubuntu" }];
  const { container } = render(<ImageManagement />);
  const actions = container.querySelector('[data-testid="image-page-actions"]');
  expect(actions).toHaveClass("grid-cols-2", "sm:flex");
  expect(screen.getByRole("button", { name: "Windows Servicing" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Import Existing" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Create Image" })).toBeInTheDocument();
  state.imageCatalog = originalCatalog;
});

it("shows an image load error and retry action instead of the empty state", () => {
  state.imageCatalog = [];
  state.mastersError = "Image catalog unavailable";
  state.fetchMasters.mockClear();
  render(<ImageManagement />);

  expect(screen.getByRole("alert")).toHaveTextContent("Image catalog unavailable");
  expect(screen.queryByText("No Images Available")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(state.fetchMasters).toHaveBeenCalledOnce();
  state.mastersError = null;
});

it("shows admin-only image tools as disabled with an explanation for other users", () => {
  state.role = "user";
  render(<ImageManagement />);
  const hint = screen.getByText(/Administrator required for Windows Servicing and Linux Image Builder/);
  for (const name of ["Windows Servicing", "Linux Image Builder"]) {
    const button = screen.getByRole("button", { name });
    expect(button).toBeDisabled();
    expect(button).toHaveAccessibleDescription(hint.textContent);
  }
  state.role = "admin";
});

it("shows a loading skeleton instead of the empty state until the first image load finishes", () => {
  state.imageCatalog = [];
  state.mastersLoaded = false;
  const { rerender } = render(<ImageManagement />);
  expect(screen.getByRole("status", { name: "Loading images" })).toBeInTheDocument();
  expect(screen.queryByText("No images available")).not.toBeInTheDocument();

  state.mastersLoaded = true;
  rerender(<ImageManagement />);
  expect(screen.queryByRole("status", { name: "Loading images" })).not.toBeInTheDocument();
  expect(screen.getByText("No images available")).toBeInTheDocument();
});

it("keeps the load error and Retry instead of a skeleton when the first load fails", () => {
  state.imageCatalog = [];
  state.mastersLoaded = true;
  state.mastersError = "Image catalog unavailable";
  render(<ImageManagement />);
  expect(screen.getByRole("alert")).toHaveTextContent("Image catalog unavailable");
  expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  expect(screen.queryByRole("status", { name: "Loading images" })).not.toBeInTheDocument();
  state.mastersError = null;
});
