import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { useRefreshableData } from "./useRefreshableData";

const advance = (ms) => act(() => vi.advanceTimersByTimeAsync(ms));

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it("skips polls while loading and ignores a poll completed after a forced refresh", async () => {
  const pending = Promise.withResolvers();
  const fetchData = vi.fn()
    .mockResolvedValueOnce("initial")
    .mockReturnValueOnce(pending.promise)
    .mockResolvedValueOnce("forced")
    .mockResolvedValueOnce("next poll");
  const { result } = renderHook(() => useRefreshableData(fetchData, { pollIntervalMs: 1000 }));
  await advance(0);
  expect(result.current.data).toBe("initial");
  await advance(3000);
  expect(fetchData.mock.calls).toEqual([[false], [false]]);

  await act(() => result.current.reload(true));
  expect(result.current.data).toBe("forced");
  await act(async () => pending.resolve("stale"));
  expect(result.current.data).toBe("forced");
  await advance(1000);
  expect(result.current.data).toBe("next poll");
  expect(fetchData.mock.calls).toEqual([[false], [false], [true], [false]]);
});

it("stops timers and does not reload after unmount", async () => {
  const pending = Promise.withResolvers();
  const fetchData = vi.fn().mockReturnValue(pending.promise);
  const { result, unmount } = renderHook(() => useRefreshableData(fetchData, { pollIntervalMs: 1000 }));
  await advance(0);
  const reload = result.current.reload;
  unmount();
  await act(async () => pending.reject(new Error("late failure")));
  await reload(true);
  await advance(5000);
  expect(fetchData).toHaveBeenCalledTimes(1);
});
