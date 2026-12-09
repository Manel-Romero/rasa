# Installing Rasa OS on Real Hardware

This guide explains how to build the static `rasa` binary, provision a target disk from a Void Linux Live USB (with optional LUKS2 encryption), and verify the first boot.

---

## 1. Build the Static `rasa` Binary

On your build machine (with `rust-musl` or the `x86_64-unknown-linux-musl` target; `rasa/.cargo/config.toml` sets `target = "x86_64-unknown-linux-musl"` by default):

```bash
cd rasa
cargo build --release
```

The static binary (with no `glibc` runtime dependencies) is produced at:
`rasa/target/x86_64-unknown-linux-musl/release/rasa`

---

## 2. Prepare the Installation Media

1. Flash `void-base.iso` to a USB drive:
   ```bash
   sudo dd if=void-base.iso of=/dev/sdX bs=4M status=progress oflag=sync
   ```
2. Copy the repository directories (`rasa/`, `system/`, `scripts/`) to a second USB drive or accessible partition (you do not need `lab/disks/` or `void-base.iso`).
3. Boot the target machine in **UEFI mode** (with **Secure Boot disabled**, as Limine is unsigned) and log in as `root` (password: `voidlinux`).
4. Connect to the network (Ethernet via `dhcpcd` or Wi-Fi via `wpa_supplicant`/`iwctl`) and mount the repository directory at `/mnt/rasa-src`.

---

## 3. Run the Hardware Installer (`scripts/deploy-hardware.sh`)

> [!CAUTION]
> This script wipes the partition table and all existing data on the target `--disk`.

### Option A: Without LUKS2 Encryption
```bash
bash /mnt/rasa-src/scripts/deploy-hardware.sh \
  --disk /dev/nvme0n1 \
  --user simon \
  --hostname pathos-ii
```

### Option B: With LUKS2 Encryption (Recommended for Laptops)
```bash
bash /mnt/rasa-src/scripts/deploy-hardware.sh \
  --disk /dev/nvme0n1 \
  --user simon \
  --hostname pathos-ii \
  --luks
```

The script automatically performs:
1. GPT partitioning: `p1` (2 GB default FAT32 ESP, configurable via `--esp-size`; 2–4 GB recommended) + `p2` (remaining space, optional LUKS2 → Btrfs with `-O squota`).
2. Flat subvolume creation under `subvolid=5` (`@core_commit-0001`, `@temp_active`, `@home`, `@state`, `@vol_skeleton`, `@vol_current`, `@rasa_meta` with `RASA_DEFAULT_COMMIT="commit-0001"` in `boot.env`).
3. Void installation of all packages in `system/rasa-spec/packages/base.list` (`base-system`, `btrfs-progs`, `cryptsetup`, `dracut`, `limine`, `openssh`, `zstd`, `age`, `rclone`, `iwd`, `bluez`, `alsa-utils`, `chrony`, `opendoas`).
4. Installation of `system/` (`90rasa` with `crypt dm`, `runit` patches, `99-rasa.conf`, `system/rasa-spec/overlay/etc/` including `doas.conf` and hardened `sshd_config`), the `rasa` binary, identity symlinks (`/etc/hostname`, `/etc/machine-id` → `/var/lib/rasa-identity/`), and seeding `@rasa_meta/rasa-spec/`.
5. Portable `initramfs` generation (`--no-hostonly`), **Limine** installation (`BOOTX64.EFI` / `BOOTAA64.EFI` + Normal/Restore `limine.conf`), and sealing `@core_commit-0001` as `ro=true`.

---

## 4. Set Passwords Before Rebooting

Before rebooting, temporarily unseal `@core_commit-0001` to set passwords for `root` and your user:

```bash
# Use /dev/mapper/rasa_crypt if you passed --luks, or /dev/nvme0n1p2 otherwise
POOL_DEV=/dev/mapper/rasa_crypt

mkdir -p /mnt/pool
mount -o subvolid=5 "$POOL_DEV" /mnt/pool
CORE=/mnt/pool/@core_commit-0001

btrfs property set -ts "$CORE" ro false
mount --rbind /dev "$CORE/dev"
mount -t proc proc "$CORE/proc"

chroot "$CORE" passwd root
chroot "$CORE" passwd simon

umount -R "$CORE/dev" "$CORE/proc"
btrfs property set -ts "$CORE" ro true
sync
umount /mnt/pool
```

---

## 5. First Boot and Verification

1. Remove the installation USB and run `reboot`.
2. In the **Limine** menu, select **`Rasa Linux (commit-0001 - Normal)`**.
3. Log in and verify system health:
   ```bash
   rasa status
   rasa doctor --scrub
   ```
4. *(Optional)* Customize `rasa` defaults in `@rasa_meta/config.toml` (e.g., `repo_url`, `arch`, `btrfs_opts`, `shell`, `volatile_restore_subdir`, `esp_min_margin_mib`, `keyframe_max_inc`, `keyframe_max_pct`).

---

## Alternative: Provisioning a Second Machine via `rasa pull`

If you already pushed encrypted commits with `rasa push` to an `rclone` remote:
1. Boot the new machine from the Void Live USB, partition GPT (`p1` 2–4 GB FAT32 ESP, e.g., 2 GB + `p2` optional LUKS2 → Btrfs `-O squota`), and create local subvolumes under `subvolid=5`:
   - `@home` (with `<user>` directory owned by `UID:GID`, `0700`)
   - `@state` (with `iwd`, `bluetooth`, `alsa`, `ssh-host-keys`, `log`, `identity/hostname`, `identity/machine-id`, `xbps-cache`)
   - `@vol_skeleton` (`ro=true`, with `Downloads` and `Scratch` owned by `UID:GID`, `0700`) and `@vol_current` (snapshot of `@vol_skeleton`)
   - `@rasa_meta` (with `manifests/`, `rasa-spec/`, optional `config.toml`, and `boot.env` containing `RASA_USER`, `RASA_LIMIT_TEMP`, `RASA_LIMIT_VOL`, `RASA_DEFAULT_COMMIT="commit-NNNN"`, and optional `RASA_BTRFS_OPTS`)
2. Install `age`, `rclone`, and `zstd` on the Live USB, and make sure the static `rasa` binary is available. Because `rasa` runs as `root`, place your `rclone` configuration at `/root/.config/rclone/rclone.conf` (or set `RCLONE_CONFIG`).
3. Configure the remote (writes `@rasa_meta/remote.json`) and pull the target commit (with `subvolid=5` unmounted so `rasa` manages its own private namespace):
   ```bash
   rasa remote-init <remote> <age_pubkey> <age_identity>
   rasa pull commit-NNNN
   ```
   > [!NOTE]
   > `/etc/passwd`, `/etc/group`, and `/etc/shadow` reside inside `@core_commit-*` (and are migrated during `rasa rebase`). Consequently, `rasa pull` carries over the source machine's users and password hashes bit-for-bit unless you run `rasa rebase` locally.
4. Verify `BOOTX64.EFI` (or `BOOTAA64.EFI` on `aarch64`) is present in `EFI/BOOT/` on the ESP (copying it from `@core_commit-NNNN/usr/share/limine/` if needed) and reboot. `rasa pull` automatically extracts `vmlinuz`/`initramfs` and writes `limine.conf` with the local machine's UUIDs.
