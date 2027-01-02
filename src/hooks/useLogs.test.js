import { act, renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { getLogs } from "@/api/modules/logs";
import { useLogs } from "./useLogs";

vi.mock("@/api/modules/logs", () => ({ getLogs: vi.fn() }));

it("serializes source changes, discards stale results, and pauses live follow while hidden", async () => {
  vi.useFakeTimers();
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  let resolveOld;
  getLogs.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
  getLogs.mockResolvedValue({ text: "current source" });
  const tick = (ms) => act(() => vi.advanceTimersByTimeAsync(ms));
  const { result, rerender, unmount } = renderHook(
    ({ unit }) => useLogs(unit, 50, "", true),
    { initialProps: { unit: "http" } },
  );
  try {
    await tick(0);
    expect(getLogs).toHaveBeenCalledOnce();
    rerender({ unit: "samba" });
    await tick(9000);
    expect(getLogs).toHaveBeenCalledOnce();
    await act(async () => resolveOld({ text: "stale source" }));
    expect(getLogs).toHaveBeenLastCalledWith("samba", 50, "");
    expect(result.current.result.text).toBe("current source");

    hidden.mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    await tick(9000);
    expect(getLogs).toHaveBeenCalledTimes(2);
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    await tick(0);
    expect(getLogs).toHaveBeenCalledTimes(3);
    await tick(3000);
    expect(getLogs).toHaveBeenCalledTimes(4);
  } finally {
    unmount();
    hidden.mockRestore();
    vi.useRealTimers();
  }
});
