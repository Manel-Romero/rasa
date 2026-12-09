# rasa

**Rasa** is a minimalist, immutable layered Linux architecture built on **Void Linux** (`xbps` + `runit`), flat **Btrfs** (`squota`), **OverlayFS**, **dracut**, and **Limine** — managed through the **`rasa`** CLI.

You get the speed and simplicity of native Void without giving up a 100% read-only core, zero-drift transactional updates, bit-for-bit rollbacks, or encrypted remote replication. Install packages on the fly with `xbps-install`, test freely, and reboot back to a clean slate.

---

## Core Idea

- **100% immutable core (`ro`), live flexibility:** The base system (`/usr`, `/etc`, `/var/db/xbps`, `/boot`) lives in a read-only Btrfs subvolume (`@core_commit-NNNN`). At boot, `dracut` (`90rasa`) layers an ephemeral disk-backed `upperdir` (`@temp_active`) over it via OverlayFS. Live `xbps-install` runs work natively and vanish on the next Normal reboot.
- **Zero state drift (Hybrid model):** `@temp_active/upper` is **never** merged raw into the core. New commits are always built cleanly on top of `@core_commit-HEAD` via isolated transactions (`rasa tx`), interactive promotion of approved changes (`rasa promote`), or a pristine from-scratch rebuild (`rasa rebase`).
- **Declarative spec in plain text:** Package lists (with swappable profiles), `runit` services, fixed `UID`/`GID` definitions (`sysusers.conf`), and custom `/etc` + `/usr/local` overrides live in `@rasa_meta/rasa-spec/` (Git-versioned).
- **Bit-for-bit history & rollbacks:** Every commit is an independent read-only Btrfs subvolume paired with its own versioned `vmlinuz` + portable (`--no-hostonly`) `initramfs` in the ESP and boot entries in **Limine**.
- **Persistent vs. volatile user space with a safety net:** `/home` is persistent (with Btrfs snapshots), while `~/Downloads` and `~/Scratch` reset on every **Normal** boot — rotating the previous session to `@vol_prev` for 1-boot recovery, or staying intact when booting into **Restore** mode (`rasa.restore=1`).
- **Encrypted, portable replication:** `rasa push` and `rasa pull` stream full and incremental commits (`btrfs send`/`receive`) compressed with `zstd` and client-side encrypted with `age`, bootable bit-for-bit on different hardware while keeping local machine identity isolated in `@state`.

---

## Layout Overview

Strictly flat Btrfs subvolume layout directly under `subvolid=5` (no nested subvolumes; `subvolid=5` and the 2–4 GB FAT32 ESP remain unmounted during normal operation):

```text
Btrfs Pool (subvolid=5, compress=zstd:3, squota, optional LUKS2)
├── @core_commit-0001   # Read-only immutable commits (the ARK; includes /var/db/xbps & /boot)
├── @core_commit-0002
├── @temp_active        # Ephemeral RW OverlayFS upper/ & work/ (wiped on boot, squota-capped)
├── @home               # Persistent user data (/home)
├── @snapshots_home_*   # Point-in-time RO snapshots of @home
├── @state              # Local machine state & identity (iwd, ssh-host-keys, hostname, machine-id, xbps-cache, logs)
├── @vol_skeleton       # RO empty template for ~/Downloads & ~/Scratch (0700, user UID:GID)
├── @vol_current        # RW bind-mounted to ~/Downloads & ~/Scratch (rotates on Normal boot, kept on Restore)
├── @vol_prev           # RO 1-boot safety net of previous @vol_current
└── @rasa_meta          # config.toml, remote.json, boot.env, rasa-spec/ (Git), and manifests/*.json
```

---

## CLI (`rasa`)

