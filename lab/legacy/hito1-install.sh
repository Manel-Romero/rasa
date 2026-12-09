#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
EFI_MNT="${EFI_MNT:-/mnt/efi}"
REPO="${REPO:-https://repo-de.voidlinux.org/current}"
RASA_USER="${RASA_USER:-simon}"
RASA_UID="${RASA_UID:-1000}"
RASA_GID="${RASA_GID:-1000}"
ARCH="${ARCH:-$(uname -m)}"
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

CORE=""
COPIED_RESOLV=0

cleanup() {
  set +e
  if [[ "$COPIED_RESOLV" -eq 1 && -n "$CORE" ]]; then
    rm -f "$CORE/etc/resolv.conf"
  fi
  if [[ -n "$CORE" ]]; then
    mountpoint -q "$CORE/dev" && umount -R "$CORE/dev"
    mountpoint -q "$CORE/sys" && umount -R "$CORE/sys"
    mountpoint -q "$CORE/proc" && umount "$CORE/proc"
  fi
  mountpoint -q "$EFI_MNT" && umount "$EFI_MNT"
  mountpoint -q "$POOL_MNT" && umount "$POOL_MNT"
}
trap cleanup EXIT INT TERM

echo "[hito1] Waiting for IPv4 network..."
NET_IFACE=""
for _ in $(seq 1 30); do
  NET_IFACE=$(ip -o -4 addr show scope global | awk '{print $2; exit}')
  if [[ -n "$NET_IFACE" ]]; then
    break
  fi
  sleep 1
done
[[ -n "$NET_IFACE" ]] || { echo "ERROR: no non-loopback interface has an IPv4 address"; exit 1; }
echo "[hito1] Network ready on $NET_IFACE"

echo "[hito1] Partitioning $DISK as GPT (p1=2G ESP, p2=rest Btrfs)..."
wipefs -af "$DISK"
sfdisk "$DISK" <<'EOF'
label: gpt
size=2G, type=uefi, name="RASA_ESP"
type=linux, name="RASA_POOL"
EOF
udevadm settle --timeout=10

echo "[hito1] Formatting ESP (FAT32) and Pool (Btrfs -O squota)..."
mkfs.vfat -F32 -n RASA_ESP "$P1"
mkfs.btrfs -f -O squota -L rasa_pool "$P2"

mkdir -p "$POOL_MNT" "$EFI_MNT"
mount -o compress=zstd:3,noatime,space_cache=v2,subvolid=5 "$P2" "$POOL_MNT"

echo "[hito1] Creating flat subvolumes under subvolid=5..."
btrfs subvolume create "$POOL_MNT/@core_commit-0001"
btrfs subvolume create "$POOL_MNT/@temp_active"
mkdir -p "$POOL_MNT/@temp_active/upper" "$POOL_MNT/@temp_active/work"

btrfs subvolume create "$POOL_MNT/@home"
btrfs subvolume create "$POOL_MNT/@state"
mkdir -p \
  "$POOL_MNT/@state/iwd" \
  "$POOL_MNT/@state/bluetooth" \
  "$POOL_MNT/@state/alsa" \
  "$POOL_MNT/@state/ssh-host-keys" \
  "$POOL_MNT/@state/log" \
  "$POOL_MNT/@state/identity" \
  "$POOL_MNT/@state/xbps-cache"

btrfs subvolume create "$POOL_MNT/@vol_skeleton"
mkdir -p "$POOL_MNT/@vol_skeleton/Downloads" "$POOL_MNT/@vol_skeleton/Scratch"
chown -R "${RASA_UID}:${RASA_GID}" "$POOL_MNT/@vol_skeleton/Downloads" "$POOL_MNT/@vol_skeleton/Scratch"
chmod 0700 "$POOL_MNT/@vol_skeleton/Downloads" "$POOL_MNT/@vol_skeleton/Scratch"
btrfs property set -ts "$POOL_MNT/@vol_skeleton" ro true
btrfs subvolume snapshot "$POOL_MNT/@vol_skeleton" "$POOL_MNT/@vol_current"

btrfs subvolume create "$POOL_MNT/@rasa_meta"
mkdir -p "$POOL_MNT/@rasa_meta/manifests" "$POOL_MNT/@rasa_meta/rasa-spec"
cat > "$POOL_MNT/@rasa_meta/boot.env" <<EOF
RASA_USER="$RASA_USER"
RASA_LIMIT_TEMP="4G"
RASA_LIMIT_VOL="4G"
RASA_DEFAULT_COMMIT="commit-0001"
EOF

