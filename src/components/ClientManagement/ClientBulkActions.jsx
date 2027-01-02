import { useState } from "react";
import { Modal } from "@/components/ui";
import { Checkbox } from "@/components/ui/checkbox";
import { Button } from "@/components/ui/button";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { updateClient } from "@/api/modules/clients";
import { rebootClient, shutdownClient } from "@/api/modules/control";
import { setClientGroup } from "@/api/modules/groups";
import { isOnlineStatus } from "@/lib/clientStatus";
import { checkClientResponse, runClientBatch } from "@/lib/clientBatch";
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
  const [acknowledged, setAcknowledged] = useState("");
  const [busy, setBusy] = useState(false);
  const [report, setReport] = useState(null);
  const moving = action === "Change group";
  const group = groups?.find(({ id }) => id === destination);
  const targetChosen = destination === "none" || !!group;
  const entries = selection.map((client) => {
    const online = isOnlineStatus(client.status);
    let skip;
    if (action === "Wake" && online) skip = "Already online";
    if ((action === "Reboot" || action === "Shut down") && !online) skip = "Offline";
    if (moving && targetChosen && (memberships.get(client.id)?.id ?? null) === (group?.id ?? null)) {
      skip = "Already in the destination group";
    }
    return { key: client.id, name: client.name, skip };
  });
  const eligible = entries.filter(({ skip }) => !skip);
  const atRisk = group?.keep_writeback === false
    ? selection.filter((client) => client.keep_writeback !== false && memberships.get(client.id)?.id !== group.id)
    : [];
  const warningKey = JSON.stringify([destination, ...atRisk.map(({ id }) => id)]);
  const close = () => {
    if (busy) return;
    setReport(null);
    setAction(null);
    setDestination("");
    setAcknowledged("");
  };
  const run = async () => {
    setBusy(true);
    try {
      const completed = await runClientBatch(eligible, 4, async ({ key }) => {
        const response = checkClientResponse(await (moving
          ? actions[action](key, group?.id ?? null)
          : actions[action](key)));
        return response?.note || response?.message;
      });
      let index = 0;
      const results = entries.map(({ skip }) => skip
        ? { status: "Skipped", message: skip }
        : completed[index++]);
      setReport({ entries, results });
      await refresh?.();
    } finally {
      setBusy(false);
    }
  };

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
            <ClientBatchResults items={report.entries} results={report.results} label="Bulk client results" />
          ) : (
            <>
              {moving && (
                <>
                  <NativeSelect aria-label="Destination group" value={destination} disabled={busy} onChange={(event) => { setDestination(event.target.value); setAcknowledged(""); }}>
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
                    <div className="space-y-2 rounded-md border border-destructive p-3 text-sm text-destructive">
                      <p>This group disables persistence. These clients will lose any saved disk changes when their disks reset or are replaced.</p>
                      <ul className="list-disc pl-5">{atRisk.map(({ id, name }) => <li key={id}>{name}</li>)}</ul>
                      <label className="flex items-center gap-2">
                        <Checkbox checked={acknowledged === warningKey} disabled={busy}
                          onCheckedChange={(checked) => setAcknowledged(checked ? warningKey : "")} />
                        I understand that saved disk changes will be lost
                      </label>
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
            {!report && <Button disabled={busy || !eligible.length || (moving && !targetChosen) || (!!atRisk.length && acknowledged !== warningKey)} onClick={run}>{action}</Button>}
          </div>
        </Modal>
      )}
    </>
  );
}
