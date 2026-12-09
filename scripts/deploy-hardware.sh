#!/usr/bin/env bash
# Clean deployment of Rasa OS on real hardware (Void + Runit + Btrfs squota + OverlayFS + Limine)
set -euo pipefail

usage() {
  cat <<EOF
Usage: $0 --disk /dev/nvme0n1 [options]
Options:
  --disk             Target disk (e.g., /dev/nvme0n1 or /dev/sda)
  --user             Primary human user (default: simon)
  --uid              Primary user UID (default: 1000)
  --gid              Primary user GID (default: 1000)
  --arch             Target architecture (default: $(uname -m))
  --repo             Void XBPS repository URL (default: https://repo-default.voidlinux.org/current)
  --hostname         Local machine hostname in @state/identity/hostname (default: rasa-lab)
  --luks             Encrypt the pool partition with LUKS2 before formatting Btrfs
  --luks-name        Device-mapper name for LUKS2 container (default: rasa_crypt)
  --luks-keyfile     Keyfile for non-interactive LUKS2 formatting and opening (--batch-mode)
  --limit-temp       Btrfs squota limit for @temp_active (default: 8G)
  --limit-vol        Btrfs squota limit for @vol_current (default: 8G)
  --authorized-keys  Path to SSH public keys file for primary user (enables sshd)
  --enable-sshd      Enable sshd even without --authorized-keys (not recommended without auth)
  --esp-size         FAT32 ESP partition size (default: 2G)
  -y, --yes          Skip interactive confirmation before wiping --disk
EOF
}

DISK=""
RASA_USER="simon"
RASA_UID="1000"
RASA_GID="1000"
ARCH="$(uname -m)"
RASA_HOST="rasa-lab"
USE_LUKS=0
LUKS_NAME="rasa_crypt"
LUKS_KEYFILE=""
LUKS_OPENED=0
LIMIT_TEMP="8G"
LIMIT_VOL="8G"
BTRFS_OPTS="compress=zstd:3,noatime,space_cache=v2"
AUTHORIZED_KEYS=""
ENABLE_SSHD=0
ESP_SIZE="2G"
ASSUME_YES=0
REPO="https://repo-default.voidlinux.org/current"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

POOL_MNT="/mnt/rasa_deploy_pool"
EFI_MNT="/mnt/rasa_deploy_efi"
CORE=""
COPIED_RESOLV=0

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  set +e
  if [[ "$COPIED_RESOLV" -eq 1 && -n "$CORE" ]]; then
    rm -f "$CORE/etc/resolv.conf"
  fi
  if [[ -n "$CORE" ]]; then
    if mountpoint -q "$CORE/sys"; then
      umount -R "$CORE/sys" || echo "WARNING: failed to unmount $CORE/sys" >&2
    fi
    if mountpoint -q "$CORE/proc"; then
      umount "$CORE/proc" || echo "WARNING: failed to unmount $CORE/proc" >&2
    fi
    if mountpoint -q "$CORE/dev"; then
      umount -R "$CORE/dev" || echo "WARNING: failed to unmount $CORE/dev" >&2
    fi
  fi
  if mountpoint -q "$EFI_MNT"; then
    umount "$EFI_MNT" || echo "WARNING: failed to unmount $EFI_MNT" >&2
  fi
  if mountpoint -q "$POOL_MNT"; then
    umount "$POOL_MNT" || umount -R "$POOL_MNT" || echo "WARNING: failed to unmount $POOL_MNT" >&2
  fi
  if [[ "$LUKS_OPENED" -eq 1 && -e "/dev/mapper/$LUKS_NAME" ]]; then
    cryptsetup close "$LUKS_NAME" || {
      echo "ERROR: failed to close /dev/mapper/$LUKS_NAME" >&2
      [[ "$rc" -eq 0 ]] && rc=1
    }
  fi
  exit "$rc"
}
trap cleanup EXIT INT TERM

