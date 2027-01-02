import { useClientActions } from "@/hooks/useClientActions";
import {
  Card,
  CardContent,
} from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Skeleton } from "@/components/ui/skeleton";
import { Modal, PageHeader, StatCard } from "@/components/ui";
import ClientActionsMenu from "./ClientActionsMenu";
import { HardDrive, PlusCircle, Users, Wifi, WifiOff, History, Clock, ChevronDown } from "lucide-react";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { useShallow } from "zustand/react/shallow";
import { useAppStore } from "../../store/useAppStore";
import { isOnlineStatus } from "@/lib/clientStatus";
import { listImages } from "@/api/modules/images";
import { getSettings } from "@/api/modules/system";
import { listGroups } from "@/api/modules/groups";
import { exportClientCsv } from "@/lib/clientCsv";
import ClientCsvImport from "./ClientCsvImport";
import ClientFormModal from "./ClientFormModal";
import SystemSection from "./SystemSection";
import { getNextClientIdentity } from "./clientDefaults";
import ClientTable from "./ClientTable";
import ClientHero from "./ClientHero";
import PowerActionModal from "./PowerActionModal";
import AuditLogViewer from "./AuditLogViewer";
import ScheduledOperationsList from "./ScheduledOperationsList";
import LegacySuperExitDialog from "./LegacySuperExitDialog";

const MemoizedClientTable = memo(ClientTable);

