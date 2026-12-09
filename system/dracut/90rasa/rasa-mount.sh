#!/bin/sh
# 90rasa: Assembly of OverlayFS, @temp_active, @vol_current/@vol_prev, @home, tmpfs, and @state

# Act if rasa.commit is present in /proc/cmdline or RASA_DEFAULT_COMMIT is set in boot.env
RASA_COMMIT=""
RASA_RESTORE="0"
RASA_ROOT_SPEC=""

for arg in $(cat /proc/cmdline); do
    case "$arg" in
        rasa.commit=*)
            RASA_COMMIT="${arg#rasa.commit=}"
            ;;
        rasa.restore=*)
            RASA_RESTORE="${arg#rasa.restore=}"
            ;;
        root=*)
            RASA_ROOT_SPEC="${arg#root=}"
            ;;
    esac
done

validate_commit_id() {
    case "$1" in
        commit-[0-9][0-9][0-9][0-9]*)
            case "${1#commit-}" in
                *[!0-9]*|"") return 1 ;;
                *) return 0 ;;
            esac
            ;;
        *)
            return 1
            ;;
    esac
}

if [ -n "$RASA_COMMIT" ]; then
    validate_commit_id "$RASA_COMMIT" || die "90rasa: invalid rasa.commit '$RASA_COMMIT'"
fi

case "$RASA_RESTORE" in
    0|1) ;;
    *) die "90rasa: invalid rasa.restore '$RASA_RESTORE' (must be 0 or 1)" ;;
esac

if [ -z "$RASA_ROOT_SPEC" ]; then
    [ -z "$RASA_COMMIT" ] && return 0
    die "90rasa: missing root= parameter in /proc/cmdline"
fi

BTRFS_DEV=""
case "$RASA_ROOT_SPEC" in
    UUID=*)
        val="${RASA_ROOT_SPEC#UUID=}"
        [ -n "$val" ] || die "90rasa: empty root=UUID= parameter"
        BTRFS_DEV="/dev/disk/by-uuid/${val}"
        ;;
    PARTUUID=*)
        val="${RASA_ROOT_SPEC#PARTUUID=}"
        [ -n "$val" ] || die "90rasa: empty root=PARTUUID= parameter"
        BTRFS_DEV="/dev/disk/by-partuuid/${val}"
        ;;
    LABEL=*)
        val="${RASA_ROOT_SPEC#LABEL=}"
        [ -n "$val" ] || die "90rasa: empty root=LABEL= parameter"
        BTRFS_DEV="/dev/disk/by-label/${val}"
        ;;
    /dev/*)
        BTRFS_DEV="$RASA_ROOT_SPEC"
        ;;
    *)
        [ -z "$RASA_COMMIT" ] && return 0
        die "90rasa: unsupported root= parameter '$RASA_ROOT_SPEC'"
        ;;
esac

if [ ! -b "$BTRFS_DEV" ]; then
    warn "90rasa: waiting for device $BTRFS_DEV..."
    udevadm settle --timeout=15
fi
[ -b "$BTRFS_DEV" ] || die "90rasa: device $BTRFS_DEV does not exist"

BTRFS_OPTS="compress=zstd:3,noatime,space_cache=v2"
POOL="/run/rasa_pool"
mkdir -p "$POOL"
mount -t btrfs -o "${BTRFS_OPTS},subvolid=5" "$BTRFS_DEV" "$POOL" || die "90rasa: failed mounting subvolid=5"

# Parse boot.env safely (never source untrusted shell code)
BOOT_ENV="$POOL/@rasa_meta/boot.env"
if [ ! -f "$BOOT_ENV" ]; then
    if [ -z "$RASA_COMMIT" ]; then
        umount "$POOL" 2>/dev/null || true
        rmdir "$POOL" 2>/dev/null || true
        return 0
    fi
    die "90rasa: missing @rasa_meta/boot.env"
fi

read_boot_env_var() {
    grep -E "^${1}=" "$BOOT_ENV" 2>/dev/null \
        | tail -n1 \
        | sed -E "s/^${1}=[[:space:]]*[\"']?([^\"'#]*)[\"']?.*$/\1/; s/^[[:space:]]+//; s/[[:space:]]+$//"
}

RASA_USER=$(read_boot_env_var "RASA_USER")
RASA_LIMIT_TEMP=$(read_boot_env_var "RASA_LIMIT_TEMP")
RASA_LIMIT_VOL=$(read_boot_env_var "RASA_LIMIT_VOL")
RASA_DEFAULT_COMMIT=$(read_boot_env_var "RASA_DEFAULT_COMMIT")
RASA_BTRFS_OPTS=$(read_boot_env_var "RASA_BTRFS_OPTS")

if [ -n "$RASA_BTRFS_OPTS" ]; then
    case "$RASA_BTRFS_OPTS" in
        *[!a-zA-Z0-9_,:=.-]*)
            die "90rasa: invalid RASA_BTRFS_OPTS '$RASA_BTRFS_OPTS' in boot.env"
            ;;
    esac
    BTRFS_OPTS="$RASA_BTRFS_OPTS"
fi

case "$RASA_USER" in
    ""|*/*|*..*|*[[:space:]]*)
        die "90rasa: invalid RASA_USER '$RASA_USER' in boot.env"
        ;;
