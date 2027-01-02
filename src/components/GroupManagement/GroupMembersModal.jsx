import { setClientGroup } from "@/api/modules/groups";
import { Button, Modal } from "@/components/ui";
import { Checkbox } from "@/components/ui/checkbox";
import { DialogFooter } from "@/components/ui/dialog";
import { Field, FieldContent, FieldDescription, FieldLabel } from "@/components/ui/field";
import { useToastStore } from "@/store/useToastStore";
import { Save } from "lucide-react";
import { useState } from "react";

const GroupMembersModal = ({ group, groups, clients, isOpen, onClose, refresh, onNotes }) => {
  const { success, error, warning } = useToastStore();
  const [selected, setSelected] = useState(() => new Set(group.client_ids));
  const [saving, setSaving] = useState(false);
  const unapplied = new Set(group.unapplied_client_ids);
  const keepsImage = new Set(group.overriding_client_ids);

  const otherGroupOf = (clientId) =>
    groups.find((other) => other.id !== group.id && other.client_ids.includes(clientId));

  const toggle = (clientId) =>
    setSelected((current) => {
      const next = new Set(current);
      if (!next.delete(clientId)) next.add(clientId);
      return next;
    });

  const save = async () => {
    setSaving(true);
    const before = new Set(group.client_ids);
    const notes = [];
    let failed = false;
    let unfinished = false;
    try {
      for (const client of clients) {
        const stays = selected.has(client.id) && before.has(client.id);
        if (stays ? !unapplied.has(client.id) : selected.has(client.id) === before.has(client.id)) continue;
        try {
          const joined = stays
            ? await setClientGroup(client.id, group.id, !keepsImage.has(client.id))
            : await setClientGroup(client.id, selected.has(client.id) ? group.id : null);
          if (joined?.note) notes.push(joined.note);
          if (joined?.needs_attention) unfinished = true;
        } catch (e) {
          failed = true;
          notes.push(e?.message || String(e));
        }
      }
      onNotes?.(notes);
      if (failed) error("Groups", `Some members of ${group.name} could not be changed.`);
      else if (unfinished) warning("Groups", `Members of ${group.name} saved, but some did not take all its settings.`);
      else success("Groups", `Members of ${group.name} saved.`);
      onClose();
    } finally {
      setSaving(false);
      await refresh();
    }
  };

  return (
    <Modal isOpen={isOpen} onClose={onClose} title={`Members of ${group.name}`} size="xl">
      <p className="text-sm text-muted-foreground">
        A member takes the group's image, writeback policy, game disks and an address in its
        range: at once when it is powered off, otherwise at its next boot. A member that keeps
        its changes between boots stays on its current image until you reset it.
      </p>
      <div className="mt-3 flex max-h-[50vh] flex-col gap-3 overflow-y-auto pr-1">
        {clients.length === 0 && (
          <p className="text-sm text-muted-foreground">No clients yet.</p>
        )}
        {clients.map((client) => {
          const id = `group-member-${client.id}`;
          const other = otherGroupOf(client.id);
          return (
            <Field key={client.id} orientation="horizontal">
              <Checkbox
                id={id}
                checked={selected.has(client.id)}
                onCheckedChange={() => toggle(client.id)}
              />
              <FieldContent>
                <FieldLabel htmlFor={id} className="cursor-pointer">
                  {client.name}
                </FieldLabel>
                <FieldDescription className="text-xs">
                  {client.ip}
                  {other && ` · currently in ${other.name}`}
                  {unapplied.has(client.id) && " · lacks some group settings; they apply when you save, or at the next start if it is running"}
                </FieldDescription>
              </FieldContent>
            </Field>
          );
        })}
      </div>
      <DialogFooter className="mt-6">
        <Button type="button" variant="primary" icon={Save} disabled={saving} onClick={save}>
          Save members
        </Button>
        <Button type="button" variant="ghost" onClick={onClose}>
          Cancel
        </Button>
      </DialogFooter>
    </Modal>
  );
};

export default GroupMembersModal;
