#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
HOST_DIR="${HOST_DIR:-/tmp/host}"
ARCH="${ARCH:-$(uname -m)}"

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

SPEC="$POOL_MNT/@rasa_meta/rasa-spec"
mkdir -p "$SPEC/packages" "$SPEC/overlay/etc/ssh" "$SPEC/overlay/usr/lib/dracut/modules.d/90rasa" "$SPEC/overlay/usr/local/bin"

cp "$HOST_DIR/system/rasa-spec/packages/base.list" "$SPEC/packages/base.list"
cp "$HOST_DIR/system/rasa-spec/services.list" "$SPEC/services.list"
cp "$HOST_DIR/system/rasa-spec/sysusers.conf" "$SPEC/sysusers.conf"

# Full overlay from system/ + rasa-spec/overlay/ + rasa binary
cp -a "$HOST_DIR/system/etc/." "$SPEC/overlay/etc/"
cp -a "$HOST_DIR/system/rasa-spec/overlay/etc/." "$SPEC/overlay/etc/"
cp -a "$HOST_DIR/system/dracut/90rasa/." "$SPEC/overlay/usr/lib/dracut/modules.d/90rasa/"
cp "$HOST_DIR/rasa/target/${ARCH}-unknown-linux-musl/release/rasa" "$SPEC/overlay/usr/local/bin/rasa"
chmod 0755 "$SPEC/overlay/usr/local/bin/rasa"

# Static identity symlinks and minimal fstab (tmpfs mounts are handled by 90rasa)
rm -f "$SPEC/overlay/etc/hostname" "$SPEC/overlay/etc/machine-id"
ln -s /var/lib/rasa-identity/hostname "$SPEC/overlay/etc/hostname"
ln -s /var/lib/rasa-identity/machine-id "$SPEC/overlay/etc/machine-id"
cat > "$SPEC/overlay/etc/fstab" <<'FSTAB'
# Managed by 90rasa initramfs
FSTAB

# Install rasa binary into current HEAD only if missing; never mutate an existing sealed commit in-place
HEAD_CORE=$(ls -1d "$POOL_MNT"/@core_commit-[0-9]* | sort -V | tail -n1)
if [[ ! -x "$HEAD_CORE/usr/local/bin/rasa" ]]; then
  echo "[hito5] Installing initial rasa binary into $HEAD_CORE..."
  btrfs property set -ts "$HEAD_CORE" ro false 2>/dev/null || true
  mkdir -p "$HEAD_CORE/usr/local/bin"
  cp "$SPEC/overlay/usr/local/bin/rasa" "$HEAD_CORE/usr/local/bin/rasa"
  chmod 0755 "$HEAD_CORE/usr/local/bin/rasa"
  btrfs property set -ts "$HEAD_CORE" ro true
else
  echo "[hito5] $HEAD_CORE already has rasa; leaving sealed commit untouched (updated binary is in $SPEC/overlay/usr/local/bin/rasa)."
fi

# Pre-warm @state/xbps-cache if packages exist in lab/xbps-cache
mkdir -p "$POOL_MNT/@state/xbps-cache"
cp -n "$HOST_DIR/lab/xbps-cache/"*.xbps* "$POOL_MNT/@state/xbps-cache/" 2>/dev/null || true

sync
umount "$POOL_MNT"
echo "[hito5] rasa-spec/ seeded into @rasa_meta/rasa-spec and binary updated."
