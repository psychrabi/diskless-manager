import { useToastStore } from "@/store/useToastStore";
import { authenticateAdmin } from "@/api/modules/auth";
import {
  Eye,
  Play,
  RefreshCcw,
  StopCircle,
  ToggleLeft,
  ToggleRight,
} from "lucide-react";
import { useState } from "react";
import { Badge } from "@/components/ui/badge";
import { Button, Card, Input, Modal } from "@/components/ui";
import { getServiceIcon } from "@/constants/serviceIcons";

const serviceNames = { dhcp: "DHCP", tftp: "TFTP", http: "HTTP", iscsi: "iSCSI", nfs: "NFS", samba: "Samba" };

const serviceDescriptions = {
  dhcp: "Provides IP addresses and PXE boot parameters to network boot clients.",
  tftp: "Serves boot files (bootloader, kernel, initrd, boot menu ipxe files) via TFTP protocol.",
  iscsi: "iSCSI Target (LIO) — serves disk images as network block devices via LIO/ConfigFS.",
  nfs: "Network File System server for sharing filesystems (used for linux OSes).",
  samba: "Samba file server for Windows-compatible network file sharing.",
  http: "Apache2 HTTP server for serving boot files and iPXE scripts.",
};

export default function ServiceCard({
  onViewConfig,
  service,
  startService,
  stopService,
  restartService,
  enableServiceBoot,
  disableServiceBoot,
}) {
  const { success, error: showError } = useToastStore();
  const [loadingAction, setLoadingAction] = useState(null);
  const [elevation, setElevation] = useState(null);
  const [adminUsername, setAdminUsername] = useState("");
  const [adminPassword, setAdminPassword] = useState("");

  const handleAction = async (action, fn) => {
    setLoadingAction(action);
    const labels = { start: "started", stop: "stopped", restart: "restarted" };
    try {
      await fn(service.name);
      success(`${displayName} ${labels[action] || action} successfully`);
    } catch (e) {
      if (e.status === 403) {
        setElevation({ action, fn });
        return;
      }
      showError(`Failed to ${action} ${displayName}: ${e.message || e}`);
    } finally {
      setLoadingAction(null);
    }
  };

  const closeElevation = () => {
    setElevation(null);
    setAdminUsername("");
    setAdminPassword("");
  };

  const authorizeAndRetry = async (event) => {
    event.preventDefault();
    setLoadingAction(elevation.action);
    try {
      const response = await authenticateAdmin(adminUsername, adminPassword);
      if (response.user?.role !== "admin") throw new Error("Administrator account required");
      await elevation.fn(service.name, response.token);
      const labels = { start: "started", stop: "stopped", restart: "restarted" };
      success(`${displayName} ${labels[elevation.action]} successfully`);
      setElevation(null);
      setAdminPassword("");
    } catch (e) {
      showError(`Authorization failed: ${e.message || e}`);
    } finally {
      setLoadingAction(null);
    }
  };

  const handleBootToggle = async () => {
    const action = service.starts_on_boot ? "disable_boot" : "enable_boot";
    const fn = service.starts_on_boot ? disableServiceBoot : enableServiceBoot;
    const label = service.starts_on_boot
      ? "will no longer start on boot"
      : "will now start on boot";
    setLoadingAction(action);
    try {
      await fn(service.name);
      success(`${displayName} ${label}`);
    } catch (e) {
      showError(`Failed to change boot setting for ${displayName}: ${e.message || e}`);
    } finally {
      setLoadingAction(null);
    }
  };

  const Icon = getServiceIcon(service.name);
  const displayName = service.display_name || serviceNames[service.name] || service.name;

  return (
    <Card
      icon={Icon}
      title={<h2 className="wrap-anywhere">{displayName}</h2>}
      subtitle={displayName.toLowerCase() === service.name.toLowerCase() ? undefined : service.name}
      className="pt-0 md:row-span-4 md:grid md:grid-rows-subgrid md:gap-y-0"
      headerClass="flex-nowrap [&>div:first-child]:flex-1 [&>div:last-child]:shrink-0"
      bodyClass="md:row-span-3 md:grid md:grid-rows-subgrid"
      actions={
        <Badge variant={service.running ? "success" : "destructive"} className="gap-1.5">
          <span className="size-1.5 rounded-full bg-current" aria-hidden="true" />
          {service.running ? "Running" : "Stopped"}
        </Badge>
      }
    >
      <div className="flex flex-col gap-2 pb-3 md:pt-3">
        <p className="text-sm leading-relaxed text-muted-foreground">
          {serviceDescriptions[service.name] || "System service"}
        </p>
        {service.pid != null && <p className="mt-auto text-xs text-muted-foreground">Process ID: {service.pid}</p>}
      </div>

      <div className="flex flex-wrap gap-2">
        {service.running ? (
          <>
            <Button
              icon={RefreshCcw}
              variant="outline"
              className="flex-1"
              loading={loadingAction === "restart"}
              onClick={() => handleAction("restart", restartService)}
            >
              Restart
            </Button>
            <Button
              icon={StopCircle}
              variant="destructive"
              className="flex-1"
              loading={loadingAction === "stop"}
              onClick={() => handleAction("stop", stopService)}
            >
              Stop
            </Button>
          </>
        ) : (
          <Button
            icon={Play}
            variant="success"
            className="flex-1"
            loading={loadingAction === "start"}
            onClick={() => handleAction("start", startService)}
          >
            Start
          </Button>
        )}
      </div>
      <div className="mt-3 flex flex-wrap items-center justify-between gap-x-2 border-t border-border pt-2">
        <Button
          icon={Eye}
          variant="ghost"
          onClick={() => onViewConfig(service.name, displayName)}
        >
          View Config
        </Button>
        <Button
          icon={service.starts_on_boot ? ToggleRight : ToggleLeft}
          variant="ghost"
          className={service.starts_on_boot ? "text-primary" : "text-muted-foreground"}
          aria-pressed={Boolean(service.starts_on_boot)}
          loading={loadingAction === "enable_boot" || loadingAction === "disable_boot"}
          onClick={handleBootToggle}
        >
          Start on boot
        </Button>
      </div>
      <Modal isOpen={!!elevation} onClose={closeElevation} title="Administrator authorization" size="sm">
        <form onSubmit={authorizeAndRetry} className="space-y-4">
          <p className="text-sm text-muted-foreground">Enter administrator credentials to perform this action.</p>
          <Input label="Administrator username" value={adminUsername} onChange={(e) => setAdminUsername(e.target.value)} required autoComplete="username" />
          <Input label="Administrator password" type="password" value={adminPassword} onChange={(e) => setAdminPassword(e.target.value)} required autoComplete="current-password" />
          <Button type="submit" className="w-full" loading={loadingAction === elevation?.action}>Authorize</Button>
        </form>
      </Modal>
    </Card>
  );
}
