import { useEffect, useState } from "react";
import { useWatch } from "react-hook-form";
import { apiRequest } from "@/api/client";
import { useConfirm } from "@/contexts/confirmDialog";
import { usePxeAction } from "@/hooks/usePxeAction";
import { Button } from "../../ui";
import PxeProgress from "./PxeProgress";

export default function PxeTools({ control, setValue, config }) {
  const confirm = useConfirm();
  const task = usePxeAction();
  const isc = useWatch({ control, name: "enabled" });
  const [active, setActive] = useState(null);
  const [enabled, setEnabled] = useState(false);
  const [installed, setInstalled] = useState(false);
  const [secureChoice, setSecure] = useState(null);
  const secure = secureChoice ?? Boolean(config?.boot_file_uefi64_shim || config?.boot_file_uefi_arm64_shim);
  const [statusError, setStatusError] = useState(false);

  useEffect(() => {
    let current = true;
    apiRequest("/api/pxe/manage").then((status) => {
      if (current) {
        setActive(status.active);
        setEnabled(status.enabled);
        setStatusError(false);
      }
    }).catch(() => { if (current) setStatusError(true); });
    return () => { current = false; };
  }, [config]);

  const install = async () => {
    const response = await task.run({ action: "install_loaders" },
      "Downloading and verifying iPXE and signed shims…", "Verified boot files installed. Review and save the DHCP fields.");
    if (!response) return;
    const dir = response.directory;
    const loaders = {
      boot_file_legacy: "undionly.kpxe",
      boot_file_uefi32: "ipxe.efi",
      boot_file_uefi64: "x86_64-sb/snponly.efi",
      boot_file_uefi_arm64: "arm64-sb/snponly.efi",
      boot_file_uefi64_shim: secure ? "x86_64-sb/snponly-shimx64.efi" : "",
      boot_file_uefi_arm64_shim: secure ? "arm64-sb/snponly-shimaa64.efi" : "",
    };
    for (const [key, path] of Object.entries(loaders)) {
      setValue(key, path ? `${dir}/${path}` : "", { shouldDirty: true, shouldValidate: true });
    }
    setInstalled(true);
  };

  const changeProxy = async (enabled) => {
    if (!await confirm({
      title: enabled ? "Activate proxy DHCP?" : "Stop proxy DHCP?",
      description: enabled
        ? "Apply the saved DHCP settings and restart the proxy. Your router must provide addresses. Existing PXE clients may need to retry."
        : "Stop and disable the proxy at boot. Clients will need another source of network boot information.",
      confirmText: enabled ? "Activate proxy" : "Stop proxy", cancelText: "Cancel",
    })) return;
    const result = await task.run({ action: "proxy", enabled },
      enabled ? "Validating and activating proxy DHCP…" : "Stopping proxy DHCP…",
      enabled ? "Proxy DHCP is active." : "Proxy DHCP is disabled.");
    if (result) {
      setActive(result.active);
      setEnabled(result.active);
    }
  };

  const busy = Boolean(task.pending);
  const canApply = !busy && active !== null && config?.enabled === false && isc === false;
  return (
    <div className="col-span-full grid gap-3 rounded-lg border p-3 text-sm">
      <strong>Verified bootloaders</strong>
      <p className="text-muted-foreground">Install iPXE 2.0.0 in a separate TFTP directory. Review the new paths before saving DHCP.</p>
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={secure} disabled={busy} onChange={(e) => setSecure(e.target.checked)} />
        Use the signed x64 and ARM64 shims
      </label>
      <Button type="button" variant="outline" onClick={install} disabled={busy}>Install and fill bootloader paths</Button>
      {installed && <p role="status">Files verified. Save DHCP settings to use the filled paths.</p>}
      <strong>Proxy DHCP · {statusError ? "Status unavailable" : active === null ? "Checking…" : active ? "Active" : enabled ? "Enabled but stopped" : "Off"}</strong>
      <p className="text-muted-foreground">For router-assigned addresses, clear DHCP Server and save. In Services, stop ISC DHCP and disable start at boot. Apply the proxy after each change to saved network settings.</p>
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" disabled={!canApply} onClick={() => changeProxy(true)}>
          {active ? "Reapply proxy DHCP" : "Activate proxy DHCP"}
        </Button>
        {(active || enabled) && <Button type="button" variant="outline" disabled={busy} onClick={() => changeProxy(false)}>Stop proxy DHCP</Button>}
      </div>
      <PxeProgress {...task} />
    </div>
  );
}
