# Remote consoles

Administrators can view and control a client's screen in the browser, both
while WinPE installs or adapts Windows and after Windows has booted. Both
consoles use UltraVNC on the client, and the browser reaches them only through
the management server's WebSocket relay. Linux clients have a console through
the same relay; see [Linux client console](#linux-client-console).

## UltraVNC release

At startup the server downloads UltraVNC 1.8.3.2 from
`https://uvnc.eu/download/1800/UltraVNC_1832.zip`. It installs the archive only
if its SHA-256 matches the pinned value in
`src-tauri/src/infrastructure/pxe/ultravnc.rs`, then extracts the amd64 server
files into `<boot root>/tools/ultravnc/1.8.3.2/` with a `manifest.json`. If the
download fails or the digest differs, the consoles stay unavailable, boots are
unaffected, and the server log records the reason. To move to another release,
change the URL, digest, version and file list together.

## WinPE console

- wimboot injects the UltraVNC files into `X:\Windows\System32`.
- The installer derives the console password from the session token, writes
  `ultravnc.ini`, admits TCP 5900 from the boot server in the WinPE firewall
  and runs UltraVNC as an application.
- The console is available while the installation session is `installing` or
  `adapting`.

## Windows client console

The Diskless Manager reporter service sets up the console on every boot, before
anyone signs in. Managed servicing installs the reporter into committed images;
**Images > Add Diskless Client** adds it to any other Windows image
(see [client setup](#add-the-console-and-client-setup-to-an-image)). The service
starts the console first, using the iSCSI target named by the firmware table,
and only then collects its driver report:

1. Downloads any UltraVNC file that differs from the server manifest into
   `%ProgramFiles%\Diskless Manager\UltraVNC`, verifying each SHA-256.
2. Generates a fresh eight-character password and registers it with
   `POST /api/pxe/remote-console/register`. The server accepts the
   registration only from an address that holds a live iSCSI session on the
   client's own target. It replies with the boot server address.
3. Writes `%ProgramData%\UltraVNC\ultravnc.ini`, the file the UltraVNC service
   reads, in a directory only SYSTEM and Administrators can open. It also adds
   the firewall rule "Diskless Manager UltraVNC". Both admit only the boot
   server address.
4. Installs and starts the `uvnc_service` service. Its start type is manual, so
   Windows never starts it with the previous boot's password.

Clients use the enrollment listener (port 4237 by default) for these requests,
because the management port may not be reachable from their network.

A console failure is logged in the reporter log and never blocks the driver
report. Images without the reporter have no client console.

## Linux client console

[Diskless Client](../../tools/diskless-client/README.md) serves the screen of a
Linux client itself, because UltraVNC has no Linux version and VNC servers for
X11 cannot see a Wayland desktop. At each start it makes up a password, registers
it like the Windows reporter does, and accepts TCP 5900 only from the boot server
address in the reply. An administrator can turn it off on the client's **System**
tab, which also removes the registration. The decision is recorded in
[ADR 0015](../adr/0015-linux-client-service.md).

## Add the console and client setup to an image

An administrator chooses **Add Diskless Client** on a Windows image.
The server clones the image's snapshot, writes to the clone's offline volume and
publishes it as a new image; the source image is not changed. The new image
contains the UltraVNC files, the reporter service, and `diskless-early-boot.exe`.

`diskless-early-boot.exe` runs from `BootExecute`, before Windows starts its
services or shows the sign-in screen. It reads the iSCSI Boot Firmware Table
that iPXE leaves in memory and, for the options chosen, sets:

- **Computer name**: the name in the client's Windows identity settings, or one
  derived from the client's name. It applies to the same boot. Domain members
  keep their name.
- **Static address**: the address the client booted with, its subnet mask and
  DNS servers, and the gateway from the server's DHCP settings. The boot script
  hides the gateway from the firmware table, so the image stores it. If the
  gateway changes, add the setup to the image again.

Windows binds the network driver before `BootExecute`, so on an iSCSI boot the
firmware's address is active at once, and the stored static address replaces
the DHCP configuration from the next boot. For the same reason:

- After a client's reservation changes, a client that keeps its disk also holds
  its old address for one boot.
- Do not make an image from a client whose address was pinned. Every client
  would start its first boot with that address.
- An adapter that Windows has not installed yet is pinned on the second boot.

The boot script hides the gateway from Windows, so a client whose address is not
pinned yet starts without a default route. The reporter service asks the server
for the gateway (`GET /boot/net-config/{mac}`) and adds the route for that boot
only, if the boot NIC has none.

The new image also gets the graphical tool, `diskless-windows-servicer-gui.exe`,
if it is published next to the other tools. The shaders make it a Windows-only
release build; see the servicer's README.

Requirements: `diskless-windows-servicer.exe` and `diskless-early-boot.exe` in
`<boot root>/tools/windows-servicer/`, the downloaded UltraVNC release,
`ntfs-3g` and `hivexregedit` on the server, and a snapshot of a Windows that was
shut down fully. The reporter log
(`%ProgramData%\Diskless Manager\logs\client.log`) records what the boot-stage
program did. The decision is recorded in
[ADR 0014](../adr/0014-boot-stage-client-identity.md).

## Remote page

The administrator-only Remote page (`/remote`) lists every online client with a
live, view-only preview, and opens the full console on request. A client without
a console is listed without a preview. `GET /api/remote-consoles` lists those consoles without passwords. A
client in WinPE is listed with its installation session instead of the console
its installed Windows registered. A preview connects only while its tile is on
screen, sends no input, and retries every 15 seconds after losing its
connection.

## Relay and access

- `GET /api/clients/{id}/console` returns the registered password with
  `Cache-Control: no-store`.
- `GET /ws/client-console/{id}` relays the browser to the client's TCP 5900 from
  the boot server address.
- Both require an administrator. The relay closes when the admin session ends
  or the client registers a new console.
- The console is refused when the client's address has changed since it
  registered.

Classic VNC authentication and RFB traffic are not encrypted. Keep consoles on
the isolated provisioning network and use HTTPS for management access.
