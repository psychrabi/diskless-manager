import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { Save } from "lucide-react";
import z from "zod";
import { Button, Modal } from "@/components/ui";
import { useImageForm } from "./useImageForm";
import { createSnapshot } from "@/api/modules/images";

const snapshotSchema = z.object({
  name: z.string().min(1, "Snapshot name is required"),
});

const CreateSnapshotModal = ({
  openSnapshotCreateModal,
  setOpenSnapshotCreateModal,
  selectedImage,
}) => {
  const {
    register,
    formState: { errors, isSubmitting },
    submit,
    close,
  } = useImageForm({
    schema: snapshotSchema,
    defaultValues: { name: "" },
    save: ({ name }) => createSnapshot(selectedImage.id, name),
    successMessage: () => "Snapshot created successfully",
    failurePrefix: "Failed to create snapshot",
    onClose: () => setOpenSnapshotCreateModal(false),
  });

  return (
    <Modal
      isOpen={openSnapshotCreateModal}
      onClose={close}
      title={`Create Snapshot for ${selectedImage.name}`}
      size="2xl"
    >
      <form onSubmit={submit} className="space-y-2">
        <Field>
          <FieldLabel htmlFor="name">
            Snapshot Name
          </FieldLabel>
          <TextInput
            {...register("name")}
            type="text"
            id="name"
            placeholder="Enter snapshot name (e.g., my-snapshot-name)"
            className="w-full"
          />
          {errors.name && (
            <FieldError>{errors.name.message}</FieldError>
          )}
        </Field>
        <FieldDescription className="mt-2">
          This operation will capture the current state of{" "}
          <strong className="font-semibold">{selectedImage.name}</strong>.
        </FieldDescription>
        <DialogFooter className="mt-6">
          <Button
            type="submit"
            variant="primary"
            icon={Save}
            disabled={isSubmitting}
          >
            {isSubmitting ? "Creating..." : "Create Snapshot"}
          </Button>
          <Button
            type="button"
            variant="destructive"
            onClick={close}
            disabled={isSubmitting}
          >
            Cancel
          </Button>
        </DialogFooter>
      </form>
    </Modal>
  );
};

export default CreateSnapshotModal;
