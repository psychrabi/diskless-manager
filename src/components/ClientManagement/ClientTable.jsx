import { forwardRef, useEffect, useMemo, useState } from "react";
import { TableVirtuoso } from "react-virtuoso";
import { Search } from "lucide-react";
import { useAppStore } from "../../store/useAppStore";
import { useMetrics } from "@/contexts/useMetrics";
import { getClientIoMetrics } from "@/api/modules/dashboard";
import { Input } from "@/components/ui/input";
import { FilterToggleGroup, NoMatchesState } from "@/components/ui/FilterToolbar";
import { isOnlineStatus } from "@/lib/clientStatus";
import ClientTableEmptyState from "./ClientTableEmptyState";
import ClientTableHeader from "./ClientTableHeader";
import ClientTableRow from "./ClientTableRow";

const syncClientStatuses = (clients, metricsMap) => {
  let hasChanges = false;

  const updatedClients = clients.map((client) => {
    const nextStatus = metricsMap[client.ip]?.status;
    if (!nextStatus || nextStatus === client.status) {
      return client;
    }

    hasChanges = true;
    return { ...client, status: nextStatus };
  });

  return hasChanges ? updatedClients : clients;
};

// Define Virtuoso components outside to prevent remounting
const VirtuosoTableComponents = {
  Table: ({ style, ...props }, ref) => (
    <table
      {...props}
      className="w-full min-w-0 bg-card xl:min-w-[1000px]"
      style={{ ...style }}
      ref={ref}
    />
  ),
  TableBody: forwardRef((props, ref) => <tbody {...props} ref={ref} />),
  TableRow: forwardRef((props, ref) => {
    // Destructure to avoid passing non-DOM props to tr, but capture item and context

    const { item, context, ...rest } = props;
    return (
      <tr
        {...rest}
        onContextMenu={(e) => {
          if (context?.handleClientContextMenu && item) {
            context.handleClientContextMenu(e, item);
          }
        }}
        className={`group border-b border-border/60 transition-colors hover:bg-muted/30 cursor-context-menu ${props.className || ""
          }`}
        ref={ref}
      />
    );
  }),
};

const FILTERS = [
  { id: "all", label: "All" },
  { id: "online", label: "Online" },
  { id: "offline", label: "Offline" },
];

const ClientTable = ({ handleClientContextMenu, focusClient }) => {
  const clients = useAppStore((state) => state.clients);
  const setClients = useAppStore((state) => state.setClients);
  const { metrics, isConnected } = useMetrics();
  const [polledMetrics, setPolledMetrics] = useState(null);
  const liveClients = isConnected ? metrics?.clients : null;
  const hasLiveClients = Array.isArray(liveClients);
  const activeMetrics = hasLiveClients ? liveClients : polledMetrics;
  // The deep-linked client seeds the search box. The caller keys this
  // component on the focused client so a new link restarts from a clean view.
  const [query, setQuery] = useState(focusClient?.name ?? "");
  const [statusFilter, setStatusFilter] = useState("all");
  const scrollParent = document.getElementById("main-content");

  const metricsMap = useMemo(() => {
    const map = {};
    activeMetrics?.forEach((metric) => {
      map[metric.ip] = metric;
    });
    return map;
  }, [activeMetrics]);

  useEffect(() => {
    if (hasLiveClients) return;

    const controller = new AbortController();
    let timeout;
    const refresh = async () => {
      try {
        const result = await getClientIoMetrics(controller.signal);
        if (!controller.signal.aborted && Array.isArray(result.clients)) {
          setPolledMetrics(result.clients);
        }
      } catch (error) {
        if (!controller.signal.aborted) console.warn("Client metrics polling failed:", error);
      } finally {
        if (!controller.signal.aborted) timeout = setTimeout(refresh, 5000);
      }
    };
    refresh();
    return () => {
      controller.abort();
      clearTimeout(timeout);
    };
  }, [hasLiveClients]);

  useEffect(() => {
    if (!activeMetrics) return;

    const updatedClients = syncClientStatuses(clients, metricsMap);
    if (updatedClients !== clients) {
      setClients(updatedClients);
    }
  }, [clients, activeMetrics, metricsMap, setClients]);

  const shownClients = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return clients.filter((client) => {
      const online = isOnlineStatus(client.status);
      if (statusFilter === "online" && !online) return false;
      if (statusFilter === "offline" && online) return false;
      if (!needle) return true;
      return [client.name, client.mac, client.ip, client.master]
        .some((value) => String(value ?? "").toLowerCase().includes(needle));
    });
  }, [clients, query, statusFilter]);

  return (
    <div className="table-panel">
      <div className="flex flex-col gap-2 border-b border-border/70 p-3 sm:flex-row sm:items-center sm:justify-between sm:gap-3 sm:p-4">
        <div className="relative w-full sm:max-w-xs">
          <Search className="pointer-events-none absolute top-1/2 left-3 size-3.5 -translate-y-1/2 text-muted-foreground" aria-hidden="true" />
          <Input
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Search clients, MAC, IP, image…"
            aria-label="Search clients"
            className="h-11 rounded-lg border-border/80 bg-background pl-9 text-[12px] shadow-none xl:h-9"
          />
        </div>
        <FilterToggleGroup
          label="Client status"
          options={FILTERS}
          value={statusFilter}
          onChange={setStatusFilter}
          count={{ shown: shownClients.length, total: clients.length }}
        />
      </div>

      {/* The table keeps a minimum width on wide layouts; scroll it sideways
          instead of letting the panel clip the actions column. */}
      <div className="w-full overflow-x-auto">
        {clients.length === 0 ? (
          <ClientTableEmptyState />
        ) : shownClients.length === 0 ? (
          <NoMatchesState
            className="h-full p-8"
            title="No clients match this view"
            hint="Try a different status filter or clear the search term."
          />
        ) : (
          scrollParent && (
            <TableVirtuoso
              customScrollParent={scrollParent}
              data={shownClients}
              context={{ handleClientContextMenu }}
              components={VirtuosoTableComponents}
              fixedHeaderContent={() => <ClientTableHeader fixed />}
              itemContent={(_, client) => (
                <ClientTableRow
                  client={client}
                  clientMetrics={metricsMap[client.ip] || null}
                  onMoreActions={handleClientContextMenu}
                />
              )}
            />
          )
        )}
      </div>
    </div>
  );
};

export default ClientTable;
