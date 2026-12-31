import { createGroup, updateGroup } from "@/api/modules/groups";
import { listGameDisks } from "@/api/modules/zfs";
import ClientGameDiskPicker from "@/components/ClientManagement/ClientGameDiskPicker";
import { Button, Input, Modal, Select } from "@/components/ui";
import { Checkbox } from "@/components/ui/checkbox";
import { DialogFooter } from "@/components/ui/dialog";
import { Field, FieldContent, FieldDescription, FieldLabel } from "@/components/ui/field";
import { NativeSelectOption } from "@/components/ui/native-select";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { Save } from "lucide-react";
import { useEffect, useState } from "react";
import { useForm, useWatch } from "react-hook-form";
import { z } from "zod";
import { LATEST_SNAPSHOT, snapshotSource } from "./groupSettings";

const ipv4 = /^(25[0-5]|2[0-4]\d|1?\d?\d)(\.(25[0-5]|2[0-4]\d|1?\d?\d)){3}$/;
const ipValue = (ip) => ip.split(".").reduce((value, part) => value * 256 + Number(part), 0);

const groupSchema = z
  .object({
    name: z.string().trim().min(1, "Group name is required").max(64, "At most 64 characters"),
    master: z.string(),
    snapshot: z.string(),
    ip_start: z.string().trim(),
    ip_end: z.string().trim(),
    keep_writeback: z.boolean(),
    use_game_disk: z.boolean(),
    game_disks: z.array(z.string()),
  })
  .superRefine((value, context) => {
    const issue = (path, message) =>
      context.addIssue({ code: z.ZodIssueCode.custom, path: [path], message });
    if (value.master && !value.snapshot) {
      issue("snapshot", "Select Latest or the snapshot the group's clients share");
    }
    for (const field of ["ip_start", "ip_end"]) {
      if (value[field] && !ipv4.test(value[field])) issue(field, "Enter a valid IPv4 address");
    }
    if (Boolean(value.ip_start) !== Boolean(value.ip_end)) {
      issue(value.ip_start ? "ip_end" : "ip_start", "Set both ends of the range, or neither");
    } else if (
      ipv4.test(value.ip_start) &&
      ipv4.test(value.ip_end) &&
      ipValue(value.ip_start) > ipValue(value.ip_end)
    ) {
      issue("ip_end", "The end must not be before the start");
    }
  });

