import { Checkbox } from "@/components/ui/checkbox";

// A labelled checkbox card. The whole card is the label, so clicking the
// description toggles the option too.
export function ServicingToggle({ id, checked, onChange, label, description, danger = false, disabled = false }) {
  return (
    <label
      htmlFor={id}
      className="flex cursor-pointer items-start gap-3 rounded-md border border-border/60 p-3 has-data-disabled:cursor-not-allowed"
    >
      <Checkbox
        id={id}
        checked={checked}
        disabled={disabled}
        onCheckedChange={(value) => onChange(Boolean(value))}
        className="mt-0.5"
      />
      <span className="space-y-1">
        <span className={danger ? "font-medium text-destructive" : "font-medium"}>
          {label}
        </span>
        {description && (
          <span className="block text-xs text-muted-foreground">{description}</span>
        )}
      </span>
    </label>
  );
}
