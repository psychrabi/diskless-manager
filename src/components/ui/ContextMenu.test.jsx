import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { ContextMenu } from "./ContextMenu";
import { AuthContext } from "@/contexts/auth";

const actions = { edit: vi.fn(), inventoryBoot: vi.fn(), delete: vi.fn(), startSuper: vi.fn(), saveSuper: vi.fn(), discardSuper: vi.fn() };

function show(client, { role = "admin", onExitLegacySuper = vi.fn(), onClose = vi.fn(), superStatus, superLoading = false, superError = false, targetImage } = {}) {
  render(
    <AuthContext.Provider value={{ user: { role } }}>
      <ContextMenu
        isOpen
        xPos={10}
        yPos={10}
        targetClient={client}
        onClose={onClose}
        actions={actions}
        onExitLegacySuper={onExitLegacySuper}
        superStatus={superStatus}
        superLoading={superLoading}
        superError={superError}
        targetImage={targetImage}
      />
    </AuthContext.Provider>,
  );
  return { onExitLegacySuper, onClose };
}

it("opens outside the page layout at the supplied viewport coordinates", () => {
  show({ name: "PC009", status: "Offline", master: "pending" });

  const menu = screen.getByRole("menu").parentElement;
  expect(menu.parentElement).toBe(document.body);
  expect(menu).toHaveStyle({ left: "10px", top: "10px" });
});

it("offers an inventory boot for pending clients", () => {
  show({ name: "PC009", ip: "192.0.2.9", mac: "02:00:00:00:00:09", status: "Offline", master: "pending" });
  expect(screen.getByRole("button", { name: "Request Inventory Boot" })).toBeInTheDocument();
});

// A provisioned client needs a new inventory when it moves to an image that
// was prepared for another adapter, so the request stays available. The boot
// itself is one-shot and returns to the normal menu.
it("offers the one-shot inventory boot for provisioned clients", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" });
  const request = screen.getByRole("button", { name: "Request Inventory Boot" });
  expect(request).toBeEnabled();
  expect(
    screen.getByText(/next boots WinPE to record its Boot NIC/),
  ).toBeInTheDocument();
  fireEvent.click(request);
  expect(actions.inventoryBoot).toHaveBeenCalled();
});

it("hides the inventory boot while the client is online", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Online", master: "tank/image/windows" });
  expect(screen.queryByRole("button", { name: "Request Inventory Boot" })).not.toBeInTheDocument();
});

// A client assigned an image directly, with no snapshot clone, is the super
// client even when a legacy or imported row never stored the mode flag.
it("offers the normal Super session without installer media", () => {
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" };
  show(client, {
    targetImage: { os_type: "windows", status: "ready" },
  });
  const start = screen.getByRole("button", { name: "Start Super session" });
  expect(start).toBeEnabled();
  fireEvent.click(start);
  expect(actions.startSuper).toHaveBeenCalledWith(client, false, undefined);
});

it("enables normal Super without a recorded ISO boot result", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" }, {
    targetImage: { os_type: "windows", status: "ready" },
  });
  const start = screen.getByRole("button", { name: "Start Super session" });
  expect(start).toBeEnabled();
  fireEvent.click(start);
  expect(actions.startSuper).toHaveBeenCalledWith(expect.objectContaining({ id: "c1" }), false, undefined);
});

it("starts Super from the working clone regardless of image OS", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" }, {
    targetImage: { os_type: "windows", status: "ready" },
  });
  const start = screen.getByRole("button", { name: "Start Super session" });
  expect(start).toBeEnabled();
  fireEvent.click(start);
  expect(actions.startSuper).toHaveBeenCalledWith(expect.objectContaining({ id: "c1" }), false, undefined);
});

it("allows a ready direct image assignment without a snapshot to start Super", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", pxe_mode: "uefi" }, {
    superStatus: { mode: "normal", legacy: false, session: null },
    targetImage: { os_type: "windows", status: "ready" },
  });
  expect(screen.getByRole("button", { name: "Start Super session" })).toBeEnabled();
});

