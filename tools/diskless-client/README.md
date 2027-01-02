# Diskless Client for Linux

A service for Linux clients that run from a Diskless Manager network disk. The
Windows counterpart is in [`tools/windows-servicer`](../windows-servicer/README.md).

It checks in with the server every 5 seconds and:

- reports the computer name, system, kernel, desktop, signed-in users, uptime
  and processor, memory and disk use, and the processor's temperature where the
  kernel has a sensor for it (the client's **System** tab);
- shows a short message from an administrator as a desktop notification
  and reports whether the desktop accepted it. While no desktop is on the
  monitor, the message is not shown and the administrator is told so;
- shuts down or restarts the client without SSH credentials;
- turns the SSH server on or off. The image must have OpenSSH server installed;
  Ubuntu and Kubuntu desktops do not include it;
- shows the screen on the **Remote** page, including the sign-in screen, on
  Wayland and X11.

SSH and screen sharing are settings kept on the server. The client applies them
again at every start, so they also hold for clients whose disk is reset.

## Publish it on the server

`packaging/install.sh` does this. From a source tree:

```sh
cargo build --release --locked --manifest-path tools/diskless-client/Cargo.toml
sudo install -D -m 0755 tools/diskless-client/target/release/diskless-client \
  /srv/tftp/tools/diskless-client/diskless-client
```

Use the server's boot root if it is not `/srv/tftp`. The program needs glibc
2.34 or later (Ubuntu 22.04, Debian 12, RHEL 9). Before glibc 2.39 it prints a
harmless "weak version not found" line when it starts.

## Add it to clients

- **An image:** choose **Images > Add Diskless Client**. The server clones a
  snapshot, adds the service offline and publishes the clone as a new image.
  ext4, XFS and Btrfs root volumes are supported; LVM and encrypted ones are not.
- **New Linux installations** from the server include it when it is published.
- **A running client:** the client's **System** tab shows the commands. On a
  client whose disk is reset at each start, use an image instead.

`diskless-client status` prints what is reported, and
`journalctl -u diskless-client` shows problems.

## Screen sharing

The service reads the picture from the kernel's display interface (DRM/KMS) and
types through `uinput`, so the desktop does not have to cooperate and shows no
notice that someone is watching.

- Port 5900 accepts only the boot server's address, with a new password at each
  start. Where firewalld runs, the port is opened for that address only.
- Only the first screen is shown. With several screens, the pointer can be off.
- No picture is available while the screen is off or no monitor is connected.
  Moving the mouse wakes a sleeping screen.
- The image needs the graphics driver for the client's GPU. NVIDIA's own driver
  needs `nvidia-drm.modeset=1`, the default in current releases.
- Sound and clipboard are not shared.

## Trust

The client's identity is its network disk: the server accepts a check-in only
from the address with the live iSCSI session on that client's own target. The
server can ask only for the fixed actions above and cannot send commands to run.
The text of a message is only shown, never run.
The connection is not encrypted, so keep it on the provisioning network.

## Tests

```sh
cargo test --manifest-path tools/diskless-client/Cargo.toml
# Also read back a real GPU buffer; nothing appears on the screen:
DISKLESS_CLIENT_TEST_CARD=/dev/dri/card0 cargo test \
  --manifest-path tools/diskless-client/Cargo.toml tiled -- --ignored
```
