#!/bin/bash

check() {
    require_binaries btrfs || return 1
    return 0
}

depends() {
    echo "btrfs crypt dm"
    return 0
}

installkernel() {
    hostonly='' instmods overlay
}

install() {
    inst_multiple btrfs blkid findmnt mkdir mount umount rm rmdir mv cp chown chmod stat grep sed cut udevadm
    inst_hook pre-pivot 90 "$moddir/rasa-mount.sh"
}
