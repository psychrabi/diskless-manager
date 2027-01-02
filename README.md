# Diskless Manager

Diskless Manager is a Linux server with a browser UI for managing PXE/iPXE boot,
ZFS-backed client disks, and iSCSI targets. The React frontend and Rust/Axum
backend run without a desktop shell. The backend serves both the API and the
built frontend; `src-tauri/` retains its historical directory name.

## Features

- **Storage and images:** ZFS pool creation, master images, snapshots, client
  clones, and game disk assignment.
- **Clients:** image and snapshot selection, persistent or resettable writeback,
  BIOS/UEFI PXE configuration, per-client CHAP credentials, Wake-on-LAN, and
  remote power actions.
- **Enrollment:** a time-limited registration window for unknown PXE clients.
  Newly enrolled clients remain disabled until configured and enabled.
- **Live boot:** an optional iPXE menu of Linux live images (kernel, initrd,
  command line) served to unregistered clients while enrollment is closed.
- **Monitoring:** live client and server metrics, service status, ZFS statistics,
  and application logs.
- **Server setup:** privileged access, dependency installation, storage, network,
  DHCP, TFTP, HTTP, Samba, and boot script configuration with readiness checks.
- **Administration:** first-administrator setup, role-based access, user and
  license management, SSH testing, and application backup/restore.
- **Experimental NVMe/TCP:** boot a client's Windows image over NVMe/TCP.
  Preparing the target on the client's Advanced tab selects it; removing the
  target returns the client to iSCSI, the default. It needs x86-64 UEFI without
  Secure Boot, the `nvtcpboot` driver in the image, and the launcher from the
  `nvme-tcp-netboot` project as `nvme-tcp-boot.efi` in the HTTP boot root. It
  also needs `nft`, and the client must use its reserved IPv4 address. Each
  export accepts only its client's random host ID, and port 4420 only the
  addresses of clients with an export. This is an allow-list, not real
  authentication: the ID and all disk data cross the network unencrypted, and
  addresses can be forged. Use it only on a trusted network. The boot menu's
  older iPXE NVMe entry does not send the ID, so it cannot connect.

## Requirements

The backend integrates with systemd and Linux storage/network tools. Distribution
handling covers Debian/Ubuntu, Fedora/RHEL derivatives, and Arch Linux.

For a source build, install Bun, a current stable Rust toolchain, and native build
tools including `pkg-config` and OpenSSL development headers. React 19 and Vite 8
are installed through `bun install`; they are not separate server prerequisites.

Package installation is restricted to administrators and the setup dependency list.
Account passwords must be 8-72 bytes and include uppercase, lowercase, and a digit.
Client API responses omit CHAP credentials; administrators can see new credentials
once after rotating them. Failed storage cleanup retains the client record for retry.

The setup wizard checks distribution-specific packages and can install them
through the authorized backend account. Core tools include OpenZFS, `targetcli`,
`qemu-img`, ISC DHCP, TFTP, Apache, and Samba. NFS tools are required when NFS is
enabled. Wake-on-LAN, `iftop`, and 7-Zip are optional for setup readiness, but
building Windows images needs 7-Zip.

| Service/tool | Debian/Ubuntu package | Fedora/RHEL package | Arch package |
| --- | --- | --- | --- |
| ZFS | `zfsutils-linux` | `zfs` | `zfs-utils` |
| iSCSI targets | `targetcli-fb` | `targetcli` | `targetcli-fb` |
| Image conversion | `qemu-utils` | `qemu-img` | `qemu` |
| DHCP | `isc-dhcp-server` | `dhcp-server` | `dhcp` |
| TFTP | `tftpd-hpa` | `tftp-server` | `tftp-hpa` |
| HTTP boot files | `apache2` | `httpd` | `apache` |
| Samba | `samba` | `samba` | `samba` |
| Reading Windows ISOs | `7zip` | `7zip` | `7zip` |
| NFS | `nfs-kernel-server` | `nfs-utils` | `nfs-utils` |
| Building Windows images on the server (optional) | `qemu-system-x86 libvirt-daemon-system ovmf` | `qemu-kvm libvirt edk2-ovmf` | `qemu-base libvirt edk2-ovmf` |

