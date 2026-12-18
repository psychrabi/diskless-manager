import { useConfirm } from "@/contexts/confirmDialog";
import { useToastStore } from "@/store/useToastStore";
import { useCallback, useMemo } from "react";
import { updateClient, deleteClient, enterSuper, saveSuper as saveSuperSession, discardSuper as discardSuperSession } from "@/api/modules/clients";
import { requestInventoryBoot } from "@/api/modules/clientProvisioning";
import { isOnlineStatus } from "@/lib/clientStatus";
import { getSuperActionState } from "@/lib/superClientActions";

const TITLE = "Client Management";
const describeError = (error) => error?.message || String(error);

function saveDescription(client, session) {
  const description = session.isolated
    ? "Publish the working disk as a new snapshot and assign it to this client. Other clients keep their current assignments."
    : session.direct_master
      ? "Create a new snapshot of the updated master image and boot this client from it. The pre-session checkpoint is removed."
      : `Publish ${client.name}'s installer changes as a new image revision and return the client to normal mode?`;
  const check = session.boot_nic_check;
  if (check === null) {
    return `${description} This session has no boot NIC check. After driver changes, run diskless-windows-servicer.exe check-boot-nic before shutting down the Super Client.`;
  }
  if (!check) return description;
  const reportedAt = new Date(check.reported_at).toLocaleString();
  const flag = check.network_boot_enabled ? "set" : "missing";
  const warning = check.network_boot_enabled ? "" : " The saved image may fail to boot.";
  return `${description} Windows boot NIC driver ${check.service} reported its network boot flag ${flag} at ${reportedAt}.${warning}`;
}

