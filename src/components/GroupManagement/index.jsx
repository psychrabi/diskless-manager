import { deleteGroup, listGroups } from "@/api/modules/groups";
import {
  Button,
  PageHeader,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardTitle } from "@/components/ui/card";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { Boxes, PlusCircle } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import GroupFormModal from "./GroupFormModal";
import GroupMembersModal from "./GroupMembersModal";

export default function GroupManagement() {
  const { user } = useAuth();
  const confirm = useConfirm();
  const { success, error } = useToastStore();
  const clients = useAppStore((state) => state.clients);
  const masters = useAppStore((state) => state.masters);
  const fetchClients = useAppStore((state) => state.fetchClients);
  const fetchMasters = useAppStore((state) => state.fetchMasters);
  // `null` means not loaded yet.
  const [groups, setGroups] = useState(null);
  const [loadError, setLoadError] = useState("");
  const [editing, setEditing] = useState(null);
  const [membersOf, setMembersOf] = useState(null);
  // Members that could not take a saved group's settings right away.
  const [notes, setNotes] = useState([]);

  const refresh = useCallback(async () => {
    try {
      const [loaded] = await Promise.all([listGroups(), fetchClients()]);
      setGroups(loaded ?? []);
      setLoadError("");
    } catch (e) {
      setLoadError(e?.message || "Unable to load groups.");
    }
  }, [fetchClients]);

  // State is only set in the async continuations, never in the effect body.
  useEffect(() => {
    let cancelled = false;
    fetchClients();
    fetchMasters();
    listGroups().then(
      (loaded) => {
        if (!cancelled) setGroups(loaded ?? []);
      },
      (e) => {
        if (!cancelled) setLoadError(e?.message || "Unable to load groups.");
      },
    );
    return () => {
      cancelled = true;
    };
  }, [fetchClients, fetchMasters]);

  const handleDelete = async (group) => {
    const ok = await confirm({
      title: "Delete group",
      description: `Delete the group "${group.name}"? Its ${group.client_ids.length} client(s) keep their current image and disks and become ungrouped.`,
      confirmText: "Delete group",
      cancelText: "Cancel",
      confirmVariant: "destructive",
    });
    if (!ok) return;
    try {
      await deleteGroup(group.id);
      success("Groups", `Group ${group.name} deleted.`);
      await refresh();
    } catch (e) {
      error("Groups", e);
    }
  };

  const isAdmin = user?.role === "admin";

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Groups"
        description="Members boot their group's image and game disks and take an address from its range. Powered-off clients change at once; running clients at their next boot."
        actions={
          <Button variant="primary" icon={PlusCircle} onClick={() => setEditing({})}>
            Add Group
          </Button>
        }
      />

      {loadError && (
        <Alert variant="destructive">
          <AlertDescription>{loadError}</AlertDescription>
        </Alert>
      )}

      {notes.length > 0 && (
        <Alert aria-live="polite">
          <AlertDescription className="space-y-2">
            <ul className="space-y-1">
              {notes.map((note) => (
                <li key={note}>{note}</li>
              ))}
            </ul>
            <Button variant="ghost" size="sm" onClick={() => setNotes([])}>
              Dismiss
            </Button>
          </AlertDescription>
        </Alert>
      )}

      {groups?.length === 0 ? (
        <Card className="border border-border/50 shadow-sm">
          <CardContent className="flex flex-col items-center gap-4 p-12 text-center">
            <div className="flex size-20 items-center justify-center rounded-full bg-muted">
              <Boxes />
            </div>
            <CardTitle className="text-2xl">No groups yet</CardTitle>
            <CardDescription className="max-w-md">
              Create a group to give a room or a row of clients the same image, IP range, and game disks.
            </CardDescription>
            <Button variant="primary" onClick={() => setEditing({})}>
              Add Group
            </Button>
          </CardContent>
        </Card>
      ) : (
        groups && (
          <div className="overflow-x-auto rounded-xl border border-border bg-card">
            <Table className="bg-card" aria-label="Client groups">
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Image</TableHead>
                  <TableHead>IP range</TableHead>
                  <TableHead>Writeback</TableHead>
                  <TableHead>Game disks</TableHead>
                  <TableHead>Clients</TableHead>
                  <TableHead>Actions</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {groups.map((group) => (
                  <TableRow key={group.id}>
                    <TableCell className="font-medium">
                      {group.name}
                      {group.is_default && (
                        <Badge variant="secondary" className="ml-2">
                          Default
                        </Badge>
                      )}
                      {group.is_default && (
                        <div className="text-xs font-normal text-muted-foreground">
                          Newly enrolled clients join this group
                        </div>
                      )}
                    </TableCell>
                    <TableCell>
                      {group.master ? (
                        <>
                          {group.master}
                          <div className="text-xs text-muted-foreground">
                            {group.snapshot
                              ? group.snapshot.split("@").pop()
                              : group.latest_snapshot
                                ? `Latest (${group.latest_snapshot.split("@").pop()})`
                                : "Latest: no snapshot yet"}
                          </div>
                        </>
                      ) : (
                        <span className="text-muted-foreground">
                          {group.is_default ? "Default image" : "Not set"}
                        </span>
                      )}
                    </TableCell>
                    <TableCell>
                      {group.ip_start ? (
                        <>
                          {group.ip_start} to {group.ip_end}
                          <div className="text-xs text-muted-foreground">
                            {group.next_free_ip ? `Next free: ${group.next_free_ip}` : "Range is full"}
                          </div>
                        </>
                      ) : (
                        <span className="text-muted-foreground">Not set</span>
                      )}
                    </TableCell>
                    <TableCell>
                      <Badge variant={group.keep_writeback ? "default" : "secondary"}>
                        {group.keep_writeback ? "Keeps changes" : "Resets after shutdown"}
                      </Badge>
                    </TableCell>
                    <TableCell>
                      {!group.use_game_disk
                        ? "Off"
                        : group.game_disks.length === 0
                          ? "All"
                          : group.game_disks.map((disk) => disk.split("/").pop()).join(", ")}
                    </TableCell>
                    <TableCell>
                      {group.client_ids.length}
                      {group.overriding_client_ids.length > 0 && (
                        <div className="text-xs text-muted-foreground">
                          {group.overriding_client_ids.length} with own image
                        </div>
                      )}
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-wrap gap-2">
                        <Button variant="info" size="sm" onClick={() => setEditing(group)}>
                          Edit
                        </Button>
                        <Button variant="info" size="sm" onClick={() => setMembersOf(group)}>
                          Members
                        </Button>
                        {isAdmin && !group.is_default && (
                          <Button variant="destructive" size="sm" onClick={() => handleDelete(group)}>
                            Delete
                          </Button>
                        )}
                      </div>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        )
      )}

      {editing && (
        <GroupFormModal
          group={editing}
          masters={masters}
          isOpen
          onClose={() => setEditing(null)}
          refresh={refresh}
          onNotes={setNotes}
        />
      )}
      {membersOf && (
        <GroupMembersModal
          group={membersOf}
          groups={groups ?? []}
          clients={clients}
          isOpen
          onClose={() => setMembersOf(null)}
          refresh={refresh}
          onNotes={setNotes}
        />
      )}
    </div>
  );
}
