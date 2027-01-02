import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { getLogs, clearLogs, getLogDates } from "@/api/modules/logs";
import AppLogs from "./AppLogs";

const auth = vi.hoisted(() => ({ role: "admin" }));
vi.mock("@/contexts/auth", () => ({ useAuth: () => ({ user: { role: auth.role } }) }));
const confirm = vi.hoisted(() => vi.fn());
vi.mock("@/contexts/confirmDialog", () => ({ useConfirm: () => confirm }));
vi.mock("@/api/modules/logs", () => ({ getLogs: vi.fn(), getLogDates: vi.fn().mockResolvedValue({ dates: [] }), clearLogs: vi.fn().mockResolvedValue({}) }));

it("preserves captured logs when clearing is declined and clears only after confirmation", async () => {
  const user = userEvent.setup();
  clearLogs.mockClear();
  getLogs.mockResolvedValue({ text: "Synthetic diagnostic entry" });
  render(<AppLogs />);
  await screen.findByText("Synthetic diagnostic entry");
  confirm.mockResolvedValue(false);
  await user.click(screen.getByRole("button", { name: "Clear logs" }));
  expect(clearLogs).not.toHaveBeenCalled();
  confirm.mockResolvedValue(true);
  getLogs.mockResolvedValue({ text: "" });
  await user.click(screen.getByRole("button", { name: "Clear logs" }));
  await waitFor(() => expect(clearLogs).toHaveBeenCalledOnce());
  expect(await screen.findByText("No log entries yet.")).toBeVisible();
  expect(screen.getByRole("button", { name: "Clear logs" })).toBeDisabled();
});

it("filters entire entries and loads the selected application day and line count", async () => {
  const user = userEvent.setup();
  getLogDates.mockResolvedValue({ dates: ["2026-12-18"] });
  getLogs.mockResolvedValue({ text: [
    "2026-12-18T10:00:00Z  WARN discovery: scan failed",
    "  diagnostic <em>details</em>",
    "2026-12-18T10:01:00Z  INFO discovery: scan complete",
    "  other details",
  ].join("\n") });
  render(<AppLogs />);
  const output = screen.getByLabelText("Log output");
  await waitFor(() => expect(output).toHaveTextContent("scan complete"));
  await user.type(screen.getByRole("searchbox", { name: "Filter text" }), "DETAILS");
  await user.selectOptions(screen.getByLabelText("Level"), "WARN");
  expect(output).toHaveTextContent("scan failed");
  expect(output).toHaveTextContent("<em>details</em>");
  expect(output.querySelector("em")).toBeNull();
  expect(output).not.toHaveTextContent("scan complete");
  await user.selectOptions(screen.getByLabelText("Lines"), "250");
  await user.selectOptions(screen.getByLabelText("Day"), "2026-12-18");
  await waitFor(() => expect(getLogs).toHaveBeenLastCalledWith(null, 250, "2026-12-18"));
});

it("shows the current UTC date as Today with clear and follow available", async () => {
  getLogDates.mockResolvedValue({ today: "2027-01-02", dates: ["2027-01-01", "2027-01-02"] });
  getLogs.mockResolvedValue({ text: "Current output" });
  render(<AppLogs />);
  expect(await screen.findByRole("option", { name: "2027-01-01" })).toBeVisible();
  expect(screen.queryByRole("option", { name: "2027-01-02" })).toBeNull();
  expect(screen.getByLabelText("Day")).toHaveValue("");
  await screen.findByText("Current output");
  expect(screen.getByRole("button", { name: "Clear logs" })).toBeEnabled();
  expect(screen.getByLabelText("Live follow")).toBeEnabled();
});

it("offers clearing to administrators only", async () => {
  auth.role = "user";
  try {
    getLogs.mockResolvedValue({ text: "Current output" });
    render(<AppLogs />);
    await screen.findByText("Current output");
    expect(screen.getByRole("button", { name: "Refresh" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Clear logs" })).toBeNull();
  } finally {
    auth.role = "admin";
  }
});
