import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import { Trash2 } from "lucide-react";

const ONLINE_HINT_ID = "delete-writeback-online-hint";

/** Destructive storage actions, kept apart from Save/Cancel. */
export function DangerZone({ online, deleting, onDeleteWriteback }) {
  return (
    <section aria-labelledby="client-danger-zone-title" className="space-y-3 rounded-lg border border-destructive/40 bg-destructive/5 p-4">
      <h3 id="client-danger-zone-title" className="text-sm font-semibold text-destructive">Danger zone</h3>
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="space-y-1 text-xs text-muted-foreground">
          <p>
            Deleting writeback discards every change in this client's boot and game clones.
            Storage is recreated from its configured sources on the next PXE boot.
          </p>
          {online && (
            <p id={ONLINE_HINT_ID} className="font-medium text-foreground">
              Take the client offline before deleting its writeback.
            </p>
          )}
        </div>
        <Button
          type="button"
          variant="destructive"
          className="shrink-0"
          disabled={deleting || online}
          aria-describedby={online ? ONLINE_HINT_ID : undefined}
          onClick={onDeleteWriteback}
        >
          {deleting ? <Spinner data-icon="inline-start" /> : <Trash2 data-icon="inline-start" />}
          {deleting ? "Deleting..." : "Delete Writeback"}
        </Button>
      </div>
    </section>
  );
}
