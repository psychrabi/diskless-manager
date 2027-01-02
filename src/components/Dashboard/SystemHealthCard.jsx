import { useCallback, useState } from "react";
import { apiRequest } from "@/api/client";
import { Card } from "@/components/ui";
import { Progress, ProgressLabel, ProgressValue } from "@/components/ui/progress";
import { useVisiblePolling } from "@/hooks/useLogs";

function Usage({ label, value }) {
  return Number.isFinite(value) ? (
    <Progress value={value}>
      <ProgressLabel>{label}</ProgressLabel>
      <ProgressValue />
    </Progress>
  ) : <p>{label} unavailable</p>;
}

export default function SystemHealthCard() {
  const [health, setHealth] = useState(undefined);
  const load = useCallback(async (isCurrent) => {
    try {
      const data = await apiRequest("/api/system/health");
      if (isCurrent()) setHealth(data);
    } catch {
      if (isCurrent()) setHealth(null);
    }
  }, []);
  useVisiblePolling(load, 3000);

  return (
    <Card title="Server health">
      {health === undefined ? <p role="status">Loading server health…</p> : health === null ? (
        <p role="status">Server health unavailable</p>
      ) : (
        <div className="grid gap-3 text-sm">
          <Usage label="CPU usage" value={health.cpu_percent} />
          <Usage label="Memory usage" value={health.memory_percent} />
          <p>Load average (1, 5, 15 min) {health.load_averages?.map((value) => value.toFixed(2)).join(" / ") ?? "unavailable"}</p>
          {health.temperatures.length ? (
            <dl className="grid gap-1">
              {health.temperatures.map(({ chip, label, celsius }, index) => (
                <div key={`${chip}-${label}-${index}`} className="flex justify-between gap-3">
                  <dt>{chip} · {label}</dt>
                  <dd>{celsius.toFixed(1)} °C</dd>
                </div>
              ))}
            </dl>
          ) : <p>Temperatures unavailable</p>}
        </div>
      )}
    </Card>
  );
}
