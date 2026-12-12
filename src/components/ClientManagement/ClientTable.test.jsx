import { act, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { getClientIoMetrics } from "@/api/modules/dashboard";
import { MetricsContext } from "@/contexts/metrics-context";
import { useAppStore } from "@/store/useAppStore";
import ClientTable from "./ClientTable";

vi.mock("@/api/modules/dashboard", () => ({ getClientIoMetrics: vi.fn() }));
vi.mock("react-virtuoso", () => ({
  TableVirtuoso: ({ data }) => data.map((client) => (
    <div key={client.id}>{client.name}: {client.status}</div>
  )),
}));

it("updates both status transitions when the metrics socket is disconnected", async () => {
  vi.useFakeTimers();
  const previousClients = useAppStore.getState().clients;
  const client = { id: "1", name: "PC001", ip: "192.0.2.1", status: "Offline" };
  useAppStore.setState({ clients: [client] });
  vi.mocked(getClientIoMetrics)
    .mockResolvedValueOnce({ clients: [{ ip: client.ip, status: "Online" }] })
    .mockResolvedValueOnce({ clients: [{ ip: client.ip, status: "Offline" }] });
  const view = render(
    <MetricsContext.Provider value={{ isConnected: false, metrics: { clients: [{ ...client, status: "Online" }] } }}>
      <div id="main-content" />
      <ClientTable />
    </MetricsContext.Provider>,
  );
  try {
    await act(async () => {});
    expect(screen.getByText("PC001: Online")).toBeInTheDocument();
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(screen.getByText("PC001: Offline")).toBeInTheDocument();
  } finally {
    view.unmount();
    useAppStore.setState({ clients: previousClients });
    vi.useRealTimers();
  }
});