while [[ $# -gt 0 ]]; do
  case "$1" in
    --disk) DISK="$2"; shift 2 ;;
    --user) RASA_USER="$2"; shift 2 ;;
    --uid) RASA_UID="$2"; shift 2 ;;
    --gid) RASA_GID="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --repo) REPO="$2"; shift 2 ;;
    --hostname) RASA_HOST="$2"; shift 2 ;;
    --luks) USE_LUKS=1; shift ;;
    --luks-name) LUKS_NAME="$2"; shift 2 ;;
    --luks-keyfile) LUKS_KEYFILE="$2"; USE_LUKS=1; shift 2 ;;
    --limit-temp) LIMIT_TEMP="$2"; shift 2 ;;
    --limit-vol) LIMIT_VOL="$2"; shift 2 ;;
    --authorized-keys) AUTHORIZED_KEYS="$2"; shift 2 ;;
    --enable-sshd) ENABLE_SSHD=1; shift ;;
    --esp-size) ESP_SIZE="$2"; shift 2 ;;
    -y|--yes) ASSUME_YES=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

[[ -n "$DISK" ]] || { usage; exit 1; }
[[ -b "$DISK" ]] || { echo "ERROR: $DISK is not a block device" >&2; exit 1; }
if [[ -z "$RASA_USER" || "$RASA_USER" == *"/"* || "$RASA_USER" == *".."* || "$RASA_USER" =~ [[:space:]] || ! "$RASA_USER" =~ ^[a-z_][a-z0-9_-]*$ ]]; then
  echo "ERROR: Invalid --user '$RASA_USER' (must be a valid POSIX username matching ^[a-z_][a-z0-9_-]*$)" >&2
  exit 1
fi
if [[ ! "$LUKS_NAME" =~ ^[a-zA-Z0-9_.-]+$ ]]; then
  echo "ERROR: Invalid --luks-name '$LUKS_NAME'" >&2
  exit 1
fi
if [[ "$USE_LUKS" -eq 1 && -e "/dev/mapper/$LUKS_NAME" ]]; then
  echo "ERROR: /dev/mapper/$LUKS_NAME already exists; choose a different --luks-name or close it first." >&2
  exit 1
fi
RASA_BIN="$ROOT_DIR/rasa/target/${ARCH}-unknown-linux-musl/release/rasa"
if [[ ! -f "$RASA_BIN" ]]; then
  echo "ERROR: Static musl rasa binary not found: $RASA_BIN" >&2
  echo "       Build it first (e.g., 'cd rasa && cargo build --release')." >&2
  exit 1
fi
if [[ -n "$LUKS_KEYFILE" && ! -f "$LUKS_KEYFILE" ]]; then
  echo "ERROR: LUKS keyfile not found: $LUKS_KEYFILE" >&2
  exit 1
fi
if [[ -n "$AUTHORIZED_KEYS" && ! -f "$AUTHORIZED_KEYS" ]]; then
  echo "ERROR: Authorized keys file not found: $AUTHORIZED_KEYS" >&2
  exit 1
fi

REQUIRED_CMDS=(sfdisk mkfs.vfat mkfs.btrfs btrfs xbps-install dracut)
if [[ "$USE_LUKS" -eq 1 ]]; then
  REQUIRED_CMDS+=(cryptsetup)
fi
for cmd in "${REQUIRED_CMDS[@]}"; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "ERROR: Required command not found in PATH: $cmd" >&2
    exit 1
  fi
done

if [[ ! -d /var/db/xbps/keys ]] || ! compgen -G "/var/db/xbps/keys/*" >/dev/null; then
  echo "ERROR: /var/db/xbps/keys is missing or empty. Run this script from a Void Linux host or Live USB." >&2
  exit 1
fi

if command -v lsblk >/dev/null 2>&1; then
  MOUNTED_PARTS=$(lsblk -nrpo NAME,MOUNTPOINT "$DISK" | awk '$2 != "" {print $1 " -> " $2}')
  if [[ -n "$MOUNTED_PARTS" ]]; then
    echo "ERROR: $DISK has mounted partitions; unmount them before continuing:" >&2
    echo "$MOUNTED_PARTS" >&2
    exit 1
  fi
elif command -v findmnt >/dev/null 2>&1; then
  MOUNTED_PARTS=$(findmnt -rn -o SOURCE,TARGET | awk -v d="$DISK" 'index($1, d) == 1 {print $1 " -> " $2}')
  if [[ -n "$MOUNTED_PARTS" ]]; then
    echo "ERROR: $DISK has mounted partitions; unmount them before continuing:" >&2
    echo "$MOUNTED_PARTS" >&2
    exit 1
  fi
fi

if [[ "$DISK" =~ (nvme|mmcblk|loop) ]]; then
  P1="${DISK}p1"
  P2="${DISK}p2"
