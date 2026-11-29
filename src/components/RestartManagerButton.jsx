import { useState } from "react";
import { RefreshCw } from "lucide-react";
import { restartManager } from "@/api/modules/services";
import { Button } from "@/components/ui";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { useToastStore } from "@/store/useToastStore";

export default function RestartManagerButton() {
  const { user } = useAuth();
  const confirm = useConfirm();
  const showInfo = useToastStore((state) => state.info);
  const showError = useToastStore((state) => state.error);
  const [pending, setPending] = useState(false);

  if (user?.role !== "admin") return null;

  async function handleRestart() {
    const confirmed = await confirm({
      title: "Restart Diskless Manager?",
      description: "The web interface will briefly disconnect while Diskless Manager restarts.",
      confirmText: "Restart",
      cancelText: "Cancel",
      confirmVariant: "destructive",
    });
    if (!confirmed) return;

    setPending(true);
    try {
      await restartManager();
      showInfo("Restart requested", "The web interface may briefly disconnect.");
    } catch (error) {
      showError("Diskless Manager", error.message || "Failed to request a restart.");
    } finally {
      setPending(false);
    }
  }

  return (
    <Button icon={RefreshCw} variant="outline" loading={pending} aria-busy={pending} onClick={handleRestart}>
      {pending ? "Requesting restart…" : "Restart Diskless Manager"}
    </Button>
  );
}