ZFS also needs a working kernel module for the running kernel. The Fedora/RHEL
installation path attempts to enable the OpenZFS repository and install matching
kernel development packages. On Arch, provision a compatible ZFS module and any
packages unavailable through your configured repositories before retrying setup.

Remote client actions need SSH access and credentials for the client computer.
Bootloader binaries and bootable OS images must be supplied separately.

## Build and run

```bash
git clone https://github.com/psychrabi/diskless-manager.git
cd diskless-manager
bun install --frozen-lockfile
bun run build
cargo build --release --locked --manifest-path src-tauri/Cargo.toml
FRONTEND_DIR="$PWD/dist" ./src-tauri/target/release/diskless-manager
```

Open `http://localhost:8080`. Run the backend as the account that will own its
configuration and application database.

For development, use two terminals from the repository root:

```bash
# Terminal 1: backend
bun run dev:backend

# Terminal 2: frontend
bun dev
```

Open the Vite URL, normally `http://localhost:5173`. Vite proxies `/api` and `/ws`
to the backend at `127.0.0.1:8080`.

## First-run setup

1. Create the first administrator and sign in. No default administrator password
   is shipped.
2. Complete **Authorize** to grant the backend account the required privileged
   commands.
3. Install missing dependencies and create or select the configured ZFS pool.
4. Save the server network settings, then configure DHCP with matching server
   address, subnet mask, and gateway. Saving network settings in the wizard does
   not apply them to the host interface.
5. Apply TFTP, HTTP, and Samba configuration.
6. Review and save the iPXE boot script. Place the configured bootloader binaries
   in the TFTP root (default `/srv/tftp`). The defaults are `undionly.kpxe`,
   `ipxe.efi`, and `snponly.efi`; saving the script does not install these files.
   Optional ARM64 and Secure Boot entries can be configured in the DHCP settings:
   an ARM64 iPXE binary (architecture 0x000B) and per-architecture shims. When a
   shim is configured it becomes the DHCP boot file and loads the matching iPXE
   binary from the same directory, so both files must be present.
7. Refresh server readiness and confirm setup to open the dashboard.

Management pages remain blocked until setup is confirmed and the readiness checks
pass. Checks cover authorization, required dependencies, saved network settings,
the selected pool, applied service configurations, and nonempty boot files.
Existing installations also need this review and confirmation. Changed settings
or service files can invalidate readiness and require setup again.

### Privileged access on a headless server

The browser authorization button requests approval through Polkit on the **server
computer**, even when the browser runs on another computer. Without a desktop
Polkit authentication agent, run this in a terminal as the backend account:

```bash
diskless-manager authorize
# From a development checkout after building:
./src-tauri/target/debug/diskless-manager authorize
```

Sudo prompts in that terminal. The command generates a distribution-specific
sudoers rule and validates it before replacing the existing rule. Retry
**Authorize** in the browser afterwards; an existing grant returns
**Already Authorized**.

### Mixed-architecture live boot

In **Settings → Live Boot**, add one entry per kernel architecture. Existing
entries default to **Any architecture**. Review them before enabling a mixed
fleet. With enrollment closed, an unknown machine boots the first matching
entry after 15 seconds. A failed boot returns to manual selection. With no
match, only shell and reboot are available.

For UEFI Secure Boot, supply the distribution's matching signed shim URL
alongside its signed kernel. This is a separate step from the DHCP shim
that starts iPXE. The iPXE build must support the shim command. BIOS skips
the distribution shim. Verify the complete chain on each target firmware.
Use public boot URLs without credentials because unknown clients receive
the generated script.

**Add distribution** fills in a preset for Alpine live or a Debian, Ubuntu
Server, Fedora or Rocky Linux installer. Verify the architecture and URLs
before saving. These are editable release recipes. Ubuntu Server uses the
24.04.5 ISO, so review the ISO URL when the 24.04 netboot tree changes.
Allow outbound HTTPS from the boot environment or use a compatible mirror.
Installers may write local disks. Put your preferred unattended default first.

### Provisioning PXE files

In **Settings → DHCP**, select **Use the signed x64 and ARM64 shims** if
needed, then **Install and fill bootloader paths**. The server verifies
downloads before installing them in `ipxe-2.0.0/` under the TFTP root. The
existing paths remain active until you review the fields and save DHCP.
Keep the server's boot directories restricted to trusted administrators.