else
  P1="${DISK}1"
  P2="${DISK}2"
fi

echo "=== WARNING: All contents on $DISK will be destroyed ==="
echo "  ESP:  $P1 ($ESP_SIZE FAT32)"
echo "  Pool: $P2 (LUKS2=$USE_LUKS -> Btrfs -O squota)"
echo "  User: $RASA_USER (${RASA_UID}:${RASA_GID}) | Arch: $ARCH | Hostname: $RASA_HOST"

if [[ "$ASSUME_YES" -ne 1 ]]; then
  if [[ -t 0 ]]; then
    read -r -p "Type 'yes' to wipe $DISK and continue: " CONFIRM
    if [[ "$CONFIRM" != "yes" ]]; then
      echo "Aborted." >&2
      exit 1
    fi
  else
    echo "ERROR: Refusing to wipe $DISK in non-interactive mode without --yes/-y." >&2
    exit 1
  fi
fi

wipefs -af "$DISK"
sfdisk "$DISK" <<EOF
label: gpt
size=$ESP_SIZE, type=uefi, name="RASA_ESP"
type=linux, name="RASA_POOL"
EOF
udevadm settle --timeout=10

mkfs.vfat -F32 -n RASA_ESP "$P1"

LUKS_UUID=""
POOL_DEV="$P2"
if [[ "$USE_LUKS" -eq 1 ]]; then
  if [[ -e "/dev/mapper/$LUKS_NAME" ]]; then
    echo "ERROR: /dev/mapper/$LUKS_NAME already exists before cryptsetup open" >&2
    exit 1
  fi
  if [[ -n "$LUKS_KEYFILE" ]]; then
    cryptsetup luksFormat --type luks2 --batch-mode "$P2" "$LUKS_KEYFILE"
    LUKS_UUID=$(blkid -s UUID -o value "$P2")
    cryptsetup open --key-file "$LUKS_KEYFILE" "$P2" "$LUKS_NAME"
  else
    cryptsetup luksFormat --type luks2 "$P2"
    LUKS_UUID=$(blkid -s UUID -o value "$P2")
    cryptsetup open "$P2" "$LUKS_NAME"
  fi
  LUKS_OPENED=1
  POOL_DEV="/dev/mapper/$LUKS_NAME"
fi

mkfs.btrfs -f -O squota -L rasa_pool "$POOL_DEV"
BTRFS_UUID=$(blkid -s UUID -o value "$POOL_DEV")

mkdir -p "$POOL_MNT" "$EFI_MNT"
mount -o "${BTRFS_OPTS},subvolid=5" "$POOL_DEV" "$POOL_MNT"

btrfs subvolume create "$POOL_MNT/@core_commit-0001"
btrfs subvolume create "$POOL_MNT/@temp_active"
mkdir -p "$POOL_MNT/@temp_active/upper" "$POOL_MNT/@temp_active/work"
btrfs subvolume create "$POOL_MNT/@home"
btrfs subvolume create "$POOL_MNT/@state"
mkdir -p "$POOL_MNT/@state"/{iwd,bluetooth,alsa,ssh-host-keys,log,identity,xbps-cache}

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
RASA_LIMIT_TEMP="$LIMIT_TEMP"
RASA_LIMIT_VOL="$LIMIT_VOL"
RASA_DEFAULT_COMMIT="commit-0001"
RASA_BTRFS_OPTS="$BTRFS_OPTS"
EOF

