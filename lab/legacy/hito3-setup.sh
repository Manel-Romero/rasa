#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
HOST_DIR="${HOST_DIR:-/tmp/host}"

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

echo "[hito3] Installing runit patches (03-filesystems.sh, 60-umount.sh) and xbps protection (99-rasa.conf)..."
mkdir -p "$CORE/etc/runit/core-services" "$CORE/etc/runit/shutdown.d" "$CORE/etc/xbps.d"
cp "$HOST_DIR/system/etc/runit/core-services/03-filesystems.sh" "$CORE/etc/runit/core-services/03-filesystems.sh"
chmod 0644 "$CORE/etc/runit/core-services/03-filesystems.sh"

cp "$HOST_DIR/system/etc/runit/shutdown.d/60-umount.sh" "$CORE/etc/runit/shutdown.d/60-umount.sh"
chmod 0755 "$CORE/etc/runit/shutdown.d/60-umount.sh"

cp "$HOST_DIR/system/etc/xbps.d/99-rasa.conf" "$CORE/etc/xbps.d/99-rasa.conf"
chmod 0644 "$CORE/etc/xbps.d/99-rasa.conf"

echo "[hito3] Configuring static identity symlinks (/etc/hostname, /etc/machine-id)..."
rm -f "$CORE/etc/hostname" "$CORE/etc/machine-id"
ln -s /var/lib/rasa-identity/hostname "$CORE/etc/hostname"
ln -s /var/lib/rasa-identity/machine-id "$CORE/etc/machine-id"

echo "[hito3] Configuring sshd for /var/lib/ssh-host-keys..."
sed -i '/^#\?HostKey /d' "$CORE/etc/ssh/sshd_config"
cat >> "$CORE/etc/ssh/sshd_config" <<'EOF'
HostKey /var/lib/ssh-host-keys/ssh_host_rsa_key
HostKey /var/lib/ssh-host-keys/ssh_host_ecdsa_key
HostKey /var/lib/ssh-host-keys/ssh_host_ed25519_key
EOF

cp "$HOST_DIR/system/etc/sv/sshd/run" "$CORE/etc/sv/sshd/run"
chmod 0755 "$CORE/etc/sv/sshd/run"
ln -sfn /etc/sv/sshd "$CORE/etc/runit/runsvdir/default/sshd"

echo "[hito3] Sealing @core_commit-0001 as ro=true..."
btrfs property set -ts "$CORE" ro true

sync
umount "$POOL_MNT"
echo "[hito3] Setup completed."
