import { useCallback, useEffect, useRef, useState } from "react";

/**
 * Load when enabled and optionally poll while `shouldPoll` accepts the last
 * successful result. Polls skip an active load; an explicit
 * reload can supersede it, for example after a mutation. Only the latest
 * request may update the view, and cleanup ignores outstanding responses.
 * Keep `fetchData` and `shouldPoll` stable unless their behavior changes.
 */
export function useRefreshableData(fetchData, {
  enabled = true,
  pollIntervalMs,
  shouldPoll,
} = {}) {
  const [data, setData] = useState(null);
  const [error, setError] = useState(null);
  const [loading, setLoading] = useState(false);
  const lifecycle = useRef(null);

  const reload = useCallback(async (refresh = false) => {
    const current = lifecycle.current;
    if (!current) return;
    const requestId = ++current.requestId;
    current.loading = true;
    const isLatest = () => lifecycle.current === current && current.requestId === requestId;
    setLoading(true);
    setError(null);
    try {
      const value = await fetchData(refresh);
      if (isLatest()) {
        current.data = value;
        setData(value);
      }
    } catch (cause) {
      if (isLatest()) setError(cause || new Error());
    } finally {
      if (isLatest()) {
        current.loading = false;
        setLoading(false);
      }
    }
  }, [fetchData]);

  useEffect(() => {
    if (!enabled) return;
    const current = { requestId: 0, loading: false, data: null };
    lifecycle.current = current;
    const tick = () => {
      if (!current.loading) void reload();
    };
    const initialLoad = setTimeout(tick, 0);
    const poll = pollIntervalMs ? setInterval(() => {
      if (!shouldPoll || shouldPoll(current.data)) tick();
    }, pollIntervalMs) : null;
    return () => {
      lifecycle.current = null;
      clearTimeout(initialLoad);
      if (poll !== null) clearInterval(poll);
    };
  }, [enabled, pollIntervalMs, reload, shouldPoll]);

  return { data, error, loading, reload };
}
