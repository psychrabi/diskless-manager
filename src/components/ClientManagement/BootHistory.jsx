import { getClientBootHistory } from "@/api/modules/clients";
import { Badge } from "@/components/ui/badge";
import { useEffect, useState } from "react";

const outcome = (success) => {
  if (success === true) return ["Started", "default"];
  if (success === false) return ["Failed", "destructive"];
  return ["Unconfirmed", "secondary"];
};

/** The client's latest boot attempts, newest first. */
export default function BootHistory({ clientId, reloadKey }) {
  const [entries, setEntries] = useState(null);
  const [error, setError] = useState("");

  useEffect(() => {
    let cancelled = false;
    getClientBootHistory(clientId).then(
      (loaded) => {
        if (cancelled) return;
        setEntries(loaded);
        setError("");
      },
      (failure) => {
        if (!cancelled) setError(failure?.message || "Failed to load boot history");
      },
    );
    return () => {
      cancelled = true;
    };
  }, [clientId, reloadKey]);

  return (
    <div className="space-y-2 border-t border-border/60 pt-3 text-sm">
      <div className="font-medium">Boot history</div>
      {error && <p className="text-destructive" role="alert">{error}</p>}
      {entries?.length === 0 && (
        <p className="text-xs text-muted-foreground">No boots recorded yet.</p>
      )}
      {entries?.length > 0 && (
        <ul aria-label="Boot history" className="max-h-64 divide-y divide-border/60 overflow-y-auto">
          {entries.map((entry) => {
            const [label, variant] = outcome(entry.success);
            return (
              <li key={entry.id} className="py-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span>{new Date(entry.boot_time).toLocaleString()}</span>
                  <Badge variant={variant}>{label}</Badge>
                </div>
                <p className="wrap-anywhere text-xs text-muted-foreground">
                  {[
                    entry.image_name?.split("/").at(-1),
                    entry.duration_ms != null && `ready in ${Math.round(entry.duration_ms / 1000)} s`,
                    entry.message,
                  ].filter(Boolean).join(" · ")}
                </p>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