const GroupFormModal = ({ group, masters, isOpen, onClose, refresh, onNotes }) => {
  const { success, error } = useToastStore();
  // `null` means not fetched yet (loading); an array may be empty.
  const [gameMasters, setGameMasters] = useState(null);

  const {
    register,
    handleSubmit,
    formState: { errors, isSubmitting },
    setValue,
    control,
  } = useForm({
    resolver: zodResolver(groupSchema),
    defaultValues: {
      name: group?.name ?? "",
      master: group?.master ?? "",
      snapshot: group?.snapshot ?? (group?.master ? LATEST_SNAPSHOT : ""),
      ip_start: group?.ip_start ?? "",
      ip_end: group?.ip_end ?? "",
      keep_writeback: group?.keep_writeback ?? false,
      use_game_disk: group?.use_game_disk ?? false,
      game_disks: group?.game_disks ?? [],
    },
  });

  useEffect(() => {
    let cancelled = false;
    listGameDisks().then(
      (data) => {
        if (!cancelled) setGameMasters(data?.disks ?? []);
      },
      () => {
        if (!cancelled) setGameMasters([]);
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const [selectedMaster, selectedSnapshot, keepWriteback, useGameDisk, selectedGameDisks] = useWatch({
    control,
    name: ["master", "snapshot", "keep_writeback", "use_game_disk", "game_disks"],
  });
  const snapshots = masters?.find((master) => master.name === selectedMaster)?.snapshots ?? [];
  const change = (field, value) =>
    setValue(field, value, { shouldValidate: true, shouldDirty: true });

  const toggleGameDisk = (dataset) =>
    change(
      "game_disks",
      selectedGameDisks.includes(dataset)
        ? selectedGameDisks.filter((disk) => disk !== dataset)
        : [...selectedGameDisks, dataset],
    );

  const onSubmit = async (data) => {
    const request = {
      ...data,
      master: data.master || null,
      snapshot: data.master && data.snapshot !== LATEST_SNAPSHOT ? data.snapshot : null,
      ip_start: data.ip_start || null,
      ip_end: data.ip_end || null,
      game_disks: data.use_game_disk ? data.game_disks : [],
    };
    try {
      if (group?.id) {
        const saved = await updateGroup(group.id, request);
        onNotes?.(saved?.notes ?? []);
        success("Groups", `Group ${data.name} saved.`);
      } else {
        await createGroup(request);
        success("Groups", `Group ${data.name} created.`);
      }
      onClose();
      await refresh();
    } catch (e) {
      error("Groups", e);
    }
  };

  return (
    <Modal isOpen={isOpen} onClose={onClose} title={group?.id ? "Edit group" : "Add group"} size="xl" className="max-h-[90vh] overflow-y-auto">
      <form onSubmit={handleSubmit(onSubmit)} className="space-y-4">
        <Input
          label="Group name"
          register={register("name")}
          type="text"
          placeholder="Lab"
          error={errors.name?.message}
        />

        <Select
          label="Image"
          register={register("master")}
          onChange={(e) => {
            change("master", e.target.value);
            change("snapshot", "");
          }}
          error={errors.master?.message}
        >
          <NativeSelectOption value="">
            {group?.is_default ? "Default image" : "No shared image"}
          </NativeSelectOption>
          {masters?.map((master) => (
            <NativeSelectOption key={master.name} value={master.name}>
              {master.name}
            </NativeSelectOption>
          ))}
        </Select>

        {selectedMaster && (
          <Select
            label="Snapshot"
            register={register("snapshot")}
            onChange={(e) => change("snapshot", e.target.value)}
            error={errors.snapshot?.message}
          >
            <NativeSelectOption value="">Select snapshot</NativeSelectOption>
            <NativeSelectOption value={LATEST_SNAPSHOT}>Latest</NativeSelectOption>
            {snapshots.map((snapshot) => {
              const value = snapshotSource(selectedMaster, snapshot.name);
              return (
                <NativeSelectOption key={value} value={value}>
                  {value.split("@").pop()}
                </NativeSelectOption>
              );
            })}
          </Select>
        )}
        {selectedMaster && selectedSnapshot === LATEST_SNAPSHOT && (
          <p className="text-xs text-muted-foreground">
            Members take the newest snapshot at their next boot, whether or not it has been tested:
            a Super save, adaptation, Diskless Client update or manual snapshot.
          </p>
        )}

        <div className="grid gap-4 sm:grid-cols-2">
          <Input
            label="IP range start"
            register={register("ip_start")}
            type="text"
            placeholder="192.168.1.101"
            error={errors.ip_start?.message}
          />
          <Input
            label="IP range end"
            register={register("ip_end")}
            type="text"
            placeholder="192.168.1.150"
            error={errors.ip_end?.message}
          />
        </div>
        <p className="text-xs text-muted-foreground">
          Members whose address is outside the range are moved to a free address in it.
        </p>

        <Field orientation="horizontal">
          <Checkbox
            id="group-keep-writeback"
            checked={keepWriteback}
            onCheckedChange={(checked) => change("keep_writeback", Boolean(checked))}
          />
          <FieldContent>
            <FieldLabel htmlFor="group-keep-writeback" className="cursor-pointer">
              Keep changes between boots
            </FieldLabel>
            <FieldDescription className="text-xs">
              When off, a client returns to the clean snapshot once it has been powered off for the delay set in Settings. A quick restart keeps its changes.
            </FieldDescription>
          </FieldContent>
        </Field>

        <Field orientation="horizontal">
          <Checkbox
            id="group-use-game-disk"
            checked={useGameDisk}
            onCheckedChange={(checked) => {
              change("use_game_disk", Boolean(checked));
              if (!checked) change("game_disks", []);
            }}
          />
          <FieldContent>
            <FieldLabel htmlFor="group-use-game-disk" className="cursor-pointer">
              Attach game disks
            </FieldLabel>
            <FieldDescription className="text-xs">
              With none ticked, members get every game disk.
            </FieldDescription>
          </FieldContent>
        </Field>
        {useGameDisk && (
          <ClientGameDiskPicker
            title="Game disks for this group"
            masters={gameMasters ?? []}
            loading={gameMasters === null}
            selected={selectedGameDisks}
            onToggle={toggleGameDisk}
            onNavigateAway={onClose}
          />
        )}

        <DialogFooter className="mt-6">
          <Button type="submit" variant="primary" icon={Save} disabled={isSubmitting}>
            {group?.id ? "Save group" : "Create group"}
          </Button>
          <Button type="button" variant="ghost" onClick={onClose}>
            Cancel
          </Button>
        </DialogFooter>
      </form>
    </Modal>
  );
};

export default GroupFormModal;
