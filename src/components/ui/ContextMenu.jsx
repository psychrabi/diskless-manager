import {
  HardDrive,
  History,
  Network,
  RefreshCw,
  Settings,
  ShieldAlert,
  Trash2,
} from "lucide-react";
import { useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useOnClickOutside } from "../../hooks/useOnClickOutside";
import { cn } from "@/lib/utils";
import { isSuperClient } from "@/lib/clientMode";
import { getSuperActionState } from "@/lib/superClientActions";
import { useAuth } from "@/contexts/auth";
import { Badge } from "@/components/ui/badge";

const MenuItem = ({
  icon: Icon,
  label,
  onClick,
  variant = "default",
  className = "",
  disabled = false,
  describedBy,
}) => {
  const variants = {
    default: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    success: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    warning: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    error: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    info: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    secondary: "enabled:hover:bg-accent enabled:hover:text-accent-foreground",
    destructive:
      "text-destructive enabled:hover:bg-destructive enabled:hover:text-destructive-foreground",
  };

  const handleKeyDown = (e) => {
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      onClick?.(e);
    }
  };

  return (
    <li role="none">
      <button
        type="button"
        disabled={disabled}
        aria-describedby={describedBy}
        onClick={onClick}
        onKeyDown={handleKeyDown}
        className={cn(
          "flex w-full cursor-pointer items-center gap-3 rounded-md px-3 py-2 text-sm outline-none transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50",
          variants[variant],
          className
        )}
      >
        <Icon className="size-4 shrink-0" />
        <span>{label}</span>
      </button>
    </li>
  );
};

const SectionHeader = ({ label }) => (
  <div className="px-3 py-1.5 text-xs font-semibold text-muted-foreground uppercase tracking-widest">
    {label}
  </div>
);