In **Settings → Live Boot**, select a distribution and **Cache and add
distribution**. The server downloads the matching kernel and initramfs, or
verifies and reuses an existing pair. The new entry points to the server
HTTP root. Review it and save Live Boot settings. Only **Add distribution**
uses the optional custom mirror field.

#### Optional CLI provisioning

These commands read the saved settings from the server's database, and do not
change it. Run them as the server account. Confirm the roots match the running server and that
the account can write them. Only use directories controlled by trusted admins.

```sh
config="$HOME/.config/com.diskless.local/diskless.db"
diskless-manager pxe-loaders "$config"
diskless-manager pxe-cache "$config" alpine-x86_64
```

The loader command verifies pinned SHA-256 values for the iPXE 2.0.0 release
archive and both iPXE 16.1 shims. It needs tar and gzip. It refuses to replace
different existing files. Back those up outside the TFTP tree before updating.
Select the resulting files in DHCP settings.

| Firmware | Loader | Optional first stage |
| --- | --- | --- |
| BIOS | `undionly.kpxe` | |
| IA32 | `ipxe.efi` | |
| x86_64 | `x86_64-sb/snponly.efi` | `x86_64-sb/snponly-shimx64.efi` |
| ARM64 | `arm64-sb/snponly.efi` | `arm64-sb/snponly-shimaa64.efi` |

Some computers hang at the manufacturer logo when Windows starts, because their
network firmware reports a packet as sent before the adapter has read it (seen
with Realtek RTL8125). For these, build and install the patched loaders:

```sh
./scripts/build-patched-ipxe.sh --install /srv/tftp
```

Then edit the client and, on the **Boot** tab, choose a patched **UEFI boot file**. Other clients keep
the loader from the DHCP settings. The patched loaders are unsigned, so Secure
Boot must be off on that computer. The setting needs the managed ISC DHCP
server; proxy DHCP does not support it.

Each registered client also reports its processor, memory, motherboard, GPU,
network and storage controllers while iPXE boots it. Administrators see the
latest report on the **Hardware** tab of the client. Device names need the
server's PCI ID list (`hwdata` or `pci.ids` package); without it the tab shows
device IDs. A failed report never stops the boot. Legacy BIOS clients do not
report, because iPXE leaves the needed commands out of its BIOS builds.

### Diskless Client

Diskless Client is the program that runs on a client. Choose **Images > Add
Diskless Client** to add it to an image. On Linux it reports system details,
restarts or shuts down the client without SSH credentials, turns SSH on or off,
and shows the screen on the **Remote** page. See the
[Linux guide](tools/diskless-client/README.md) and the
[Windows guide](tools/windows-servicer/README.md).

The cache command publishes a kernel, initrd and SHA256SUMS together under
`live-cache/<id>/` in the HTTP root. Use the ID shown in the distribution
catalog in `src/schema/liveCatalog.json`. Set **Local cache URL** to the public base, for example
`http://192.168.1.250/live-cache`, before adding the preset. To refresh,
move the old directory aside first. The recorded checksums describe downloaded
bytes. They do not authenticate distribution releases. The installer repository,
ISO or Alpine modloop still needs a reachable mirror.

Reapply HTTP configuration to regenerate the managed dispatcher. It probes up
to 64 interfaces for DHCP and a boot server. It sends the selected adapter's
MAC for enrollment and keeps that identity for storage. A denied enrollment
or failed storage login never triggers a switch to a different MAC.

### Optional proxy DHCP

Use this mode when the router assigns leases. Reserve client addresses there.
Install dnsmasq with the host package manager and avoid starting its default
instance on the PXE interface. Clear **DHCP Server** in settings, save, and
stop and disable the existing ISC DHCP unit on the selected LAN before enabling
the proxy. Saving the checkbox alone does not stop a running system service.

In **Services**, stop ISC DHCP and turn off **Starts on boot**. In
**Settings → DHCP**, select **Activate proxy DHCP** and confirm. After
changing settings, save first and select **Reapply proxy DHCP**. The server
tests the generated configuration before publishing it and attempts to
restore the previous file and service state if activation fails. Select
**Stop proxy DHCP** before switching back to ISC. The packaged proxy unit,
dnsmasq and permission to manage systemd and write `/etc` are required.

