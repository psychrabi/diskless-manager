import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { useForm } from "react-hook-form";

export function useImageForm({ schema, defaultValues, save, successMessage, failurePrefix, onClose }) {
  const fetchMasters = useAppStore((state) => state.fetchMasters);
  const { success, error } = useToastStore();
  const { register, handleSubmit, formState, reset } = useForm({
    resolver: zodResolver(schema),
    defaultValues,
  });

  const close = () => {
    reset();
    onClose();
  };

  const submit = handleSubmit(async (values) => {
    try {
      await save(values);
      success("Image Management", successMessage(values));
      await fetchMasters();
      close();
    } catch (cause) {
      error("Image Management", `${failurePrefix}: ${cause?.message || cause || "An unknown error occurred"}`);
    }
  });

  return { register, formState, submit, close };
}
