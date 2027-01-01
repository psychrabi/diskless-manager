import { useEffect, useState } from "react";
import {
  getClientNvmeOfStatus,
  prepareClientNvmeOf,
  removeClientNvmeOf,
} from "@/api/modules/clients";
import { readConfig } from "@/api/modules/config";
import { useToastStore } from "@/store/useToastStore";

async function resolveNvmeServerIp() {
  const config = await readConfig();
  return (
    config?.settings?.dhcp?.next_server_ip ||
    config?.settings?.server?.ip_address ||
    config?.settings?.http?.server_ip ||
    ""
  ).trim();
}

export function useClientNvmeExport({ client, isOpen, enabled }) {
  const { success, error } = useToastStore();
  const clientId = client?.id;
  const clientName = client?.name;
  const [nvmeStatus, setNvmeStatus] = useState(null);
  const [nvmeLoading, setNvmeLoading] = useState(Boolean(isOpen && clientId && enabled));
  const [nvmeAction, setNvmeAction] = useState(null);
  const [nvmeError, setNvmeError] = useState("");

  const loadNvmeStatus = async () => {
    if (!isOpen || !clientId || !enabled) {
      setNvmeStatus(null);
      setNvmeError("");
      return;
    }

    setNvmeLoading(true);
    setNvmeError("");
    try {
      const status = await getClientNvmeOfStatus(clientId);
      setNvmeStatus(status);
    } catch (e) {
      setNvmeStatus(null);
      setNvmeError(e?.message || String(e));
    } finally {
      setNvmeLoading(false);
    }
  };

  useEffect(() => {
    if (!isOpen || !clientId || !enabled) return;
    let cancelled = false;
    getClientNvmeOfStatus(clientId).then(
      (status) => {
        if (cancelled) return;
        setNvmeStatus(status);
        setNvmeError("");
        setNvmeLoading(false);
      },
      (failure) => {
        if (cancelled) return;
        setNvmeStatus(null);
        setNvmeError(failure?.message || String(failure));
        setNvmeLoading(false);
      },
    );
    return () => { cancelled = true; };
  }, [clientId, isOpen, enabled]);

  const handlePrepareNvme = async () => {
    if (!clientId || !enabled) return;

    setNvmeAction("prepare");
    setNvmeError("");
    try {
      const serverIp = await resolveNvmeServerIp();
      if (!serverIp) {
        throw new Error("No diskless server IP is configured.");
      }

      const preparation = await prepareClientNvmeOf(clientId, serverIp);
      setNvmeStatus({ ...preparation.export, boot_enabled: true });
      success(
        "NVMe/TCP",
        `NVMe/TCP target prepared for ${clientName} on ${serverIp}:4420.`
      );
    } catch (e) {
      const message = e?.message || String(e);
      setNvmeError(message);
      error("NVMe/TCP", e);
    } finally {
      setNvmeAction(null);
    }
  };

  const handleRemoveNvme = async () => {
    if (!clientId) return;

    setNvmeAction("remove");
    setNvmeError("");
    try {
      await removeClientNvmeOf(clientId);
      success("NVMe/TCP", `NVMe/TCP target removed for ${clientName}.`);
      await loadNvmeStatus();
    } catch (e) {
      const message = e?.message || String(e);
      setNvmeError(message);
      error("NVMe/TCP", e);
    } finally {
      setNvmeAction(null);
    }
  };

  const nvmeReady = Boolean(
    nvmeStatus?.subsystem_present &&
      nvmeStatus?.namespace_enabled &&
      nvmeStatus?.port_attached
  );

  return {
    status: nvmeStatus,
    loading: nvmeLoading,
    ready: nvmeReady,
    error: nvmeError,
    action: nvmeAction,
    onPrepare: handlePrepareNvme,
    onRefresh: loadNvmeStatus,
    onRemove: handleRemoveNvme,
  };
}
