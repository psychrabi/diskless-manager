import { useState } from "react";
import { Modal } from "@/components/ui";
import { Button } from "@/components/ui/button";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { updateClient } from "@/api/modules/clients";
import { rebootClient, shutdownClient } from "@/api/modules/control";
import { setClientGroup } from "@/api/modules/groups";
import { isOnlineStatus } from "@/lib/clientStatus";
import { checkClientResponse, groupJoinResult, runClientBatch } from "@/lib/clientBatch";
import ClientBatchResults from "./ClientBatchResults";

const actions = {
  Wake: (id) => updateClient(id, { action: "wake" }),
  Reboot: rebootClient,
  "Shut down": shutdownClient,
  "Change group": setClientGroup,
};

export default function ClientBulkActions({ selection, hiddenCount, groups, memberships, onClear, refresh }) {
  const [action, setAction] = useState(null);
  const [destination, setDestination] = useState("");
  const [busy, setBusy] = useState(false);
  const [report, setReport] = useState(null);
  // Members that joined a group without taking all its settings, as client ID to group ID.
  const [unfinished, setUnfinished] = useState(() => new Map());
  const moving = action === "Change group";
  const group = groups?.find(({ id }) => id === destination);
  const targetChosen = destination === "none" || !!group;
  const entries = selection.map((client) => {
    const online = isOnlineStatus(client.status);
    let skip;
    if (action === "Wake" && online) skip = "Already online";
    if ((action === "Reboot" || action === "Shut down") && !online) skip = "Offline";
    if (moving && targetChosen && (memberships.get(client.id)?.id ?? null) === (group?.id ?? null) &&
      !(group && unfinished.get(client.id) === group.id)) {
      skip = "Already in the destination group";
    }
    return { key: client.id, name: client.name, skip };
  });
  const eligible = entries.filter(({ skip }) => !skip);
  const atRisk = group?.keep_writeback === false
    ? selection.filter((client) => client.keep_writeback !== false && client.writeback?.trim() && memberships.get(client.id)?.id !== group.id)
    : [];
  const close = () => {
    if (busy) return;
    setReport(null);
    setAction(null);
    setDestination("");
  };
  const move = async (id) => {
    // A repeated change must not replace an image the member keeps as its own.
    const keepsImage = group?.overriding_client_ids?.includes(id);
    return groupJoinResult(await (keepsImage
      ? setClientGroup(id, group.id, false)
      : setClientGroup(id, group?.id ?? null)));
  };
  const run = async (targets, previous) => {
    setBusy(true);
    try {
      const completed = await runClientBatch(targets, 4, async ({ key }) => {
        if (moving) return move(key);
        const response = checkClientResponse(await actions[action](key));
        return response?.note || response?.message;
      });
      const byClient = new Map(targets.map(({ key }, index) => [key, completed[index]]));
      if (moving) {
        setUnfinished((current) => {
          const next = new Map(current);
          for (const [id, { status }] of byClient) {
            if (status === "Needs attention") next.set(id, group?.id);
            else if (status === "Succeeded") next.delete(id);
          }
          return next;
        });
      }
      const items = previous?.entries ?? entries;
      setReport({
        entries: items,
        results: items.map(({ key, skip }, index) => byClient.get(key) ??
          previous?.results[index] ?? { status: "Skipped", message: skip }),
      });
      await refresh?.();
    } finally {
      setBusy(false);
    }
  };

  const retryable = moving && report
    ? report.entries.filter((_, index) => ["Failed", "Needs attention"].includes(report.results[index].status))
    : [];

  return (
    <>
      {(selection.length > 0 || hiddenCount > 0) && (
        <div className="flex flex-wrap items-center gap-2 border-b p-3">
          <p className="text-sm" aria-live="polite">
            {selection.length} shown selected{hiddenCount > 0 && ` · ${hiddenCount} hidden and excluded`}
          </p>
          {Object.keys(actions).map((label) => (
            <Button key={label} variant="outline" size="sm" disabled={!selection.length || (label === "Change group" && !groups)}
              onClick={() => setAction(label)}>{label}</Button>
          ))}
          <Button variant="ghost" size="sm" onClick={onClear}>Clear selection</Button>
        </div>
      )}
      {action && (
        <Modal isOpen onClose={close} title={`${action} · ${report ? "Results" : "Confirm"}`} showCloseButton={!busy}>
          {report ? (
            <>
              <ClientBatchResults items={report.entries} results={report.results} label="Bulk client results" />
              {busy && <p role="status">Running {action.toLowerCase()}…</p>}
            </>
          ) : (
            <>
              {moving && (
                <>
                  <NativeSelect aria-label="Destination group" value={destination} disabled={busy} onChange={(event) => setDestination(event.target.value)}>
                    <NativeSelectOption value="" disabled>Choose a destination</NativeSelectOption>
                    <NativeSelectOption value="none">No group</NativeSelectOption>
                    {groups?.map(({ id, name }) => <NativeSelectOption key={id} value={id}>{name}</NativeSelectOption>)}
                  </NativeSelect>
                  <p className="text-sm">
                    Joining a group can change the boot image, writeback policy, game disks and IP address.
                    Offline clients can change immediately. Running clients take settings at their next boot.
                    An image change can replace a non-persistent writeback disk. A group that keeps persistence enabled leaves a persistent disk with saved changes on its current image until reset. Removing membership leaves the current settings in place.
                  </p>
                  {atRisk.length > 0 && (
                    <div className="space-y-2 rounded-md border p-3 text-sm">
                      <p>This group does not keep disk changes. The server refuses these clients if they have saved changes; reset them first.</p>
                      <ul className="list-disc pl-5">{atRisk.map(({ id, name }) => <li key={id}>{name}</li>)}</ul>
                    </div>
                  )}
                </>
              )}
              <p className="text-sm" aria-live="polite">
                {eligible.length} eligible · {entries.length - eligible.length} skipped · {hiddenCount} hidden and excluded
              </p>
              {busy && <p role="status">Running {action.toLowerCase()}…</p>}
            </>
          )}
          <div className="flex justify-end gap-2">
            <Button variant="outline" disabled={busy} onClick={close}>{report ? "Close" : "Cancel"}</Button>
            {retryable.length > 0 && (
              <Button disabled={busy || !targetChosen} onClick={() => run(retryable, report)}>
                Retry {retryable.length} {retryable.length === 1 ? "client" : "clients"}
              </Button>
            )}
            {!report && <Button disabled={busy || !eligible.length || (moving && !targetChosen)} onClick={() => run(eligible)}>{action}</Button>}
          </div>
        </Modal>
      )}
    </>
  );
}
