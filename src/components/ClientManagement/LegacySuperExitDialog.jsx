import { useState } from "react";
import { Button } from "@/components/ui/button";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { exitLegacySuper } from "@/api/modules/clients";
import { useToastStore } from "@/store/useToastStore";

const TITLE = "Client Management";
const describeError = (cause) => cause?.message || String(cause);

function getSnapshots(masters, masterName) {
  const prefix = `${masterName}@`;
  const belongsToMaster = (value) => Boolean(masterName && value?.startsWith(prefix) && value.length > prefix.length);
  const snapshots = masters?.find((item) => item.name === masterName)?.snapshots ?? [];
  const options = new Set(snapshots
    .map(({ name }) => name.includes("@") ? name : `${prefix}${name}`)
    .filter(belongsToMaster));
  return { options, belongsToMaster };
}

const LegacySuperExitDialog = ({ client, masters, isOpen, onClose, refresh }) => {
  const { user } = useAuth();
  const confirm = useConfirm();
  const { success, error } = useToastStore();
  const [selection, setSelection] = useState(null);
  const [busy, setBusy] = useState(false);

  if (user?.role !== "admin") return null;

  const masterName = client?.master;
  const { options, belongsToMaster } = getSnapshots(masters, masterName);
  const isRecovery = client?.legacy_super_state === "recovery_required";
  const journalSnapshot = client?.legacy_super_snapshot;
  // Recovery uses the journal even if the catalog no longer lists that snapshot.
  if (isRecovery && belongsToMaster(journalSnapshot)) options.add(journalSnapshot);
  const selected = selection?.clientId === client?.id && selection?.master === masterName ? selection?.value : "";
  const snapshot = (isRecovery ? journalSnapshot : selected) || "";
  const offline = typeof client?.status === "string" && client.status.toLowerCase() === "offline";
  const canExit = offline && options.has(snapshot) && !busy;

  const handleExit = async () => {
    if (!canExit) return;
    setBusy(true);
    try {
      const approved = await confirm({
        title: "Exit Legacy Super",
        description: `Confirm the client is offline before exiting. The direct-master legacy mapping for ${client.name} will be replaced with the selected snapshot.`,
        confirmText: "Exit Legacy Super",
        cancelText: "Cancel",
        confirmVariant: "destructive",
      });
      if (!approved) return;

      let exited = false;
      try {
        const response = await exitLegacySuper(client.id, snapshot);
        exited = true;
        success(TITLE, response?.message || "Legacy Super exited successfully.");
      } catch (cause) {
        error(TITLE, `Failed to exit Legacy Super: ${describeError(cause)}`);
      }

      // Even a failed exit can advance the recovery journal. Reload it before
      // allowing another attempt so the new snapshot selection can't override it.
      try {
        await refresh?.();
      } catch (cause) {
        error(TITLE, `Unable to refresh client status: ${describeError(cause)}`);
      }
      if (exited) onClose();
    } catch (cause) {
      error(TITLE, `Unable to confirm Legacy Super exit: ${describeError(cause)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open={isOpen} onOpenChange={(open) => !open && !busy && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Exit Legacy Super</DialogTitle>
          <DialogDescription>
            Select a snapshot belonging to {masterName}. The client must be offline before its direct-master legacy mapping is replaced.
          </DialogDescription>
        </DialogHeader>
        <label className="space-y-2 text-sm font-medium" htmlFor="legacy-super-snapshot">
          Master snapshot
          <NativeSelect
            id="legacy-super-snapshot"
            value={snapshot}
            disabled={isRecovery || busy}
            onChange={(event) => setSelection({ clientId: client?.id, master: masterName, value: event.target.value })}
          >
            <NativeSelectOption value="">Select snapshot…</NativeSelectOption>
            {[...options].map((value) => (
              <NativeSelectOption key={value} value={value}>{value}</NativeSelectOption>
            ))}
          </NativeSelect>
        </label>
        <DialogFooter>
          <Button type="button" variant="ghost" disabled={busy} onClick={onClose}>Cancel</Button>
          <Button type="button" disabled={!canExit} onClick={handleExit}>
            Exit Legacy Super
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
};

export default LegacySuperExitDialog;
