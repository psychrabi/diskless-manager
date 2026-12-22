import { useEffect, useMemo, useState } from "react";
import { getClientIoMetrics } from "@/api/modules/dashboard";
import { useMetrics } from "@/contexts/useMetrics";

/**
 * Live metrics by client IP, or `null` until any arrived. They carry the real
 * online state; the status stored with a client does not. Polls while the
 * metrics socket is down.
 */
export function useClientMetrics() {
  const { metrics, isConnected } = useMetrics();
  const [polledMetrics, setPolledMetrics] = useState(null);
  const liveClients = isConnected ? metrics?.clients : null;
  const hasLiveClients = Array.isArray(liveClients);
  const activeMetrics = hasLiveClients ? liveClients : polledMetrics;

  useEffect(() => {
    if (hasLiveClients) return;

    const controller = new AbortController();
    let timeout;
    const refresh = async () => {
      try {
        const result = await getClientIoMetrics(controller.signal);
        if (!controller.signal.aborted && Array.isArray(result.clients)) {
          setPolledMetrics(result.clients);
        }
      } catch (error) {
        if (!controller.signal.aborted) console.warn("Client metrics polling failed:", error);
      } finally {
        if (!controller.signal.aborted) timeout = setTimeout(refresh, 5000);
      }
    };
    refresh();
    return () => {
      controller.abort();
      clearTimeout(timeout);
    };
  }, [hasLiveClients]);

  return useMemo(
    () => (activeMetrics ? Object.fromEntries(activeMetrics.map((metric) => [metric.ip, metric])) : null),
    [activeMetrics],
  );
}
