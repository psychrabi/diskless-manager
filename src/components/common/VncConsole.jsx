import { useEffect, useRef, useState } from "react";
import { apiRequest } from "@/api/client";
import { Button } from "@/components/ui";

/**
 * Browser UltraVNC viewer relayed through the management server.
 *
 * `credentialsPath` returns the console password; `socketPath` is the
 * WebSocket relay. The auth token rides the WebSocket subprotocol so it never
 * appears in a URL.
 */
export default function VncConsole({ credentialsPath, socketPath, label, onClose }) {
  const screen = useRef(null);
  const [status, setStatus] = useState(`Connecting to ${label}…`);

  useEffect(() => {
    let disposed = false;
    let viewer;
    const token = localStorage.getItem("authToken");
    const connect = async () => {
      const [{ default: RFB }, { password }] = await Promise.all([
        import("@novnc/novnc"),
        apiRequest(credentialsPath),
      ]);
      if (disposed) return;
      const url = new URL(socketPath, window.location.href);
      url.protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
      viewer = new RFB(screen.current, url.href, {
        credentials: { password },
        wsProtocols: ["diskless-auth", token],
      });
      viewer.scaleViewport = true;
      viewer.addEventListener("connect", () => {
        if (!disposed) setStatus(`Connected to ${label}`);
      });
      viewer.addEventListener("disconnect", (event) => {
        if (!disposed) setStatus(event.detail.clean ? "Console disconnected" : `Could not connect to UltraVNC on ${label}`);
      });
    };
    void connect().catch((error) => {
      if (!disposed) setStatus(error?.message || `Could not open the ${label} console`);
    });
    return () => {
      disposed = true;
      viewer?.disconnect();
    };
  }, [credentialsPath, socketPath, label]);

  return (
    <section aria-label={`${label} console`} className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <p role="status" className="text-xs text-muted-foreground">{status}</p>
        <Button variant="outline" size="sm" onClick={onClose}>Close console</Button>
      </div>
      <div ref={screen} className="h-[60vh] overflow-hidden rounded-md bg-black" />
    </section>
  );
}
