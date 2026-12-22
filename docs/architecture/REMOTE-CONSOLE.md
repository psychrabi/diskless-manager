# Remote consoles (UltraVNC)

Administrators can view and control a client's screen in the browser, both
while WinPE installs or adapts Windows and after Windows has booted. Both
consoles use UltraVNC on the client, and the browser reaches them only through
the management server's WebSocket relay.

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

The Diskless Manager reporter service, which managed servicing installs into
committed images, sets up the console on every boot:

1. Downloads any UltraVNC file that differs from the server manifest into
   `%ProgramFiles%\Diskless Manager\UltraVNC`, verifying each SHA-256.
2. Generates a fresh eight-character password and registers it with
   `POST /api/pxe/remote-console/register`. The server accepts the
   registration only from an address that holds a live iSCSI session on the
   client's own target. It replies with the boot server address.
3. Writes `ultravnc.ini` (readable by SYSTEM and Administrators only) and adds
   the firewall rule "Diskless Manager UltraVNC". Both admit only the boot
   server address.
4. Installs and starts the `uvnc_service` service.

A console failure is logged in the reporter log and never blocks the driver
report. Images without the reporter have no client console.

## Remote page

The administrator-only Remote page (`/remote`) shows a live, view-only preview
of every client whose console can be opened, and opens the full console on
request. `GET /api/remote-consoles` lists those consoles without passwords. A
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
