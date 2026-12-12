import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useForm } from "react-hook-form";
import { beforeEach, expect, it, vi } from "vitest";
import { apiRequest } from "@/api/client";
import DHCPForm from "./DHCPForm";
import LiveBootForm from "./LiveBootForm";

const confirm = vi.hoisted(() => vi.fn());
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => confirm }));
vi.mock("@/api/client", () => ({ apiRequest: vi.fn() }));
vi.mock("@/store/useToastStore", () => ({ useToastStore: () => ({ success: vi.fn(), error: vi.fn() }) }));

const defaults = { enabled: false };
function Form({ live = false }) {
  const methods = useForm({ defaultValues: live ? { entries: [] } : defaults });
  const Component = live ? LiveBootForm : DHCPForm;
  return <Component {...methods} errors={{}} config={defaults} />;
}

beforeEach(() => {
  apiRequest.mockReset().mockResolvedValue({ active: false });
  confirm.mockReset();
});

it("shows progress then fills both matching shim paths without submitting DHCP", async () => {
  render(<Form />);
  await screen.findByText(/Proxy DHCP · Off/);
  let finish;
  apiRequest.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  fireEvent.click(screen.getByLabelText(/Use the signed/));
  fireEvent.click(screen.getByText("Install and fill bootloader paths"));
  expect(screen.getByRole("progressbar")).toBeInTheDocument();
  finish({ directory: "ipxe-2.0.0" });
  expect(await screen.findByDisplayValue("ipxe-2.0.0/arm64-sb/snponly-shimaa64.efi")).toBeInTheDocument();
  expect(screen.getByDisplayValue("ipxe-2.0.0/x86_64-sb/snponly-shimx64.efi")).toBeInTheDocument();
  expect(apiRequest).toHaveBeenCalledTimes(2);
});

it("requires confirmation for proxy changes and reports a failed activation", async () => {
  render(<Form />);
  await screen.findByText(/Proxy DHCP · Off/);
  const activate = screen.getByRole("button", { name: "Activate proxy DHCP" });
  confirm.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  fireEvent.click(activate);
  await waitFor(() => expect(confirm).toHaveBeenCalledOnce());
  expect(apiRequest).toHaveBeenCalledTimes(1);
  apiRequest.mockRejectedValueOnce(new Error("ISC DHCP is active"));
  fireEvent.click(activate);
  expect(await screen.findByRole("alert")).toHaveTextContent("ISC DHCP is active");
  expect(activate).toBeEnabled();
});

it("uses the server cache URL and the selected distribution ID", async () => {
  render(<Form live />);
  apiRequest.mockResolvedValueOnce({ base: "http://mirror/live-cache" });
  fireEvent.change(screen.getByLabelText("Distribution"), { target: { value: "alpine-arm64" } });
  fireEvent.click(screen.getByText("Cache and add distribution"));
  expect(await screen.findByDisplayValue("http://mirror/live-cache/alpine-arm64/kernel")).toBeInTheDocument();
  expect(JSON.parse(apiRequest.mock.calls[0][1].body)).toEqual({ action: "cache", id: "alpine-arm64" });
});
