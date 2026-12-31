import { Button } from "@/components/ui";
import { Progress } from "@/components/ui/progress";
import { FlaskConical, ShieldCheck } from "lucide-react";

const RUN_REASON_ID = "servicing-run-blocker";
const COMMIT_REASON_ID = "servicing-commit-blocker";

/**
 * The dialog's always-visible actions. Each disabled action is described by
 * the visible reason it cannot run; reasons are hidden while work is running
 * because the busy state already explains it.
 */
export function ActionFooter({
  preparing,
  updates,
  runBlocker,
  commitBlocker,
  onDryRun,
  onCommit,
  onClose,
}) {
  const showRunReason = !preparing && runBlocker;
  const showCommitReason = !preparing && !runBlocker && commitBlocker;
  const commitDescribedBy = showRunReason ? RUN_REASON_ID : showCommitReason ? COMMIT_REASON_ID : undefined;

  return (
    <div className="shrink-0 space-y-3 border-t pt-4">
      {preparing && updates && (
        <div role="status" className="grid gap-2 text-sm">
          Verifying {updates.packages.length} update package(s) and servicing the WIM…
          <Progress value={null} aria-label="Servicing WIM" />
        </div>
      )}
      <div className="flex flex-wrap items-center gap-2">
        <Button
          variant="outline"
          icon={FlaskConical}
          loading={preparing}
          disabled={Boolean(runBlocker) || preparing}
          aria-describedby={showRunReason ? RUN_REASON_ID : undefined}
          onClick={onDryRun}
        >
          Dry Run
        </Button>
        <Button
          variant="primary"
          icon={ShieldCheck}
          loading={preparing}
          disabled={Boolean(runBlocker) || preparing || Boolean(commitBlocker)}
          aria-describedby={commitDescribedBy}
          onClick={onCommit}
        >
          Prepare and Commit
        </Button>
        <Button variant="ghost" disabled={preparing} onClick={onClose}>
          Close
        </Button>
      </div>
      {(showRunReason || showCommitReason) && (
        <div className="space-y-1 text-xs text-muted-foreground">
          {showRunReason && (
            <p id={RUN_REASON_ID}>
              <span className="font-medium text-foreground">Dry Run and Commit unavailable:</span> {runBlocker}
            </p>
          )}
          {showCommitReason && (
            <p id={COMMIT_REASON_ID}>
              <span className="font-medium text-foreground">Commit unavailable:</span> {commitBlocker}
            </p>
          )}
        </div>
      )}
    </div>
  );
}
