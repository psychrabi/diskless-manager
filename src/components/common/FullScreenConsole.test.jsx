import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import FullScreenConsole from "./FullScreenConsole";

const { useVncViewer } = vi.hoisted(() => ({
  useVncViewer: vi.fn(() => ({ screen: { current: null }, status: "Connected to PC001" })),
}));
vi.mock("@/hooks/useVncViewer", () => ({ useVncViewer }));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const viewer = { credentialsPath: "/c", socketPath: "/s", label: "PC001" };

it("covers the browser window and closes from its only close button", async () => {
  const onClose = vi.fn();
  render(<FullScreenConsole open title="Console: PC001" description="Relayed." onClose={onClose} {...viewer} />);

  const dialog = screen.getByRole("dialog", { name: "Console: PC001" });
  expect(dialog).toHaveClass("h-dvh", "w-screen", "max-w-none", "sm:max-w-none", "translate-x-0");
  // The centred dialog's own size and position must not survive the merge.
  expect(dialog).not.toHaveClass("sm:max-w-sm");
  expect(dialog).not.toHaveClass("-translate-x-1/2");
  await userEvent.click(screen.getByRole("button", { name: /close/i }));
  expect(onClose).toHaveBeenCalledOnce();
});

it("does not connect while closed", () => {
  render(<FullScreenConsole open={false} title="Console" description="Relayed." onClose={() => {}} {...viewer} />);
  expect(useVncViewer).not.toHaveBeenCalled();
});
