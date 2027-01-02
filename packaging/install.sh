#!/bin/sh
# Universal installer for diskless-manager (x86_64).
# Run from the bundle built by packaging/package-linux.sh: diskless-manager,
# dist/, diskless-manager.service, diskless-proxy-dhcp.service and
# diskless-manager.logrotate next to this script, and diskless-client, which
# the server hands to Linux clients.
# Usage: sudo ./install.sh
# Set BOOT_ROOT if the server's boot files are not in /srv/tftp.
set -e

if [ "$(id -u)" -ne 0 ]; then
  echo "Run as root: sudo ./install.sh" >&2
  exit 1
fi

detect_distro() {
  if [ -f /etc/debian_version ]; then echo debian;
  elif [ -f /etc/redhat-release ]; then echo redhat;
  elif [ -f /etc/arch-release ]; then echo arch;
  else echo unknown; fi
}

DISTRO=$(detect_distro)
echo "Detected distribution family: $DISTRO"

install_deps() {
  case "$DISTRO" in
    debian) apt-get update && apt-get install -y isc-dhcp-server tftpd-hpa samba apache2 wakeonlan targetcli-fb zfsutils-linux ntfs-3g libwin-hivex-perl iputils-arping qemu-utils 7zip unzip rsync parted dosfstools smartmontools ;;
    redhat) dnf install -y dhcp-server tftp-server samba httpd wol targetcli zfs ntfs-3g perl-hivex iputils qemu-img 7zip unzip rsync parted dosfstools smartmontools ;;
    arch) pacman -Sy --noconfirm dhcp tftp-hpa samba apache wakeonlan targetcli-fb zfs-dkms zfs-utils ntfs-3g hivex iputils qemu-img 7zip unzip rsync parted dosfstools smartmontools ;;
    *) echo "Unknown distribution; install DHCP/TFTP/Samba/HTTPD/WOL/targetcli/ZFS equivalents manually." ;;
  esac
}

if [ "${SKIP_DEPS:-0}" != "1" ]; then
  install_deps
fi

install -m 0755 diskless-manager /usr/bin/diskless-manager
mkdir -p /opt/diskless-manager/dist
cp -r dist/. /opt/diskless-manager/dist/
if [ -d /usr/lib/systemd/system ]; then UNIT_DIR=/usr/lib/systemd/system; else UNIT_DIR=/lib/systemd/system; fi
install -m 0644 diskless-manager.service "$UNIT_DIR/diskless-manager.service"
if [ -f diskless-proxy-dhcp.service ]; then
  install -m 0644 diskless-proxy-dhcp.service "$UNIT_DIR/diskless-proxy-dhcp.service"
fi
if [ -f diskless-client ]; then
  install -D -m 0755 diskless-client "${BOOT_ROOT:-/srv/tftp}/tools/diskless-client/diskless-client"
fi
if [ -d /etc/logrotate.d ] && [ -f diskless-manager.logrotate ]; then
  install -m 0644 diskless-manager.logrotate /etc/logrotate.d/diskless-manager
fi
systemctl daemon-reload

echo "Installed. Next steps:"
echo "  1. Run Privileged Access setup from the app wizard (writes /etc/sudoers.d/diskless-manager)."
echo "  2. Set a JWT secret for the service user."
echo "  3. systemctl enable --now diskless-manager"
echo "  4. Open http://localhost:8080 (LAN: DISKLESS_API_ADDR=0.0.0.0:8080 via systemctl edit)."
echo "     For HTTPS, set DISKLESS_HTTPS_ADDR=0.0.0.0:8443 the same way; see HTTPS in the README."
