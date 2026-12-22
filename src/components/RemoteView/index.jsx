import { useEffect, useMemo, useState } from "react";
import { consolePaths, listRemoteConsoles } from "@/api/modules/remote";
import VncConsole from "@/components/common/VncConsole";
import { Input, PageHeader } from "@/components/ui";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { isOnlineStatus } from "@/lib/clientStatus";
import { useAppStore } from "@/store/useAppStore";
import RemotePreview from "./RemotePreview";

const REFRESH_MS = 10000;

/** Live UltraVNC previews of every client that has a console. */
export default function RemoteView() {
  const clients = useAppStore((state) => state.clients);
  const fetchClients = useAppStore((state) => state.fetchClients);
  // `null` means not loaded yet.
  const [consoles, setConsoles] = useState(null);
  const [loadError, setLoadError] = useState("");
  const [query, setQuery] = useState("");
  const [openId, setOpenId] = useState(null);

  // State is only set in the async continuations, never in the effect body.
  useEffect(() => {
    let cancelled = false;
    const refresh = () => {
      fetchClients();
      listRemoteConsoles().then(
        (loaded) => {
          if (cancelled) return;
          setConsoles(loaded ?? []);
          setLoadError("");
        },
        (error) => {
          if (!cancelled) setLoadError(error?.message || "Unable to load remote consoles.");
        },
      );
    };
    refresh();
    const timer = setInterval(refresh, REFRESH_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [fetchClients]);

  const { shown, unavailable } = useMemo(() => {
    const byClient = new Map((consoles ?? []).map((target) => [target.client_id, target]));
    const needle = query.trim().toLowerCase();
    const result = { shown: [], unavailable: [] };
    for (const client of clients) {
      const target = byClient.get(client.id);
      const online = isOnlineStatus(client.status);
      if (needle && !`${client.name} ${client.ip}`.toLowerCase().includes(needle)) continue;
      // A WinPE session is live by itself; a registration outlives its boot.
      if (target && (target.kind === "winpe" || online)) result.shown.push({ client, target });
      else if (online) result.unavailable.push(client);
    }
    return result;
  }, [clients, consoles, query]);

  const opened = shown.find(({ client }) => client.id === openId);

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Remote"
        description="Live, view-only previews of clients that run UltraVNC. Open one to control it."
        actions={
          <Input type="search" aria-label="Filter clients" placeholder="Filter by name or IP" value={query} onChange={(event) => setQuery(event.target.value)} />
        }
      />
      {loadError && (
        <Alert variant="destructive"><AlertDescription>{loadError}</AlertDescription></Alert>
      )}
      {consoles === null && !loadError && <p role="status" className="text-sm text-muted-foreground">Loading consoles…</p>}
      {consoles !== null && shown.length === 0 && (
        <p className="rounded-lg border border-dashed border-border p-8 text-center text-sm text-muted-foreground">
          {query ? "No matching client has a console right now." : "No client has a console right now. Clients appear here while they run WinPE from an installation session, or a Windows image serviced with the Diskless Manager reporter."}
        </p>
      )}
      <ul aria-label="Client previews" className="grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-3 2xl:grid-cols-4">
        {shown.map(({ client, target }) => (
          <RemotePreview
            key={`${client.id}:${target.session_id ?? "client"}`}
            client={client}
            target={target}
            paused={openId === client.id}
            onOpen={() => setOpenId(client.id)}
          />
        ))}
      </ul>
      {consoles !== null && unavailable.length > 0 && (
        <p className="text-xs text-muted-foreground">
          Online without a console: {unavailable.map((client) => client.name).join(", ")}
        </p>
      )}
      <Dialog open={!!opened} onOpenChange={(open) => { if (!open) setOpenId(null); }}>
        <DialogContent className="sm:max-w-5xl">
          <DialogHeader>
            <DialogTitle>Console: {opened?.client.name}</DialogTitle>
            <DialogDescription>UltraVNC session relayed through the boot server. Keyboard and mouse input reach the client.</DialogDescription>
          </DialogHeader>
          {opened && (
            <VncConsole {...consolePaths(opened.target)} label={opened.client.name} onClose={() => setOpenId(null)} />
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
