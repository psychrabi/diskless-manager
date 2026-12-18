import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { renameImage } from "@/api/modules/images";
import { Save } from "lucide-react";
import z from "zod";
import { Button, Modal } from "@/components/ui";
import { useImageForm } from "./useImageForm";

const renameImageSchema = z.object({
  newName: z
    .string()
    .min(1, "New name is required")
    .regex(
      /^[\w-]+$/,
      "Name can only contain alphanumeric characters, underscores, and hyphens"
    ),
});

const RenameImageModal = ({
  openRenameModal,
  setOpenRenameModal,
  selectedImage,
}) => {

  const {
    register,
    formState: { errors, isSubmitting },
    submit,
    close,
  } = useImageForm({
    schema: renameImageSchema,
    defaultValues: { newName: "" },
    save: ({ newName }) => renameImage(selectedImage.id, newName),
    successMessage: ({ newName }) => `Image renamed to ${newName}`,
    failurePrefix: "Failed to rename image",
    onClose: () => setOpenRenameModal(false),
  });

  return (
    <Modal
      isOpen={openRenameModal}
      onClose={close}
      title="Rename Master Image"
      size="xl"
    >
      <form onSubmit={submit} className="space-y-4">
        <div className="space-y-2">
          <FieldDescription>
            Rename master image &quot;{selectedImage.name}&quot; to a new name.
          </FieldDescription>
          <Field>
            <FieldLabel htmlFor="newName">
              New Name
            </FieldLabel>
            <TextInput
              {...register("newName")}
              type="text"
              id="newName"
              placeholder="e.g., win11-enterprise (will create pool/name-master)"
              className="w-full"
            />
            {errors.newName && (
              <FieldError>{errors.newName.message}</FieldError>
            )}
          </Field>
        </div>

        <DialogFooter className="mt-6">
          <Button
            type="submit"
            variant="primary"
            icon={Save}
            disabled={isSubmitting}
          >
            {isSubmitting ? "Renaming..." : "Rename Image"}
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

export default RenameImageModal;
