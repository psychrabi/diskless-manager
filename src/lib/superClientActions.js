import { isOnlineStatus } from "./clientStatus";

/** Frontend eligibility only; the lifecycle endpoints re-check before mutating. */
export function getSuperActionState(client, status) {
  const session = status?.session;
  const sessionState = session?.state?.toLowerCase().replaceAll("_", "");
  const legacy = client?.legacy_super_state;
  const isLegacySuper = Boolean(status?.legacy || legacy === "legacy" || legacy === "recovery_required");
  const isManagedSuper = Boolean(session && sessionState !== "completed");
  const isOnline = isOnlineStatus(client?.status);
  const hasPendingRecovery = Boolean(client?.recovery_required || status?.storage_recovery);
  // An open image verification borrows the working disk until it is closed.
  const isDiskReserved = Boolean(status?.installation_pending);
  const canChange = Boolean(client && !isOnline && !client.mutation_state && !hasPendingRecovery && !isDiskReserved);
  const retrySave = sessionState === "recoveryrequired" && session?.resume_state === "saving";
  const retryDiscard = sessionState === "recoveryrequired" && session?.resume_state === "discarding";

  return {
    session,
    sessionState,
    isLegacySuper,
    isManagedSuper,
    isOnline,
    hasPendingRecovery,
    isDiskReserved,
    retrySave,
    retryDiscard,
    canStart: canChange && !isLegacySuper && !isManagedSuper,
    canSave: canChange && !isLegacySuper && !session?.verification_only && (sessionState === "active" || retrySave),
    canDiscard: canChange && !isLegacySuper && (sessionState === "active" || retryDiscard),
  };
}
