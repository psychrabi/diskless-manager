import { useEffect, useMemo, useState } from "react";
import { consolePaths, listRemoteConsoles } from "@/api/modules/remote";
import VncConsole from "@/components/common/VncConsole";
import { Input, PageHeader } from "@/components/ui";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useClientMetrics } from "@/hooks/useClientMetrics";
import { isOnlineStatus } from "@/lib/clientStatus";
import { useAppStore } from "@/store/useAppStore";
import RemotePreview from "./RemotePreview";

const REFRESH_MS = 10000;

/** Every online client, with a live UltraVNC preview of those that have a console. */
export default function RemoteView() {
  const clients = useAppStore((state) => state.clients);
  const fetchClients = useAppStore((state) => state.fetchClients);
  const metrics = useClientMetrics();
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

  const shown = useMemo(() => {
    const byClient = new Map((consoles ?? []).map((target) => [target.client_id, target]));
    const needle = query.trim().toLowerCase();
    return clients.flatMap((client) => {
      if (needle && !`${client.name} ${client.ip}`.toLowerCase().includes(needle)) return [];
      const target = byClient.get(client.id);
      // A WinPE session is live by itself; a registration outlives its boot.
      const online = isOnlineStatus(metrics?.[client.ip]?.status ?? client.status);
      return online || target?.kind === "winpe" ? [{ client, target }] : [];
    });
  }, [clients, consoles, metrics, query]);

  const opened = shown.find(({ client, target }) => target && client.id === openId);

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Remote"
        description="Every online client, with a live, view-only preview. Open one to control it."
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
          {query ? "No matching client is online." : "No client is online. Clients appear here while they run from their network disk, or WinPE from an installation session."}
        </p>
      )}
      <ul aria-label="Client previews" className="grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-3 2xl:grid-cols-4">
        {consoles !== null && shown.map(({ client, target }) => (
          <RemotePreview
            key={`${client.id}:${target?.session_id ?? target?.kind}`}
            client={client}
            target={target}
            paused={openId === client.id}
            onOpen={() => setOpenId(client.id)}
          />
        ))}
      </ul>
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
