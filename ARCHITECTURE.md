# Technical Specification: Immutable Layered Operating System (Void + Runit + Btrfs + OverlayFS)

## 1. Objective and Design Principles

Build a minimalist Linux operating system based on **Void Linux** without `systemd` (using `runit`), flat **Btrfs** storage, and early-boot assembly via **OverlayFS** in `initramfs`, operated through the **`rasa`** CLI tool.

### Non-Negotiable Requirements

1. **100% Immutable Core (`ro`):** The base system (`/usr`, `/bin`, `/sbin`, `/lib`, `/etc`, `/var/db/xbps`, `/boot`) resides on a Btrfs subvolume with `ro=true`. Nothing modifies it live.
2. **On-Disk Temporary Layer (`upperdir`):** Any live write (e.g., `xbps-install nmap`) lands in a temporary on-disk subvolume. It works immediately and disappears upon rebooting in Normal mode.
3. **Zero State Drift (Hybrid Model):** `@temp_active/upper` is **never** merged raw into the Core. Commits are built transactionally and cleanly on top of `@core_commit-HEAD` (`rasa tx`), by promoting only intentional changes (`rasa promote`), or by rebuilding a 100% pristine system from a declarative recipe (`rasa rebase`).
4. **Bit-for-Bit History and Full Rollback:** Each commit is an independent `ro` Btrfs subvolume (`@core_commit-NNNN`) paired with its own versioned `vmlinuz` + `initramfs` pair on the ESP.
5. **Persistent vs. Volatile User Data with Safety Net:**
   * `/home` is persistent and mutable, with on-demand and pre-rollback Btrfs snapshots.
   * `~/Downloads` and `~/Scratch` are volatile: on a **Normal** boot they are rotated to `@vol_prev` (1-boot rescue window) and provisioned empty; on a **Restore** boot (`rasa.restore=1` in Limine) they are preserved intact.
6. **Encrypted, Portable Remote Replication:** `rasa push` and `rasa pull` transfer full and incremental block-level commits (`btrfs send`/`receive`), client-side encrypted and bootable on any target machine.

## 2. Storage and Layer Architecture

### 2.1. GPT Partitioning

| Partition | Size | Format | Mount Point | Critical Notes |
| :--- | :--- | :--- | :--- | :--- |
| `p1` (ESP) | **2–4 GB** | FAT32 | Unmounted in normal use (`/run/rasa_ns/efi` in `rasa`) | Stores Limine (`/limine/limine.conf`) and versioned pairs `/rasa/commit-NNNN/{vmlinuz,initramfs}` (~50–80 MB per commit; FAT32 does not support links). Only mounted by `rasa` inside `unshare -m`. |
| `p2` (Pool) | Remainder | LUKS2 (opt.) → **Btrfs** | `subvolid=5` hidden after `initramfs` | Format: `mkfs.btrfs -O squota`. Mount: `compress=zstd:3,noatime,space_cache=v2`. |

### 2.2. Strictly Flat Btrfs Subvolume Layout (`subvolid=5`)

**Rule:** No subvolume may be nested inside another. All hang directly off `subvolid=5`.

| Subvolume | Mode | Contents and Purpose | Lifecycle |
| :--- | :--- | :--- | :--- |
| `@core_commit-0001` | `ro` | Immutable root of commit 1 (includes `/var/db/xbps` and `/boot`). | Permanent until `rasa gc`. |
| `@core_commit-NNNN` | `ro` | Successive commits created via `rasa tx`, `promote`, or `rebase`. | Permanent until `rasa gc`. |
| `@temp_active` | `rw` | **Single subvolume** containing two regular internal directories: `upper/` and `work/`. | Destroyed and recreated on every Normal boot. |
| `@home` | `rw` | Mounted at `/home` (avoids hardcoding the username in `initramfs`). | Persistent. |
| `@state` | `rw` | Local machine state and identity excluded from commits and cloud sync. | Persistent. |
| `@vol_skeleton` | `ro` | Empty template with `Downloads/` and `Scratch/` directories owned by the user's `UID:GID` (`0700`). | Permanent. |
| `@vol_current` | `rw` | Bind-mounted at `~/Downloads` and `~/Scratch`. | On Normal: rotated to `@vol_prev` and recreated from `@vol_skeleton`. On Restore: intact. |
| `@vol_prev` | `ro` | Copy from the previous boot (protection against forgetting to select Restore in the bootloader). | Deleted on the next Normal boot. |
| `@snapshots_home_*` | `ro` | Point-in-time snapshots of `@home`. | Managed by `rasa`. |
| `@rasa_meta` | `rw` | Configuration (`config.toml`, `remote.json`), boot variables (`boot.env`), declarative recipe (`rasa-spec/`), and manifests (`manifests/*.json`). | Persistent. |

