#!/usr/bin/env bash
set -euo pipefail

DISK="${DISK:-/dev/vda}"
POOL_MNT="${POOL_MNT:-/mnt/pool}"
EFI_MNT="${EFI_MNT:-/mnt/efi}"
HOST_DIR="${HOST_DIR:-/tmp/host}"

if [[ "$DISK" =~ (nvme|mmcblk|loop) ]]; then
  P1="${DISK}p1"
  P2="${DISK}p2"
else
  P1="${DISK}1"
  P2="${DISK}2"
fi

CORE=""
cleanup() {
  set +e
  if [[ -n "$CORE" ]]; then
    mountpoint -q "$CORE/dev" && umount -R "$CORE/dev"
    mountpoint -q "$CORE/sys" && umount -R "$CORE/sys"
    mountpoint -q "$CORE/proc" && umount "$CORE/proc"
  fi
  mountpoint -q "$EFI_MNT" && umount "$EFI_MNT"
  mountpoint -q "$POOL_MNT" && umount "$POOL_MNT"
}
trap cleanup EXIT INT TERM

mkdir -p "$POOL_MNT" "$EFI_MNT"
mount -o compress=zstd:3,noatime,space_cache=v2,subvolid=5 "$P2" "$POOL_MNT"

CORE="$POOL_MNT/@core_commit-0001"
btrfs property set -ts "$CORE" ro false 2>/dev/null || true

echo "[hito2] Installing 90-rasa.conf and dracut module 90rasa..."
mkdir -p "$CORE/etc/dracut.conf.d" "$CORE/usr/lib/dracut/modules.d/90rasa"
cp "$HOST_DIR/system/etc/dracut.conf.d/90-rasa.conf" "$CORE/etc/dracut.conf.d/90-rasa.conf"
cp "$HOST_DIR/system/dracut/90rasa/module-setup.sh" "$CORE/usr/lib/dracut/modules.d/90rasa/module-setup.sh"
cp "$HOST_DIR/system/dracut/90rasa/rasa-mount.sh" "$CORE/usr/lib/dracut/modules.d/90rasa/rasa-mount.sh"
chmod +x "$CORE/usr/lib/dracut/modules.d/90rasa/module-setup.sh" "$CORE/usr/lib/dracut/modules.d/90rasa/rasa-mount.sh"

# Ensure /etc/resolv.conf does not block anything and mountpoints exist in @core
mkdir -p \
  "$CORE/var/lib/iwd" \
  "$CORE/var/lib/bluetooth" \
  "$CORE/var/lib/alsa" \
  "$CORE/var/lib/ssh-host-keys" \
  "$CORE/var/lib/rasa-identity" \
  "$CORE/var/log" \
  "$CORE/var/cache/xbps" \
  "$CORE/home"

echo "[hito2] Regenerating initramfs with dracut --no-hostonly..."
mount --rbind /dev "$CORE/dev"
mount --make-rslave "$CORE/dev"
mount -t proc proc "$CORE/proc"
mount --rbind /sys "$CORE/sys"
mount --make-rslave "$CORE/sys"

KVER=$(ls -1 "$CORE/usr/lib/modules" | sort -V | tail -n1)
chroot "$CORE" dracut --force --no-hostonly --kver "$KVER" "/boot/initramfs-${KVER}.img"

umount -R "$CORE/dev" "$CORE/sys"
umount "$CORE/proc"

echo "[hito2] Copying kernel and initramfs to ESP and updating limine.conf..."
mount "$P1" "$EFI_MNT"
mkdir -p "$EFI_MNT/rasa/commit-0001" "$EFI_MNT/limine"
cp "$CORE/boot/vmlinuz-${KVER}" "$EFI_MNT/rasa/commit-0001/vmlinuz"
cp "$CORE/boot/initramfs-${KVER}.img" "$EFI_MNT/rasa/commit-0001/initramfs"

BTRFS_UUID=$(blkid -s UUID -o value "$P2")
cat > "$EFI_MNT/limine/limine.conf" <<EOF
timeout: 3
default_entry: 1

/Rasa Linux (commit-0001 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: root=UUID=${BTRFS_UUID} rasa.commit=commit-0001 rasa.restore=0 console=ttyS0,115200

/Rasa Linux (commit-0001 - RESTORE Volatiles)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: root=UUID=${BTRFS_UUID} rasa.commit=commit-0001 rasa.restore=1 console=ttyS0,115200
EOF

echo "[hito2] Sealing @core_commit-0001 as ro=true..."
btrfs property set -ts "$CORE" ro true

sync
umount "$EFI_MNT"
umount "$POOL_MNT"
echo "[hito2] Setup completed."
