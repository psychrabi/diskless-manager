import { Field, FieldError, FieldLabel } from "@/components/ui/field";
import { DialogFooter } from "@/components/ui/dialog";
import { Input as TextInput } from "@/components/ui/input";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { Save } from "lucide-react";
import { Button, Modal } from "@/components/ui";
import { useImageForm } from "./useImageForm";
import { createImage } from "@/api/modules/images";
import { imageSchema } from "@/schema";

const CreateImageModal = ({
  openImageCreateModal,
  setOpenImageCreateModal,
}) => {

  const {
    register,
    formState: { errors, isSubmitting },
    submit,
    close,
  } = useImageForm({
    schema: imageSchema,
    defaultValues: { name: "", size_gb: 50, os_type: "windows" },
    save: createImage,
    successMessage: ({ name }) => `Image ${name} created successfully`,
    failurePrefix: "Failed to create image",
    onClose: () => setOpenImageCreateModal(false),
  });

  return (
    <Modal
      isOpen={openImageCreateModal}
      onClose={close}
      title="Create Image"
      size="xl"
    >
      <form onSubmit={submit} className="space-y-4">
        <Field>
          <FieldLabel htmlFor="name">
            Image Name
          </FieldLabel>
          <TextInput
            {...register("name")}
            type="text"
            id="name"
            placeholder="e.g., win11-enterprise (will create pool/name-master)"
            className="w-full"
          />
          {errors.name && (
            <FieldError>{errors.name.message}</FieldError>
          )}
        </Field>

        <Field>
          <FieldLabel htmlFor="os_type">
            Operating System
          </FieldLabel>
          <NativeSelect {...register("os_type")} id="os_type" className="w-full">
            <NativeSelectOption value="windows">Windows</NativeSelectOption>
            <NativeSelectOption value="linux">Linux</NativeSelectOption>
          </NativeSelect>
          {errors.os_type && (
            <FieldError>{errors.os_type.message}</FieldError>
          )}
        </Field>

        <Field>
          <FieldLabel htmlFor="size_gb">
            Image Size (in GB)
          </FieldLabel>
          <TextInput
            {...register("size_gb")}
            type="number"
            id="size_gb"
            placeholder="e.g., 50, 100, 1000"
            className="w-full"
            title="Enter size (e.g., 50, 100, 1000)"
            min="1"
          />
          {errors.size_gb && (
            <FieldError>{errors.size_gb.message}</FieldError>
          )}
        </Field>
        <DialogFooter className="mt-6">
          <Button
            type="submit"
            variant="primary"
            icon={Save}
            disabled={isSubmitting}
          >
            {isSubmitting ? "Creating..." : "Create Image"}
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

export default CreateImageModal;
