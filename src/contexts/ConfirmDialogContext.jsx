import { Label } from "@/components/ui/label";
import { Input as TextInput } from "@/components/ui/input";
import { Button, Modal } from "@/components/ui";
import { Checkbox } from "@/components/ui/checkbox";
import { useToastStore } from "@/store/useToastStore";
import { Copy } from "lucide-react";
import { useCallback, useMemo, useRef, useState } from "react";
import { ConfirmDialogContext } from "./confirmDialog";

export const ConfirmDialogProvider = ({ children }) => {
  const [isOpen, setIsOpen] = useState(false);
  const [inputValue, setInputValue] = useState("");
  const [checked, setChecked] = useState(false);
  const [options, setOptions] = useState({
    title: "Confirm",
    description: "",
    content: null,
    confirmText: "Confirm",
    cancelText: "Cancel",
    confirmVariant: "primary",
    size: "md",
    showInput: false,
    inputPlaceholder: "",
    inputLabel: "",
    inputType: "text",
    requireTyping: false,
    typingValue: "",
    checkboxLabel: "",
    onCheckboxChange: null,
  });

  const resolverRef = useRef(null);
  const confirmationValueRef = useRef(null);

  const confirm = useCallback((opts = {}) => {
    return new Promise((resolve) => {
      resolverRef.current = resolve;
      setOptions((prev) => ({
        ...prev,
        title: "Confirm",
        description: "",
        content: null,
        confirmText: "Confirm",
        cancelText: "Cancel",
        confirmVariant: "primary",
        size: "md",
        showInput: false,
        inputPlaceholder: "",
        inputLabel: "",
        inputType: "text",
        requireTyping: false,
        typingValue: "",
        checkboxLabel: "",
        onCheckboxChange: null,
        ...opts,
      }));
      setInputValue(opts.defaultValue || "");
      setChecked(false);
      setIsOpen(true);
    });
  }, []);

  const close = useCallback(() => {
    setIsOpen(false);
    resolverRef.current = null;
  }, []);

  const handleCancel = useCallback(() => {
    if (resolverRef.current) resolverRef.current(false);
    close();
  }, [close]);

  const typingMatched =
    !options.requireTyping || inputValue.trim() === options.typingValue;

  const copyConfirmationValue = async () => {
    const { success, error } = useToastStore.getState();
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(options.typingValue);
      } else {
        // Clipboard API access requires a secure context, and LAN installs can use HTTP.
        const selection = window.getSelection();
        if (!selection || !confirmationValueRef.current) throw new Error("No text to copy");
        const previousRange = selection.rangeCount ? selection.getRangeAt(0) : null;
        const range = document.createRange();
        range.selectNodeContents(confirmationValueRef.current);
        selection.removeAllRanges();
        try {
          selection.addRange(range);
          if (!document.execCommand?.("copy")) throw new Error("Clipboard unavailable");
        } finally {
          selection.removeAllRanges();
          if (previousRange) selection.addRange(previousRange);
        }
      }
      success("Confirmation value copied");
    } catch {
      error("Could not copy confirmation value", "Select and copy the value manually, or type it into the field.");
    }
  };

  const handleConfirm = useCallback(() => {
    if (options.requireTyping && !typingMatched) return;
    if (resolverRef.current) {
      if (options.showInput) {
        resolverRef.current(inputValue);
      } else {
        resolverRef.current(true);
      }
    }
    close();
  }, [close, options.showInput, options.requireTyping, typingMatched, inputValue]);

  // Keep the context value stable: the provider re-renders on every keystroke
  // in the dialog input, and a fresh object would re-render all consumers.
  const value = useMemo(() => ({ confirm }), [confirm]);

  return (
    <ConfirmDialogContext.Provider value={value}>
      {children}
      <Modal
        isOpen={isOpen}
        onClose={handleCancel}
        title={options.title}
        size={options.size}
      >
        <div className="space-y-4">
          {options.description && (
            <p className="text-sm opacity-70">{options.description}</p>
          )}

          {options.showInput && (
            <div className="space-y-2">
              {options.inputLabel && (
                <Label htmlFor="confirmation-input" className="text-xs font-bold uppercase tracking-wider opacity-50">
                  {options.inputLabel}
                </Label>
              )}
              <TextInput
                id="confirmation-input"
                aria-label={options.inputLabel || options.inputPlaceholder || "Confirmation value"}
                autoFocus
                type={options.inputType || "text"}
                placeholder={options.inputPlaceholder}
                value={inputValue}
                onChange={(e) => setInputValue(e.target.value)}
                className="w-full"
                onKeyDown={(e) => {
                  if (e.key === "Enter") handleConfirm();
                  if (e.key === "Escape") handleCancel();
                }}
              />
              {options.requireTyping && (
                <div className="flex flex-wrap items-center gap-2">
                  <p className="min-w-0 text-xs text-muted-foreground">
                    Type{" "}
                    <span ref={confirmationValueRef} className="font-mono-data font-semibold break-all text-foreground">
                      {options.typingValue}
                    </span>{" "}
                    to confirm.
                  </p>
                  <Button variant="outline" size="sm" icon={Copy} aria-label="Copy confirmation value" onClick={copyConfirmationValue}>
                    Copy
                  </Button>
                </div>
              )}
            </div>
          )}

          {options.checkboxLabel && (
            <div className="flex items-center gap-2">
              <Checkbox
                id="confirmation-checkbox"
                checked={checked}
                onCheckedChange={(value) => {
                  setChecked(Boolean(value));
                  options.onCheckboxChange?.(Boolean(value));
                }}
              />
              <Label htmlFor="confirmation-checkbox" className="cursor-pointer text-sm">
                {options.checkboxLabel}
              </Label>
            </div>
          )}

          {options.content}

          <div className="flex justify-end space-x-3 mt-6">
            <Button variant="ghost" onClick={handleCancel}>
              {options.cancelText || "Cancel"}
            </Button>
            <Button
              variant={options.confirmVariant || "primary"}
              onClick={handleConfirm}
              disabled={!typingMatched}
              title={!typingMatched ? "Enter the confirmation value to continue" : undefined}
            >
              {options.confirmText || "Confirm"}
            </Button>
          </div>
        </div>
      </Modal>
    </ConfirmDialogContext.Provider>
  );
};
