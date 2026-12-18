import { useCallback } from "react";
import { getSuperStatus } from "@/api/modules/clients";
import { getPendingClientRecoveries } from "@/api/modules/reconciliation";
import { ContextMenu } from "@/components/ui/ContextMenu";
import { useAuth } from "@/contexts/auth";
import { useRefreshableData } from "@/hooks/useRefreshableData";

// The page mounts a fresh menu for each opening, even for the same client.
export default function ClientActionsMenu({ targetClient, ...menuProps }) {
  const { user } = useAuth();
  const enabled = user?.role === "admin";
  const clientId = targetClient.id;
  const loadStatus = useCallback(async () => {
    const [status, response] = await Promise.all([
      getSuperStatus(clientId),
      getPendingClientRecoveries(),
    ]);
    const storageRecovery = (response.recoveries ?? []).some(
      (recovery) => recovery.client_id === clientId && recovery.kind !== "boot_failure",
    );
    return { ...status, storage_recovery: storageRecovery };
  }, [clientId]);
  const { data, error } = useRefreshableData(loadStatus, { enabled });

  return (
    <ContextMenu
      {...menuProps}
      isOpen
      targetClient={targetClient}
      superStatus={enabled ? data : null}
      superLoading={enabled && !data && !error}
      superError={enabled && Boolean(error)}
    />
  );
}
