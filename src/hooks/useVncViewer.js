import { useEffect, useRef, useState } from "react";
import { apiRequest } from "@/api/client";

/**
 * Attach a noVNC viewer, relayed through the management server, to an element.
 *
 * `credentialsPath` returns the console password; `socketPath` is the
 * WebSocket relay. The auth token rides the WebSocket subprotocol so it never
 * appears in a URL. A `preview` viewer never sends input and asks for a
 * low-bandwidth picture. `retryMs` reconnects after a lost or failed
 * connection; zero leaves it closed.
 */
export function useVncViewer({ credentialsPath, socketPath, label, preview = false, retryMs = 0 }) {
  const screen = useRef(null);
  const [state, setState] = useState("connecting");
  const [status, setStatus] = useState(`Connecting to ${label}…`);

  useEffect(() => {
    let disposed = false;
    let viewer;
    let timer;
    const report = (nextState, message) => {
      if (disposed) return;
      setState(nextState);
      setStatus(message);
      if (nextState === "disconnected" && retryMs > 0) timer = setTimeout(open, retryMs);
    };
    const connect = async () => {
      const [{ default: RFB }, { password }] = await Promise.all([
        import("@novnc/novnc"),
        apiRequest(credentialsPath),
      ]);
      if (disposed) return;
      const url = new URL(socketPath, window.location.href);
      url.protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
      const token = localStorage.getItem("authToken");
      viewer = new RFB(screen.current, url.href, {
        credentials: { password },
        wsProtocols: ["diskless-auth", token],
      });
      viewer.scaleViewport = true;
      if (preview) {
        viewer.viewOnly = true;
        viewer.focusOnClick = false;
        viewer.qualityLevel = 2;
        viewer.compressionLevel = 9;
      }
      viewer.addEventListener("connect", () => report("connected", `Connected to ${label}`));
      viewer.addEventListener("disconnect", (event) =>
        report("disconnected", event.detail.clean ? "Console disconnected" : `Could not connect to the screen of ${label}`));
    };
    function open() {
      void connect().catch((error) => report("disconnected", error?.message || `Could not open the ${label} console`));
    }
    open();
    return () => {
      disposed = true;
      clearTimeout(timer);
      viewer?.disconnect();
    };
  }, [credentialsPath, socketPath, label, preview, retryMs]);

  return { screen, state, status };
}
