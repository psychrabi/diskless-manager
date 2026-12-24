import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { configureDisklessClient, getDisklessClient } from "@/api/modules/clients";
import SystemSection from "./SystemSection";

vi.mock("@/api/modules/clients", () => ({ getDisklessClient: vi.fn(), configureDisklessClient: vi.fn() }));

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
    },
    ...changes,
  },
});

beforeEach(() => {
  getDisklessClient.mockReset();
  configureDisklessClient.mockReset();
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
