import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";
import { getClientBootLoader, setClientBootLoader } from "@/api/modules/clients";
import BootLoaderSection from "./BootLoaderSection";

const toast = vi.hoisted(() => ({ success: vi.fn(), info: vi.fn() }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => toast }));
vi.mock("@/api/modules/clients", () => ({
  getClientBootLoader: vi.fn(),
  setClientBootLoader: vi.fn(),
}));

beforeEach(() => {
  vi.clearAllMocks();
  getClientBootLoader.mockResolvedValue({ boot_loader: "default" });
});

it("applies a patched loader and warns about Secure Boot", async () => {
  const user = userEvent.setup();
  setClientBootLoader.mockResolvedValue({ boot_loader: "patched_snponly", note: null });
  render(<BootLoaderSection clientId="pc1" />);
  const select = screen.getByLabelText("UEFI boot file");
  await waitFor(() => expect(select).toBeEnabled());
  expect(screen.queryByText(/Secure Boot off/)).not.toBeInTheDocument();

  await user.selectOptions(select, "patched_snponly");
  expect(screen.getByText(/Secure Boot off/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Apply" }));

  expect(setClientBootLoader).toHaveBeenCalledWith("pc1", "patched_snponly");
  await waitFor(() => expect(toast.success).toHaveBeenCalled());
  expect(screen.getByRole("button", { name: "Apply" })).toBeDisabled();
});

it("shows why a choice was refused and lets it be retried", async () => {
  const user = userEvent.setup();
  setClientBootLoader.mockRejectedValue(new Error("files are not installed"));
  render(<BootLoaderSection clientId="pc1" />);
  const select = screen.getByLabelText("UEFI boot file");
  await waitFor(() => expect(select).toBeEnabled());
  await user.selectOptions(select, "patched_ipxe");
  await user.click(screen.getByRole("button", { name: "Apply" }));

  expect(await screen.findByText("files are not installed")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Apply" })).toBeEnabled();
});
