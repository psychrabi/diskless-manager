import { getLogs } from "@/api/modules/logs";
import { useCallback, useEffect, useRef, useState } from "react";

export function useVisiblePolling(load, interval) {
  const active = useRef(null);
  const refreshRef = useRef(null);

  useEffect(() => {
    let disposed = false;
    let timer;
    let waiting = false;
    let started = false;

    async function run() {
      timer = undefined;
      if (disposed || document.hidden || waiting) return;
      waiting = true;
      if (active.current) await active.current;
      waiting = false;
      if (disposed || document.hidden) return;

      started = true;
      const request = load(() => !disposed);
      active.current = request;
      try {
        await request;
      } finally {
        if (active.current === request) active.current = null;
        if (!disposed && !document.hidden && interval && !waiting && timer === undefined) {
          timer = setTimeout(run, interval);
        }
      }
    }

    function refresh() {
      clearTimeout(timer);
      timer = setTimeout(run, 0);
    }

    function onVisibility() {
      clearTimeout(timer);
      timer = undefined;
      if (!document.hidden && (!started || interval)) refresh();
    }

    refreshRef.current = refresh;
    refresh();
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      disposed = true;
      refreshRef.current = null;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [load, interval]);

  return useCallback(() => refreshRef.current?.(), []);
}

export function useLogs(unit, lines, date, follow) {
  const [result, setResult] = useState(null);
  const query = JSON.stringify([unit, lines, date]);
  const load = useCallback(async (isCurrent) => {
    try {
      const response = await getLogs(unit, lines, date);
      if (isCurrent()) setResult({ query, text: response?.text ?? response ?? "" });
    } catch (error) {
      if (isCurrent()) setResult({ query, text: "", error: error.message });
    }
  }, [unit, lines, date, query]);
  const refresh = useVisiblePolling(load, follow ? 3000 : 0);
  return { result: result?.query === query ? result : null, refresh };
}
