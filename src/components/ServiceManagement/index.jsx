import RestartManagerButton from "@/components/RestartManagerButton";
import { PlayCircle, StopCircle } from "lucide-react";
import { useCallback, useState } from "react";
import { useShallow } from "zustand/shallow";
import { useServiceManager } from "../../hooks/useServiceManager";
import { useAppStore } from "@/store/useAppStore";
import { useConfirm } from "@/contexts/confirmDialog";
import { Button, PageHeader } from "@/components/ui";
import BootScript from "./BootScript";
import FirewallBanner from "./FirewallBanner";
import ServiceConfigModal from "./ServiceConfigModal";
import ServicesList from "./ServicesList";

const ServiceManagement = () => {
  const { fetchServiceConfig, startAllServices, stopAllServices } =
    useServiceManager();
  const confirm = useConfirm();
  const services = useAppStore(
    useShallow((state) => ({ services: state.services })),
  ).services;
  const [globalLoading, setGlobalLoading] = useState(null);
  const [modalState, setModalState] = useState({
    isOpen: false,
    serviceKey: "",
    title: "",
    configContent: "",
    loading: false,
    path: "",
  });

  const handleGlobalAction = async (action, fn) => {
    setGlobalLoading(action);
    try {
      await fn();
    } finally {
      setGlobalLoading(null);
    }
  };

  /**
   * Stopping the whole stack is the widest-blast-radius action in the app:
   * it severs PXE, DHCP/TFTP, the iSCSI target, and file sharing for every
   * client at once, so it is gated and names what it is about to take down.
   */
  const handleStopAll = useCallback(async () => {
    const running = (services || []).filter((service) => service.running);
    const names = running.map((service) => service.display_name || service.name);
    const confirmed = await confirm({
      title: "Stop all services",
      description: `This stops ${
        names.length ? names.join(", ") : "every managed service"
      }. Clients that are still booting are interrupted, and no new client can be provisioned until the services are started again. The server refuses while a client is using its disk.`,
      confirmText: "Stop all services",
      cancelText: "Cancel",
      confirmVariant: "destructive",
      size: "2xl",
    });
    if (!confirmed) return;
    await handleGlobalAction("stop", stopAllServices);
  }, [confirm, services, stopAllServices]);

  const handleViewConfig = useCallback(
    async (serviceKey, serviceName) => {
      setModalState((prev) => ({
        ...prev,
        isOpen: true,
        loading: true,
        title: `${serviceName} Configuration`,
        serviceKey,
      }));
      try {
        const data = await fetchServiceConfig(serviceKey);
        setModalState((prev) => ({
          ...prev,
          configContent: data?.text || "No service config found",
          path: data?.path || "",
          loading: false,
        }));
      } catch (error) {
        setModalState((prev) => ({
          ...prev,
          configContent: `Error: ${error.message}`,
          loading: false,
        }));
      }
    },
    [fetchServiceConfig]
  );

  const closeModal = useCallback(() => {
    setModalState((prev) => ({ ...prev, isOpen: false }));
  }, []);

  return (
    <div className="flex flex-col gap-5">
      <PageHeader
        title="Services"
        description="Manage boot, storage, and file sharing. Stopping all services disconnects active clients."
        actions={
          <>
            <RestartManagerButton />
            <Button
              icon={PlayCircle}
              variant="default"
              disabled={services.length === 0 || services.every((service) => service.running) || !!globalLoading}
              loading={globalLoading === "start"}
              onClick={() => handleGlobalAction("start", startAllServices)}
              title="Start all services"
            >
              Start All
            </Button>
            <Button
              icon={StopCircle}
              variant="outline"
              className="text-destructive hover:bg-destructive/10"
              disabled={!services.some((service) => service.running) || !!globalLoading}
              loading={globalLoading === "stop"}
              onClick={handleStopAll}
              title="Stop all services"
            >
              Stop All
            </Button>
          </>
        }
      />
      <div className="space-y-4 min-h-[50vh]">
        <FirewallBanner />
        {services.length > 0 && (
          <ul aria-label="Service status" className="flex flex-wrap gap-2 md:hidden">
            {services.map((service) => (
              <li key={service.name} className="rounded-lg border border-border bg-card px-2.5 py-1.5 text-xs font-medium">
                <span className={service.running ? "text-success" : "text-destructive"}>{service.display_name || service.name.toUpperCase()}</span>
                <span className="ml-1.5 text-muted-foreground">{service.running ? "Running" : "Stopped"}</span>
              </li>
            ))}
          </ul>
        )}
        <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 2xl:grid-cols-4 gap-4">
          <ServicesList onViewConfig={handleViewConfig} />
        </div>
        <BootScript onViewConfig={handleViewConfig} />
        <ServiceConfigModal
          isOpen={modalState.isOpen}
          onClose={closeModal}
          title={modalState.title}
          serviceKey={modalState.serviceKey}
          initialConfig={modalState.configContent}
          initialLoading={modalState.loading}
          path={modalState.path}
        />
      </div>
    </div>
  );
};

export default ServiceManagement;
