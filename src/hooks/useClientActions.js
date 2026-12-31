import { useConfirm } from "@/contexts/confirmDialog";
import { useToastStore } from "@/store/useToastStore";
import { useCallback, useMemo } from "react";
import { updateClient, deleteClient, enterSuper, saveSuper as saveSuperSession, discardSuper as discardSuperSession } from "@/api/modules/clients";
import { requestInventoryBoot } from "@/api/modules/clientProvisioning";
import { isOnlineStatus } from "@/lib/clientStatus";
import { getSuperActionState } from "@/lib/superClientActions";

const TITLE = "Client Management";
const DISK_RESERVED = "An open Image Factory session is using this client's disk. Finish it or clear its recovery first.";
const describeError = (error) => error?.message || String(error);

// Whether the client's group would put its own snapshot back at the next boot.
function returnsToGroupImage(client, group) {
  return client.keep_writeback === false && (group?.reach === "fixed" || group?.reach === "other_image");
}

function rolloutDescription(client, { group, latest_groups: latest = [] } = {}) {
  const sentences = [];
  if (group?.reach === "fixed") {
    sentences.push(returnsToGroupImage(client, group)
      ? `${client.name} follows group "${group.name}", which boots a fixed snapshot: unless the group uses the new one, ${client.name} returns to the old snapshot at its next boot.`
      : `Members of group "${group.name}" stay on its fixed snapshot unless the group uses the new one.`);
  } else if (returnsToGroupImage(client, group)) {
    sentences.push(`${client.name} follows group "${group.name}", which boots another image: it returns to that image at its next boot.`);
  }
  if (latest.length > 0) {
    sentences.push(`Groups following the latest snapshot (${latest.join(", ")}) take this one at their members' next boot; members that keep changes stay on their disk.`);
  }
  return sentences.join(" ");
}

function saveDescription(client, session) {
  const publication = session.direct_master
    ? "Create a new snapshot of the updated master image and boot this client from it. The pre-session checkpoint is removed."
    : "Publish the working disk as a new snapshot and assign it to this client. Other clients keep their current assignments.";
  const previousDisk = client.keep_writeback === false
    ? "The client's previous disk is deleted."
    : "The client starts on a fresh disk; its previous one, with its own changes, is kept.";
  let description = [publication, previousDisk, rolloutDescription(client, session.rollout)]
    .filter(Boolean)
    .join(" ");
  const check = session.boot_nic_check;
  if (session.boot_verified_at) {
    const verifiedAt = new Date(session.boot_verified_at).toLocaleString();
    description += ` Windows boot verification passed at ${verifiedAt}. Changes made after that are not verified.`;
  } else if (check === null) {
    return `${description} This session has no boot NIC check. After driver changes, run diskless-windows-servicer.exe check-boot-nic before shutting down the Super Client.`;
  }
  if (!check) return description;
  const reportedAt = new Date(check.reported_at).toLocaleString();
  const flag = check.network_boot_enabled ? "set" : "missing";
  const warning = check.network_boot_enabled ? "" : " The saved image may fail to boot.";
  return `${description} Windows boot NIC driver ${check.service} reported its network boot flag ${flag} at ${reportedAt}.${warning}`;
}

export function useClientActions({ refresh, openEdit, openPower } = {}) {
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
    // A warning replaces the success message: it says what did succeed.
    const message = response?.warning ? "" : response?.message || successMessage;
    if (message) success(TITLE, message);
    if (response?.warning) showError(TITLE, response.warning);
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
        const { canStart, isDiskReserved } = getSuperActionState(client, status);
        if (!canStart) {
          showError(TITLE, isDiskReserved ? DISK_RESERVED : "Client must be offline with no open Super session, pending mutation, or recovery to start Super mode.");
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
        const { session, retrySave, canSave, isDiskReserved } = getSuperActionState(client, status);
        if (!canSave) {
          showError(TITLE, session?.verification_only
            ? "Verification-only sessions cannot be saved."
            : isDiskReserved ? DISK_RESERVED : "Save is available only for an offline client with an active Super session or a matching pending operation.");
          return;
        }
        const snapshotRequired = !retrySave;
        const group = session.rollout?.group;
        let updateGroup = false;
        return runConfirmed({
          prompt: {
            title: retrySave ? "Retry Super Save" : "Save Super Changes",
            description: saveDescription(client, session),
            ...(snapshotRequired && { showInput: true, inputLabel: "Snapshot name", inputPlaceholder: "driver-update-2" }),
            ...(group?.reach === "fixed" && {
              checkboxLabel: `Use this snapshot for the whole group "${group.name}"`,
              onCheckboxChange: (checked) => { updateGroup = checked; },
            }),
            confirmText: "Save Changes",
          },
          snapshotRequired,
          execute: async (input) => {
            const snapshot = snapshotRequired ? input : undefined;
            if (updateGroup) return saveSuperSession(client.id, snapshot, true);
            const response = await (snapshotRequired ? saveSuperSession(client.id, snapshot) : saveSuperSession(client.id));
            return returnsToGroupImage(client, group)
              ? { message: `Super changes saved. ${client.name} returns to its group's image at its next boot.` }
              : response;
          },
          successMessage: "Super changes saved. The client now boots from the new snapshot.",
          failureMessage: "Failed to save Super changes",
        });
      },
      async discardSuper(client, status) {
        if (!client) return;
        const { session, retryDiscard, canDiscard, isDiskReserved } = getSuperActionState(client, status);
        if (!canDiscard) {
          showError(TITLE, isDiskReserved ? DISK_RESERVED : "Discard is available only for an offline client with an active Super session or a matching pending operation.");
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
  }, [openEdit, openPower, runConfirmed, showError]);
}