export const ContextMenu = ({
  isOpen,
  xPos,
  yPos,
  targetClient,
  onClose,
  actions,
  onExitLegacySuper,
  superStatus,
  superLoading = false,
  superError = false,
  targetImage,
}) => {
  const menuRef = useRef(null);
  const [coords, setCoords] = useState({ x: xPos, y: yPos });
  const { user } = useAuth();
  const isAdmin = user?.role === "admin";
  const adminHintId = useId();
  useOnClickOutside(menuRef, onClose);

  // Keep the menu anchored to the pointer that opened it. The menu is rendered
  // with `position: fixed`, so client coordinates are the right frame of
  // reference. Re-sync whenever the pointer position or open state changes so
  // a re-opened menu never keeps a stale position.
  useLayoutEffect(() => {
    if (!isOpen) return;
    const node = menuRef.current;
    if (!node) {
      setCoords({ x: xPos, y: yPos });
      return;
    }
    const { width, height } = node.getBoundingClientRect();
    setCoords({
      x: Math.min(Math.max(0, xPos), Math.max(0, window.innerWidth - width)),
      y: Math.min(Math.max(0, yPos), Math.max(0, window.innerHeight - height)),
    });
  }, [isOpen, xPos, yPos]);

  if (!isOpen || !targetClient) return null;

  const {
    session, sessionState, isOnline, isLegacySuper, isManagedSuper, hasPendingRecovery, isDiskReserved,
    retrySave, retryDiscard, canSave, canDiscard, canStart,
  } = getSuperActionState(targetClient, superStatus);
  const isSuper = !isLegacySuper && (isManagedSuper || (superStatus == null && isSuperClient(targetClient)));
  const isUnprovisioned = targetClient?.master === "pending";
  const isPersistent =
    targetClient?.snapshot && targetClient?.keep_writeback && !isSuper;
  const isNonPersistent =
    targetClient?.snapshot && !targetClient?.keep_writeback && !isSuper;
  const hasReadyAssignment = !!targetImage && targetImage.status === "ready" && !!targetClient?.master && targetClient.master !== "pending";
  const canStartNormal = hasReadyAssignment && canStart && !superLoading && !superError;
  const inventoryBlocked = isSuper || isLegacySuper;

  const handleAction = (action, ...args) => {
    onClose();
    void action(targetClient, ...args);
  };

  // The page entrance animation transforms an ancestor, so mount the fixed
  // menu outside the page to keep its coordinates relative to the viewport.
  return createPortal(
    <div
      ref={menuRef}
      style={{ top: coords.y, left: coords.x }}
      className="fixed z-50 min-w-55 overflow-hidden rounded-xl bg-popover p-1.5 text-popover-foreground shadow-2xl ring-1 ring-foreground/10 backdrop-blur-md"
    >
      <div className="border-b border-border px-3 py-2.5">
        <p className="text-xs font-bold uppercase tracking-widest text-primary mb-0.5">
          {targetClient.name}
        </p>

        <p className="truncate text-xs text-muted-foreground">
          {targetClient.ip} • {targetClient.mac}
        </p>
      </div>

      <ul className="flex w-full flex-col p-0" role="menu">
        {isOnline && isAdmin && isManagedSuper && (
          <>
            <SectionHeader label="Super session" />
            <div className="px-3 py-1.5 text-xs text-muted-foreground">
              <Badge variant="secondary">Super session: {sessionState === "recoveryrequired" ? "Recovery required" : session?.state?.replaceAll("_", " ")}</Badge>
              <p className="mt-1">Take the client offline before finishing the Super session.</p>
              {hasPendingRecovery && <p className="mt-1 text-destructive">Client storage recovery is pending.</p>}
            </div>
            <MenuItem icon={History} label={session?.verification_only ? "Save unavailable (verification only)" : retrySave ? "Retry Super Save" : "Save Super Changes"} disabled />
            <MenuItem icon={ShieldAlert} label={retryDiscard ? "Retry Super Discard" : "Discard Super Changes"} variant="destructive" disabled />
          </>
        )}
        {!isOnline && isAdmin && (
          <>
            <SectionHeader label="Maintenance" />
            {isLegacySuper ? (
              <MenuItem
                icon={ShieldAlert}
                label="Exit Legacy Super"
                variant="warning"
                onClick={() => handleAction(onExitLegacySuper)}
              />
            ) : isManagedSuper ? (
              <>
                <div className="px-3 py-1.5 text-xs text-muted-foreground">
                  <Badge variant={sessionState === "recoveryrequired" ? "destructive" : "secondary"}>
                    Super session: {sessionState === "recoveryrequired" ? "Recovery required" : session?.state?.replaceAll("_", " ")}
                  </Badge>
                  {session?.verification_only && <p className="mt-1">Verification only · changes are disposable</p>}
                  {targetClient.use_game_disk && <p className="mt-1">Use game disk stays enabled; its LUN is temporarily unmapped.</p>}
                  {hasPendingRecovery && <p className="mt-1 text-destructive">Client storage recovery is pending; retry recovery before finishing this session.</p>}
                  {isDiskReserved && <p className="mt-1">An open Image Factory session is using this disk. Finish it before saving or discarding.</p>}
                </div>
                <MenuItem
                  icon={History}
                  label={session?.verification_only ? "Save unavailable (verification only)" : retrySave ? "Retry Super Save" : "Save Super Changes"}
                  variant="secondary"
                  disabled={!canSave}
                  onClick={() => canSave && handleAction(actions.saveSuper, superStatus)}
                />
                <MenuItem
                  icon={ShieldAlert}
                  label={retryDiscard ? "Retry Super Discard" : "Discard Super Changes"}
                  variant="destructive"
                  disabled={!canDiscard}
                  onClick={() => canDiscard && handleAction(actions.discardSuper, superStatus)}
                />
              </>
            ) : isSuper ? (
              <div className="px-3 py-2 text-sm text-warning">
                Super session status is unavailable. Refresh client status before taking action.
              </div>
            ) : (
              <>
                <MenuItem
                  icon={HardDrive}
                  label={superLoading ? "Checking Super-session…" : canStartNormal ? "Start Super session" : "Super session unavailable"}
                  variant="secondary"
                  disabled={!canStartNormal}
                  onClick={() => canStartNormal && handleAction(actions.startSuper, false, superStatus)}
                />
                {!superLoading && !superError && hasPendingRecovery && <p className="px-3 pb-2 text-xs text-destructive">Client storage recovery is pending; retry recovery before starting a session.</p>}
                {!superLoading && !superError && isDiskReserved && <p className="px-3 pb-2 text-xs text-muted-foreground">An open Image Factory session is using this client. Finish it before starting a session.</p>}
                {!superLoading && superError && <p className="px-3 pb-2 text-xs text-destructive">Unable to load Super-session status. Reopen the menu to retry.</p>}
                {!superLoading && !superError && !hasReadyAssignment && <p className="px-3 pb-2 text-xs text-muted-foreground">An assigned ready image revision is required.</p>}
              </>
            )}
          </>
        )}

        {!isAdmin && (!isOnline || isManagedSuper) && (
          <>
            <SectionHeader label="Maintenance" />
            <MenuItem icon={ShieldAlert} label="Manage Super session" disabled describedBy={adminHintId} />
            <p id={adminHintId} className="px-3 pb-2 text-xs text-muted-foreground">
              Administrator required to start, save, or discard Super sessions.
            </p>
          </>
        )}
        {isOnline && (
          <>
            <SectionHeader label="Management" />
            {/* Editing waits for the client to be off; what it reports does not. */}
            <MenuItem icon={Settings} label="System details" onClick={() => handleAction(actions.system)} />
          </>
        )}
        {!isOnline && (
          <>
            <SectionHeader label="Management" />
            <MenuItem
              icon={Settings}
              label="Edit Client"
              onClick={() => handleAction(actions.edit)}
            />

            <MenuItem
              icon={Network}
              label="Request Inventory Boot"
              variant="info"
              disabled={inventoryBlocked}
              onClick={() => handleAction(actions.inventoryBoot)}
            />
            {inventoryBlocked ? (
              <p className="px-3 pb-2 text-xs text-muted-foreground">
                Finish the Super session before requesting an inventory boot.
              </p>
            ) : !isUnprovisioned && (
              <p className="px-3 pb-2 text-xs text-muted-foreground">
                A provisioned client next boots WinPE to record its Boot NIC, then returns to its
                normal boot.
              </p>
            )}

            {isPersistent && (
              <MenuItem
                icon={History}
                label="Reset Writeback"
                variant="warning"
                onClick={() => handleAction(actions.reset)}
              />
            )}
            {isNonPersistent && (
              <MenuItem
                icon={RefreshCw}
                label="Reset to Clean"
                variant="warning"
                onClick={() => handleAction(actions.resetToClean)}
              />
            )}

            <MenuItem
              icon={Trash2}
              label="Delete Client"
              variant="destructive"
              onClick={() => handleAction(actions.delete)}
            />
          </>
        )}
      </ul>
    </div>,
    document.body
  );
};
