import { Button } from "@/components/ui";
import { useVncViewer } from "@/hooks/useVncViewer";

/** Interactive browser VNC console relayed through the management server. */
export default function VncConsole({ credentialsPath, socketPath, label, onClose }) {
  const { screen, status } = useVncViewer({ credentialsPath, socketPath, label });

  return (
    // min-w-0: the remote screen's own width must not stretch the dialog's grid.
    <section aria-label={`${label} console`} className="min-w-0 space-y-2">
      <div className="flex items-center justify-between gap-2">
        <p role="status" className="text-xs text-muted-foreground">{status}</p>
        <Button variant="outline" size="sm" onClick={onClose}>Close console</Button>
      </div>
      {/* Always 16:9; the width limit keeps it inside short windows. */}
      <div ref={screen} className="mx-auto aspect-video w-full max-w-[calc(70dvh*16/9)] overflow-hidden rounded-md bg-black" />
    </section>
  );
}
