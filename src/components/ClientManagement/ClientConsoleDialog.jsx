import VncConsole from "@/components/common/VncConsole";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";

/** UltraVNC console of a booted Windows client, relayed by the server. */
export default function ClientConsoleDialog({ client, isOpen, onClose }) {
  const id = encodeURIComponent(client?.id ?? "");
  return (
    <Dialog open={isOpen} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="sm:max-w-5xl">
        <DialogHeader>
          <DialogTitle>Console: {client?.name}</DialogTitle>
          <DialogDescription>
            UltraVNC session relayed through the boot server. The client registers a new console password each time Windows starts.
          </DialogDescription>
        </DialogHeader>
        {isOpen && client?.id && (
          <VncConsole
            credentialsPath={`/api/clients/${id}/console`}
            socketPath={`/ws/client-console/${id}`}
            label={client.name}
            onClose={onClose}
          />
        )}
      </DialogContent>
    </Dialog>
  );
}
