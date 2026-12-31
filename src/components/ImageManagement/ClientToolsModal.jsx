import { Field, FieldContent, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { addClientTools } from "@/api/modules/images";
import { MonitorPlay } from "lucide-react";
import z from "zod";
import { Button, Modal } from "@/components/ui";
import { useImageForm } from "./useImageForm";

const schema = z.object({
  source_snapshot: z.string().min(1, "Choose a snapshot"),
  snapshot_name: z.string().trim().min(1, "Enter a name for the new snapshot"),
  set_computer_name: z.boolean(),
  static_address: z.boolean(),
});

const OPTIONS = [
  {
    field: "set_computer_name",
    label: "Set the computer name at boot",
    description: "Uses the name in the client's Windows identity settings, or the client's own name. Domain members keep their name.",
  },
  {
    field: "static_address",
    label: "Use the DHCP address as a static address",
    description: "Windows keeps the address the client booted with, and the gateway from the server's DHCP settings.",
  },
];

/** The first of client-tools, client-tools-2, … that no snapshot has yet. */
const freeName = (snapshots) => {
  const taken = new Set(snapshots.map((snapshot) => snapshot.name));
  let name = "client-tools";
  for (let number = 2; taken.has(name); number += 1) name = `client-tools-${number}`;
  return name;
};

/** The server lists snapshots by name, so the newest is picked by its time. */
const newestName = (snapshots) =>
  snapshots.reduce((newest, snapshot) => (!newest || snapshot.created > newest.created ? snapshot : newest), null)?.name ?? "";

/** Add Diskless Client to an image as a new snapshot. */
export default function ClientToolsModal({ image, onClose }) {
  const windows = image.os_type === "windows";
  const snapshots = image.snapshots ?? [];
  const { register, formState: { errors, isSubmitting }, submit, close } = useImageForm({
    schema,
    defaultValues: {
      source_snapshot: newestName(snapshots),
      snapshot_name: freeName(snapshots),
      set_computer_name: windows,
      static_address: false,
    },
    save: (request) => addClientTools(image.id, request),
    successMessage: ({ snapshot_name }) => `Added snapshot ${snapshot_name} to ${image.name}`,
    failurePrefix: "Could not add Diskless Client",
    onClose,
  });

  return (
    <Modal isOpen onClose={isSubmitting ? () => {} : close} title="Add Diskless Client" size="xl">
      <form onSubmit={submit} className="space-y-4">
        <FieldDescription>
          Adds a snapshot to {image.name}. Clients on earlier snapshots are not affected.{" "}
          {windows
            ? "Its screen sharing starts with Windows, so you can open a client from the Remote page at its sign-in screen."
            : "Clients then report their details, and you can open their screen, restart them and switch SSH on or off from here."}
        </FieldDescription>
        <Field>
          <FieldLabel htmlFor="client-tools-snapshot">Build on snapshot</FieldLabel>
          <NativeSelect id="client-tools-snapshot" className="w-full" {...register("source_snapshot")}>
            {snapshots.map((snapshot) => (
              <NativeSelectOption key={snapshot.name} value={snapshot.name}>{snapshot.name}</NativeSelectOption>
            ))}
          </NativeSelect>
          <FieldDescription>Only the newest snapshot can be built upon.</FieldDescription>
          {errors.source_snapshot && <FieldError>{errors.source_snapshot.message}</FieldError>}
        </Field>
        <Field>
          <FieldLabel htmlFor="client-tools-name">New snapshot name</FieldLabel>
          <TextInput id="client-tools-name" {...register("snapshot_name")} />
          {errors.snapshot_name && <FieldError>{errors.snapshot_name.message}</FieldError>}
        </Field>
        {windows && OPTIONS.map(({ field, label, description }) => (
          <Field key={field} orientation="horizontal">
            <input
              id={`client-tools-${field}`}
              type="checkbox"
              className="mt-0.5 size-4 accent-primary"
              aria-describedby={`client-tools-${field}-hint`}
              {...register(field)}
            />
            <FieldContent>
              <FieldLabel htmlFor={`client-tools-${field}`}>{label}</FieldLabel>
              <FieldDescription id={`client-tools-${field}-hint`}>{description}</FieldDescription>
            </FieldContent>
          </Field>
        ))}
        <DialogFooter className="mt-6">
          <Button type="submit" variant="primary" icon={MonitorPlay} disabled={isSubmitting}>
            {isSubmitting ? "Adding…" : "Add snapshot"}
          </Button>
          <Button type="button" variant="ghost" onClick={close} disabled={isSubmitting}>Cancel</Button>
        </DialogFooter>
      </form>
    </Modal>
  );
}