### 2.3. `squota` Quotas and Boot Configuration (`boot.env`)

* **Activation:** On Linux 6.7+, **there is no mount option** for `squota`. It must be enabled at format time (`mkfs.btrfs -O squota`) or with `btrfs quota enable --simple` on an empty filesystem.
* **`@rasa_meta/boot.env` File:** Flat POSIX file (`RASA_USER=...`, `RASA_LIMIT_TEMP=...`, `RASA_LIMIT_VOL=...`, `RASA_DEFAULT_COMMIT=...`, optional `RASA_BTRFS_OPTS=...`) that `90rasa` parses safely from `/run/rasa_pool/@rasa_meta/boot.env`. Avoids parsing TOML in `sh` and allows changing quotas, mount options, the user, or the default fallback commit without regenerating `initramfs`.
* **Reapplication on Every Boot:** When deleting and recreating `@temp_active` and `@vol_current`, each new subvolume receives a different `subvolid` with no limit. The `90rasa` module queries the new `id` and applies `btrfs qgroup limit <LIMIT> 0/<id>` on every boot.
* **Shared parent qgroups (e.g., `1/10`) are prohibited for `@temp_active`:** Always apply the limit directly to the newly created `0/<id>`.

### 2.4. Separation of Dynamic Paths and Machine Identity

* **Inside the Core (`@core_commit-NNNN`):** `/usr`, `/bin`, `/sbin`, `/lib`, `/etc` (including `/etc/passwd`, `/etc/group`, and `/etc/shadow`, except `@state` exceptions), `/var/db/xbps`, `/boot`. Because `/etc/passwd`, `/etc/group`, and `/etc/shadow` reside in `@core_commit-*` (migrated from `@core_commit-HEAD` during `rasa rebase`), `rasa pull` carries over the source machine's users and password hashes bit-for-bit unless rebased locally.
* **Outside the Core — Directory bind-mounts from `@state`:**
  * Networking and devices: `/var/lib/iwd` (or `/etc/NetworkManager/system-connections`), `/var/lib/bluetooth`, `/var/lib/alsa`.
  * SSH host keys: mount dedicated directory `/var/lib/ssh-host-keys` (never a glob `/etc/ssh/ssh_host_*`, which fails with `EBUSY` on `ssh-keygen -A` / `rename()`). Configure `HostKey /var/lib/ssh-host-keys/...` in `/etc/ssh/sshd_config` and adapt `/etc/sv/sshd/run`.
  * Local identity (to avoid cloning identity across machines during `rasa pull`): mount `@state/identity` at `/var/lib/rasa-identity` and use **two static symlinks** in the Core (`/etc/hostname -> /var/lib/rasa-identity/hostname` and `/etc/machine-id -> /var/lib/rasa-identity/machine-id`). Avoids the `EBUSY` of single-file bind-mounts and requires no pre-existing files in `@core`.
  * Logs and package cache: `/var/log` and persistent `xbps` cache in `@state/xbps-cache` (mounted at `/var/cache/xbps` during `rasa tx` and live).
* **Outside the Core — `tmpfs` in RAM:** `/tmp`, `/var/tmp`, `/var/cache` (sized with an appropriate `size=`), `/run`, `/dev/shm`.

## 3. Bootloader, `initramfs`, and `runit`

### 3.1. Bootloader: Limine

