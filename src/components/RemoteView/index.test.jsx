import { cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import RemoteView from "./index";

const mocks = vi.hoisted(() => ({ apiRequest: vi.fn(), viewers: [], clients: [], metrics: null, fetchClients: vi.fn() }));

vi.mock("@/api/client", () => ({ apiRequest: mocks.apiRequest }));
vi.mock("@/store/useAppStore", () => ({
  useAppStore: (select) => select({ clients: mocks.clients, fetchClients: mocks.fetchClients }),
}));
vi.mock("@/hooks/useClientMetrics", () => ({ useClientMetrics: () => mocks.metrics }));
vi.mock("@novnc/novnc", () => ({
  default: class extends EventTarget {
    constructor(_element, url) {
      super();
      this.path = new URL(url).pathname;
      this.closed = false;
      mocks.viewers.push(this);
      queueMicrotask(() => this.dispatchEvent(new Event("connect")));
    }
    disconnect() {
      this.closed = true;
    }
  },
}));

const setConsoles = (consoles) =>
  mocks.apiRequest.mockImplementation(async (path) =>
    path === "/api/remote-consoles" ? consoles : { password: "test-vnc" });

beforeEach(() => {
  vi.stubGlobal("IntersectionObserver", undefined);
  mocks.viewers.length = 0;
  mocks.metrics = null;
  mocks.clients = [
    { id: "a", name: "PC001", ip: "192.0.2.1", status: "online" },
    { id: "b", name: "PC002", ip: "192.0.2.2", status: "offline" },
    { id: "c", name: "PC003", ip: "192.0.2.3", status: "offline" },
    { id: "d", name: "PC004", ip: "192.0.2.4", status: "online" },
  ];
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it("previews online clients and WinPE sessions without sending input", async () => {
  setConsoles([
    { client_id: "a", kind: "client", session_id: null },
    { client_id: "b", kind: "winpe", session_id: "s1" },
    { client_id: "c", kind: "client", session_id: null },
  ]);
  render(<RemoteView />);
  await waitFor(() => expect(mocks.viewers).toHaveLength(2));
  expect(mocks.viewers.map((viewer) => viewer.path).sort()).toEqual(["/ws/client-console/a", "/ws/winpe-console/s1"]);
  expect(mocks.viewers.every((viewer) => viewer.viewOnly)).toBe(true);
  const list = within(screen.getByRole("list", { name: "Client previews" }));
  expect(list.queryByText("PC003")).not.toBeInTheDocument();
  // Online without a console: listed, but there is nothing to open.
  expect(list.getByText("PC004")).toBeInTheDocument();
  expect(list.getByRole("button", { name: "Open console: PC004" })).toBeDisabled();
});

it("trusts the live status over the one stored with the client", async () => {
  mocks.clients = [
    { id: "a", name: "PC001", ip: "192.0.2.1", status: "ready" },
    { id: "b", name: "PC002", ip: "192.0.2.2", status: "online" },
  ];
  mocks.metrics = {
    "192.0.2.1": { ip: "192.0.2.1", status: "Online" },
    "192.0.2.2": { ip: "192.0.2.2", status: "Offline" },
  };
  setConsoles([{ client_id: "a", kind: "client", session_id: null }]);
  render(<RemoteView />);
  await waitFor(() => expect(mocks.viewers).toHaveLength(1));
  expect(mocks.viewers[0].path).toBe("/ws/client-console/a");
  expect(screen.queryByText("PC002")).not.toBeInTheDocument();
});

it("replaces the preview with a controllable console and resumes it afterwards", async () => {
  setConsoles([{ client_id: "a", kind: "client", session_id: null }]);
  const user = userEvent.setup();
  render(<RemoteView />);
  await waitFor(() => expect(mocks.viewers).toHaveLength(1));
  await user.click(screen.getByRole("button", { name: "Open console: PC001" }));
  await waitFor(() => expect(mocks.viewers).toHaveLength(2));
  expect(mocks.viewers[0].closed).toBe(true);
  expect(mocks.viewers[1].viewOnly).toBeUndefined();
  await user.click(await screen.findByRole("button", { name: "Close console" }));
  await waitFor(() => expect(mocks.viewers).toHaveLength(3));
  expect(mocks.viewers[1].closed).toBe(true);
  expect(mocks.viewers[2].viewOnly).toBe(true);
});

it("explains an empty page", async () => {
  mocks.clients = [];
  setConsoles([]);
  render(<RemoteView />);
  expect(await screen.findByText(/No client is online/)).toBeInTheDocument();
});
