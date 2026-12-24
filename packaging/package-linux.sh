#!/bin/sh
# Package the Linux server archive from an existing build.
#
# Expects `bun run build` (dist/) and
# `cargo build --release --locked --manifest-path src-tauri/Cargo.toml`, and
# the same for tools/diskless-client/Cargo.toml, to have run. Writes diskless-manager-linux-x86_64.tar.gz in the repository
# root and fails if any file the installer needs is missing from it.
# CI and the release workflow both call this so they ship the same layout.
set -eu

cd "$(dirname "$0")/.."

archive=diskless-manager-linux-x86_64.tar.gz
work=src-tauri/target/package
staging="$work/diskless-manager"

rm -rf "$work" "$archive"
mkdir -p "$staging"
install -m 755 src-tauri/target/release/diskless-manager \
  tools/diskless-client/target/release/diskless-client packaging/install.sh "$staging/"
install -m 644 systemd/diskless-manager.service systemd/diskless-proxy-dhcp.service \
  packaging/diskless-manager.logrotate "$staging/"
cp -r dist "$staging/"

tar -C "$work" -czf "$archive" diskless-manager
tar -tzf "$archive" > "$work/contents.txt"
for required in \
  diskless-manager/diskless-manager \
  diskless-manager/diskless-client \
  diskless-manager/install.sh \
  diskless-manager/diskless-manager.service \
  diskless-manager/diskless-proxy-dhcp.service \
  diskless-manager/diskless-manager.logrotate \
  diskless-manager/dist/index.html; do
  grep -qx "$required" "$work/contents.txt" || {
    echo "archive is missing $required" >&2
    exit 1
  }
done
echo "Packaged $archive"
