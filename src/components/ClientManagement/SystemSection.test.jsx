import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { configureDisklessClient, getDisklessClient, sendDisklessClientMessage } from "@/api/modules/clients";
import SystemSection from "./SystemSection";

vi.mock("@/api/modules/clients", () => ({
  getDisklessClient: vi.fn(),
  configureDisklessClient: vi.fn(),
  sendDisklessClientMessage: vi.fn(),
}));

const GB = 1024 ** 3;
const view = (changes = {}) => ({
  server_url: "http://192.0.2.1:4237",
  status: {
    online: true,
    seen_at: "2026-12-24T12:00:00Z",
    version: "1.0.0",
    problems: [],
    settings: { ssh: null, remote_access: true },
    details: {
      hostname: "pc001",
      os: "Kubuntu 26.04 LTS",
      kernel: "7.0.0",
      desktop: "KDE (wayland)",
      users: ["sam"],
      uptime_seconds: 3720,
      load: 0.5,
      threads: 8,
      memory_total: 16 * GB,
      memory_available: 12 * GB,
      ssh: "stopped",
      shows_messages: true,
    },
    ...changes,
  },
});

beforeEach(() => {
  getDisklessClient.mockReset();
  configureDisklessClient.mockReset();
  sendDisklessClientMessage.mockReset();
});
afterEach(cleanup);

it("shows the running system and turns SSH on", async () => {
  const user = userEvent.setup();
  getDisklessClient.mockResolvedValue(view());
  configureDisklessClient.mockResolvedValue(view({ settings: { ssh: true, remote_access: true } }));
  render(<SystemSection clientId="pc1" />);
  expect(await screen.findByText("Kubuntu 26.04 LTS")).toBeInTheDocument();
  expect(screen.getByText("KDE (wayland)")).toBeInTheDocument();
  expect(screen.getByText("1 h 2 min")).toBeInTheDocument();
  expect(screen.getByText("4.0 GB of 16.0 GB")).toBeInTheDocument();
  expect(screen.getByText("Now: Off")).toBeInTheDocument();

  await user.click(screen.getByRole("checkbox", { name: "Allow SSH sign-in" }));
  expect(configureDisklessClient).toHaveBeenCalledWith("pc1", { ssh: true });
  expect(await screen.findByText("Applying…")).toBeInTheDocument();
});

it("shows why a change failed", async () => {
  getDisklessClient.mockResolvedValue(view({
    problems: ["OpenSSH server is not installed in this image"],
    settings: { ssh: true, remote_access: false },
  }));
  render(<SystemSection clientId="pc1" />);
  expect(await screen.findByRole("alert")).toHaveTextContent("OpenSSH server is not installed");
  expect(screen.queryByText("Applying…")).not.toBeInTheDocument();
  expect(screen.getByRole("checkbox", { name: "Show the screen on the Remote page" })).not.toBeChecked();
});

it("marks an old report and explains how to install the client", async () => {
  getDisklessClient.mockResolvedValueOnce(view({ online: false }));
  const { unmount } = render(<SystemSection clientId="pc1" />);
  expect(await screen.findByText(/Not running\. Last seen/)).toBeInTheDocument();
  expect(screen.queryByText("Running for")).not.toBeInTheDocument();
  unmount();

  getDisklessClient.mockResolvedValueOnce({ status: null, server_url: "http://192.0.2.1:4237" });
  render(<SystemSection clientId="pc1" />);
  expect(await screen.findByText(/install --server http:\/\/192\.0\.2\.1:4237/)).toBeInTheDocument();
});

it("shows processor use and temperature only when the client reports them", async () => {
  const { details } = view().status;
  getDisklessClient.mockResolvedValueOnce(view({ details: { ...details, cpu_percent: 0, temperature_celsius: 61.4 } }));
  const { unmount } = render(<SystemSection clientId="pc1" />);
  expect(await screen.findByText("0%")).toBeInTheDocument();
  expect(screen.getByText("61 °C")).toBeInTheDocument();
  unmount();

  getDisklessClient.mockResolvedValueOnce(view());
  render(<SystemSection clientId="pc1" />);
  await screen.findByText("Kubuntu 26.04 LTS");
  expect(screen.queryByText(/°C/)).not.toBeInTheDocument();
});

it("sends a message and keeps the text when that fails", async () => {
  const user = userEvent.setup();
  getDisklessClient.mockResolvedValue(view());
  sendDisklessClientMessage.mockRejectedValueOnce(new Error("The client did not answer")).mockResolvedValueOnce("");
  render(<SystemSection clientId="pc1" />);
  const box = await screen.findByRole("textbox", { name: "Message to the user" });
  const send = screen.getByRole("button", { name: "Send message" });
  expect(send).toBeDisabled();

  await user.type(box, " Restarting soon ");
  await user.click(send);
  expect(await screen.findByRole("alert")).toHaveTextContent("The client did not answer");
  expect(box).toHaveValue(" Restarting soon ");

  await user.click(send);
  expect(sendDisklessClientMessage).toHaveBeenLastCalledWith("pc1", "Restarting soon");
  await waitFor(() => expect(box).toHaveValue(""));
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it.each([
  ["accepted", (send) => send.resolve(""), "status", /accepted the message/],
  ["failed", (send) => send.reject(new Error("It is unknown whether it was shown")), "alert", /unknown whether/],
])("keeps the result of a send that %s after the client went offline", async (_, finish, role, text) => {
  const user = userEvent.setup();
  const send = Promise.withResolvers();
  getDisklessClient.mockResolvedValueOnce(view()).mockResolvedValue(view({ online: false }));
  sendDisklessClientMessage.mockReturnValueOnce(send.promise);
  render(<SystemSection clientId="pc1" />);
  await user.type(await screen.findByRole("textbox", { name: "Message to the user" }), "Restarting");
  await user.click(screen.getByRole("button", { name: "Send message" }));

  await user.click(screen.getByRole("button", { name: "Refresh system details" }));
  await screen.findByText(/Not running\. Last seen/);
  expect(screen.getByRole("textbox", { name: "Message to the user" })).toBeDisabled();
  finish(send);
  expect(await screen.findByText(text)).toHaveAttribute("role", role);
  expect(screen.getByRole("button", { name: "Send message" })).toBeDisabled();

  await user.click(screen.getByRole("button", { name: "Dismiss" }));
  expect(screen.queryByRole("textbox", { name: "Message to the user" })).not.toBeInTheDocument();
});

it("offers messages only to running clients that can show them", async () => {
  const { details } = view().status;
  getDisklessClient.mockResolvedValueOnce(view({ details: { ...details, shows_messages: false } }));
  const { unmount } = render(<SystemSection clientId="pc1" />);
  expect(await screen.findByRole("textbox", { name: "Message to the user" })).toBeDisabled();
  expect(screen.getByText(/too old to show messages/)).toBeInTheDocument();
  unmount();

  getDisklessClient.mockResolvedValueOnce(view({ online: false }));
  render(<SystemSection clientId="pc1" />);
  await screen.findByText(/Not running\. Last seen/);
  expect(screen.queryByRole("textbox", { name: "Message to the user" })).not.toBeInTheDocument();
});