Flat configuration `/limine/limine.conf` on the ESP (mounted at `/run/rasa_ns/efi` by `rasa` — referred to as `/efi` in prose — while entries inside `limine.conf` use Limine's `boot():/rasa/...` URI relative to the ESP root), regenerated atomically (`limine.conf.tmp` → `fsync(fd)` → `rename()` → **`fsync(dir_fd)`** on `/run/rasa_ns/efi/limine/` due to the lack of journaling in FAT32):

```
timeout: 5
default_entry: 1

/Rasa Linux (commit-0002 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0002/vmlinuz
    module_path: boot():/rasa/commit-0002/initramfs
    cmdline: rd.luks.uuid=<LUKS_UUID_LOCAL> root=UUID=<BTRFS_UUID_LOCAL> rasa.commit=commit-0002 rasa.restore=0 quiet

/Rasa Linux (commit-0002 - RESTORE Volatiles)
    protocol: linux
    kernel_path: boot():/rasa/commit-0002/vmlinuz
    module_path: boot():/rasa/commit-0002/initramfs
    cmdline: rd.luks.uuid=<LUKS_UUID_LOCAL> root=UUID=<BTRFS_UUID_LOCAL> rasa.commit=commit-0002 rasa.restore=1

/+Commit History
    //commit-0001 (Normal)
        protocol: linux
        kernel_path: boot():/rasa/commit-0001/vmlinuz
        module_path: boot():/rasa/commit-0001/initramfs
        cmdline: rd.luks.uuid=<LUKS_UUID_LOCAL> root=UUID=<BTRFS_UUID_LOCAL> rasa.commit=commit-0001 rasa.restore=0 quiet
```

*(Omit `rd.luks.uuid=` if LUKS2 encryption is not used).*

### 3.2. `initramfs` Module (`dracut` module `90rasa`)

* **Mandatory Portability:** Always generate with **`--no-hostonly`** (in `/etc/dracut.conf.d/90-rasa.conf`) so any commit downloaded via `rasa pull` boots on different hardware (NVMe, virtio, LUKS).
* **Ordering with LUKS2:** The `90rasa` hook must run **after** `cryptsetup` and `udev` have unlocked the container and exposed `/dev/disk/by-uuid/<BTRFS_UUID>`.
* **Exact Flow Before `switch_root`:**
  1. Parse `/proc/cmdline`: extract `rasa.commit`, `rasa.restore` (default `0`), and `root=UUID=...`.
  2. Temporarily mount `subvolid=5` at `/run/rasa_pool` with `compress=zstd:3,noatime,space_cache=v2`.
  3. Load boot configuration: `. /run/rasa_pool/@rasa_meta/boot.env` (`RASA_USER`, `RASA_LIMIT_TEMP`, `RASA_LIMIT_VOL`, `RASA_DEFAULT_COMMIT`).
  4. **Temporary Layer:**
     * Delete `@temp_active` if it exists and recreate it: `btrfs subvolume create /run/rasa_pool/@temp_active`.
     * Create `upper/` and `work/` inside `@temp_active`.
     * Query its `subvolid` and apply `btrfs qgroup limit "$RASA_LIMIT_TEMP" 0/<id>`.
  5. **Volatile Layer:**
     * If `rasa.restore=0`:
       * Delete `@vol_prev` if it exists.
       * If `@vol_current` exists, move it to `@vol_prev` and seal it `ro=true`.
       * Create `@vol_current` as a `rw` snapshot of `@vol_skeleton`.
       * Apply `btrfs qgroup limit "$RASA_LIMIT_VOL" 0/<id>` to the new `@vol_current`.
     * If `rasa.restore=1`: keep `@vol_current` intact without rotating.
  6. **Mount OverlayFS at `/sysroot`:**
     * Verify that `@core_${RASA_COMMIT}` exists and is `ro`.
     * Mount with `metacopy=off,redirect_dir=off,index=off`.
       *(Note: `metacopy=off` is mandatory so `rasa promote` does not copy 0-byte stubs after a `chmod`; `redirect_dir=off` causes direct `rename(2)` on `lowerdir` directories to return `EXDEV`, handled by `mv`).*
  7. **Mount Persistent, Volatile, and `tmpfs` Paths (strict order):**
     * Mount `subvol=@home` at `/sysroot/home`.
     * Mount `subvol=@vol_current` at `/run/rasa_vol`, ensure `mkdir -p` for `Downloads` and `Scratch` in `/sysroot/home/$RASA_USER` (preserving `UID:GID`), and `mount --bind` both directories.
     * Mount `tmpfs` at `/sysroot/tmp`, `/sysroot/var/tmp`, and `/sysroot/var/cache` **before** bind-mounts living inside `/var/cache`.
     * Mount `subvol=@state` at `/run/rasa_state` and apply directory bind-mounts: `iwd`, `bluetooth`, `alsa`, `ssh-host-keys`, `log`, `identity` (at `/sysroot/var/lib/rasa-identity`), and finally `mkdir -p /sysroot/var/cache/xbps` + bind-mount `@state/xbps-cache` at `/sysroot/var/cache/xbps`.
  8. **Hide `subvolid=5`:** Unmount `/run/rasa_pool`, `/run/rasa_vol`, and `/run/rasa_state` before `switch_root` to `/sbin/init` (`runit`).

### 3.3. Void Linux Adaptation and Protection (`runit` and `dracut`)

* **Required Patches:**
  * `/etc/runit/core-services/03-filesystems.sh`: skip `fsck` on `/` (OverlayFS) and avoid conflicting `remount,rw /`.
  * `/etc/runit/shutdown.d/60-umount.sh`: ensure clean unmounting of `/home`, `@state` and `@vol_current` bind-mounts, run `sync`, and do not force `remount,ro` on the `/` overlay which causes `target is busy`.
* **Protection Against `runit-void` and `dracut` Updates:** Block extraction of the patched scripts and automatic `dracut` hooks (to prevent double `dracut` execution during `rasa tx`) in `/etc/xbps.d/99-rasa.conf`:
  ```
  noextract=/etc/runit/core-services/03-filesystems.sh
  noextract=/etc/runit/shutdown.d/60-umount.sh
  noextract=/etc/kernel.d/post-install/20-dracut
  noextract=/etc/kernel.d/post-remove/20-dracut
  ```
* **`/etc/fstab`:** Minimalist (no `/` and no `/boot/efi`).

## 4. Declarative Recipe (`rasa-spec`) and `rasa` CLI

### 4.1. Structure of `rasa-spec/` (in `@rasa_meta/rasa-spec/`, Git-versionable)

```
rasa-spec/
├── packages/
│   ├── base.list          # base-system, btrfs-progs, cryptsetup, dracut, limine, openssh, zstd, age, rclone, iwd, bluez, alsa-utils, chrony, opendoas
│   ├── dev.list           # clang, rust, git, neovim...
│   └── desktop-sway.list  # interchangeable profiles (e.g., desktop-kde.list)
├── services.list          # active symlinks in /etc/runit/runsvdir/default/
├── sysusers.conf          # fixed UID/GID for human user and daemons touching @state (bluetooth, dbus, _chrony...)
└── overlay/               # ONLY custom files in /etc and /usr/local (NEVER /etc/shadow)
    ├── etc/
    │   ├── xbps.d/99-rasa.conf
    │   ├── dracut.conf.d/90-rasa.conf
    │   ├── ssh/sshd_config
    │   ├── hostname -> /var/lib/rasa-identity/hostname
    │   ├── machine-id -> /var/lib/rasa-identity/machine-id
    │   └── doas.conf
    └── usr/local/bin/
        └── rasa           # static binary built with x86_64-unknown-linux-musl (rasa/.cargo/config.toml)
```

* **`@rasa_meta/config.toml`:** Optional TOML configuration file (top-level or `[rasa]` section) for `rasa` runtime defaults (`repo` / `repo_url`, `arch`, `btrfs_opts`, `shell`, `volatile_restore_subdir`, `esp_min_margin_mib`, `keyframe_max_inc`, `keyframe_max_pct`). Explicit `RASA_*` environment variables take precedence over `config.toml`.

### 4.2. Isolation, Locking, and Chaos Recovery in `rasa`

Upon starting any state-modifying command, `rasa`:
1. Acquires an exclusive lock on `/run/rasa.lock` (`flock`).
2. Enters a **private mount namespace** (`unshare(CLONE_NEWNS)` + `MS_REC|MS_PRIVATE`).
3. Mounts `subvolid=5` at `/run/rasa_ns/pool` and the ESP at `/run/rasa_ns/efi` (only if the command updates boot).
4. **Power-loss self-cleanup:** Purges any `@core_commit-*.tmp` and orphaned ESP directories not referenced in `manifests/` left behind by a prior power failure.
5. When the process exits, the kernel automatically unmounts everything.

### 4.3. Transactional Algorithm (`rasa tx` / `rasa promote` / `rasa rebase`)

All commits are **always** built on top of `@core_commit-HEAD` (the last sealed commit, never on top of the live `upperdir`), allowing multiple commits to be chained without rebooting and maintaining a strictly linear DAG.

#### Phase A: Target Tree Preparation (`@core_commit-$NEXT.tmp`)

* **`rasa tx <cmd | shell>` (e.g., `rasa tx xbps-install -Su` or `rasa tx shell`):**
  1. Clones `@core_commit-HEAD` → `@core_commit-$NEXT.tmp` (`rw`).
  2. Mounts `/sys`, `/dev`, `@state/xbps-cache` (at `<tmp>/var/cache/xbps`), a **clean `tmpfs` at `<tmp>/run`** (never the host's live `/run`, to avoid exposing `runit`/`dbus`/`udev` sockets), and bind-mounts only `/etc/resolv.conf` in `ro` mode for DNS.
  3. Enters the isolated namespace (`unshare -mpfu`), mounts **`<tmp>/proc` after entering the new PID namespace**, performs `chroot`, and executes the command.
  4. **Automatic rollback on failure:** If the command or `rasa tx shell` returns a non-zero exit code, `rasa` aborts the transaction and deletes `@core_commit-$NEXT.tmp`.

* **`rasa promote` (promote live tests made in `@temp_active`):**
  1. Computes the bidirectional diff (added **and removed**) of explicit packages (`xbps-query -m` normalized with `xbps-uhelper getpkgname`) between the `ro` Core and the live system.
  2. Scans `/etc` and `/usr/local` inside `@temp_active/upper`, detecting new files, modified files, **`0/0` whiteouts (deletions)**, and **removed symlinks in `/etc/runit/runsvdir/default/`**, prompting for interactive confirmation one by one (`git add -p` style).
  3. Updates `rasa-spec/packages/`, `rasa-spec/services.list`, and `rasa-spec/overlay/` with the approved items.
  4. Executes a clean transaction on a pristine clone of `@core_commit-HEAD`, applying only those approved installations/removals and file changes/deletions.

* **`rasa rebase [--profile <profile>]` (100% clean factory build):**
  1. Creates an **empty** subvolume `@core_commit-$NEXT.tmp`.
  2. Copies repository RSA keys from `@core_commit-HEAD/var/db/xbps/keys/`.
  3. **Strict identity and account ordering:**
     * Installs **only `base-files` first** via `xbps-install -r <tmp> -S base-files` (creates Void's base `/etc/passwd`, `/etc/group`, `/etc/shadow` without `.new-*` conflicts).
     * Applies `sysusers.conf` on top (pinning UID/GID of the human user and all daemons that write to `@state`, such as `bluetooth`, `dbus`, `_chrony`).
     * Migrates password hashes in `/etc/shadow` (user and `root`) from `@core_commit-HEAD` (or from a local secret in `@state`) to avoid lockout on reboot.
  4. Runs `xbps-install -r <tmp> -S` with the remaining active lists from `rasa-spec/packages/` (using `@state/xbps-cache`).
  5. Applies `rasa-spec/overlay/` (including `hostname`/`machine-id` symlinks) and enables services from `services.list`.
  6. Marks the commit as a *keyframe* (`is_full: true`) for remote synchronization.

#### Phase B: Kernel, `initramfs`, ESP, and Atomic Sealing (common to all 3 modes)

1. **Deterministic kernel selection:** Pick the highest semantic version kernel present in `@core_commit-$NEXT.tmp/boot/vmlinuz-*` (and maintain a clear cleanup policy with `vkpurge`).
2. **`initramfs` regeneration triggers:** Regenerate if any of the following changed: `/boot/vmlinuz-*`, `/usr/lib/modules`, `90rasa` module, `/etc/dracut.conf*`, `btrfs-progs`, `cryptsetup`, `intel-ucode`/`amd-ucode`, or if `--rebuild-initramfs` was passed.
   * Run `dracut` explicitly inside chroot with `--no-hostonly --kver <NEW_KVER>`, saving the output in `@core_commit-$NEXT.tmp/boot/` **before** sealing `ro` (required for `rasa pull`).
3. **Space check and copy to ESP:** Check free space on `/run/rasa_ns/efi` (~100 MB minimum margin) and copy `vmlinuz` and `initramfs` to `/run/rasa_ns/efi/rasa/commit-$NEXT/`.
4. **Immutable sealing:** Rename `@core_commit-$NEXT.tmp` → `@core_commit-$NEXT` and run `btrfs property set -ts @core_commit-$NEXT ro true`.
5. **Metadata and Limine:** Write `@rasa_meta/manifests/commit-$NEXT.json`, regenerate `limine.conf` atomically (`tmp` → `fsync(file)` → `rename` → `fsync(dir)`), and run `btrfs filesystem sync`.

### 4.4. `rasa` CLI Commands

| Command | Exact Function |
| :--- | :--- |
| `rasa status` | Shows booted commit, current `HEAD`, mode (`Normal`/`Restore`), and summarized diff in `@temp_active/upper`. |
| `rasa tx [--rebuild-initramfs] [-m <msg>] <cmd \| shell>` | Executes a clean transactional update or change on a pristine clone of `HEAD` (aborts if exit code != 0). |
| `rasa add <pkg...>` | Shortcut: adds `<pkg...>` to `rasa-spec/packages/custom.list` and runs `rasa tx xbps-install -Sy <pkg...>`. |
| `rasa promote` | Extracts added/removed packages and approved changes/deletions in `/etc`, `/usr/local`, and `runsvdir` from `@temp_active` and applies them to a pristine clone of `HEAD`. |
| `rasa rebase [--profile P]` | Rebuilds a 100% clean commit from scratch from `rasa-spec/`, preserving `/etc/shadow` and UID/GID. |
| `rasa audit` | Cross-checks `xbps-pkgdb -a` and `rasa-spec/overlay/` against the `ro` Core to detect drift or orphaned files. |
| `rasa doctor [--scrub]` | Verifies system health, Btrfs `squota` limits, subvolume layout, ESP integrity, and optionally runs `btrfs scrub`. |
| `rasa list` | Lists local commits, exclusive size, date, message, and status (booted / default / pinned / synced). |
| `rasa rollback <id>` | Sets `<id>` as the default entry in `limine.conf` (optional `--snapshot-home`). |
| `rasa pin <id>` / `unpin <id>` | Marks or unmarks a commit as pinned so `rasa gc` never prunes it. |
| `rasa gc --keep <N>` | Purges old commits and their ESP directories, always protecting: `pin` commits, currently booted commit, default Limine commit, and last remotely synced commit. |
| `rasa restore-volatile` | Inspects or recovers files from `@vol_prev` to `~/Downloads`, preserving the user's `UID:GID`. |
| `rasa snapshot-home [name]` | Creates an instant `ro` snapshot of `@home`. |
| `rasa remote-init <remote> <age_pubkey> <age_identity>` | Configures the `rclone` remote, `age` public key, and `age` identity key path in `@rasa_meta/remote.json`. |
| `rasa push [id]` | Uploads encrypted commit(s) via `btrfs send`. |
| `rasa pull <id>` | Downloads commit chain, verifies SHA-256, decrypts, applies `btrfs receive`, and registers in Limine with local UUIDs. |

## 5. Bit-for-Bit Remote Synchronization (`rasa push` / `rasa pull`)

### 5.1. Consistency and Integrity Rules

* **Mandatory Client-Side Encryption:** Every stream passes through `zstd -T0 -6 | age -r <PUBKEY>` before leaving the machine.
* **Full Pipeline Verification:** In `rasa` (C/Rust), verify the exit code of **every** process in the pipeline (`btrfs send`, `zstd`, `age`, `rclone`) and compute the SHA-256 of the encrypted stream before renaming `.part` on the remote. If any process fails, abort and delete `.part`.
* **Keyframe Policy:** Every **8–10 commits**, on every `rasa rebase`, or if accumulated incrementals exceed 40% of the base, upload a full stream (`full`).
* **Local vs. Remote Manifests:** Each local commit stores its own metadata file in `@rasa_meta/manifests/commit-NNNN.json` (`id`, `parent_id`, `kernel_version`, `created_at`, `message`, `is_full`, `pinned`, `btrfs_uuid`), while the remote repository maintains a single DAG index `<remote>/manifest.json` recording `id`, `parent_id`, `btrfs_uuid`, `received_uuid`, `is_full`, `kernel_version`, and `sha256_encrypted`.
* **Remote Configuration (`@rasa_meta/remote.json` & `rclone.conf`):** `rasa remote-init <remote> <age_pubkey> <age_identity>` stores `remote`, `age_pubkey`, and `age_identity` in `@rasa_meta/remote.json`. Because `rasa` runs as `root`, `rclone` reads `/root/.config/rclone/rclone.conf` unless `RCLONE_CONFIG` is set.
* **`received_uuid` Rule:** **Never** set a subvolume received via `btrfs receive` to `ro=false`; Btrfs clears its `received_uuid` and breaks future incrementals.

### 5.2. Flows

* **`rasa push commit-NNNN`:**
  * Determines whether an incremental (`btrfs send -p @core_commit-PREV @core_commit-NNNN`) or full (`btrfs send @core_commit-NNNN`) stream is needed.
  * Uploads to `streams/commit-NNNN.<inc|full>.btrfs.zst.age.part`, verifies exit codes + SHA-256, renames on remote, and updates `<remote>/manifest.json`.
* **`rasa pull commit-NNNN`:**
  1. Resolves the minimal chain in `<remote>/manifest.json` from the last `full` (or from an already-local ancestor) to `commit-NNNN`.
  2. Cleans up any partial `rw` subvolume left behind by a previously interrupted `btrfs receive`.
  3. Downloads each link, validates `sha256_encrypted`, decrypts with `age -d -i $KEY`, decompresses with `zstd -d`, and applies `btrfs receive` directly into the pool root (`subvolid=5` — or a staging name/path before renaming to `@core_commit-NNNN` under `subvolid=5` without permanent nesting), verifying the received subvolume and UUID upon completion.
  4. Extracts `vmlinuz` and `initramfs` from `@core_commit-NNNN/boot/` to the local ESP.
  5. Regenerates `limine.conf`, injecting the **local machine's `BTRFS_UUID` and `LUKS_UUID`** (never those from the remote `manifest.json`).

## 6. Unbreakable Rules (Failure Prevention)

1. **Never** merge `@temp_active/upper` raw into `@core`; always use `rasa tx`, `rasa promote`, or `rasa rebase`.
2. **Never** mount OverlayFS without `metacopy=off,redirect_dir=off,index=off`.
3. **Never** split `upper/` and `work/` across separate Btrfs subvolumes or nest subvolumes.
4. **Never** enable `squota` as a mount option or use shared parent qgroups for `@temp_active`; enable at `mkfs.btrfs -O squota` and apply `btrfs qgroup limit` to the newly created `0/<id>` by reading `@rasa_meta/boot.env`.
5. **Never** leave the ESP or `subvolid=5` mounted during normal use, nor bind-mount the host's live `/run` inside `rasa tx`.
6. **Never** use single-file bind-mounts (`/etc/ssh/ssh_host_*`, `/etc/hostname`, `/etc/machine-id`); mount directories from `@state` and use static paths/symlinks.
7. **Never** leave `03-filesystems.sh`, `60-umount.sh`, or `20-dracut` without `noextract=` in `/etc/xbps.d/99-rasa.conf`.
8. **Never** generate `initramfs` with `--hostonly` or forget `fsync()` on the parent directory after `rename()` on FAT32.
9. **Never** delete `@vol_current` without first rotating it to `@vol_prev`.
10. **Never** set a subvolume received via `btrfs receive` to `ro=false` or upload streams without client-side encryption.

## 7. Detailed Implementation Roadmap (No Dates)

Each milestone is blocking: do not proceed to the next without meeting its **Validation Criteria**.

### Milestone 0: Reproducible QEMU/KVM Lab

* **Tasks:**
  * Create a QCOW2 disk (40 GB) with UEFI firmware (OVMF) and serial console (`ttyS0` / `-nographic`) to debug `initramfs`.
  * Create a QEMU launch script with QCOW2 snapshots to revert failed tests in seconds.
* **Validation Criteria:** The Void live ISO boots in UEFI inside QEMU with a working serial console, and you can restore the virtual disk in a single command.

### Milestone 1: Partitioning, Flat Btrfs (`squota`), and Base Void

* **Tasks:**
  * Partition GPT: FAT32 ESP (2–4 GB) + Btrfs (optionally over LUKS2) with `mkfs.btrfs -O squota`.
  * Create flat subvolumes (`@core_commit-0001`, `@temp_active`, `@home`, `@state`, `@vol_skeleton`, `@vol_current`, `@rasa_meta`) and create `@rasa_meta/boot.env`.
  * Install base Void (`base-system`, `btrfs-progs`, `dracut`, `limine`) into `@core_commit-0001` via `xbps-install -r`.
  * Configure user, create `Downloads` and `Scratch` in `@vol_skeleton` (user's `UID:GID`, `0700`), and seal it `ro`.
  * Install Limine on the ESP and create an initial direct entry to `@core_commit-0001`.
* **Validation Criteria:** Void boots with `runit`, login works, `btrfs subvolume list` shows a flat layout, and `btrfs qgroup show` confirms `squota` is active.

### Milestone 2: `initramfs` Module (`90rasa`), OverlayFS, and Restore Flow

* **Tasks:**
  * Configure `--no-hostonly` in `/etc/dracut.conf.d/90-rasa.conf`.
  * Write `dracut` module `90rasa` (ordered after `cryptsetup`/`udev` if LUKS2 is used): read `@rasa_meta/boot.env`, recreate `@temp_active/{upper,work}` + `btrfs qgroup limit`, rotate `@vol_current` → `@vol_prev` + `btrfs qgroup limit` if `restore=0`, mount OverlayFS (`metacopy=off,redirect_dir=off,index=off`), mount `@home` at `/sysroot/home`, mount `tmpfs` at `/var/cache` **before** bind-mounting `@state/xbps-cache`, bind-mount volatiles and `@state`, and hide `subvolid=5`.
  * Mark `@core_commit-0001` as `ro=true` and configure **Normal** and **Restore** entries in `limine.conf`.
* **Validation Criteria:**
  * Install `nmap` live, verify it works, reboot in **Normal** → `nmap` disappears from disk and from `xbps-query`.
  * Create a file in `~/Downloads` and `~/Documents`, reboot in **Normal** → `Documents` persists, `Downloads` is empty, and the old file exists in `@vol_prev`.
  * Create a file in `~/Downloads`, reboot in **Restore** → the file remains intact in `~/Downloads`.

### Milestone 3: `@state` Isolation, Identity, and `runit` Hardening

* **Tasks:**
  * Configure `@state` bind-mounts (`iwd`, `bluetooth`, `alsa`, `/var/lib/ssh-host-keys`, `log`, `/var/lib/rasa-identity`, `/var/cache/xbps`) and static symlinks `/etc/hostname` and `/etc/machine-id`.
  * Adjust `/etc/ssh/sshd_config` and `/etc/sv/sshd/run` to use `/var/lib/ssh-host-keys`.
  * Patch `/etc/runit/core-services/03-filesystems.sh` and `/etc/runit/shutdown.d/60-umount.sh`, and protect them along with `20-dracut` using `noextract=` in `/etc/xbps.d/99-rasa.conf`.
  * Confirm the ESP remains unmounted after boot.
* **Validation Criteria:**
  * `poweroff` and `reboot` complete without `target is busy`.
  * `ssh-keygen -A` and `sshd` work without `EBUSY`; `hostname` and `/etc/machine-id` read from `/var/lib/rasa-identity`.
  * Filling `~/Downloads` or `@temp_active` with `dd` hits its `squota` limit without hanging the system.

### Milestone 4: `rasa` Core (`tx`, `add`, `promote`, `audit`)

* **Tasks:**
  * Implement `flock` + `unshare -m` isolation and self-cleanup of orphaned `.tmp` items.
  * Implement `rasa tx` (`HEAD` cloning, clean `tmpfs` at `<tmp>/run`, `/etc/resolv.conf` `ro`, mounting `<tmp>/proc` after `unshare -mpfu`, abort and cleanup on non-zero exit code, `initramfs` regeneration detection with `--kver` and `--no-hostonly`, ESP copy with space check, `ro` sealing, atomic `limine.conf` update with parent directory `fsync`).
  * Implement `rasa status`, `rasa add`, `rasa promote` (bidirectional `xbps-query -m` diff + files/`0/0` whiteouts in `/etc` and `/usr/local` + `runsvdir` symlinks), and `rasa audit`.
* **Validation Criteria:**
  * Test `nmap` live, delete a file in `/etc`, and run `rasa promote` → reboot → both changes persist without carrying over junk from `@temp_active`.
  * Run `rasa tx false` → verify it aborts and leaves no `@core_commit-*.tmp`.
  * Chain two `rasa tx` runs back-to-back without rebooting → both commits are sealed linearly on top of `HEAD` and boot properly.

### Milestone 5: `rasa rebase`, History, Rollback, GC, and Volatile Rescue

* **Tasks:**
  * Write initial `rasa-spec/` (package lists, `services.list`, `sysusers.conf`, `overlay/`).
  * Implement `rasa rebase [--profile]` following the order: `base-files` → `sysusers.conf` → `/etc/shadow` migration → remaining packages → `overlay/` + `services.list`.
  * Implement `rasa list`, `rasa rollback`, `rasa gc --keep` (protecting `pin`, booted, default, and last synced), `rasa snapshot-home`, and `rasa restore-volatile` (preserving `UID:GID`).
* **Validation Criteria:**
  * Running `rasa rebase` produces a 100% clean bootable system where password login works, UID/GIDs in `/home` and `@state` match, and you can roll back bit-for-bit to the previous commit in Limine.
  * `rasa gc` frees space on Btrfs and the ESP without breaking Limine entries or remote chains.

### Milestone 6: Encrypted, Portable Remote Sync (`rasa push` / `rasa pull`)

* **Tasks:**
  * Implement `manifest.json` DAG, *keyframe* policy, and `btrfs send | zstd | age | rclone` pipeline verifying all exit codes and SHA-256 before renaming `.part`.
  * Implement `rasa pull` with cleanup of interrupted `btrfs receive` runs, SHA-256 verification, `/boot/` extraction to ESP, and injection of **local UUIDs** into `limine.conf`.
* **Validation Criteria:** Upload 3 commits (1 full + 2 incrementals) to a remote, create a **second empty VM with a different disk/UUID**, run `rasa pull` for the latest commit, and boot a bit-for-bit identical system without touching local identity.

### Milestone 7: Chaos Testing and Real Hardware Deployment

* **Tasks:**
  * **Simulated power loss:** `kill -9` QEMU during `rasa tx`, `rasa rebase`, and during boot; verify booting the previous commit and self-cleanup of `.tmp` and orphaned ESP directories.
  * **Edge-case tests:** verify `mv` and direct `rename(2)` behavior on `lowerdir` directories (`redirect_dir=off`), `runit-void` and `dracut` updates verifying `noextract=`, and `btrfs scrub` verification.
  * Integrate real hardware drivers/firmware into `rasa-spec/` and deploy to physical disk.
* **Validation Criteria:** All chaos tests pass without manual intervention and `btrfs scrub` reports 0 errors.