import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Field, FieldContent, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Copy, Eye, EyeOff, KeyRound, RefreshCw } from "lucide-react";
import { FormSection } from "./FormSection";

const ROTATION_HELP_ID = "chap-rotation-help";

/**
 * CHAP toggle and, for a saved client, the iSCSI login secret. The secret is
 * only known after an administrator rotates it in this dialog.
 */
export function ChapSection({
  showSecret,
  enabled,
  onEnabledChange,
  username,
  secret,
  revealed,
  onToggleRevealed,
  onCopy,
  canRotate,
  rotating,
  onRotate,
}) {
  return (
    <FormSection title="iSCSI security">
      <Field orientation="horizontal">
        <Checkbox id="chap-enabled" checked={enabled} onCheckedChange={(checked) => onEnabledChange(Boolean(checked))} />
        <FieldContent>
          <FieldLabel htmlFor="chap-enabled" className="cursor-pointer">
            CHAP Authentication
          </FieldLabel>
          <FieldDescription>
            If checked, the iSCSI target requires the login secret
            below. The boot menu carries it automatically.
          </FieldDescription>
        </FieldContent>
      </Field>
      {showSecret && (
        <div className="flex flex-col gap-2 rounded-lg border border-border bg-muted/30 p-3">
          <div className="flex items-center gap-2 text-sm font-medium">
            <KeyRound className="size-4 text-muted-foreground" />
            iSCSI login secret
          </div>
          <div className="grid gap-1 text-sm">
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground">Username</span>
              <span>{username || "—"}</span>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground">Secret</span>
              <span className="flex items-center gap-1">
                <span>{secret ? (revealed ? secret : "••••••••••••") : "—"}</span>
                {secret && (
                  <>
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon"
                      title={revealed ? "Hide secret" : "Show secret"}
                      aria-label="Show secret"
                      aria-pressed={revealed}
                      onClick={onToggleRevealed}
                    >
                      {revealed ? <EyeOff aria-hidden="true" /> : <Eye aria-hidden="true" />}
                    </Button>
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon"
                      title="Copy secret"
                      aria-label="Copy secret"
                      onClick={onCopy}
                    >
                      <Copy aria-hidden="true" />
                    </Button>
                  </>
                )}
              </span>
            </div>
          </div>
          <div>
            <Button
              type="button"
              variant="ghost"
              disabled={rotating || !canRotate}
              aria-describedby={ROTATION_HELP_ID}
              onClick={onRotate}
            >
              <RefreshCw data-icon="inline-start" />
              {rotating ? "Rotating..." : "Rotate secret"}
            </Button>
          </div>
          <p id={ROTATION_HELP_ID} className="text-xs text-muted-foreground">
            Login credentials are shown only after an administrator rotates the secret.
            Rotation applies to the live target at once; existing
            sessions stay up, new logins need the new secret, and the
            boot menu is republished automatically.
          </p>
        </div>
      )}
    </FormSection>
  );
}
