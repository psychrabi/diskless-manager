import { Button } from "@/components/ui";
import { useVncViewer } from "@/hooks/useVncViewer";
import { cn } from "@/lib/utils";

/**
 * Interactive browser VNC console relayed through the management server.
 *
 * `fill` takes the full height of a flex column parent; without it the screen
 * keeps a 16:9 box in the page. `heading` is shown before the status.
 */
export default function VncConsole({ credentialsPath, socketPath, label, onClose, heading, fill = false }) {
  const { screen, status } = useVncViewer({ credentialsPath, socketPath, label });

  return (
    // min-w-0: the remote screen's own width must not stretch its parent.
    <section aria-label={`${label} console`} className={cn("min-w-0", fill ? "flex min-h-0 flex-1 flex-col" : "space-y-2")}>
      <div className={cn("flex items-center justify-between gap-2", fill && "px-3 py-1.5")}>
        <div className="flex min-w-0 flex-wrap items-baseline gap-x-3">
          {heading}
          <p role="status" className="text-xs text-muted-foreground">{status}</p>
        </div>
        <Button variant="outline" size="sm" onClick={onClose}>Close console</Button>
      </div>
      {/* Inline: always 16:9; the width limit keeps it inside short windows. */}
      <div
        ref={screen}
        className={cn("overflow-hidden bg-black", fill ? "min-h-0 flex-1" : "mx-auto aspect-video w-full max-w-[calc(70dvh*16/9)] rounded-md")}
      />
    </section>
  );
}