CORE="$POOL_MNT/@core_commit-0001"
mkdir -p "$CORE/var/db/xbps/keys"
cp -a /var/db/xbps/keys/* "$CORE/var/db/xbps/keys/"

echo "[hito1] Installing base Void into @core_commit-0001..."
mkdir -p /tmp/host/lab/xbps-cache
XBPS_ARCH="$ARCH" xbps-install -Sy -R "$REPO" -c /tmp/host/lab/xbps-cache -r "$CORE" \
  base-system btrfs-progs dracut limine openssh

echo "[hito1] Configuring user, services, and fstab in chroot..."
mkdir -p "$CORE/dev" "$CORE/proc" "$CORE/sys" "$CORE/run"
mount --rbind /dev "$CORE/dev"
mount --make-rslave "$CORE/dev"
mount -t proc proc "$CORE/proc"
mount --rbind /sys "$CORE/sys"
mount --make-rslave "$CORE/sys"
cp /etc/resolv.conf "$CORE/etc/resolv.conf"
COPIED_RESOLV=1

chroot "$CORE" /bin/bash -euo pipefail <<EOF
xbps-reconfigure -fa

groupadd -g "${RASA_GID}" "${RASA_USER}"
useradd -m -u "${RASA_UID}" -g "${RASA_GID}" -G wheel -s /bin/bash "${RASA_USER}"
echo "root:rasa" | chpasswd -c SHA512
echo "${RASA_USER}:rasa" | chpasswd -c SHA512

# Enable serial console ttyS0 and dhcpcd
ln -sf /etc/sv/agetty-ttyS0 /etc/runit/runsvdir/default/agetty-ttyS0
ln -sf /etc/sv/dhcpcd /etc/runit/runsvdir/default/dhcpcd

# Minimal /etc/fstab (tmpfs mounts are handled by 90rasa in initramfs)
cat > /etc/fstab <<'FSTAB'
# Managed by 90rasa initramfs
FSTAB
EOF

rm -f "$CORE/etc/resolv.conf"
COPIED_RESOLV=0

# Move /home/$RASA_USER to @home subvolume and leave /home empty in @core
mkdir -p "$POOL_MNT/@home/$RASA_USER"
shopt -s dotglob nullglob
home_files=("$CORE/home/$RASA_USER"/*)
if [[ ${#home_files[@]} -gt 0 ]]; then
  cp -a "${home_files[@]}" "$POOL_MNT/@home/$RASA_USER/"
fi
shopt -u dotglob nullglob
chown -R "${RASA_UID}:${RASA_GID}" "$POOL_MNT/@home/$RASA_USER"
chmod 0700 "$POOL_MNT/@home/$RASA_USER"
rm -rf "$CORE/home/"*

# Initialize local identity in @state/identity
echo "$RASA_HOST" > "$POOL_MNT/@state/identity/hostname"
dbus-uuidgen > "$POOL_MNT/@state/identity/machine-id" 2>/dev/null || cat /proc/sys/kernel/random/uuid | tr -d '-' > "$POOL_MNT/@state/identity/machine-id"

# Unmount chroot binds
umount -R "$CORE/dev" "$CORE/sys"
umount "$CORE/proc"

echo "[hito1] Installing Limine on ESP..."
mount "$P1" "$EFI_MNT"
mkdir -p "$EFI_MNT/EFI/BOOT" "$EFI_MNT/limine" "$EFI_MNT/rasa/commit-0001"
EFI_BOOT_BIN="BOOTX64.EFI"
[[ "$ARCH" == "aarch64" ]] && EFI_BOOT_BIN="BOOTAA64.EFI"
cp "$CORE/usr/share/limine/${EFI_BOOT_BIN}" "$EFI_MNT/EFI/BOOT/${EFI_BOOT_BIN}"

VMLINUZ=$(ls -1 "$CORE/boot/vmlinuz-"* | sort -V | tail -n1)
INITRAMFS=$(ls -1 "$CORE/boot/initramfs-"* | sort -V | tail -n1)
cp "$VMLINUZ" "$EFI_MNT/rasa/commit-0001/vmlinuz"
cp "$INITRAMFS" "$EFI_MNT/rasa/commit-0001/initramfs"

BTRFS_UUID=$(blkid -s UUID -o value "$P2")
cat > "$EFI_MNT/limine/limine.conf" <<EOF
timeout: 3
default_entry: 1

/Rasa Linux (Hito 1 - Direct @core_commit-0001)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: root=UUID=${BTRFS_UUID} rootflags=subvol=@core_commit-0001,compress=zstd:3 rw console=ttyS0,115200
EOF

sync
umount "$EFI_MNT"
umount "$POOL_MNT"
echo "[hito1] Installation completed. BTRFS_UUID=${BTRFS_UUID}"
