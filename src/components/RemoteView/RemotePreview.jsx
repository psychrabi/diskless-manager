import { Monitor } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { consolePaths } from "@/api/modules/remote";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui";
import { useVncViewer } from "@/hooks/useVncViewer";

const RETRY_MS = 15000;

function LiveScreen({ client, target }) {
  const { screen, state, status } = useVncViewer({
    ...consolePaths(target),
    label: client.name,
    preview: true,
    retryMs: RETRY_MS,
  });
  return (
    <>
      <div ref={screen} aria-hidden="true" inert className="pointer-events-none absolute inset-0" />
      {state !== "connected" && (
        <p role="status" className="absolute inset-0 flex items-center justify-center p-4 text-center text-xs text-white/80">{status}</p>
      )}
    </>
  );
}

/**
 * Live view-only preview of one client. The stream runs only while the tile is
 * on screen and `paused` is false, so a long list does not stream every client.
 * An online client without a console has no `target`; its tile says so.
 */
export default function RemotePreview({ client, target, paused, onOpen }) {
  const tile = useRef(null);
  const [visible, setVisible] = useState(() => typeof IntersectionObserver === "undefined");

  useEffect(() => {
    if (typeof IntersectionObserver === "undefined") return undefined;
    const observer = new IntersectionObserver(([entry]) => setVisible(entry.isIntersecting));
    observer.observe(tile.current);
    return () => observer.disconnect();
  }, []);

  return (
    <li ref={tile} className="overflow-hidden rounded-lg border border-border bg-card">
      <div className="relative aspect-video bg-black">
        {target && visible && !paused && <LiveScreen client={client} target={target} />}
        {!target && (
          <p className="absolute inset-0 flex items-center justify-center p-4 text-center text-xs text-white/80">
            Online, but no console is registered. The image needs UltraVNC and client setup, or Windows is still starting.
          </p>
        )}
      </div>
      <div className="flex items-center justify-between gap-2 p-3">
        <div className="min-w-0">
          <p className="truncate text-sm font-medium">{client.name}</p>
          <p className="text-xs text-muted-foreground">{client.ip}</p>
        </div>
        <div className="flex items-center gap-2">
          {target?.kind === "winpe" && <Badge variant="secondary">WinPE</Badge>}
          <Button size="sm" variant="outline" icon={Monitor} disabled={!target} onClick={onOpen} aria-label={`Open console: ${client.name}`}>
            Open
          </Button>
        </div>
      </div>
    </li>
  );
}
