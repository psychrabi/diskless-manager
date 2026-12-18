import { useCallback, useEffect, useRef, useState } from "react";

/**
 * Load on mount and optionally poll. Polls skip an active load; an explicit
 * reload can supersede it, for example after a mutation. Only the latest
 * request may update the view, and cleanup ignores outstanding responses.
 * Keep `fetchData` stable unless the data source changes.
 */
export function useRefreshableData(fetchData, { pollIntervalMs } = {}) {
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
      if (isLatest()) setData(value);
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
    const current = { requestId: 0, loading: false };
    lifecycle.current = current;
    const tick = () => {
      if (!current.loading) void reload();
    };
    const initialLoad = setTimeout(tick, 0);
    const poll = pollIntervalMs ? setInterval(tick, pollIntervalMs) : null;
    return () => {
      lifecycle.current = null;
      clearTimeout(initialLoad);
      if (poll !== null) clearInterval(poll);
    };
  }, [pollIntervalMs, reload]);

  return { data, error, loading, reload };
}
