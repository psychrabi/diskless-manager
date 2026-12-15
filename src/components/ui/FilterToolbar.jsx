import { SearchX } from "lucide-react";
import { Button } from "@/components/ui/button";

/**
 * Single-choice filter buttons for list toolbars. Each option is a toggle
 * button exposing `aria-pressed`, grouped under an accessible label.
 */
export const FilterToggleGroup = ({ label, options, value, onChange, count }) => (
  <div className="flex flex-wrap items-center gap-1">
    <div role="group" aria-label={label} className="flex flex-wrap items-center gap-1">
      {options.map((option) => (
        <Button
          key={option.id}
          type="button"
          variant="ghost"
          size="sm"
          aria-pressed={value === option.id}
          onClick={() => onChange(option.id)}
          className="px-2.5 aria-pressed:bg-primary/10 aria-pressed:text-primary"
        >
          {option.label}
        </Button>
      ))}
    </div>
    {count && (
      <span className="ml-1 text-xs tabular-nums text-muted-foreground sm:ml-2">
        {count.shown} of {count.total}
      </span>
    )}
  </div>
);

/** Empty state for a list whose filters or search hide every item. */
export const NoMatchesState = ({ title, hint, className = "py-16" }) => (
  <div className={`flex flex-col items-center justify-center text-center ${className}`}>
    <span className="flex size-11 items-center justify-center rounded-full border border-border/80 bg-muted/40">
      <SearchX className="size-5 text-muted-foreground" aria-hidden="true" />
    </span>
    <p className="mt-3 text-sm font-medium">{title}</p>
    <p className="mt-1 max-w-xs text-xs text-muted-foreground">{hint}</p>
  </div>
);