export function useClientActions({ refresh, openEdit, openRemote, openPower } = {}) {
  const { success, error: showError, info } = useToastStore();
  const confirm = useConfirm();

  const runConfirmed = useCallback(async ({ prompt, execute, successMessage, failureMessage, cancelMessage, snapshotRequired = false }) => {
    let response;
    try {
      const answer = await confirm({ cancelText: "Cancel", confirmVariant: "primary", size: "2xl", ...prompt });
      if (!answer && typeof answer !== "string") {
        if (cancelMessage) info(cancelMessage);
        return;
      }
      if (prompt.requireTyping && (typeof answer !== "string" || answer.trim() !== prompt.typingValue)) return;
      const input = typeof answer === "string" ? answer.trim() : "";
      if (snapshotRequired && !input) {
        showError(TITLE, "Enter a snapshot name.");
        return;
      }
      response = await execute(input);
    } catch (error) {
      showError(TITLE, `${failureMessage}: ${describeError(error)}`);
      return;
    }
    const message = response?.message || successMessage;
    if (message) success(TITLE, message);
    try {
      await refresh?.();
    } catch (error) {
      showError(TITLE, `Action completed, but client data could not be refreshed: ${describeError(error)}`);
    }
  }, [confirm, info, refresh, showError, success]);

  return useMemo(() => {
    const offline = (client, action) => {
      if (!client) return false;
      if (!isOnlineStatus(client.status)) return true;
      showError(TITLE, `Client must be offline to ${action}.`);
      return false;
    };
    const online = (client, action) => {
      if (!client) return false;
      if (isOnlineStatus(client.status)) return true;
      showError(TITLE, `Client must be online to ${action}.`);
      return false;
    };
    const power = (client, operation) => {
      if (!online(client, operation)) return;
      if (!openPower) {
        showError(TITLE, "Power action modal is not available.");
        return;
      }
      openPower(client, operation);
    };

    return {
      edit(client) {
        if (offline(client, "make changes")) openEdit?.(client);
      },
      reboot: (client) => power(client, "reboot"),
      shutdown: (client) => power(client, "shutdown"),
      remote(client) {
        if (online(client, "open the remote console")) openRemote?.(client);
      },
      async wake(client) {
        if (!offline(client, "wake")) return;
        return runConfirmed({
          prompt: { title: "Wake Client", description: `Wake client "${client.name}"?`, confirmText: "Wake Client" },
          execute: () => updateClient(client.id, { action: "wake" }),
          successMessage: "Client Woken", failureMessage: "Failed to wake client", cancelMessage: "Client wake up cancelled.",
        });
      },
      async reset(client) {
        if (!offline(client, "reset the writeback")) return;
        return runConfirmed({
          prompt: {
            title: "Reset client writeback",
            description: `Reset the writeback for "${client.name}"? This will destroy their ZFS clone and remove configurations.`,
            confirmText: "Reset Client",
          },
          execute: () => updateClient(client.id, { action: "reset" }),
          successMessage: `Successfully reset writeback for client '${client.name}'`,
          failureMessage: "Failed to reset writeback", cancelMessage: "Client reset cancelled.",
        });
      },
      async resetToClean(client) {
        if (!offline(client, "reset to clean state")) return;
        if (client.keep_writeback !== false) {
          showError(TITLE, "Client is in persistent mode. Only non-persistent clients can be reset to clean state.");
          return;
        }
        return runConfirmed({
          prompt: {
            title: "Reset to Clean State",
            description: `This will delete the writeback for "${client.name}" and recreate it from the snapshot. All changes will be lost. Continue?`,
            confirmText: "Reset to Clean",
          },
          execute: () => updateClient(client.id, { action: "reset_clean" }),
          successMessage: `Successfully reset client '${client.name}' to clean state`,
          failureMessage: "Failed to reset to clean state", cancelMessage: "Reset to clean cancelled.",
        });
      },
      async inventoryBoot(client) {
        if (!offline(client, "request an inventory boot")) return;
        return runConfirmed({
          prompt: {
            title: "Request Inventory Boot",
            description: `On its next PXE boot, "${client.name}" will start WinPE to record its network adapter IDs, then return to the normal boot menu. Continue?`,
            confirmText: "Request Inventory Boot",
          },
          execute: () => requestInventoryBoot(client.id),
          successMessage: `Inventory boot requested for '${client.name}'. Reboot the client to collect its Boot NIC inventory.`,
          failureMessage: "Failed to request inventory boot", cancelMessage: "Inventory boot request cancelled.",
        });
      },
      async delete(client) {
        if (!offline(client, "delete it")) return;
        return runConfirmed({
          prompt: {
            title: "Delete Client",
            description: `This permanently deletes the client "${client.name}", destroys its ZFS clone, and removes its iSCSI configuration. Any writeback state stored only on that clone is lost. This cannot be undone.`,
            confirmText: "Delete Client", confirmVariant: "destructive",
            showInput: true, inputLabel: "Client name", requireTyping: true, typingValue: client.name,
          },
          execute: () => deleteClient(client.id),
          successMessage: "Client deleted successfully", failureMessage: "Failed to delete client",
        });
      },
      async startSuper(client, verificationOnly = false, status) {
        if (!client) return;
        if (!getSuperActionState(client, status).canStart) {
          showError(TITLE, "Client must be offline with no open Super session, pending mutation, or recovery to start Super mode.");
          return;
        }
        return runConfirmed({
          prompt: {
            title: verificationOnly ? "Start Verification Session" : "Start Super Session",
            description: verificationOnly
              ? `Start a disposable installer boot test for ${client.name}. Its working changes will be discarded and cannot be saved.`
              : `Start ${client.name} on a private working disk. Save publishes a snapshot on the existing image. Other clients keep their current assignments.`,
            confirmText: verificationOnly ? "Start Test Session" : "Start Super Session",
          },
          execute: () => enterSuper(client.id, { verification_only: verificationOnly, confirmed: verificationOnly }),
          successMessage: verificationOnly ? "Disposable verification session started." : "Super session started.",
          failureMessage: "Failed to start Super session",
        });
      },
      async saveSuper(client, status) {
        if (!client) return;
        const { session, retrySave, canSave } = getSuperActionState(client, status);
        if (!canSave) {
          showError(TITLE, session?.verification_only
            ? "Verification-only sessions cannot be saved."
            : "Save is available only for an offline client with an active Super session or a matching pending operation.");
          return;
        }
        const savesSnapshot = Boolean(session.isolated || session.direct_master);
        const snapshotRequired = savesSnapshot && !retrySave;
        return runConfirmed({
          prompt: {
            title: retrySave ? "Retry Super Save" : "Save Super Changes",
            description: saveDescription(client, session),
            ...(snapshotRequired && { showInput: true, inputLabel: "Snapshot name", inputPlaceholder: "driver-update-2" }),
            confirmText: "Save Changes",
          },
          snapshotRequired,
          execute: (input) => snapshotRequired ? saveSuperSession(client.id, input) : saveSuperSession(client.id),
          successMessage: savesSnapshot
            ? "Super changes saved. The client now boots from the new snapshot."
            : "Super changes saved as a new image revision.",
          failureMessage: "Failed to save Super changes",
        });
      },
      async discardSuper(client, status) {
        if (!client) return;
        const { session, retryDiscard, canDiscard } = getSuperActionState(client, status);
        if (!canDiscard) {
          showError(TITLE, "Discard is available only for an offline client with an active Super session or a matching pending operation.");
          return;
        }
        return runConfirmed({
          prompt: {
            title: retryDiscard ? "Retry Super Discard" : "Discard Super Changes",
            description: session.direct_master
              ? "Roll the master image back to its state before this Super Client session?"
              : `Permanently remove ${client.name}'s Super-session changes and restore its prior image assignment?`,
            confirmText: "Discard Changes", confirmVariant: "destructive",
          },
          execute: () => discardSuperSession(client.id),
          successMessage: "Super changes discarded; the prior assignment was restored.",
          failureMessage: "Failed to discard Super changes",
        });
      },
    };
  }, [openEdit, openPower, openRemote, runConfirmed, showError]);
}
