import { cn } from "@/lib/utils";

export const StatusDot = ({ running, label, className = "" }) => {
  const status = running ? "Running" : "Stopped";

  return (
    <span
      role="img"
      aria-label={label ? `${label}: ${status}` : status}
      title={status}
      className={cn("relative flex size-2.5 shrink-0", className)}
    >
      <span
        className={cn(
          "relative inline-flex size-2.5 rounded-full",
          running ? "bg-success" : "bg-destructive"
        )}
      />
    </span>
  );
};
