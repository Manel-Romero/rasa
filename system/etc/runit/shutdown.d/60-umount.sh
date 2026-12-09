#!/bin/sh
# 60-umount.sh: Clean unmount of @state, @vol_current, and /home bind-mounts
# without forcing remount,ro on / overlay (avoids "target is busy").

msg "Unmounting Rasa state and volatile bind-mounts..."

safe_umount() {
    mp="$1"
    if ! mountpoint -q "$mp" 2>/dev/null; then
        return 0
    fi
    if ! umount "$mp" 2>/dev/null; then
        msg "WARNING: normal umount failed for $mp, falling back to lazy umount"
        if ! umount -l "$mp" 2>/dev/null; then
            msg "ERROR: failed to unmount $mp"
            return 1
        fi
    fi
    return 0
}

MOUNTS_FILE="/run/rasa_mounts"
if [ -r "$MOUNTS_FILE" ]; then
    sed '1!G;h;$!d' "$MOUNTS_FILE" | while IFS= read -r mp; do
        [ -n "$mp" ] && { safe_umount "$mp" || true; }
    done
else
    # Minimal safe fallback if /run/rasa_mounts is missing
    safe_umount /var/cache/xbps || true
    for mp in /var/lib/rasa-identity /var/log /var/lib/ssh-host-keys /var/lib/alsa /var/lib/bluetooth /var/lib/iwd; do
        safe_umount "$mp" || true
    done
    for mp in /home/*/Downloads /home/*/Scratch; do
        [ -e "$mp" ] && { safe_umount "$mp" || true; }
    done
    for mp in /var/cache /var/tmp /tmp /home; do
        safe_umount "$mp" || true
    done
fi

sync
