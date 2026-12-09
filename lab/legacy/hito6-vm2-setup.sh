#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
EFI_MNT="${EFI_MNT:-/mnt/efi}"
HOST_DIR="${HOST_DIR:-/tmp/host}"
REPO="${REPO:-https://repo-de.voidlinux.org/current}"
RASA_USER="${RASA_USER:-simon}"
RASA_UID="${RASA_UID:-1000}"
RASA_GID="${RASA_GID:-1000}"
ARCH="${ARCH:-$(uname -m)}"
COMMIT_ID="${COMMIT_ID:-commit-0008}"
if [[ -n "${RASA_HOSTNAME:-}" ]]; then
  RASA_HOST="$RASA_HOSTNAME"
elif [[ -n "$(printenv HOSTNAME 2>/dev/null || true)" ]]; then
  RASA_HOST="$(printenv HOSTNAME)"
else
  RASA_HOST="rasa-lab"
fi

if [[ "$DISK" =~ (nvme|mmcblk|loop) ]]; then
  P1="${DISK}p1"
  P2="${DISK}p2"
else
  P1="${DISK}1"
  P2="${DISK}2"
fi

cleanup() {
  set +e
  mountpoint -q "$EFI_MNT" && umount "$EFI_MNT"
  mountpoint -q "$POOL_MNT" && umount "$POOL_MNT"
  mountpoint -q "$HOST_DIR" && umount "$HOST_DIR"
}
trap cleanup EXIT INT TERM

echo "[vm2] Waiting for IPv4 network..."
NET_IFACE=""
for _ in $(seq 1 20); do
  NET_IFACE=$(ip -o -4 addr show scope global | awk '{print $2; exit}')
  [[ -n "$NET_IFACE" ]] && break
  sleep 1
done
[[ -n "$NET_IFACE" ]] || { echo "ERROR: no non-loopback interface has an IPv4 address"; exit 1; }
echo "[vm2] Network ready on $NET_IFACE"

echo "[vm2] Partitioning $DISK..."
wipefs -af "$DISK"
sfdisk "$DISK" <<'EOF'
label: gpt
size=2G, type=uefi, name="RASA_ESP"
type=linux, name="RASA_POOL"
EOF
udevadm settle --timeout=10

mkfs.vfat -F32 -n RASA_ESP "$P1"
mkfs.btrfs -f -O squota -L rasa_pool "$P2"
VM2_UUID=$(blkid -s UUID -o value "$P2")
echo "[vm2] New BTRFS_UUID=$VM2_UUID"

mkdir -p "$POOL_MNT" "$EFI_MNT" "$HOST_DIR"
mount -t 9p -o trans=virtio rasa_host "$HOST_DIR"
mount -o compress=zstd:3,noatime,space_cache=v2,subvolid=5 "$P2" "$POOL_MNT"

btrfs subvolume create "$POOL_MNT/@home"
mkdir -p "$POOL_MNT/@home/$RASA_USER"
chown "${RASA_UID}:${RASA_GID}" "$POOL_MNT/@home/$RASA_USER"
chmod 0700 "$POOL_MNT/@home/$RASA_USER"

btrfs subvolume create "$POOL_MNT/@state"
mkdir -p "$POOL_MNT/@state"/{iwd,bluetooth,alsa,ssh-host-keys,log,identity,xbps-cache}
echo "$RASA_HOST" > "$POOL_MNT/@state/identity/hostname"
cat /proc/sys/kernel/random/uuid | tr -d '-' > "$POOL_MNT/@state/identity/machine-id"

btrfs subvolume create "$POOL_MNT/@vol_skeleton"
mkdir -p "$POOL_MNT/@vol_skeleton"/{Downloads,Scratch}
chown -R "${RASA_UID}:${RASA_GID}" "$POOL_MNT/@vol_skeleton"/{Downloads,Scratch}
chmod 0700 "$POOL_MNT/@vol_skeleton"/{Downloads,Scratch}
btrfs property set -ts "$POOL_MNT/@vol_skeleton" ro true
btrfs subvolume snapshot "$POOL_MNT/@vol_skeleton" "$POOL_MNT/@vol_current"

btrfs subvolume create "$POOL_MNT/@rasa_meta"
mkdir -p "$POOL_MNT/@rasa_meta"/{manifests,rasa-spec}
cat > "$POOL_MNT/@rasa_meta/boot.env" <<EOF
RASA_USER="$RASA_USER"
RASA_LIMIT_TEMP="4G"
RASA_LIMIT_VOL="4G"
RASA_DEFAULT_COMMIT="$COMMIT_ID"
EOF

umount "$POOL_MNT"

echo "[vm2] Installing age and rclone in live ISO..."
XBPS_ARCH="$ARCH" xbps-install -Syu -R "$REPO" xbps
XBPS_ARCH="$ARCH" xbps-install -Sy -R "$REPO" age rclone zstd

RASA="$HOST_DIR/rasa/target/${ARCH}-unknown-linux-musl/release/rasa"
PUBKEY=$(age-keygen -y "$HOST_DIR/lab/age.key")
"$RASA" remote-init "$HOST_DIR/lab/remote" "$PUBKEY" "$HOST_DIR/lab/age.key"
"$RASA" pull "$COMMIT_ID"

mount -o subvolid=5 "$P2" "$POOL_MNT"
mount "$P1" "$EFI_MNT"
EFI_BOOT_BIN="BOOTX64.EFI"
[[ "$ARCH" == "aarch64" ]] && EFI_BOOT_BIN="BOOTAA64.EFI"
test -f "$EFI_MNT/EFI/BOOT/${EFI_BOOT_BIN}" || { echo "Missing ${EFI_BOOT_BIN} after rasa pull"; exit 1; }
cat "$EFI_MNT/limine/limine.conf"

sync
umount "$EFI_MNT"
umount "$POOL_MNT"
umount "$HOST_DIR" || true
echo "[vm2] Pull and installation completed."
