#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LAB_DIR="$ROOT_DIR/lab"
DISK="$LAB_DIR/disks/rasa-lab.qcow2"
OVMF_VARS_SRC="/usr/share/edk2/x64/OVMF_VARS.4m.fd"
OVMF_VARS="$LAB_DIR/ovmf/OVMF_VARS.4m.fd"

usage() {
  cat <<EOF
Usage: $0 <init|create <name>|restore <name>|delete <name>|list>
EOF
}

cmd="${1:-}"
case "$cmd" in
  init)
    mkdir -p "$LAB_DIR/disks" "$LAB_DIR/ovmf"
    rm -f "$DISK" "$OVMF_VARS"
    qemu-img create -f qcow2 "$DISK" 40G
    cp "$OVMF_VARS_SRC" "$OVMF_VARS"
    echo "[snap] QCOW2 disk (40G) and OVMF_VARS initialized."
    ;;
  create)
    name="${2:?Missing snapshot name}"
    qemu-img snapshot -c "$name" "$DISK"
    cp "$OVMF_VARS" "$OVMF_VARS.$name"
    echo "[snap] Snapshot '$name' created."
    ;;
  restore)
    name="${2:?Missing snapshot name}"
    qemu-img snapshot -a "$name" "$DISK"
    if [[ -f "$OVMF_VARS.$name" ]]; then
      cp "$OVMF_VARS.$name" "$OVMF_VARS"
    fi
    echo "[snap] Snapshot '$name' restored."
    ;;
  delete)
    name="${2:?Missing snapshot name}"
    qemu-img snapshot -d "$name" "$DISK"
    rm -f "$OVMF_VARS.$name"
    echo "[snap] Snapshot '$name' deleted."
    ;;
  list)
    qemu-img snapshot -l "$DISK"
    ;;
  *)
    usage
    exit 1
    ;;
esac
