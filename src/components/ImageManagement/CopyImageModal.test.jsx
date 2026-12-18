import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import CopyImageModal from "./CopyImageModal";

const mocks = vi.hoisted(() => ({ list: vi.fn(), start: vi.fn(), refresh: vi.fn(), toast: vi.fn() }));
vi.mock("@/api/modules/images", () => ({
  listImageCopies: mocks.list,
  copyImage: mocks.start,
  cancelImageCopy: vi.fn(),
}));
vi.mock("@/store/useAppStore", () => ({
  useAppStore: (select) => select({ fetchMasters: mocks.refresh }),
}));
vi.mock("@/store/useToastStore", () => ({
  useToastStore: () => ({ success: mocks.toast, error: mocks.toast }),
}));

const source = { id: "image-a", name: "tank/source", status: "ready" };
const job = (state) => ({
  id: "copy-1",
  source_image_id: source.id,
  destination_name: "tank/copy",
  state,
  total_bytes: 100,
  bytes_copied: 75,
});
const advance = (ms) => act(() => vi.advanceTimersByTimeAsync(ms));
const openDialog = () => render(<CopyImageModal openCopyModal setOpenCopyModal={vi.fn()} selectedImage={source} />);

beforeEach(() => {
  vi.resetAllMocks();
  vi.useFakeTimers();
});
afterEach(() => vi.useRealTimers());

it("starts a copy, polls while running, and refreshes the catalog once on completion", async () => {
  mocks.start.mockResolvedValue(job("running"));
  mocks.list.mockResolvedValueOnce([])
    .mockResolvedValueOnce([job("running")])
    .mockResolvedValue([job("completed")]);
  openDialog();
  await advance(0);
  await advance(4000);
  expect(mocks.list).toHaveBeenCalledTimes(1);

  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Start copy" })));
  expect(mocks.start).toHaveBeenCalledWith(source.id, null);
  expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "75");
  expect(screen.getByRole("button", { name: "Start copy" })).toBeDisabled();
  expect(mocks.list).toHaveBeenCalledTimes(2);

  await advance(2000);
  expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "100");
  expect(mocks.refresh).toHaveBeenCalledTimes(1);
  await advance(8000);
  expect(mocks.list).toHaveBeenCalledTimes(3);
  expect(mocks.refresh).toHaveBeenCalledTimes(1);
});

it("retries listing without reporting an accepted copy as a failed start", async () => {
  mocks.start.mockResolvedValue(job("running"));
  mocks.list.mockResolvedValueOnce([])
    .mockRejectedValueOnce(new Error("Status unavailable"))
    .mockResolvedValue([job("running")]);
  openDialog();
  await advance(0);
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Start copy" })));
  expect(screen.getByRole("alert")).toHaveTextContent("Status unavailable");
  expect(screen.getByRole("button", { name: "Start copy" })).toBeDisabled();
  expect(mocks.toast.mock.calls).toEqual([["Image copy", "Copy to tank/copy started."]]);

  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry" })));
  expect(screen.getByRole("progressbar")).toHaveAccessibleName("Copy progress for tank/copy");
  expect(mocks.start).toHaveBeenCalledTimes(1);
});
