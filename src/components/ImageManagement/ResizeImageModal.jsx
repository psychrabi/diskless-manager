import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { resizeImage } from "@/api/modules/images";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { Maximize2 } from "lucide-react";
import { useForm } from "react-hook-form";
import z from "zod";
import { Button, Modal } from "@/components/ui";

const ResizeImageModal = ({
  openResizeModal,
  setOpenResizeModal,
  selectedImage,
}) => {
  const fetchMasters = useAppStore((state) => state.fetchMasters);
  const { success, error } = useToastStore();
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
    handleSubmit,
    formState: { errors, isSubmitting },
    reset,
  } = useForm({
    resolver: zodResolver(resizeImageSchema),
    defaultValues: {
      newSizeGb: "",
    },
  });

  const onSubmit = async (data) => {
    if (!selectedImage) return;
    try {
      await resizeImage(selectedImage.id, data.newSizeGb);
      success(
        "Image Management",
        `${selectedImage.name} increased to ${data.newSizeGb} GB`
      );
      await fetchMasters();
      reset();
      setOpenResizeModal(false);
    } catch (err) {
      error(
        "Image Management",
        `Failed to resize image: ${err?.message || err || "An unknown error occurred"}`
      );
    }
  };

  const handleClose = () => {
    setOpenResizeModal(false);
    reset();
  };

  return (
    <Modal
      isOpen={openResizeModal}
      onClose={handleClose}
      title="Increase Image Size"
      size="xl"
    >
      <form onSubmit={handleSubmit(onSubmit)} className="space-y-4">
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
            onClick={handleClose}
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
