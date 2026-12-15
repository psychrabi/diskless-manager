import { Checkbox } from "@/components/ui/checkbox";
import { Field, FieldContent, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { FormSection } from "./FormSection";

/** Per-client Windows identity preview; saved through its own endpoint. */
export function WindowsIdentitySection({ draft, nameError, status, onChange }) {
  return (
    <FormSection
      title="Windows identity"
      description="This client's edit preview. The bootstrapping installer and image details are configured in Image Management."
      data-testid="windows-personalization"
    >
      <Field>
        <FieldLabel htmlFor="personalization-computer-name">Computer name</FieldLabel>
        <FieldContent>
          <Input
            id="personalization-computer-name"
            value={draft.computer_name}
            placeholder="Inherit the image's name"
            aria-invalid={Boolean(nameError)}
            onChange={(event) => onChange("computer_name", event.target.value)}
          />
          {nameError ? (
            <FieldError>{nameError}</FieldError>
          ) : (
            <FieldDescription>
              Up to 15 characters. The image identity is kept when empty.
            </FieldDescription>
          )}
        </FieldContent>
      </Field>
      <Field orientation="horizontal">
        <Checkbox
          id="personalization-dhcp"
          checked={draft.convert_static_ipv4_to_dhcp}
          onCheckedChange={(checked) => onChange("convert_static_ipv4_to_dhcp", Boolean(checked))}
        />
        <FieldContent>
          <FieldLabel htmlFor="personalization-dhcp" className="cursor-pointer">
            Switch static IPv4 interfaces to DHCP
          </FieldLabel>
          <FieldDescription>
            Only interfaces holding a static IPv4 address change;
            interfaces already using DHCP are left alone. This is an
            edit preview: commits live in Image Management.
          </FieldDescription>
        </FieldContent>
      </Field>
      <Field orientation="horizontal">
        <Checkbox
          id="personalization-drive-letters"
          checked={draft.clear_stale_drive_letters}
          onCheckedChange={(checked) => onChange("clear_stale_drive_letters", Boolean(checked))}
        />
        <FieldContent>
          <FieldLabel htmlFor="personalization-drive-letters" className="cursor-pointer">
            Clear inherited drive letters
          </FieldLabel>
          <FieldDescription>
            Removes non-C: drive-letter reservations. C: and volume
            identities are kept. This is an edit preview: commits live
            in Image Management.
          </FieldDescription>
        </FieldContent>
      </Field>
      {status?.last_error ? (
        <p className="text-xs text-destructive" role="alert">
          Last attempt failed: {status.last_error}
        </p>
      ) : status?.last_applied_at ? (
        <p className="text-xs text-muted-foreground">
          Preview. The live image and bootstrap service are configured
          in Image Management; commits run there.
        </p>
      ) : null}
    </FormSection>
  );
}
