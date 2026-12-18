import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import ClientConsoleDialog from "./ClientConsoleDialog";

const { apiRequest, connect } = vi.hoisted(() => ({ apiRequest: vi.fn(), connect: vi.fn() }));

vi.mock("@/api/client", () => ({ apiRequest }));
vi.mock("@novnc/novnc", () => ({
  default: class extends EventTarget {
    constructor(element, url, options) {
      super();
      connect(element, url, options);
      queueMicrotask(() => this.dispatchEvent(new Event("connect")));
    }
    disconnect() {}
  },
}));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  localStorage.removeItem("authToken");
});

it("relays the client console through its own credentials and socket", async () => {
  localStorage.setItem("authToken", "test-token");
  apiRequest.mockResolvedValue({ password: "Abcd1234" });
  render(<ClientConsoleDialog client={{ id: "pc 1", name: "PC001" }} isOpen onClose={() => {}} />);

  await screen.findByText("Connected to PC001");
  expect(apiRequest).toHaveBeenCalledWith("/api/clients/pc%201/console");
  const [, url, options] = connect.mock.calls[0];
  expect(new URL(url).pathname).toBe("/ws/client-console/pc%201");
  expect(options).toEqual({
    credentials: { password: "Abcd1234" },
    wsProtocols: ["diskless-auth", "test-token"],
  });
});

it("shows why the console is unavailable", async () => {
  apiRequest.mockRejectedValue(new Error("This client has not registered a console."));
  render(<ClientConsoleDialog client={{ id: "pc1", name: "PC001" }} isOpen onClose={() => {}} />);

  expect(await screen.findByText("This client has not registered a console.")).toBeTruthy();
  expect(connect).not.toHaveBeenCalled();
});