For CLI configuration, use the same database path as above.

```sh
diskless-manager proxy-dhcp "$config" > proxy.conf &&
  dnsmasq --test --conf-file=proxy.conf &&
  sudo install -m 0644 proxy.conf /etc/diskless-proxy-dhcp.conf &&
  sudo systemctl enable --now diskless-proxy-dhcp.service
```

The optional unit only supplies boot information. Setup checks that it is
running, ISC DHCP is stopped and the installed file matches saved settings.
Regenerate, validate, reinstall and restart the proxy after changing network
or loader settings. Disable and stop the proxy before returning to ISC DHCP.

### Import common Windows network drivers

In **Network Drivers**, choose **Import from Microsoft** to add common Realtek
RTL8111/8168 and RTL8125/8126/8127 drivers and Intel I217/I218/I219 and I225/I226
drivers to the catalog. The server needs internet access, `7z`, and a driver ISO
builder such as `xorriso`. The server verifies each download against its pinned
SHA-256 before importing it. Imported packages are available for selection
during Windows image preparation.

### Windows preparation evidence

In **Image Management → Prepare Windows Network-Boot Image**, check the
worker and choose **WIM file on worker**. Select **Add update package**,
enter the worker-local update directory and supply the filenames and trusted
SHA-256 hashes in prerequisite order. Select drivers, run **Dry Run**, and
check the result before **Prepare and Commit**. Use a backed-up WIM. The
worker needs the updated helper and locally staged CAB/MSU packages. The
browser sends only the package list, directory and hashes. No JSON manifest
is needed for this workflow. Managed client volumes do not accept these updates.

After preparing an image, use **Download preparation report** in the Windows
servicing dialog. The JSON summarizes drivers, registry changes, warnings,
staging cleanup and matching revision boot tests. Offline preparation never
claims a cold boot. See the [Windows helper guide](tools/windows-servicer/README.md)
for ordered, hash-verified updates on local WIM files.

## Configuration and application data

On Linux, application data lives in the backend account's
`$XDG_CONFIG_HOME/com.diskless.local/`, normally
`~/.config/com.diskless.local/`. Startup creates the directory, default settings,
and SQLite database automatically. Configure the server through the wizard and
**System Settings**; no manual copy of a sample configuration is required.

| File/directory | Purpose |
| --- | --- |
| `diskless.db` | Users, clients, image metadata, settings, and other application records |
| `jwt-secret` | Automatically generated signing secret when `JWT_SECRET` is unset |
| `https-self-signed.pem` | Generated HTTPS key and certificate, if HTTPS is enabled without a certificate of your own |
| `diskless-manager.log` | Backend log |
| `backups/` | Safety backups created during restore |

Earlier versions also kept `config.toml` and `config.json` here. They are no
longer used and can be deleted.

The default network settings target server `192.168.1.250/24`, gateway
`192.168.1.254`, and DHCP range `192.168.1.100–192.168.1.200`. Review them for your
LAN before applying service configuration. HTTP boot files and TFTP default to
`/srv/tftp`; the Samba share defaults to `/srv/shared`.

### iSCSI backend selection

The configured iSCSI backend is checked at server startup. If native configfs is
configured but its non-mutating preflight fails, the server selects `targetcli`
before making changes. The effective backend is shown in the dashboard's system
information. Selection remains fixed until restart. A later native operation
failure is reported without retrying through `targetcli`, because the first
operation may already have changed kernel state. After fixing a preflight issue
or changing the configured backend, restart the server to apply the selection.

The real-LIO integration test is ignored by default and requires root, initialized
LIO, and `DISKLESS_TEST_ZVOL` set to a disposable, unexported ZFS volume. It creates
and removes a uniquely named target and backstore. Never point it at a client or
production volume. Run it only in an isolated test host:

```bash
DISKLESS_TEST_ZVOL=diskless/test/iscsi-smoke \
  cargo test --manifest-path src-tauri/Cargo.toml \
  infrastructure::iscsi::configfs::tests::real_lio_create_inspect_and_remove \
  -- --ignored --exact
```

### Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `FRONTEND_DIR` | `../dist` relative to the backend working directory | Built frontend directory; set an absolute path for deployment |
| `DISKLESS_API_ADDR` | `127.0.0.1:8080` | Management API, WebSocket metrics, and browser UI listener |
| `DISKLESS_HTTPS_ADDR` | Unset (HTTPS off) | Additional HTTPS listener for the management UI, such as `0.0.0.0:8443`; see [HTTPS](#https) |
| `DISKLESS_HTTPS_CERT` | Self-signed certificate | PEM certificate for HTTPS, followed by any intermediate certificates |
| `DISKLESS_HTTPS_KEY` | Self-signed key | Unencrypted PEM private key for `DISKLESS_HTTPS_CERT` |
| `DISKLESS_ENROLL_ADDR` | `0.0.0.0:4237` | Dedicated PXE enrollment listener |
| `JWT_SECRET` | Generated and persisted locally | Optional signing secret override, at least 32 bytes |

An explicit signing secret can be generated with `openssl rand -base64 32` and
set in the backend environment. Keep it stable across restarts and out of version
control. A shell export does not configure a systemd service.

## Deployment

### LAN access

To serve the management UI to other computers:

```bash
DISKLESS_API_ADDR=0.0.0.0:8080 \
  FRONTEND_DIR="$PWD/dist" \
  ./src-tauri/target/release/diskless-manager
```

Open `http://<server-ip>:8080` and allow the configured management port through
your server firewall. PXE clients use the separate enrollment listener on TCP
4237 by default, alongside DHCP, TFTP, HTTP boot files, and iSCSI services.
Enrollment of unknown clients is closed until an administrator opens its
registration window.

### HTTPS

HTTPS is off by default. To add an HTTPS listener for the management UI, set its
address with `sudo systemctl edit diskless-manager` and restart the service:

```ini
[Service]
Environment=DISKLESS_HTTPS_ADDR=0.0.0.0:8443
```

Allow that TCP port through your server firewall, then open
`https://<server-ip>:8443`. The server does not change the firewall.

**Self-signed certificate.** Without a certificate of your own, the server
creates one for its hostname, `localhost`, and the server IP from **System
Settings**. Browsers warn that it is not trusted. Before accepting the warning,
compare the certificate's SHA-256 fingerprint in the browser with the one in the
backend log. The key and certificate are stored in `https-self-signed.pem` in the
application data directory, readable only by the server account. The certificate
is valid for 825 days. The server replaces it, without a restart, in the last 30
days, and at startup if it does not cover the current server IP. Browsers then
warn again. Application backups do not include it.

**Your own certificate.** Set both paths and restart. Restart again after
renewing the files:

```ini
Environment=DISKLESS_HTTPS_CERT=/etc/diskless-manager/https.crt
Environment=DISKLESS_HTTPS_KEY=/etc/diskless-manager/https.key
```

The key must belong to the server account or root and have mode `0600`. The
server refuses a key that other accounts own or can access. It does not check
whether your certificate has expired or matches the server's name; browsers
report that.

**If HTTPS does not start.** An invalid certificate, key, or address never stops
the server: HTTP and client boot keep working, and the HTTPS port refuses
connections. The UI does not show the problem. Look for `HTTPS is unavailable` in
the backend log, which gives the reason:

```bash
sudo sh -c 'grep HTTPS /root/.config/com.diskless.local/diskless-manager.log.*'
```

**HTTP stays reachable.** The HTTP listener keeps running and does not redirect to
HTTPS. Signing in over HTTP still sends the password and session token
unencrypted. To restrict it, allow the HTTP port in your firewall only
from the networks that need it. These clients may use it, and blocking them also
stops their reports and screen connections:

- Windows images and clients whose reporter or screen service was set up with
  `http://<server-ip>:8080`, including images prepared from a browser at that
  address by earlier versions.
- Windows images prepared with a **Report server URL** on that port in **System
  Settings**.
- Any other tool or script configured with the management address.

Setting `DISKLESS_API_ADDR` to `127.0.0.1:8080` cuts all of them off. Do not block
the enrollment port, 4237, or the HTTP boot file port: clients boot over them
without HTTPS. Keep addresses given to clients on HTTP, because clients do not
trust the self-signed certificate.

### Systemd

Deploy the binary to `/usr/bin/diskless-manager`, the built `dist/` directory to
`/opt/diskless-manager/dist`, and the supplied unit to
`/etc/systemd/system/diskless-manager.service`. The supplied unit runs as `root`
with `HOME=/root`; its application data therefore defaults to
`/root/.config/com.diskless.local/`. If changing the service account, update
`User` and `HOME` together and authorize that account.

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now diskless-manager
```

For LAN access, add an override with `sudo systemctl edit diskless-manager`:

```ini
[Service]
Environment=DISKLESS_API_ADDR=0.0.0.0:8080
```

Restart the service after changing its environment:

```bash
sudo systemctl restart diskless-manager
```

The service manager uses distribution-specific units:

| Service | Debian/Ubuntu | Fedora/RHEL | Arch |
| --- | --- | --- | --- |
| DHCP | `isc-dhcp-server` | `dhcpd` | `dhcpd4` |
| TFTP | `tftpd-hpa` | `tftp` (`tftp.socket` for boot activation) | `tftpd` |
| iSCSI | `rtslib-fb-targetctl` | `target` | `target` |
| HTTP | `apache2` | `httpd` | `httpd` |
| Samba | `smbd`, `nmbd` | `smb`, `nmb` | `smb`, `nmb` |
| NFS | `nfs-kernel-server` | `nfs-server` | `nfs-server` |

### Packaging

A deployment bundle contains the release binary, `dist/`,
`systemd/diskless-manager.service`, and `packaging/install.sh` copied as
`install.sh`. Run `sudo ./install.sh` from the bundle directory. The installer
copies files and reloads systemd; enable the application service afterwards.
Use `sudo SKIP_DEPS=1 ./install.sh` when dependencies are already provisioned.
The installer assumes its package names are available in configured repositories;
it does not perform the wizard's OpenZFS repository setup.

`packaging/diskless-manager.spec` provides RPM packaging for a prebuilt x86_64
binary and frontend. There is no desktop bundler.

## Application backup and restore

Administrators can download or restore a JSON backup in **Application Settings**
or the setup wizard's recovery section. Backups include the application database,
local configuration files, and signing secret. This covers users, clients, image
metadata, settings, and licenses. Store backups securely: they contain
authentication secrets.

ZFS datasets, OS image contents, and operating system service files are excluded.
An application backup alone cannot recreate the client disks on another server.

1. Choose an application backup JSON file (maximum 64 MiB).
2. Confirm **Stage restore**. Live application data remains in place until restart.
3. Restart the backend, then sign in with an administrator from the backup and
   review server setup.

Private safety backups are saved before staging and again before applying.
Restore revokes existing sessions and clears setup completion. If `JWT_SECRET`
is configured, it must match the backup's signing secret. Failed application
recovers the original installation and retains the rejected bundle as
`failed-restore-<id>.json`; check the backend log. Recovery errors stop startup
to protect the original data.

## Development checks

```bash
bun run test --run
bunx eslint src
bun run build
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

Rust WebSocket tests bind local sockets. The DHCP syntax integration test is
ignored by default and requires the ISC `dhcpd` binary.

`bun run lint` scans the whole checkout; untracked release bundles or local skill
scripts can introduce unrelated errors. The source-scoped command above checks
the frontend code.

`scripts/verify-production-diskless.sh` checks an installed server against the
repository's default network and boot layout. Review its fixed IP addresses and
interface expectations before using it on a customized installation.

## Project structure

```text
diskless-manager/
├── src/                     # React UI, API client, hooks, stores, and tests
├── src-tauri/
│   ├── src/
│   │   ├── api/             # Axum routes, handlers, authentication middleware
│   │   ├── application/     # Client and storage workflows
│   │   ├── domain/          # Domain types
│   │   ├── infrastructure/  # ZFS, iSCSI, DHCP, and PXE integrations
│   │   ├── persistence/     # SQLite repositories
│   │   └── services/        # System service configuration and control
│   ├── migrations/          # Database migrations
│   ├── script/              # iPXE scripts
│   ├── tests/               # Backend integration tests
│   └── Cargo.toml
├── scripts/                 # Deployment verification and PXE tooling
├── systemd/                 # Application service unit
├── packaging/               # Bundle installer and RPM spec
├── screenshots/
├── package.json
└── vite.config.js
```
