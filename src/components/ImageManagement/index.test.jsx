import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import ImageManagement from "./index";
const state = vi.hoisted(() => ({
  imageCatalog: [], datasets: [], zpools: ["diskless"],
  mastersError: null, mastersLoaded: true, role: "admin",
  fetchMasters: vi.fn(), fetchImages: vi.fn(), fetchDatasets: vi.fn(),
  scan: vi.fn(), error: vi.fn(), success: vi.fn(),
}));
vi.mock("../../store/useAppStore", () => ({ useAppStore: (selector) => selector(state) }));
vi.mock("@/contexts/auth", () => ({ useAuth: () => ({ user: { role: state.role } }) }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ error: state.error, success: state.success }) }));
vi.mock("@/api/modules/images", () => ({ scanAndImportImages: state.scan }));
vi.mock("react-router-dom", () => ({ Link: ({ children }) => <a>{children}</a> }));
vi.mock("./ImagesList", () => ({ ImagesList: () => null }));
vi.mock("./CreateImageModal", () => ({ default: () => null }));
vi.mock("./WindowsServicingModal", () => ({
  default: ({ isOpen, onPrepared }) => isOpen && <button onClick={onPrepared}>Finish Windows preparation</button>,
}));
vi.mock("./LinuxImageBuilderModal", () => ({
  default: ({ isOpen, onChanged }) => isOpen && <button onClick={onChanged}>Finish Linux build</button>,
}));

beforeEach(() => {
  vi.resetAllMocks();
  state.imageCatalog = [];
  state.datasets = [];
  state.mastersError = null;
  state.mastersLoaded = true;
  state.role = "admin";
});

it("loads image datasets when opened directly", async () => {
  render(<ImageManagement />);
  await waitFor(() => expect(state.fetchDatasets).toHaveBeenCalledWith("diskless"));
  expect(screen.getByRole("button", { name: "Create Image" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Upload image" })).toBeDisabled();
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
  expect(screen.queryByRole("button", { name: "Upload image" })).not.toBeInTheDocument();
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

it.each([
  ["Windows Servicing", "Finish Windows preparation"],
  ["Linux Image Builder", "Finish Linux build"],
])("refreshes both image lists after %s without reloading datasets", async (tool, finishLabel) => {
  state.datasets = [{ disk_type: "image" }];
  render(<ImageManagement />);
  await waitFor(() => expect(state.fetchDatasets).toHaveBeenCalledOnce());
  fireEvent.click(screen.getByRole("button", { name: tool }));
  fireEvent.click(screen.getByRole("button", { name: finishLabel }));
  expect(state.fetchMasters).toHaveBeenCalledOnce();
  expect(state.fetchImages).toHaveBeenCalledOnce();
  expect(state.fetchDatasets).toHaveBeenCalledOnce();
});

it("refreshes both lists and reloads the active pool after importing images", async () => {
  state.scan.mockResolvedValue({ imported_masters: 2, imported_snapshots: 3 });
  render(<ImageManagement />);
  fireEvent.click(screen.getByRole("button", { name: "Import Existing" }));
  await waitFor(() => expect(state.success).toHaveBeenCalledWith(
    "Import Images", "Scanned ZFS pool: 2 image(s) and 3 snapshot(s) imported.",
  ));
  expect(state.fetchMasters).toHaveBeenCalledOnce();
  expect(state.fetchImages).toHaveBeenCalledOnce();
  expect(state.fetchDatasets.mock.calls).toEqual([["diskless"], ["diskless"]]);
});
