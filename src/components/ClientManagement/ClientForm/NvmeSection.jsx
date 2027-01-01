import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Spinner } from "@/components/ui/spinner";
import { RefreshCw, Server, Trash2 } from "lucide-react";

function StatusValue({ label, children }) {
  return (
    <div>
      <span className="text-muted-foreground">{label}</span>{" "}
      <span>{children}</span>
    </div>
  );
}

/** Experimental NVMe/TCP export controls for a saved client. */
export function NvmeSection({ client, status, loading, ready, error, action, onPrepare, onRefresh, onRemove }) {
  return (
    <section aria-labelledby="client-nvme-title" className="rounded-lg border border-border bg-muted/30 p-4">
      <div className="mb-3 flex items-start justify-between gap-3">
        <div>
          <h3 id="client-nvme-title" className="flex items-center gap-2 text-sm font-semibold">
            <Server className="size-4" aria-hidden="true" />
            Experimental NVMe/TCP
          </h3>
          <p className="mt-1 text-xs text-muted-foreground">
            Exposes this client's existing ZVOL through Linux NVMe/TCP.
            A prepared client with a Windows image boots from it, so the image
            must contain the NVMe/TCP boot driver and Secure Boot must be off.
            Remove the target to boot over iSCSI again.
          </p>
        </div>
        <Badge variant={loading ? "secondary" : ready ? "default" : "outline"}>
          {loading ? "Checking..." : ready ? "Ready" : "Not ready"}
        </Badge>
      </div>

      <div className="grid gap-2 text-sm sm:grid-cols-2">
        <div>
          <span className="text-muted-foreground">NQN:</span>
          <div className="break-all text-xs">{status?.nqn || "—"}</div>
        </div>
        <div>
          <span className="text-muted-foreground">Block device:</span>
          <div className="break-all text-xs">
            {status?.block_device || client?.block_device || client?.block_store || "—"}
          </div>
        </div>
        <StatusValue label="Namespace:">{status?.namespace_enabled ? "Enabled" : "Disabled"}</StatusValue>
        <StatusValue label="TCP port:">{status?.tcp_port || 4420}</StatusValue>
        <StatusValue label="Subsystem:">{status?.subsystem_present ? "Present" : "Missing"}</StatusValue>
        <StatusValue label="Port attached:">{status?.port_attached ? "Yes" : "No"}</StatusValue>
        <StatusValue label="Access:">
          {!status?.subsystem_present ? "—" : status.allow_any_host ? "Open to any host" : "Restricted to this client"}
        </StatusValue>
        <StatusValue label="Next boot:">{status?.boot_enabled ? "NVMe/TCP" : "iSCSI"}</StatusValue>
      </div>

      {error && (
        <Alert variant="destructive" className="mt-3">
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      )}

      <div className="mt-4 flex flex-wrap gap-2">
        <Button type="button" variant="default" disabled={Boolean(action)} onClick={onPrepare}>
          {action === "prepare" ? <Spinner data-icon="inline-start" /> : <Server data-icon="inline-start" />}
          {action === "prepare"
            ? "Preparing..."
            : ready
              ? "Refresh NVMe/TCP Target"
              : "Prepare NVMe/TCP Target"}
        </Button>
        <Button type="button" variant="ghost" disabled={Boolean(action) || loading} onClick={onRefresh}>
          <RefreshCw data-icon="inline-start" />
          Refresh Status
        </Button>
        <Button type="button" variant="ghost" disabled={Boolean(action) || !(status?.subsystem_present || status?.boot_enabled)} onClick={onRemove}>
          <Trash2 data-icon="inline-start" />
          {action === "remove" ? "Removing..." : "Remove NVMe Target"}
        </Button>
      </div>
    </section>
  );
}
