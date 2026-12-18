import VncConsole from "@/components/common/VncConsole";

export default function WinPeConsole({ sessionId, onClose }) {
  const id = encodeURIComponent(sessionId);
  return (
    <VncConsole
      credentialsPath={`/api/installation-sessions/${id}/console`}
      socketPath={`/ws/winpe-console/${id}`}
      label="WinPE"
      onClose={onClose}
    />
  );
}