esac

if [ -n "$RASA_DEFAULT_COMMIT" ]; then
    validate_commit_id "$RASA_DEFAULT_COMMIT" || die "90rasa: invalid RASA_DEFAULT_COMMIT '$RASA_DEFAULT_COMMIT' in boot.env"
fi

if [ -z "$RASA_COMMIT" ]; then
    if [ -n "$RASA_DEFAULT_COMMIT" ]; then
        RASA_COMMIT="$RASA_DEFAULT_COMMIT"
    else
        die "90rasa: neither rasa.commit= nor RASA_DEFAULT_COMMIT is set"
    fi
fi

info "90rasa: starting assembly for $RASA_COMMIT (restore=$RASA_RESTORE)"

# Dracut's default rootfs handler may have already mounted $NEWROOT during pre-pivot;
# unmount it cleanly before assembling and mounting the Rasa OverlayFS root.
if findmnt -n "$NEWROOT" >/dev/null 2>&1; then
    umount "$NEWROOT" || die "90rasa: failed to unmount previous $NEWROOT"
fi

get_subvol_id() {
    btrfs inspect-internal rootid "$1"
}

# 1. Temporary layer (@temp_active)
if [ -d "$POOL/@temp_active" ]; then
    btrfs subvolume delete "$POOL/@temp_active" >/dev/null || die "90rasa: failed deleting @temp_active"
fi
btrfs subvolume create "$POOL/@temp_active" >/dev/null || die "90rasa: failed creating @temp_active"
mkdir -p "$POOL/@temp_active/upper" "$POOL/@temp_active/work" || die "90rasa: failed creating @temp_active upper/work directories"
TEMP_ID=$(get_subvol_id "$POOL/@temp_active")
if [ -n "$RASA_LIMIT_TEMP" ] && [ -n "$TEMP_ID" ]; then
    btrfs qgroup limit "$RASA_LIMIT_TEMP" "0/${TEMP_ID}" "$POOL" || warn "90rasa: could not apply qgroup limit to @temp_active (0/${TEMP_ID})"
fi

# 2. Volatile layer (@vol_current / @vol_prev)
if [ "$RASA_RESTORE" = "0" ]; then
    [ -d "$POOL/@vol_skeleton" ] || die "90rasa: missing @vol_skeleton"
    if [ -d "$POOL/@vol_current" ]; then
        if [ -d "$POOL/@vol_prev" ]; then
            btrfs property set -ts "$POOL/@vol_prev" ro false >/dev/null 2>&1 || true
            btrfs subvolume delete "$POOL/@vol_prev" >/dev/null || die "90rasa: failed deleting @vol_prev"
        fi
        mv "$POOL/@vol_current" "$POOL/@vol_prev" || die "90rasa: failed rotating @vol_current to @vol_prev"
        btrfs property set -ts "$POOL/@vol_prev" ro true >/dev/null || die "90rasa: failed sealing @vol_prev ro"
    fi
    if [ ! -d "$POOL/@vol_current" ]; then
        btrfs subvolume snapshot "$POOL/@vol_skeleton" "$POOL/@vol_current" >/dev/null || die "90rasa: failed creating @vol_current"
    fi
    VOL_ID=$(get_subvol_id "$POOL/@vol_current")
    if [ -n "$RASA_LIMIT_VOL" ] && [ -n "$VOL_ID" ]; then
        btrfs qgroup limit "$RASA_LIMIT_VOL" "0/${VOL_ID}" "$POOL" || warn "90rasa: could not apply qgroup limit to @vol_current (0/${VOL_ID})"
    fi
else
    if [ -d "$POOL/@vol_current" ]; then
        info "90rasa: RESTORE mode active, preserving @vol_current intact"
    else
        warn "90rasa: RESTORE mode active, but @vol_current missing; snapshotting @vol_skeleton"
        [ -d "$POOL/@vol_skeleton" ] || die "90rasa: missing @vol_skeleton"
        btrfs subvolume snapshot "$POOL/@vol_skeleton" "$POOL/@vol_current" >/dev/null || die "90rasa: failed creating @vol_current"
        VOL_ID=$(get_subvol_id "$POOL/@vol_current")
        if [ -n "$RASA_LIMIT_VOL" ] && [ -n "$VOL_ID" ]; then
            btrfs qgroup limit "$RASA_LIMIT_VOL" "0/${VOL_ID}" "$POOL" || warn "90rasa: could not apply qgroup limit to @vol_current (0/${VOL_ID})"
        fi
    fi
fi

# 3. Verify Core ro and mount OverlayFS on $NEWROOT (/sysroot)
CORE_SUBVOL="$POOL/@core_${RASA_COMMIT}"
[ -d "$CORE_SUBVOL" ] || die "90rasa: $CORE_SUBVOL does not exist"
CORE_RO=$(btrfs property get -ts "$CORE_SUBVOL" ro 2>/dev/null | cut -d= -f2)
[ "$CORE_RO" = "true" ] || die "90rasa: $CORE_SUBVOL is not sealed ro=true"

