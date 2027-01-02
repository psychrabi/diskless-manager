import { Progress } from "@/components/ui/progress";

const STEP_LABELS = {
  waiting_for_build: "Waiting for another Linux image build to finish",
  verifying_iso: "Verifying the ISO file",
  inspecting_iso: "Reading the ISO contents",
  creating_image: "Creating the new image",
  preparing_disk: "Preparing the disk",
  copying_files: "Copying system files",
  installing_packages: "Installing boot packages",
  configuring_boot: "Setting up startup",
  finishing: "Finishing and cleaning up",
  publishing_image: "Adding the image to the list",
};

function formatElapsed(seconds) {
  const pad = (value) => String(value).padStart(2, "0");
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor(seconds / 60) % 60;
  return hours > 0
    ? `${hours}:${pad(minutes)}:${pad(seconds % 60)}`
    : `${minutes}:${pad(seconds % 60)}`;
}

/** One ISO check or image build; `operation` is null until the server lists it. */
export default function LinuxImageProgress({ label, operation }) {
  const state = operation?.state ?? "running";
  const step = operation ? STEP_LABELS[operation.step] ?? "Working" : "Starting";
  const percent = operation?.percent ?? null;
  const elapsed = operation && formatElapsed(operation.elapsed_seconds);

  return (
    <div className="space-y-2 rounded-lg border border-border bg-muted/30 p-3 text-sm">
      <div className="flex items-baseline justify-between gap-3">
        <span className="min-w-0 break-all font-medium">{label}</span>
        {elapsed && (
          <span className="shrink-0 text-xs text-muted-foreground tabular-nums">
            {state === "running" ? "Elapsed" : "Took"} {elapsed}
          </span>
        )}
      </div>
      {state === "running" && <Progress value={percent} aria-label={label} />}
      <div className="flex items-baseline justify-between gap-3">
        {/* Only the step is announced; every new percentage would be noise. */}
        <p role="status" className={state === "failed" ? "text-destructive" : "text-muted-foreground"}>
          {state === "running" && `${step}…`}
          {state === "completed" && "Finished successfully"}
          {state === "failed" && `Failed while: ${step}`}
        </p>
        {state === "running" && percent !== null && (
          <span aria-hidden="true" className="shrink-0 tabular-nums">{percent}%</span>
        )}
      </div>
      {operation?.error && <p role="alert" className="break-words text-destructive">{operation.error}</p>}
    </div>
  );
}