const ClientManagement = () => {
  const {
    clients,
    clientsError,
    fetchClients,
    fetchImages,
    fetchMasters,
    masters,
    imageCatalog,
    mastersError,
    mastersLoaded,
    loading,
  } = useAppStore(
    useShallow((state) => ({
      clients: state.clients,
      clientsError: state.clientsError,
      fetchClients: state.fetchClients,
      fetchImages: state.fetchImages,
      fetchMasters: state.fetchMasters,
      masters: state.masters,
      imageCatalog: state.imageCatalog,
      mastersError: state.mastersError,
      mastersLoaded: state.mastersLoaded,
      loading: state.loading,
    })),
  );

  const [groups, setGroups] = useState(null);
  const [groupsError, setGroupsError] = useState("");
  const [exportParts, setExportParts] = useState([]);
  const [exportError, setExportError] = useState("");
  const [importCatalog, setImportCatalog] = useState(null);
  const [importError, setImportError] = useState("");
  const openImport = async () => {
    setImportError("");
    try {
      const [imageRecords, settings] = await Promise.all([listImages(), getSettings()]);
      setImportCatalog({ imageRecords, targetPrefix: settings.iscsi.target_prefix });
    } catch (error) {
      setImportError(error.message || "Unable to load CSV validation settings.");
    }
  };
  const fetchGroups = useCallback(() => listGroups().then(
    (items) => {
      setGroups(items);
      setGroupsError("");
    },
    (error) => {
      setGroups(null);
      setGroupsError(error.message || "Unable to load groups.");
    },
  ), []);
  useEffect(() => { void fetchGroups(); }, [fetchGroups]);

  const downloadCsv = (csv, filename) => {
    const url = URL.createObjectURL(new Blob([csv], { type: "text/csv;charset=utf-8" }));
    const link = document.createElement("a");
    link.href = url;
    link.download = filename;
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 0);
  };

  const exportCsv = () => {
    setExportError("");
    try {
      const parts = exportClientCsv(clients, groups);
      if (parts.length === 1) downloadCsv(parts[0], "clients.csv");
      else setExportParts(parts);
    } catch (error) {
      setExportError(error.message);
    }
  };

  const [isModalOpen, setIsModalOpen] = useState(false);
  const [powerAction, setPowerAction] = useState(null);
  const [isAuditLogViewerOpen, setIsAuditLogViewerOpen] = useState(false);
  const [isScheduledOperationsOpen, setIsScheduledOperationsOpen] = useState(false);
  const [legacySuperClient, setLegacySuperClient] = useState(null);
  const [systemClient, setSystemClient] = useState(null);
  const [client, setClient] = useState({
    name: "",
    mac: "",
    ip: "",
    master: "",
    snapshot: "",
    clone: "",
  });
  const [contextMenu, setContextMenu] = useState({
    isOpen: false,
    x: 0,
    y: 0,
    client: null,
  });
  const contextMenuRequestId = useRef(0);

  // `?client=<id>` deep links from an alarm to the one client it names.
  const [searchParams] = useSearchParams();
  const focusClientId = searchParams.get("client");
  const focusClient = useMemo(
    () =>
      focusClientId
        ? clients.find((item) => item.id === focusClientId) || null
        : null,
    [clients, focusClientId],
  );

  const handleClientContextMenu = useCallback((event, client) => {
    event.preventDefault();
    setContextMenu({
      isOpen: true,
      x: event.clientX,
      y: event.clientY,
      client: client,
      requestId: ++contextMenuRequestId.current,
    });
  }, []);

  const closeContextMenu = useCallback(() => {
    setContextMenu((prev) => ({ ...prev, isOpen: false }));
  }, []);

  // refreshData callback for actions
  const refreshData = useCallback(async () => {
    // Saving a Super session adds a snapshot, which the image list carries.
    await Promise.all([fetchClients(), fetchImages(), fetchMasters(), fetchGroups()]);
  }, [fetchClients, fetchImages, fetchMasters, fetchGroups]);

  const openEdit = useCallback((client) => {
    // Snapshots may have been published since this page loaded its images.
    void fetchMasters();
    setClient(client);
    setIsModalOpen(true);
  }, [fetchMasters]);
  const openPower = useCallback((client, operation) => {
    setClient(client);
    setPowerAction(operation);
  }, []);
  const clientActions = useClientActions({ refresh: refreshData, openEdit, openPower });
  const contextActions = useMemo(() => ({ ...clientActions, system: setSystemClient }), [clientActions]);

  const handleClientFormModalOpen = useCallback(() => {
    const { name: newName, ip: newIp } = getNextClientIdentity(clients);

    setClient({
      name: newName,
      mac: "",
      ip: newIp,
      master: masters.length > 0 ? masters[0].name : "",
      snapshot: "",
      clone: "",
    });
    setIsModalOpen(true);
  }, [clients, masters]);

  // Calculate statistics
  const onlineClients = useMemo(() => clients.filter((c) => isOnlineStatus(c.status)).length, [clients]);
  const offlineClients = clients.length - onlineClients;
  const persistentClients = useMemo(() => clients.filter((c) => c.keep_writeback !== false).length, [clients]);

  if (loading && clients.length === 0) {
    return (
      <div className="flex flex-col gap-5">
        <div className="space-y-2">
          <Skeleton className="h-3 w-20" />
          <Skeleton className="h-8 w-48" />
          <Skeleton className="h-4 w-96 max-w-full" />
        </div>
        <div className="hidden grid-cols-2 gap-4 md:grid xl:grid-cols-4">
          {Array.from({ length: 4 }, (_, i) => (
            <Skeleton key={i} className="h-32 rounded-2xl" />
          ))}
        </div>
        <Card>
          <CardContent>
            <div className="flex flex-col gap-3" aria-hidden="true">
              {Array.from({ length: 5 }, (_, index) => (
                <Skeleton key={index} className="h-12 w-full" />
              ))}
            </div>
          </CardContent>
        </Card>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-5">
      <PageHeader
        title="Clients"
        description="Every diskless machine, its current image, and the storage it is streaming."
        actions={
          <div className="flex w-full gap-2 sm:w-auto sm:[&>button]:flex-none [&>button]:h-10 [&>button]:flex-1 [&>button]:whitespace-nowrap">
            <DropdownMenu>
              <DropdownMenuTrigger render={<Button variant="outline" />}>
                Operations <ChevronDown data-icon="inline-end" />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem disabled={!groups || !mastersLoaded || !!mastersError || !!clientsError} onClick={openImport}>
                  Import CSV
                </DropdownMenuItem>
                <DropdownMenuItem disabled={!groups || !clients.length || !!clientsError} onClick={exportCsv}>
                  Export CSV
                </DropdownMenuItem>
                <DropdownMenuItem onClick={() => setIsScheduledOperationsOpen(true)}>
                  <Clock /> Scheduled Ops
                </DropdownMenuItem>
                <DropdownMenuItem onClick={() => setIsAuditLogViewerOpen(true)}>
                  <History /> Audit Logs
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
            <Button
              variant="default"
              size="sm"
              onClick={handleClientFormModalOpen}
            >
              <PlusCircle data-icon="inline-start" />
              Add Client
            </Button>
          </div>
        }
      />
      {groupsError && (
        <div role="alert" className="flex flex-wrap items-center gap-3 text-sm">
          <span>Unable to load client groups. {groupsError}</span>
          <Button variant="outline" onClick={fetchGroups}>Retry groups</Button>
        </div>
      )}
      {exportError && <p role="alert" className="text-sm text-destructive">{exportError}</p>}
      {exportParts.length > 0 && (
        <Modal isOpen onClose={() => setExportParts([])} title="Export clients">
          <p>The export is split into {exportParts.length} files so each fits the import limits.</p>
          <div className="flex flex-wrap gap-2">
            {exportParts.map((csv, index) => {
              const filename = `clients-${index + 1}.csv`;
              return <Button key={filename} variant="outline" onClick={() => downloadCsv(csv, filename)}>{filename}</Button>;
            })}
          </div>
        </Modal>
      )}
      {importError && <p role="alert" className="text-sm text-destructive">{importError}</p>}
      {importCatalog && (
        <ClientCsvImport clients={clients} groups={groups ?? []} images={imageCatalog}
          {...importCatalog} onClose={() => setImportCatalog(null)} refresh={refreshData} />
      )}
      {clientsError && (
        <div
          role="alert"
          className="flex items-center justify-between gap-4 rounded-lg border border-destructive/40 bg-destructive/5 p-4 text-sm"
        >
          <span>Failed to load clients: {clientsError}</span>
          <Button variant="outline" onClick={() => fetchClients()}>
            Retry
          </Button>
        </div>
      )}
      {clients.length > 0 && (
        <div className="hidden grid-cols-2 gap-4 md:grid xl:grid-cols-4">
          <StatCard
            icon={Users}
            label="Total clients"
            value={clients.length}
            hint="registered"
            tone="info"
            className="p-3 sm:p-5"
          />
          <StatCard
            icon={Wifi}
            label="Online"
            value={onlineClients}
            hint="streaming now"
            tone="success"
            progress={clients.length ? (onlineClients / clients.length) * 100 : 0}
            className="p-3 sm:p-5"
          />
          <StatCard
            icon={WifiOff}
            label="Offline"
            value={offlineClients}
            hint="powered down"
            tone={offlineClients > 0 ? "warning" : "primary"}
            className="p-3 sm:p-5"
          />
          <StatCard
            icon={HardDrive}
            label="Persistent"
            value={persistentClients}
            hint="writeback on"
            tone="primary"
            progress={clients.length ? (persistentClients / clients.length) * 100 : 0}
            className="p-3 sm:p-5"
          />
        </div>
      )}

      {clients.length > 0 && (
        <p className="flex flex-wrap items-center gap-x-3 gap-y-1 text-sm text-muted-foreground md:hidden">
          <span className="font-medium text-foreground">{clients.length} clients</span>
          <span className="flex items-center gap-1.5"><span aria-hidden="true" className="size-2 rounded-full bg-success" />{onlineClients} online</span>
          <span className="flex items-center gap-1.5"><span aria-hidden="true" className="size-2 rounded-full bg-warning" />{offlineClients} offline</span>
          <span>{persistentClients} persistent</span>
        </p>
      )}

      {/* Client Table or Empty State */}
      {clients.length === 0 ? (
        clientsError ? null : <ClientHero handleClientFormModalOpen={handleClientFormModalOpen} />
      ) : (
        <MemoizedClientTable
          key={focusClient?.id || "all-clients"}
          handleClientContextMenu={handleClientContextMenu}
          focusClient={focusClient}
          groups={groups}
          refresh={refreshData}
        />
      )}
      {contextMenu.isOpen && contextMenu.client && (
        <ClientActionsMenu
          key={contextMenu.requestId}
          xPos={contextMenu.x}
          yPos={contextMenu.y}
          targetClient={contextMenu.client}
          onClose={closeContextMenu}
          actions={contextActions}
          onExitLegacySuper={setLegacySuperClient}
          targetImage={masters.find((image) => image.name === contextMenu.client.master || image.id === contextMenu.client.master)}
        />
      )}
      {legacySuperClient && (
        <LegacySuperExitDialog
          client={clients.find((item) => item.id === legacySuperClient.id) || legacySuperClient}
          masters={masters}
          isOpen
          onClose={() => setLegacySuperClient(null)}
          refresh={refreshData}
        />
      )}
      <ClientFormModal
        client={client}
        setClient={setClient}
        masters={masters}
        isOpen={isModalOpen}
        onClose={() => setIsModalOpen(false)}
        refresh={refreshData}
      />
      {systemClient && (
        <Modal isOpen onClose={() => setSystemClient(null)} title={`System — ${systemClient.name}`} size="xl">
          <SystemSection clientId={systemClient.id} />
        </Modal>
      )}
      <PowerActionModal
        client={client}
        type={powerAction}
        isOpen={!!powerAction}
        onClose={() => setPowerAction(null)}
        onSuccess={refreshData}
      />
      <AuditLogViewer
        isOpen={isAuditLogViewerOpen}
        onClose={() => setIsAuditLogViewerOpen(false)}
      />
      <ScheduledOperationsList
        isOpen={isScheduledOperationsOpen}
        onClose={() => setIsScheduledOperationsOpen(false)}
      />
    </div>
  );
};

export default ClientManagement;
