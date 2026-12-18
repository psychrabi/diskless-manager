import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { resizeImage } from "@/api/modules/images";
import { Maximize2 } from "lucide-react";
import z from "zod";
import { Button, Modal } from "@/components/ui";
import { useImageForm } from "./useImageForm";

const ResizeImageModal = ({
  openResizeModal,
  setOpenResizeModal,
  selectedImage,
}) => {
  const currentSize = Number(selectedImage?.size_gb) || 0;

  const resizeImageSchema = z.object({
    newSizeGb: z.coerce
      .number()
      .int("Size must be a whole number of GB")
      .min(
        currentSize + 1,
        `Size must be greater than the current ${currentSize} GB`
      ),
  });

  const {
    register,
    formState: { errors, isSubmitting },
    submit,
    close,
  } = useImageForm({
    schema: resizeImageSchema,
    defaultValues: { newSizeGb: "" },
    save: ({ newSizeGb }) => resizeImage(selectedImage.id, newSizeGb),
    successMessage: ({ newSizeGb }) => `${selectedImage.name} increased to ${newSizeGb} GB`,
    failurePrefix: "Failed to resize image",
    onClose: () => setOpenResizeModal(false),
  });

  return (
    <Modal
      isOpen={openResizeModal}
      onClose={close}
      title="Increase Image Size"
      size="xl"
    >
      <form onSubmit={submit} className="space-y-4">
        <div className="space-y-2">
          <FieldDescription>
            Increase the storage behind &quot;{selectedImage?.name}&quot; from{" "}
            {currentSize} GB. Existing snapshots are kept and still reference
            the old data. After resizing, extend the filesystem inside the image
            (or in the client) to use the new space.
          </FieldDescription>
          <Field>
            <FieldLabel htmlFor="newSizeGb">New size (GB)</FieldLabel>
            <TextInput
              {...register("newSizeGb")}
              type="number"
              id="newSizeGb"
              placeholder={`e.g., ${currentSize + 10}`}
              className="w-full"
              step="1"
            />
            {errors.newSizeGb && (
              <FieldError>{errors.newSizeGb.message}</FieldError>
            )}
          </Field>
        </div>

        <DialogFooter className="mt-6">
          <Button
            type="submit"
            variant="primary"
            icon={Maximize2}
            disabled={isSubmitting}
          >
            {isSubmitting ? "Increasing..." : "Increase Size"}
          </Button>
          <Button
            type="button"
            variant="ghost"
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

export default ResizeImageModal;
