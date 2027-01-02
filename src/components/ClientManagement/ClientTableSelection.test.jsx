import { act, fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { MetricsContext } from "@/contexts/metrics-context";
import { useAppStore } from "@/store/useAppStore";
import ClientTable from "./ClientTable";

vi.mock("./ControlActionButtons", () => ({ default: () => null }));

vi.mock("react-virtuoso", () => ({
  TableVirtuoso: ({ data, itemContent }) => (
    <table><tbody>{data.map((client, index) => <tr key={client.id}>{itemContent(index, client)}</tr>)}</tbody></table>
  ),
}));

it("selects all filtered clients and prunes selection when a client disappears", () => {
  const previous = useAppStore.getState().clients;
  const first = { id: "1", name: "First", ip: "192.0.2.1" };
  const second = { id: "2", name: "Second", ip: "192.0.2.2" };
  useAppStore.setState({ clients: [first, second] });
  const view = render(
    <MetricsContext.Provider value={{ isConnected: true, metrics: { clients: [] } }}>
      <div id="main-content" />
      <ClientTable groups={[{ id: "lab", name: "Lab", client_ids: ["1"] }]} />
    </MetricsContext.Provider>,
  );
  try {
    const filter = screen.getByRole("combobox", { name: "Filter clients by group" });
    fireEvent.change(filter, { target: { value: "lab" } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select all shown clients" }));
    expect(screen.getByText("1 shown selected")).toBeInTheDocument();
    expect(screen.queryByRole("checkbox", { name: "Select Second" })).toBeNull();
    fireEvent.change(filter, { target: { value: "none" } });
    expect(screen.getByText("0 shown selected · 1 hidden and excluded")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Wake" })).toBeDisabled();
    act(() => useAppStore.setState({ clients: [second] }));
    act(() => useAppStore.setState({ clients: [first, second] }));
    fireEvent.change(filter, { target: { value: "" } });
    expect(screen.queryByRole("button", { name: "Clear selection" })).toBeNull();
  } finally {
    view.unmount();
    useAppStore.setState({ clients: previous });
  }
});
