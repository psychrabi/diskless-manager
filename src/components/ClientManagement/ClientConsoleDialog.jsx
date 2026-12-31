import FullScreenConsole from "@/components/common/FullScreenConsole";

/** Console of a booted client, relayed by the server. */
export default function ClientConsoleDialog({ client, isOpen, onClose }) {
  const id = encodeURIComponent(client?.id ?? "");
  return (
    <FullScreenConsole
      open={isOpen && !!client?.id}
      title={`Remote control: ${client?.name}`}
      description="Relayed through the boot server. The client registers a new console password each time it starts."
      credentialsPath={`/api/clients/${id}/console`}
      socketPath={`/ws/client-console/${id}`}
      label={client?.name}
      onClose={onClose}
    />
  );
}