CORE="$POOL_MNT/@core_commit-0001"
mkdir -p "$CORE/var/db/xbps/keys"
cp -a /var/db/xbps/keys/* "$CORE/var/db/xbps/keys/"

PKGS=$(grep -Ev '^\s*(#|$)' "$ROOT_DIR/system/rasa-spec/packages/base.list" | tr '\n' ' ')
XBPS_ARCH="$ARCH" xbps-install -Sy -R "$REPO" -r "$CORE" $PKGS

cp -a "$ROOT_DIR/system/etc/." "$CORE/etc/"
cp -a "$ROOT_DIR/system/rasa-spec/overlay/etc/." "$CORE/etc/"
mkdir -p "$CORE/usr/lib/dracut/modules.d/90rasa" "$CORE/usr/local/bin"
cp -a "$ROOT_DIR/system/dracut/90rasa/." "$CORE/usr/lib/dracut/modules.d/90rasa/"
chmod +x "$CORE/usr/lib/dracut/modules.d/90rasa/"*.sh
cp "$RASA_BIN" "$CORE/usr/local/bin/rasa"
chmod 0755 "$CORE/usr/local/bin/rasa"

mkdir -p \
  "$CORE/var/lib/iwd" \
  "$CORE/var/lib/bluetooth" \
  "$CORE/var/lib/alsa" \
  "$CORE/var/lib/ssh-host-keys" \
  "$CORE/var/lib/rasa-identity" \
  "$CORE/var/log" \
  "$CORE/var/cache/xbps" \
  "$CORE/home"

rm -f "$CORE/etc/hostname" "$CORE/etc/machine-id"
ln -s /var/lib/rasa-identity/hostname "$CORE/etc/hostname"
ln -s /var/lib/rasa-identity/machine-id "$CORE/etc/machine-id"
echo "$RASA_HOST" > "$POOL_MNT/@state/identity/hostname"
cat /proc/sys/kernel/random/uuid | tr -d '-' > "$POOL_MNT/@state/identity/machine-id"

cat > "$CORE/etc/fstab" <<'FSTAB'
# Managed by 90rasa initramfs
FSTAB

SSHD_ACTION="skip"
if [[ -n "$AUTHORIZED_KEYS" ]]; then
  SSHD_ACTION="enable"
elif [[ "$ENABLE_SSHD" -eq 1 ]]; then
  echo "WARNING: Enabling sshd without --authorized-keys; ensure passwords or keys are configured before network exposure." >&2
  SSHD_ACTION="enable"
else
  echo "NOTE: sshd not enabled (no --authorized-keys or --enable-sshd provided)."
fi

# Seed @rasa_meta/rasa-spec so `rasa rebase` works from day one (NEVER /etc/shadow)
SPEC_DST="$POOL_MNT/@rasa_meta/rasa-spec"
mkdir -p "$SPEC_DST/packages" "$SPEC_DST/overlay/etc/ssh" "$SPEC_DST/overlay/usr/lib/dracut/modules.d/90rasa" "$SPEC_DST/overlay/usr/local/bin"
cp -a "$ROOT_DIR/system/rasa-spec/." "$SPEC_DST/"
cat > "$SPEC_DST/sysusers.conf" <<EOF
# Fixed UID/GIDs for human user and daemons touching @state
g wheel 998
g ${RASA_USER} ${RASA_GID}
u ${RASA_USER} ${RASA_UID}:${RASA_GID} "Rasa User" /home/${RASA_USER} /bin/bash wheel
u dbus 22:22 "D-Bus" / /sbin/nologin
u _chrony 110:110 "Chrony" /var/lib/chrony /sbin/nologin
u bluetooth 111:111 "Bluetooth" / /sbin/nologin
EOF
{
  echo "dhcpcd"
  if [[ "$SSHD_ACTION" == "enable" ]]; then
    echo "sshd"
  fi
} > "$SPEC_DST/services.list"
cp -a "$ROOT_DIR/system/etc/." "$SPEC_DST/overlay/etc/"
cp -a "$ROOT_DIR/system/rasa-spec/overlay/etc/." "$SPEC_DST/overlay/etc/"
rm -f "$SPEC_DST/overlay/etc/hostname" "$SPEC_DST/overlay/etc/machine-id"
ln -s /var/lib/rasa-identity/hostname "$SPEC_DST/overlay/etc/hostname"
ln -s /var/lib/rasa-identity/machine-id "$SPEC_DST/overlay/etc/machine-id"
cat > "$SPEC_DST/overlay/etc/fstab" <<'FSTAB'
# Managed by 90rasa initramfs
FSTAB
cp -a "$ROOT_DIR/system/dracut/90rasa/." "$SPEC_DST/overlay/usr/lib/dracut/modules.d/90rasa/"
cp "$CORE/usr/local/bin/rasa" "$SPEC_DST/overlay/usr/local/bin/rasa"

mount --rbind /dev "$CORE/dev" && mount --make-rslave "$CORE/dev"
mount -t proc proc "$CORE/proc"
mount --rbind /sys "$CORE/sys" && mount --make-rslave "$CORE/sys"
cp /etc/resolv.conf "$CORE/etc/resolv.conf"
COPIED_RESOLV=1

chroot "$CORE" /bin/bash -euo pipefail <<EOF
xbps-reconfigure -fa
groupadd -g "${RASA_GID}" "$RASA_USER"
useradd -m -u "${RASA_UID}" -g "${RASA_GID}" -G wheel -s /bin/bash "$RASA_USER"
echo "Set passwords for root and $RASA_USER manually or after first boot."
ln -sf /etc/sv/dhcpcd /etc/runit/runsvdir/default/dhcpcd
if [[ "$SSHD_ACTION" == "enable" ]]; then
  ln -sf /etc/sv/sshd /etc/runit/runsvdir/default/sshd
fi
KVER=\$(ls -1 /usr/lib/modules | sort -V | tail -n1)
dracut --force --no-hostonly --kver "\$KVER" "/boot/initramfs-\${KVER}.img"
EOF

rm -f "$CORE/etc/resolv.conf"
COPIED_RESOLV=0

mkdir -p "$POOL_MNT/@home/$RASA_USER"
shopt -s dotglob nullglob
home_files=("$CORE/home/$RASA_USER"/*)
if [[ ${#home_files[@]} -gt 0 ]]; then
  cp -a "${home_files[@]}" "$POOL_MNT/@home/$RASA_USER/"
fi
shopt -u dotglob nullglob
if [[ -n "$AUTHORIZED_KEYS" ]]; then
  mkdir -p "$POOL_MNT/@home/$RASA_USER/.ssh"
  cp "$AUTHORIZED_KEYS" "$POOL_MNT/@home/$RASA_USER/.ssh/authorized_keys"
  chmod 0700 "$POOL_MNT/@home/$RASA_USER/.ssh"
  chmod 0600 "$POOL_MNT/@home/$RASA_USER/.ssh/authorized_keys"
fi
chown -R "${RASA_UID}:${RASA_GID}" "$POOL_MNT/@home/$RASA_USER"
chmod 0700 "$POOL_MNT/@home/$RASA_USER"
rm -rf "$CORE/home/"*
umount -R "$CORE/dev" "$CORE/sys"
umount "$CORE/proc"

mount "$P1" "$EFI_MNT"
mkdir -p "$EFI_MNT/EFI/BOOT" "$EFI_MNT/limine" "$EFI_MNT/rasa/commit-0001"
EFI_BOOT_BIN="BOOTX64.EFI"
[[ "$ARCH" == "aarch64" ]] && EFI_BOOT_BIN="BOOTAA64.EFI"
cp "$CORE/usr/share/limine/${EFI_BOOT_BIN}" "$EFI_MNT/EFI/BOOT/${EFI_BOOT_BIN}"
KVER=$(ls -1 "$CORE/usr/lib/modules" | sort -V | tail -n1)
cp "$CORE/boot/vmlinuz-${KVER}" "$EFI_MNT/rasa/commit-0001/vmlinuz"
cp "$CORE/boot/initramfs-${KVER}.img" "$EFI_MNT/rasa/commit-0001/initramfs"

LUKS_ARG=""
[[ -n "$LUKS_UUID" ]] && LUKS_ARG="rd.luks.uuid=$LUKS_UUID "
cat > "$EFI_MNT/limine/limine.conf" <<EOF
timeout: 3
default_entry: 1

/Rasa Linux (commit-0001 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: ${LUKS_ARG}root=UUID=${BTRFS_UUID} rasa.commit=commit-0001 rasa.restore=0

/Rasa Linux (commit-0001 - RESTORE Volatile)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: ${LUKS_ARG}root=UUID=${BTRFS_UUID} rasa.commit=commit-0001 rasa.restore=1
EOF

btrfs property set -ts "$CORE" ro true

CREATED_AT=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
cat > "$POOL_MNT/@rasa_meta/manifests/commit-0001.json" <<EOF
{
  "id": "commit-0001",
  "parent_id": null,
  "kernel_version": "${KVER}",
  "created_at": "${CREATED_AT}",
  "message": "Initial hardware deployment",
  "is_full": true,
  "pinned": false,
  "btrfs_uuid": "${BTRFS_UUID}"
}
EOF

sync
umount "$EFI_MNT"
umount "$POOL_MNT"
echo "[deploy] Deployment to $DISK completed (BTRFS_UUID=$BTRFS_UUID)."
