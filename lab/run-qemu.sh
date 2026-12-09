#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LAB_DIR="$ROOT_DIR/lab"
DISK="${RASA_DISK:-$LAB_DIR/disks/rasa-lab.qcow2}"
OVMF_CODE="/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS_SRC="/usr/share/edk2/x64/OVMF_VARS.4m.fd"
OVMF_VARS="${RASA_OVMF_VARS:-$LAB_DIR/ovmf/OVMF_VARS.4m.fd}"
ISO="$ROOT_DIR/void-base.iso"
ISO_BOOT_DIR="$LAB_DIR/iso-boot"

MODE="disk"
MEM="2048"
CPUS="2"
EXTRA_ARGS=()

usage() {
  cat <<EOF
Usage: $0 [--iso | --disk] [--mem MB] [--cpus N] [-- <qemu-args...>]
  --iso    Boot void-base.iso in UEFI with serial console (ttyS0)
  --disk   Boot QCOW2 disk in UEFI (default)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --iso) MODE="iso"; shift ;;
    --disk) MODE="disk"; shift ;;
    --mem) MEM="$2"; shift 2 ;;
    --cpus) CPUS="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    --) shift; EXTRA_ARGS=("$@"); break ;;
    *) echo "Unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

mkdir -p "$LAB_DIR/disks" "$LAB_DIR/ovmf"

if [[ ! -f "$DISK" ]]; then
  echo "[lab] Creating 40G QCOW2 disk at $DISK..."
  qemu-img create -f qcow2 "$DISK" 40G
fi

if [[ ! -f "$OVMF_VARS" ]]; then
  echo "[lab] Copying OVMF_VARS to $OVMF_VARS..."
  cp "$OVMF_VARS_SRC" "$OVMF_VARS"
fi

QEMU_ARGS=(
  -machine q35,accel=kvm
  -cpu host
  -smp "$CPUS"
  -m "$MEM"
  -nographic
  -drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE"
  -drive "if=pflash,format=raw,file=$OVMF_VARS"
  -drive "file=$DISK,if=virtio,format=qcow2,cache=writeback"
  -nic "user,model=virtio-net-pci,hostfwd=tcp::2222-:22"
  -virtfs "local,path=$ROOT_DIR,mount_tag=rasa_host,security_model=none,id=rasa_host"
)

if [[ "$MODE" == "iso" ]]; then
  if [[ ! -f "$ISO" ]]; then
    echo "ERROR: $ISO not found" >&2
    exit 1
  fi
  if [[ ! -f "$ISO_BOOT_DIR/vmlinuz" || ! -f "$ISO_BOOT_DIR/initrd" ]]; then
    echo "[lab] Extracting vmlinuz and initrd from void-base.iso for serial console..."
    mkdir -p "$ISO_BOOT_DIR"
    bsdtar -xf "$ISO" -C "$ISO_BOOT_DIR" --strip-components=1 boot/vmlinuz boot/initrd
  fi
  QEMU_ARGS+=(
    -cdrom "$ISO"
    -kernel "$ISO_BOOT_DIR/vmlinuz"
    -initrd "$ISO_BOOT_DIR/initrd"
    -append "root=live:CDLABEL=VOID_LIVE ro init=/sbin/init rd.luks=0 rd.md=0 rd.dm=0 loglevel=4 gpt add_efi_memmap vconsole.unicode=1 vconsole.keymap=us locale.LANG=en_US.UTF-8 rd.live.overlay.overlayfs=1 console=ttyS0,115200 live.autologin"
  )
fi

exec qemu-system-x86_64 "${QEMU_ARGS[@]}" ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"}
