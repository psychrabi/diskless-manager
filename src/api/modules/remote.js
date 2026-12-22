import { apiRequest } from "../client";

/** Consoles that can be opened now: `{ client_id, kind, session_id }[]`. */
export async function listRemoteConsoles() {
  return apiRequest("/api/remote-consoles");
}

/** Server paths of one console, for a booted client or a WinPE session. */
export function consolePaths(console) {
  if (console.kind === "winpe") {
    const id = encodeURIComponent(console.session_id);
    return { credentialsPath: `/api/installation-sessions/${id}/console`, socketPath: `/ws/winpe-console/${id}` };
  }
  const id = encodeURIComponent(console.client_id);
  return { credentialsPath: `/api/clients/${id}/console`, socketPath: `/ws/client-console/${id}` };
}
