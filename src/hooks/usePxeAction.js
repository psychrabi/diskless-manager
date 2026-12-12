import { useState } from "react";
import { apiRequest } from "@/api/client";
import { useToastStore } from "@/store/useToastStore";

export function usePxeAction() {
  const [pending, setPending] = useState("");
  const [failure, setFailure] = useState("");
  const { success, error } = useToastStore();

  const run = async (payload, progress, message) => {
    if (pending) return;
    setFailure("");
    setPending(progress);
    try {
      const response = await apiRequest("/api/pxe/manage", {
        method: "POST",
        body: JSON.stringify(payload),
      });
      success("Network boot", message);
      return response;
    } catch (err) {
      const text = err?.message || "Network boot operation failed.";
      setFailure(text);
      error("Network boot", text);
    } finally {
      setPending("");
    }
  };
  return { pending, failure, run };
}
