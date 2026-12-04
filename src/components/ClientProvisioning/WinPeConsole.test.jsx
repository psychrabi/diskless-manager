import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import WinPeConsole from "./WinPeConsole";

const { apiRequest, connect, disconnect } = vi.hoisted(() => ({
  apiRequest: vi.fn(),
  connect: vi.fn(),
  disconnect: vi.fn(),
}));

vi.mock("@/api/client", () => ({ apiRequest }));
vi.mock("@novnc/novnc", () => ({
  default: class extends EventTarget {
    constructor(element, url, options) {
      super();
      connect(element, url, options);
      queueMicrotask(() => this.dispatchEvent(new Event("connect")));
    }
    disconnect() {
      disconnect();
    }
  },
}));

afterEach(() => {
  cleanup();
  localStorage.removeItem("authToken");
});

it("opens a session-scoped console and disconnects when closed", async () => {
  localStorage.setItem("authToken", "test-token");
  apiRequest.mockResolvedValue({ password: "test-vnc" });
  function TestConsole() {
    return <WinPeConsole sessionId="session-1" onClose={() => cleanup()} />;
  }
  render(<TestConsole />);
  await screen.findByText("Connected to WinPE");
  expect(apiRequest).toHaveBeenCalledWith("/api/installation-sessions/session-1/console");
  const [, url, options] = connect.mock.calls[0];
  expect(new URL(url).pathname).toBe("/ws/winpe-console/session-1");
  expect(new URL(url).search).toBe("");
  expect(options).toEqual({
    credentials: { password: "test-vnc" },
    wsProtocols: ["diskless-auth", "test-token"],
  });
  await userEvent.click(screen.getByRole("button", { name: "Close console" }));
  await waitFor(() => expect(disconnect).toHaveBeenCalledOnce());
});
