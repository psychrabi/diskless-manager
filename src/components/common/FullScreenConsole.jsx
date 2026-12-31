import VncConsole from "@/components/common/VncConsole";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";

/**
 * Console that covers the whole browser window. It stays a dialog underneath,
 * so focus is kept inside it and returns to the opener afterwards.
 */
export default function FullScreenConsole({ open, title, description, onClose, ...viewer }) {
  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next) onClose(); }}>
      <DialogContent
        showCloseButton={false}
        className="top-0 left-0 flex h-dvh max-h-none w-screen max-w-none translate-x-0 translate-y-0 flex-col gap-0 overflow-hidden rounded-none p-0 ring-0 sm:max-w-none"
      >
        <DialogDescription className="sr-only">{description}</DialogDescription>
        {open && (
          <VncConsole {...viewer} fill heading={<DialogTitle className="truncate text-sm">{title}</DialogTitle>} onClose={onClose} />
        )}
      </DialogContent>
    </Dialog>
  );
}
