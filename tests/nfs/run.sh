#!/usr/bin/env bash
# Real-NFS smoke test: local NFSv4 server, scan it, stop the server mid-scan
# behaviour is exercised by the fake-lister unit tests; this script proves the
# tool against a live mount. Requires root (mount) -- run manually or in CI
# with sudo. It is intentionally NOT part of the default test suite.
set -euo pipefail

EXPORT_DIR="$(mktemp -d /tmp/mountkeeper-nfs.XXXXXX)"
MOUNT_POINT="$(mktemp -d /tmp/mountkeeper-mnt.XXXXXX)"
cleanup() {
  umount "$MOUNT_POINT" 2>/dev/null || true
  exportfs -ua 2>/dev/null || true
  rm -rf "$EXPORT_DIR" "$MOUNT_POINT"
}
trap cleanup EXIT

head -c 100000 /dev/zero > "$EXPORT_DIR/big.bin"
mkdir -p "$EXPORT_DIR/sub"
printf 'hello nfs\n' > "$EXPORT_DIR/sub/hello.txt"

printf '%s 127.0.0.1(rw,no_subtree_check,no_root_squash)\n' "$EXPORT_DIR" > /etc/exports.d/mountkeeper.exports
exportfs -ra
rpcbind -w 2>/dev/null || true
mount -t nfs4 -o vers=4 127.0.0.1:"$EXPORT_DIR" "$MOUNT_POINT"

BIN="${MOUNTKEEPER_BIN:-$PWD/target/debug/mountkeeper}"
"$BIN" mounts --json
"$BIN" scan "$MOUNT_POINT" --json | head -c 500
echo
"$BIN" scan "$MOUNT_POINT"
echo "NFS smoke test OK"
