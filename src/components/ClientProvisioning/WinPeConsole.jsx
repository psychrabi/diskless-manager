import { useEffect, useRef, useState } from "react";
import { apiRequest } from "@/api/client";
import { Button } from "@/components/ui";

export default function WinPeConsole({ sessionId, onClose }) {
  const screen = useRef(null);
  const [status, setStatus] = useState("Connecting to WinPE…");

  useEffect(() => {
    let disposed = false;
    let viewer;
    const id = encodeURIComponent(sessionId);
    const token = localStorage.getItem("authToken");
    const connect = async () => {
      const [{ default: RFB }, { password }] = await Promise.all([
        import("@novnc/novnc"),
        apiRequest(`/api/installation-sessions/${id}/console`),
      ]);
      if (disposed) return;
      const url = new URL(`/ws/winpe-console/${id}`, window.location.href);
      url.protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
      viewer = new RFB(screen.current, url.href, {
        credentials: { password },
        wsProtocols: ["diskless-auth", token],
      });
      viewer.scaleViewport = true;
      viewer.addEventListener("connect", () => {
        if (!disposed) setStatus("Connected to WinPE");
      });
      viewer.addEventListener("disconnect", (event) => {
        if (!disposed) setStatus(event.detail.clean ? "Console disconnected" : "Could not connect to UltraVNC in WinPE");
      });
    };
    void connect().catch(() => {
      if (!disposed) setStatus("Could not open the WinPE console");
    });
    return () => {
      disposed = true;
      viewer?.disconnect();
    };
  }, [sessionId]);

  return (
    <section aria-label="WinPE console" className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <p role="status" className="text-xs text-muted-foreground">{status}</p>
        <Button variant="outline" size="sm" onClick={onClose}>Close console</Button>
      </div>
      <div ref={screen} className="h-[60vh] overflow-hidden rounded-md bg-black" />
    </section>
  );
}
