import { getClientBootLoader, setClientBootLoader } from "@/api/modules/clients";
import { Button } from "@/components/ui/button";
import {
  Field,
  FieldContent,
  FieldDescription,
  FieldError,
  FieldLabel,
} from "@/components/ui/field";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { useToastStore } from "@/store/useToastStore";
import { useEffect, useState } from "react";
import { FormSection } from "./ClientForm/FormSection";

const LOADERS = [
  ["default", "Default (from DHCP settings)"],
  ["patched_snponly", "Patched iPXE, computer's network firmware"],
  ["patched_ipxe", "Patched iPXE, built-in network drivers"],
];

/**
 * The first file this client's UEFI firmware loads. It is stored on its own,
 * like the group, and applied straight away instead of with the form.
 */
export default function BootLoaderSection({ clientId }) {
  const { success, info } = useToastStore();
  const [saved, setSaved] = useState(null);
  const [choice, setChoice] = useState("default");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    let cancelled = false;
    getClientBootLoader(clientId).then(
      (stored) => {
        if (cancelled || !stored?.boot_loader) return;
        setSaved(stored.boot_loader);
        setChoice(stored.boot_loader);
      },
      (failure) => {
        if (!cancelled) setError(failure?.message || "Could not load the boot file");
      },
    );
    return () => {
      cancelled = true;
    };
  }, [clientId]);

  const apply = async () => {
    setSaving(true);
    setError("");
    try {
      const result = await setClientBootLoader(clientId, choice);
      setSaved(choice);
      if (result?.note) info("Client Management", result.note);
      else success("Client Management", "Boot file saved. The client uses it at its next network boot.");
    } catch (failure) {
      setError(failure?.message || "Could not save the boot file");
    } finally {
      setSaving(false);
    }
  };

  return (
    <FormSection title="Boot file">
      <Field>
        <FieldLabel htmlFor="boot-loader">UEFI boot file</FieldLabel>
        <FieldContent>
          <div className="flex gap-2">
            <NativeSelect
              id="boot-loader"
              value={choice}
              disabled={saved === null || saving}
              onChange={(event) => setChoice(event.target.value)}
            >
              {LOADERS.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
            <Button
              type="button"
              variant="outline"
              disabled={saved === null || saving || choice === saved}
              onClick={apply}
            >
              {saving ? "Applying..." : "Apply"}
            </Button>
          </div>
          <FieldDescription className="text-xs">
            Use patched iPXE only if Windows hangs at the manufacturer logo on this computer.
          </FieldDescription>
          {choice !== "default" && (
            <p className="text-xs font-medium">
              Turn Secure Boot off on this computer. The patched file is not signed.
            </p>
          )}
          <FieldError>{error}</FieldError>
        </FieldContent>
      </Field>
    </FormSection>
  );
}