mount -t overlay overlay \
    -o "lowerdir=${CORE_SUBVOL},upperdir=${POOL}/@temp_active/upper,workdir=${POOL}/@temp_active/work,metacopy=off,redirect_dir=off,index=off" \
    "$NEWROOT" || die "90rasa: failed mounting OverlayFS on $NEWROOT"

MOUNTS_FILE="/run/rasa_mounts"
: > "$MOUNTS_FILE"

# 4. Mount @home
mkdir -p "$NEWROOT/home"
mount -t btrfs -o "${BTRFS_OPTS},subvol=@home" "$BTRFS_DEV" "$NEWROOT/home" || die "90rasa: failed mounting @home"
printf '%s\n' "/home" >> "$MOUNTS_FILE"

# 5. Volatile bind-mounts (Downloads and Scratch)
VOL_MNT="/run/rasa_vol"
mkdir -p "$VOL_MNT"
mount -t btrfs -o "${BTRFS_OPTS},subvol=@vol_current" "$BTRFS_DEV" "$VOL_MNT" || die "90rasa: failed mounting @vol_current"

USER_HOME="$NEWROOT/home/${RASA_USER}"
if [ -d "$USER_HOME" ]; then
    UGID=$(stat -c '%u:%g' "$USER_HOME")
    for vdir in Downloads Scratch; do
        mkdir -p "${VOL_MNT}/${vdir}" "${USER_HOME}/${vdir}" || die "90rasa: failed creating ${vdir} directory"
        mount --bind "${VOL_MNT}/${vdir}" "${USER_HOME}/${vdir}" || die "90rasa: failed bind-mount ${vdir}"
        chown "$UGID" "${USER_HOME}/${vdir}" || die "90rasa: failed chown on ${vdir}"
        chmod 0700 "${USER_HOME}/${vdir}" || die "90rasa: failed chmod on ${vdir}"
        printf '%s\n' "/home/${RASA_USER}/${vdir}" >> "$MOUNTS_FILE"
    done
else
    warn "90rasa: user home $USER_HOME does not exist, skipping Downloads/Scratch bind-mounts"
fi

# 6. Mount tmpfs on /tmp, /var/tmp, and /var/cache BEFORE bind-mounts inside /var/cache
mkdir -p "$NEWROOT/tmp" "$NEWROOT/var/tmp" "$NEWROOT/var/cache"
mount -t tmpfs -o "nosuid,nodev,mode=1777,size=512M" tmpfs "$NEWROOT/tmp" || die "90rasa: failed mounting tmpfs on /tmp"
printf '%s\n' "/tmp" >> "$MOUNTS_FILE"
mount -t tmpfs -o "nosuid,nodev,mode=1777,size=512M" tmpfs "$NEWROOT/var/tmp" || die "90rasa: failed mounting tmpfs on /var/tmp"
printf '%s\n' "/var/tmp" >> "$MOUNTS_FILE"
mount -t tmpfs -o "nosuid,nodev,mode=0755,size=512M" tmpfs "$NEWROOT/var/cache" || die "90rasa: failed mounting tmpfs on /var/cache"
printf '%s\n' "/var/cache" >> "$MOUNTS_FILE"

# 7. Mount @state and apply directory bind-mounts
STATE_MNT="/run/rasa_state"
mkdir -p "$STATE_MNT"
mount -t btrfs -o "${BTRFS_OPTS},subvol=@state" "$BTRFS_DEV" "$STATE_MNT" || die "90rasa: failed mounting @state"

bind_state_dir() {
    src="${STATE_MNT}/$1"
    dst="${NEWROOT}$2"
    mkdir -p "$src" "$dst"
    mount --bind "$src" "$dst" || die "90rasa: failed bind-mount $1 -> $2"
    printf '%s\n' "$2" >> "$MOUNTS_FILE"
}

bind_state_dir "iwd"           "/var/lib/iwd"
bind_state_dir "bluetooth"     "/var/lib/bluetooth"
bind_state_dir "alsa"          "/var/lib/alsa"
bind_state_dir "ssh-host-keys" "/var/lib/ssh-host-keys"
bind_state_dir "log"           "/var/log"
bind_state_dir "identity"      "/var/lib/rasa-identity"
bind_state_dir "xbps-cache"    "/var/cache/xbps"

# 8. Hide subvolid=5 and auxiliary mountpoints before switch_root
umount "$STATE_MNT" || die "90rasa: failed unmounting $STATE_MNT"
umount "$VOL_MNT" || die "90rasa: failed unmounting $VOL_MNT"
umount "$POOL" || die "90rasa: failed unmounting $POOL"
rmdir "$STATE_MNT" "$VOL_MNT" "$POOL" 2>/dev/null || true

info "90rasa: assembly completed for $RASA_COMMIT"
