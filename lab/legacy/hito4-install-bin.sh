#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
ARCH="${ARCH:-$(uname -m)}"
BIN="${BIN:-/tmp/host/rasa/target/${ARCH}-unknown-linux-musl/release/rasa}"

if [[ "$DISK" =~ (nvme|mmcblk|loop) ]]; then
  P2="${DISK}p2"
else
  P2="${DISK}2"
fi

cleanup() {
  set +e
  mountpoint -q "$POOL_MNT" && umount "$POOL_MNT"
}
trap cleanup EXIT INT TERM

mkdir -p "$POOL_MNT"
mount -o compress=zstd:3,noatime,space_cache=v2,subvolid=5 "$P2" "$POOL_MNT"

CORE="$POOL_MNT/@core_commit-0001"
btrfs property set -ts "$CORE" ro false 2>/dev/null || true

mkdir -p "$CORE/usr/local/bin"
cp "$BIN" "$CORE/usr/local/bin/rasa"
chmod 0755 "$CORE/usr/local/bin/rasa"

# Create a test file in /etc to verify deletion (0/0 whiteout) with rasa promote
echo "delete-test" > "$CORE/etc/rasa-delete-me.conf"

btrfs property set -ts "$CORE" ro true
sync
umount "$POOL_MNT"
echo "[hito4] rasa binary installed at @core_commit-0001/usr/local/bin/rasa"