| Command                     | Description                                                                                                                                                                              |
| :-------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `rasa status`               | Shows booted commit, current `HEAD`, boot mode (`Normal`/`Restore`), and summary diff in `@temp_active/upper`.                                                                           |
| `rasa tx [--rebuild-initramfs] [-m <msg>] <cmd \| shell>` | Runs an isolated transactional update/command on a virgin clone of `HEAD` (auto-aborts on non-zero exit).                                                               |
| `rasa add <pkg...>`                                      | Appends package(s) to `rasa-spec/packages/custom.list` and runs `rasa tx xbps-install -Sy <pkg...>`.                                                                     |
| `rasa promote`                                           | Interactively extracts added/removed packages, `/etc` & `/usr/local` edits/deletions, and `runsvdir` changes from `@temp_active` into `rasa-spec/` and commits them cleanly onto `HEAD`. |
| `rasa rebase [--profile P]`                              | Rebuilds a 100% pristine commit from scratch using `rasa-spec/`, migrating `/etc/passwd`, `/etc/group`, and `/etc/shadow` from `@core_commit-HEAD` and applying fixed `UID`/`GID`s.      |
| `rasa audit`                                             | Cross-checks `xbps-pkgdb -a` and `rasa-spec/overlay/` against the `ro` core to detect drift or orphaned files.                                                           |
| `rasa doctor [--scrub]`                                  | Verifies system health, Btrfs `squota` limits, subvolume layout, ESP integrity, and optionally runs `btrfs scrub`.                                                       |
| `rasa list`                                              | Lists local commits, exclusive size, date, message, and state (booted / default / pinned / synced).                                                                      |
| `rasa rollback <id>`                                     | Sets `<id>` as the default entry in `limine.conf` (optional `--snapshot-home`).                                                                                          |
| `rasa pin <id>` / `unpin`                                | Marks or unmarks a commit as pinned so `rasa gc` never prunes it.                                                                                                        |
| `rasa gc --keep <N>`                                     | Prunes old commits and ESP artifacts while protecting pinned, booted, default, and last remote-synced commits.                                                           |
| `rasa restore-volatile`                                  | Inspects or recovers files from `@vol_prev` back into `~/Downloads` (preserving `UID:GID`).                                                                              |
| `rasa snapshot-home [name]`                              | Creates an instant read-only snapshot of `@home`.                                                                                                                        |
| `rasa remote-init <remote> <age_pubkey> <age_identity>`  | Configures the `rclone` remote, `age` public key, and `age` identity key path in `@rasa_meta/remote.json`.                                                               |
| `rasa push [id]`             | Streams client-side encrypted (`zstd` + `age`) full/incremental commits to remote storage via `btrfs send` (uses `/root/.config/rclone/rclone.conf` when run as `root`, or `RCLONE_CONFIG`). |
| `rasa pull <id>`             | Downloads commit chain, verifies SHA-256, decrypts, applies `btrfs receive`, updates ESP, and registers in Limine with local UUIDs (carries over `/etc/passwd`, `/etc/group`, `/etc/shadow` from `@core_commit-*` unless rebased locally). |

---

## Daily Workflow

```sh
# 1. Experiment natively on the live system (writes land in @temp_active)
cd ~/Scratch
sudo xbps-install -S nmap cmake
# ...compile, test, edit /etc, break things...

# 2. Check what changed in the live session before rebooting
rasa status

# 3. Promote only what you actually want (interactive, git add -p style)
sudo rasa promote

# Or apply updates / new packages cleanly in an isolated transaction
sudo rasa add ripgrep
sudo rasa tx xbps-install -Su

# Or rebuild a 100% clean system from your declarative spec
sudo rasa rebase --profile desktop-sway

# 4. Optionally back up the new commit encrypted to remote storage
sudo rasa push

# 5. Reboot into the new commit (Normal resets @temp_active and rotates volatiles to @vol_prev)
sudo reboot
```

Forgot a file in `~/Downloads` or `~/Scratch` before rebooting? Select the **Restore** entry in Limine (`rasa.restore=1`) to keep `@vol_current` intact, or pull it back after a Normal boot with `rasa restore-volatile`.

---

## Trade-offs

Rasa optimizes for **zero drift, native Void speed, and clean operational boundaries**, with a few explicit design trade-offs:

- **Rolling release on rebase vs. bit-for-bit commits:** Because `xbps` does not pin package hashes like Nix, running `rasa rebase` months later pulls newer package versions from Void repos. Once sealed, however, every `@core_commit-NNNN` is preserved and replicable bit-for-bit via `btrfs send`/`receive`.
- **Ephemeral root, cushioned volatiles:** Uncommitted changes in `@temp_active` vanish on reboot by design. `~/Downloads` and `~/Scratch` wipe on Normal boot too, but keep a single-boot rescue copy in `@vol_prev`.
- **Larger ESP (2–4 GB):** Because FAT32 does not support hardlinks, each commit keeps its own versioned `vmlinuz` and `--no-hostonly` `initramfs` (~50–80 MB per commit).
- **OverlayFS (`redirect_dir=off`):** Required for clean promotion and predictable `upperdir` semantics; direct `rename(2)` syscalls on directories from the read-only `lowerdir` return `EXDEV` (handled transparently by standard tools like `mv`).

For the full technical specification, `dracut` (`90rasa`) boot sequence, isolation rules, and implementation roadmap, see **[ARCHITECTURE.md](./ARCHITECTURE.md)**. For step-by-step real hardware installation instructions, see **[INSTALL.md](./INSTALL.md)**.

---

A nod to [Rasa by oktobernatt](http://www.youtube.com/watch?v=DKXp5uw_YZ8).

Every boot layers a fresh `@temp_active` over your sealed `@core_commit-*` — the previous session stays behind. There is no coin toss. And if it isn't promoted into `rasa-spec/` or stored in `@home` / `@state`, it doesn't survive the reboot.
