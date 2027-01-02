import { render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { apiRequest } from "@/api/client";
import SystemHealthCard from "./SystemHealthCard";

vi.mock("@/api/client", () => ({ apiRequest: vi.fn() }));

it("shows measured zero CPU usage and marks missing readings unavailable", async () => {
  apiRequest.mockResolvedValue({
    cpu_percent: 0,
    memory_percent: null,
    load_averages: [0.1, 0.2, 0.3],
    temperatures: [],
  });
  render(<SystemHealthCard />);
  const cpu = await screen.findByRole("progressbar", { name: "CPU usage" });
  expect(cpu).toHaveAttribute("aria-valuenow", "0");
  expect(screen.getByText("Memory usage unavailable")).toBeVisible();
  expect(screen.getByText("Temperatures unavailable")).toBeVisible();
  expect(screen.getByText(/0.10 \/ 0.20 \/ 0.30/)).toBeVisible();
});

it("shows an unavailable state when the health request fails", async () => {
  apiRequest.mockRejectedValue(new Error("offline"));
  render(<SystemHealthCard />);
  expect(await screen.findByText("Server health unavailable")).toBeVisible();
});
