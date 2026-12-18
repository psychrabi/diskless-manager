import {
  activateGameDiskVersion,
  discardGameDiskUpdate,
  listGameDisks,
  saveGameDiskUpdate,
  startGameDiskUpdate,
} from "@/api/modules/zfs";
import { Button } from "@/components/ui";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { useCallback, useEffect, useState } from "react";

const diskName = (dataset) => dataset.split("/").pop();
const versionDate = (created) =>
  created ? new Date(created * 1000).toLocaleString() : "";

function GameDisk({ disk, clients, isAdmin, busy, run }) {
  const confirm = useConfirm();
  const [clientId, setClientId] = useState("");
  const [label, setLabel] = useState("");
  const clientName = (id) => clients.find((client) => client.id === id)?.name ?? id;
  const users = disk.used_by ?? [];
  const versions = disk.versions ?? [];
  const current = versions.find((version) => version.current);
  const name = diskName(disk.dataset);

  const start = () =>
    run(`Update started on ${clientName(clientId)}. Power it on and install or patch games.`, () =>
      startGameDiskUpdate(disk.dataset, clientId),
    );
  const save = () =>
    run(`${name} saved. Clients get the new version at their next boot.`, async () => {
      await saveGameDiskUpdate(disk.dataset, label);
      setLabel("");
    });
  const discard = async () => {
    const ok = await confirm({
      title: "Discard game disk update",
      description: `Everything changed on ${clientName(disk.update_client_id)} since the update started is deleted. Clients keep the current version.`,
      confirmText: "Discard update",
      cancelText: "Cancel",
      confirmVariant: "destructive",
    });
    if (ok) run(`Update of ${name} discarded.`, () => discardGameDiskUpdate(disk.dataset));
  };
  const activate = async (version) => {
    const ok = await confirm({
      title: "Change the current version",
      description: `Clients will boot "${version.label || "Unnamed"}" of ${name} from their next boot. No version is deleted.`,
      confirmText: "Make current",
      cancelText: "Cancel",
      confirmVariant: "primary",
    });
    if (ok)
      run(`${name} now uses "${version.label || "Unnamed"}".`, () =>
        activateGameDiskVersion(disk.dataset, version.snapshot),
      );
  };

  return (
    <article className="rounded-lg border border-border p-4">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div>
          <h3 className="font-medium">{name}</h3>
          <p className="text-xs text-muted-foreground">
            Current version: {current?.label || "Original"} · used by {users.length} client
            {users.length === 1 ? "" : "s"}
          </p>
        </div>
        {disk.update_client_id && (
          <Badge variant="default">Updating on {clientName(disk.update_client_id)}</Badge>
        )}
      </div>

      {isAdmin &&
        (disk.update_client_id ? (
          <div className="mt-3 flex flex-wrap items-end gap-2">
            <div className="min-w-48 flex-1">
              <label htmlFor={`game-label-${disk.dataset}`} className="text-xs text-muted-foreground">
                Version name
              </label>
              <Input
                id={`game-label-${disk.dataset}`}
                value={label}
                maxLength={64}
                placeholder="e.g. December patches"
                onChange={(event) => setLabel(event.target.value)}
              />
            </div>
            <Button variant="primary" disabled={busy} onClick={save}>
              Save as new version
            </Button>
            <Button variant="destructive" disabled={busy} onClick={discard}>
              Discard
            </Button>
            <p className="w-full text-xs text-muted-foreground">
              Shut the update client down before saving or discarding.
            </p>
          </div>
        ) : (
          <div className="mt-3 flex flex-wrap items-end gap-2">
            <div className="min-w-48 flex-1">
              <label htmlFor={`game-client-${disk.dataset}`} className="text-xs text-muted-foreground">
                Update client
              </label>
              <NativeSelect
                id={`game-client-${disk.dataset}`}
                value={clientId}
                onChange={(event) => setClientId(event.target.value)}
              >
                <NativeSelectOption value="">Select a powered-off client</NativeSelectOption>
                {users.map((id) => (
                  <NativeSelectOption key={id} value={id}>
                    {clientName(id)}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
            <Button variant="primary" disabled={busy || !clientId} onClick={start}>
              Start update
            </Button>
            <p className="w-full text-xs text-muted-foreground">
              The update client gets a writable copy that survives its reboots. Other clients keep
              the current version until you save.
            </p>
          </div>
        ))}

      <ul className="mt-3 divide-y divide-border text-sm">
        {versions.map((version) => (
          <li key={version.snapshot} className="flex flex-wrap items-center justify-between gap-2 py-2">
            <span>
              {version.label || "Unnamed"}
              {version.created && (
                <span className="ml-2 text-xs text-muted-foreground">{versionDate(version.created)}</span>
              )}
            </span>
            {version.current ? (
              <Badge variant="secondary">Current</Badge>
            ) : (
              isAdmin && (
                <Button
                  variant="info"
                  size="sm"
                  disabled={busy || Boolean(disk.update_client_id)}
                  onClick={() => activate(version)}
                >
                  Make current
                </Button>
              )
            )}
          </li>
        ))}
      </ul>
    </article>
  );
}

/**
 * Versions of each game disk: one client updates a disk, saving publishes a
 * new version, and any earlier version can be made current again.
 */
export default function GameDiskVersions() {
  const { user } = useAuth();
  const { success, error } = useToastStore();
  const clients = useAppStore((state) => state.clients);
  const fetchClients = useAppStore((state) => state.fetchClients);
  const [disks, setDisks] = useState([]);
  const [busy, setBusy] = useState(false);

  const load = useCallback(
    () =>
      listGameDisks().then(
        (data) => setDisks(data?.disks ?? []),
        () => setDisks([]),
      ),
    [],
  );

  // State is only set in the async continuation, never in the effect body.
  useEffect(() => {
    fetchClients();
    load();
  }, [fetchClients, load]);

  const run = async (message, action) => {
    setBusy(true);
    try {
      await action();
      success("Game disks", message);
    } catch (e) {
      error("Game disks", e);
    } finally {
      setBusy(false);
      await load();
    }
  };

  if (disks.length === 0) return null;

  return (
    <Card className="border border-border/50 shadow-sm">
      <CardContent className="flex flex-col gap-4 p-6">
        <div>
          <CardTitle className="text-lg">Game disk versions</CardTitle>
          <CardDescription>
            Update a game disk on one client, then save it as a new version for everyone.
          </CardDescription>
        </div>
        {disks.map((disk) => (
          <GameDisk
            key={disk.dataset}
            disk={disk}
            clients={clients}
            isAdmin={user?.role === "admin"}
            busy={busy}
            run={run}
          />
        ))}
      </CardContent>
    </Card>
  );
}
