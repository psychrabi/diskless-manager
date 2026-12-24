import { FieldDescription, FieldLegend, FieldSet } from "@/components/ui/field";
import { cn } from "@/lib/utils";

/**
 * A headed group of related client fields, separated by a hairline. The
 * hairline sits on a wrapper because a fieldset border would cut through its
 * legend.
 */
export function FormSection({ title, description, className, children, ...props }) {
  return (
    <div data-slot="form-section" className={cn("border-t border-border pt-4", className)}>
      <FieldSet className="gap-4" {...props}>
        <FieldLegend className="mb-0 text-sm font-semibold">{title}</FieldLegend>
        {description && <FieldDescription className="-mt-3 text-xs">{description}</FieldDescription>}
        {children}
      </FieldSet>
    </div>
  );
}
