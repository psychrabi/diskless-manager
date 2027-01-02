import { forwardRef, useEffect, useMemo, useState } from "react";
import { TableVirtuoso } from "react-virtuoso";
import { Search } from "lucide-react";
import { useAppStore } from "../../store/useAppStore";
import { useClientMetrics } from "@/hooks/useClientMetrics";
import { Checkbox } from "@/components/ui/checkbox";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { clientGroupMap } from "@/lib/clientCsv";
import ClientBulkActions from "./ClientBulkActions";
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

const ClientTable = ({ handleClientContextMenu, focusClient, groups, refresh }) => {
  const storedClients = useAppStore((state) => state.clients);
  const setClients = useAppStore((state) => state.setClients);
  const metricsMap = useClientMetrics();
  // A reloaded list carries stored statuses. Showing those even once would
  // drop a running client from the Online filter and close its open dialog.
  const clients = useMemo(
    () => (metricsMap ? syncClientStatuses(storedClients, metricsMap) : storedClients),
    [storedClients, metricsMap],
  );
  // The deep-linked client seeds the search box. The caller keys this
  // component on the focused client so a new link restarts from a clean view.
  const [query, setQuery] = useState(focusClient?.name ?? "");
  const [statusFilter, setStatusFilter] = useState("all");
  const [groupFilter, setGroupFilter] = useState("");
  const [selected, setSelected] = useState(() => new Set());
  const [previousClients, setPreviousClients] = useState(clients);
  if (clients !== previousClients) {
    setPreviousClients(clients);
    if (selected.size) {
      const remaining = new Set(clients.filter(({ id }) => selected.has(id)).map(({ id }) => id));
      if (remaining.size !== selected.size) setSelected(remaining);
    }
  }
  const memberships = useMemo(() => clientGroupMap(groups ?? []), [groups]);
  const scrollParent = document.getElementById("main-content");

  useEffect(() => {
    if (clients !== storedClients) setClients(clients);
  }, [clients, storedClients, setClients]);

  const shownClients = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return clients.filter((client) => {
      const online = isOnlineStatus(client.status);
      if (statusFilter === "online" && !online) return false;
      if (statusFilter === "offline" && online) return false;
      if (groups && groupFilter && (memberships.get(client.id)?.id ?? "none") !== groupFilter) return false;
      if (!needle) return true;
      return [client.name, client.mac, client.ip, client.master]
        .some((value) => String(value ?? "").toLowerCase().includes(needle));
    });
  }, [clients, query, statusFilter, groups, groupFilter, memberships]);

  const selection = shownClients.filter(({ id }) => selected.has(id));
  const allShown = shownClients.length > 0 && selection.length === shownClients.length;
  const setChecked = (items, checked) => setSelected((previous) => {
    const next = new Set(previous);
    for (const { id } of items) {
      if (checked) next.add(id);
      else next.delete(id);
    }
    return next;
  });
  const selectAll = {
    checked: allShown,
    indeterminate: !allShown && selection.length > 0,
    disabled: !shownClients.length,
    onCheckedChange: () => setChecked(shownClients, !allShown),
    "aria-label": "Select all shown clients",
  };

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
        {groups && (
          <div className="sm:w-48">
            <NativeSelect aria-label="Filter clients by group" value={groupFilter} onChange={(event) => setGroupFilter(event.target.value)}>
              <NativeSelectOption value="">All groups</NativeSelectOption>
              <NativeSelectOption value="none">No group</NativeSelectOption>
              {groups.map(({ id, name }) => <NativeSelectOption key={id} value={id}>{name}</NativeSelectOption>)}
            </NativeSelect>
          </div>
        )}
        <FilterToggleGroup
          label="Client status"
          options={FILTERS}
          value={statusFilter}
          onChange={setStatusFilter}
          count={{ shown: shownClients.length, total: clients.length }}
        />
      </div>

      <label className="flex min-h-11 cursor-pointer items-center gap-3 border-b px-4 text-sm xl:hidden">
        <Checkbox {...selectAll} /> Select all shown clients
      </label>
      <ClientBulkActions selection={selection} hiddenCount={selected.size - selection.length}
        groups={groups} memberships={memberships} onClear={() => setSelected(new Set())} refresh={refresh} />

      {/* The table keeps a minimum width on wide layouts; scroll it sideways
          instead of letting the panel clip the actions column. */}
      <div className="w-full overflow-x-auto">
        {clients.length === 0 ? (
          <ClientTableEmptyState />
        ) : shownClients.length === 0 ? (
          <NoMatchesState
            className="h-full p-8"
            title="No clients match this view"
            hint="Change the filters or clear the search term."
          />
        ) : (
          scrollParent && (
            <TableVirtuoso
              customScrollParent={scrollParent}
              data={shownClients}
              computeItemKey={(_, client) => client.id}
              context={{ handleClientContextMenu }}
              components={VirtuosoTableComponents}
              fixedHeaderContent={() => <ClientTableHeader fixed selectAll={selectAll} />}
              itemContent={(_, client) => (
                <ClientTableRow
                  client={client}
                  clientMetrics={metricsMap?.[client.ip] || null}
                  selected={selected.has(client.id)}
                  onSelectedChange={(checked) => setChecked([client], checked)}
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