it("disables Save and Discard while an Image Factory session uses the working disk", () => {
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows" };
  show(client, { superStatus: { installation_pending: true, session: { state: "active", verification_only: false } } });
  expect(screen.getByRole("button", { name: "Save Super Changes" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeDisabled();
  expect(screen.getByText(/open Image Factory session is using this disk/)).toBeInTheDocument();
});

it("shows session state and prevents saving a verification-only session while retaining game-disk preference", () => {
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", use_game_disk: true };
  show(client, { superStatus: { session: { state: "active", verification_only: true } } });
  expect(screen.getByText("Verification only · changes are disposable")).toBeInTheDocument();
  expect(screen.getByText("Use game disk stays enabled; its LUN is temporarily unmapped.")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Save unavailable (verification only)" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeEnabled();
});

it("disables finishing actions while a Super session needs recovery", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows" }, {
    superStatus: { session: { state: "recovery_required", verification_only: false } },
  });
  expect(screen.getByText("Super session: Recovery required")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Save Super Changes" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeDisabled();
});

it("offers Retry Super Save for an offline client with a pending save", () => {
  const client = { id: "c1", name: "PC001", status: "Offline" };
  const superStatus = { session: { state: "recoveryrequired", resume_state: "saving" } };
  show(client, { superStatus });
  const retry = screen.getByRole("button", { name: "Retry Super Save" });
  expect(retry).toBeEnabled();
  fireEvent.click(retry);
  expect(actions.saveSuper).toHaveBeenCalledWith(client, superStatus);
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeDisabled();
});

it("treats the API's lowercase online status as online for Super controls", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "online", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" }, {
    targetImage: { os_type: "windows", status: "ready" },
  });
  expect(screen.queryByRole("button", { name: "Start Super session" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Start verification-only session" })).not.toBeInTheDocument();

  cleanup();
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "online", master: "tank/image/windows" }, {
    superStatus: { session: { state: "active", verification_only: false } },
  });
  expect(screen.getByRole("button", { name: "Save Super Changes" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeDisabled();
});

it("keeps Save and Discard disabled while the client is online", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Online", master: "tank/image/windows" }, {
    superStatus: { session: { state: "active", verification_only: false } },
  });
  expect(screen.getByRole("button", { name: "Save Super Changes" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Discard Super Changes" })).toBeDisabled();
});

it("shows a pointer for enabled items and a not-allowed cursor for disabled items", () => {
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows" };
  show(client, {
    superStatus: { session: { state: "active", verification_only: true } },
  });

  const save = screen.getByRole("button", { name: "Save unavailable (verification only)" });
  const discard = screen.getByRole("button", { name: "Discard Super Changes" });

  expect(save).toBeDisabled();
  expect(save).toHaveClass("disabled:cursor-not-allowed");
  expect(save).toHaveClass("disabled:opacity-50");
  expect(discard).toBeEnabled();
  expect(discard).toHaveClass("cursor-pointer");
});

it("runs Save and Discard for an active offline Super session", () => {
  vi.mocked(actions.saveSuper).mockClear();
  vi.mocked(actions.discardSuper).mockClear();
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows" };
  const superStatus = { session: { state: "active", verification_only: false } };
  show(client, { superStatus });

  fireEvent.click(screen.getByRole("button", { name: "Save Super Changes" }));
  expect(actions.saveSuper).toHaveBeenCalledWith(client, superStatus);

  fireEvent.click(screen.getByRole("button", { name: "Discard Super Changes" }));
  expect(actions.discardSuper).toHaveBeenCalledWith(client, superStatus);
});

it("blocks controls for storage recovery but ignores boot-failure recovery rows", () => {
  const client = { id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean", pxe_mode: "uefi" };
  show(client, {
    superStatus: { mode: "normal", legacy: false, session: null, storage_recovery: true },
    targetImage: { os_type: "windows", status: "ready" },
  });
  expect(screen.getByRole("button", { name: "Super session unavailable" })).toBeDisabled();
  expect(screen.getByText(/storage recovery is pending/i)).toBeInTheDocument();
});

it("starts Super when a valid ISO exists but is not the default", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Offline", master: "tank/image/linux", snapshot: "tank/image/linux@clean", pxe_mode: "uefi" }, {
    superStatus: { mode: "normal", legacy: false, session: null },
    targetImage: { os_type: "linux", status: "ready" },
  });
  expect(screen.getByRole("button", { name: "Start Super session" })).toBeEnabled();
  expect(screen.queryByText(/none is marked default/i)).not.toBeInTheDocument();
});

it("shows legacy exit only to admins and invokes its handler", () => {
  const client = {
    name: "PC002", ip: "192.0.2.2", mac: "02:00:00:00:00:02", status: "Offline",
    master: "tank/image/windows", legacy_super_state: "legacy",
  };
  const admin = show(client);
  const exitButton = screen.getByRole("button", { name: "Exit Legacy Super" });
  fireEvent.click(exitButton);
  expect(admin.onExitLegacySuper).toHaveBeenCalledWith(client);
  expect(admin.onClose).toHaveBeenCalled();

  cleanup();
  show({ ...client, name: "PC003" }, { role: "user" });
  expect(screen.queryByRole("button", { name: "Exit Legacy Super" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Save Super Changes" })).not.toBeInTheDocument();
});

it("shows Super-session maintenance to non-admins as disabled with the reason", () => {
  show(
    { name: "PC004", ip: "192.0.2.4", mac: "02:00:00:00:00:04", status: "Offline", master: "tank/image/windows", snapshot: "tank/image/windows@clean" },
    { role: "user", superStatus: { mode: "normal", legacy: false, session: null }, targetImage: { status: "ready" } },
  );
  const item = screen.getByRole("button", { name: "Manage Super session" });
  expect(item).toBeDisabled();
  expect(item).toHaveAccessibleDescription("Administrator required to start, save, or discard Super sessions.");
  expect(screen.queryByRole("button", { name: "Start Super session" })).not.toBeInTheDocument();
});

it("does not offer Super start after the status lookup fails", () => {
  show({ id: "c1", name: "PC001", status: "Offline", master: "tank/image", snapshot: "tank/image@stable" }, {
    targetImage: { status: "ready" }, superError: true,
  });
  expect(screen.getByRole("button", { name: "Super session unavailable" })).toBeDisabled();
  expect(screen.getByText(/unable to load super-session status/i)).toBeInTheDocument();
});

it("blocks inventory boot while a Super session owns the next boot", () => {
  show({ id: "c1", name: "PC001", status: "Offline", master: "tank/image" }, {
    superStatus: { session: { state: "active" } },
  });
  expect(screen.getByRole("button", { name: "Request Inventory Boot" })).toBeDisabled();
  expect(screen.getByText(/finish the super session before requesting/i)).toBeInTheDocument();
});

it("offers only the reported system details for a running client", () => {
  show({ id: "c1", name: "PC001", ip: "192.0.2.1", mac: "02:00:00:00:00:01", status: "Booted", master: "tank/image/windows" });
  expect(screen.getByRole("button", { name: "System details" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Edit Client" })).not.toBeInTheDocument();
});
