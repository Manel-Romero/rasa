use crate::bail;
use crate::boot;
use crate::btrfs;
use crate::config::{CmdlineInfo, CommitManifest, RasaConfig, run_capture};
use crate::error::{RasaError, Result};
use crate::fs_copy;
use crate::lock_ns::RasaContext;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

fn load_manifests(pool_mnt: &Path) -> Result<Vec<(PathBuf, CommitManifest)>> {
    let dir = pool_mnt.join("@rasa_meta/manifests");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            let raw = fs::read_to_string(&path)
                .map_err(|e| RasaError::io(format!("Reading manifest {}", path.display()), e))?;
            let m: CommitManifest = serde_json::from_str(&raw)
                .map_err(|e| RasaError::json(format!("Parsing manifest {}", path.display()), e))?;
            out.push((path, m));
        }
    }
    Ok(out)
}

fn parse_qgroup_exclusive_sizes(out: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut excl_idx: Option<usize> = None;
    let mut path_idx: Option<usize> = None;

    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();

        if excl_idx.is_none() {
            let e = cols
                .iter()
                .position(|c| c.eq_ignore_ascii_case("excl") || c.eq_ignore_ascii_case("exclusive"));
            let p = cols.iter().position(|c| c.eq_ignore_ascii_case("path"));
            if let (Some(e_i), Some(p_i)) = (e, p) {
                excl_idx = Some(e_i);
                path_idx = Some(p_i);
            }
            continue;
        }

        if cols.iter().all(|w| w.chars().all(|c| c == '-')) {
            continue;
        }

        if let (Some(e_i), Some(p_i)) = (excl_idx, path_idx)
            && let (Some(excl), Some(path)) = (cols.get(e_i), cols.get(p_i))
            && let Some(id) = path.strip_prefix("@core_")
        {
            map.insert(id.to_string(), (*excl).to_string());
        }
    }
    map
}

fn qgroup_exclusive_sizes(pool_mnt: &Path) -> HashMap<String, String> {
    let Some(pool_str) = pool_mnt.to_str() else {
        return HashMap::new();
    };
    if let Ok(out) = run_capture("btrfs", &["qgroup", "show", pool_str]) {
        return parse_qgroup_exclusive_sizes(&out);
    }
    HashMap::new()
}

pub fn cmd_list(ctx: &RasaContext, cmdline: &CmdlineInfo) -> Result<()> {
    let commits = btrfs::list_core_commits(&ctx.cfg.pool_mnt)?;
    let manifests: HashMap<String, CommitManifest> = load_manifests(&ctx.cfg.pool_mnt)?
        .into_iter()
        .map(|(_, m)| (m.id.clone(), m))
        .collect();
    let sizes = qgroup_exclusive_sizes(&ctx.cfg.pool_mnt);
    let default_commit = boot::read_limine_default_commit(&ctx.cfg);
    let last_synced = fs::read_to_string(ctx.cfg.pool_mnt.join("@rasa_meta/last_synced"))
        .ok()
        .map(|s| s.trim().to_string());

    println!(
        "{:<13} {:<10} {:<20} {:<24} MESSAGE",
        "COMMIT", "EXCL", "DATE", "STATE"
    );
    for (_, id, _) in commits {
        let excl = sizes.get(&id).map(|s| s.as_str()).unwrap_or("-");
        let (date, msg, pinned, is_full) = match manifests.get(&id) {
            Some(m) => (
                m.created_at.as_str(),
                m.message.as_str(),
                m.pinned,
                m.is_full,
            ),
            None => ("-", "(no manifest)", false, false),
        };
        let mut flags = Vec::new();
        if cmdline.booted_commit.as_deref() == Some(id.as_str()) {
            flags.push("booted");
        }
        if default_commit.as_deref() == Some(id.as_str()) {
            flags.push("default");
        }
        if pinned {
            flags.push("pinned");
        }
        if last_synced.as_deref() == Some(id.as_str()) {
            flags.push("synced");
        }
        if is_full {
            flags.push("keyframe");
        }
        let state_str = if flags.is_empty() {
            "-".to_string()
        } else {
            flags.join(",")
        };
        println!("{:<13} {:<10} {:<20} {:<24} {}", id, excl, date, state_str, msg);
    }
    Ok(())
}

pub fn cmd_rollback(ctx: &RasaContext, target_id: &str, snapshot_home: bool) -> Result<()> {
    let id = btrfs::normalize_commit_id(target_id)?;
    let subvol = ctx.cfg.pool_mnt.join(format!("@core_{}", id));
    if !subvol.is_dir() {
        bail!("@core_{} does not exist", id);
    }
    let esp_dir = ctx.cfg.efi_mnt.join("rasa").join(&id);
    if !esp_dir.join("vmlinuz").exists() || !esp_dir.join("initramfs").exists() {
        bail!("Missing vmlinuz/initramfs in ESP for {}", id);
    }

    if snapshot_home {
        cmd_snapshot_home(&ctx.cfg, Some(&format!("pre-rollback-{}", id)))?;
    }

    boot::regenerate_limine_conf(ctx, &id)?;
    btrfs::filesystem_sync(&ctx.cfg.pool_mnt)?;
    println!("[rasa] Rollback set: {} is now the default entry in Limine.", id);
    Ok(())
}

pub fn cmd_pin(cfg: &RasaConfig, target_id: &str, pin: bool) -> Result<()> {
    let id = btrfs::normalize_commit_id(target_id)?;
    let manifest_path = cfg
        .pool_mnt
        .join("@rasa_meta/manifests")
        .join(format!("{}.json", id));
    if !manifest_path.exists() {
        bail!("No manifest exists for {}", id);
    }
    let raw = fs::read_to_string(&manifest_path)?;
    let mut m: CommitManifest = serde_json::from_str(&raw)
        .map_err(|e| RasaError::json(format!("Parsing manifest {}", manifest_path.display()), e))?;
    m.pinned = pin;
    let json = serde_json::to_string_pretty(&m).map_err(|e| {
        RasaError::json(format!("Serializing manifest {}", manifest_path.display()), e)
    })?;
    crate::config::write_atomic_with_dir_fsync(&manifest_path, json.as_bytes())?;
    println!(
        "[rasa] Commit {} {}.",
        id,
        if pin { "pinned" } else { "unpinned" }
    );
    Ok(())
}

pub fn cmd_gc(ctx: &RasaContext, cmdline: &CmdlineInfo, keep: usize) -> Result<()> {
    let commits = btrfs::list_core_commits(&ctx.cfg.pool_mnt)?;
    let manifests = load_manifests(&ctx.cfg.pool_mnt)?;
    let default_commit = boot::read_limine_default_commit(&ctx.cfg);
    let last_synced_path = ctx.cfg.pool_mnt.join("@rasa_meta/last_synced");
    let last_synced = match fs::read_to_string(&last_synced_path) {
        Ok(s) => {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(RasaError::io(
                format!("Reading {}", last_synced_path.display()),
                e,
            ));
        }
    };

    let mut protected = BTreeSet::new();
    for (_, id, _) in commits.iter().rev().take(keep) {
        protected.insert(id.clone());
    }
    if let Some(b) = &cmdline.booted_commit {
        protected.insert(b.clone());
    }
    if let Some(d) = &default_commit {
        protected.insert(d.clone());
    }
    if let Some(s) = &last_synced {
        protected.insert(s.clone());
    }
    for (_, m) in &manifests {
        if m.pinned {
            protected.insert(m.id.clone());
        }
    }

    let mut remaining = Vec::new();
    let mut to_delete = Vec::new();
    for (_, id, path) in &commits {
        if protected.contains(id) {
            remaining.push(id.clone());
        } else {
            to_delete.push((id.clone(), path.clone()));
        }
    }

    let primary = default_commit
        .filter(|d| remaining.iter().any(|r| r == d))
        .or_else(|| remaining.last().cloned())
        .ok_or_else(|| RasaError::msg("No commits remaining after gc"))?;

    let mut deleted = 0usize;
    let mut delete_err: Option<RasaError> = None;
    for (id, path) in &to_delete {
        eprintln!("[rasa gc] Purging {}...", id);
        if let Err(e) = btrfs::set_ro(path, false) {
            delete_err = Some(RasaError::msg(format!(
                "Failed unsealing {} during gc (deleted {} commits): {}",
                id, deleted, e
            )));
            break;
        }
        if let Err(e) = btrfs::delete_subvolume(path) {
            let _ = btrfs::set_ro(path, true);
            delete_err = Some(RasaError::msg(format!(
                "Failed deleting subvolume {} during gc (deleted {} commits): {}",
                id, deleted, e
            )));
            break;
        }
        let esp_dir = ctx.cfg.efi_mnt.join("rasa").join(id);
        if esp_dir.is_dir() {
            if let Err(e) = fs::remove_dir_all(&esp_dir) {
                delete_err = Some(RasaError::io(
                    format!(
                        "removing ESP directory {} during gc (deleted {} commits)",
                        esp_dir.display(),
                        deleted
                    ),
                    e,
                ));
                break;
            }
        }
        let manifest_path = ctx
            .cfg
            .pool_mnt
            .join("@rasa_meta/manifests")
            .join(format!("{}.json", id));
        if manifest_path.exists() {
            if let Err(e) = fs::remove_file(&manifest_path) {
                delete_err = Some(RasaError::io(
                    format!(
                        "removing manifest {} during gc (deleted {} commits)",
                        manifest_path.display(),
                        deleted
                    ),
                    e,
                ));
                break;
            }
        }
        deleted += 1;
    }

    if let Some(err) = delete_err {
        let _ = boot::regenerate_limine_conf(ctx, &primary);
        let _ = btrfs::filesystem_sync(&ctx.cfg.pool_mnt);
        return Err(err);
    }

    boot::regenerate_limine_conf(ctx, &primary)?;
    btrfs::filesystem_sync(&ctx.cfg.pool_mnt)?;
    println!("[rasa gc] Deleted {} old commits.", deleted);
    Ok(())
}

/// Validates a user-supplied `@home` snapshot label as a single safe path component.
fn validate_snapshot_label(label: &str) -> Result<()> {
    if label.is_empty() {
        bail!("Snapshot label cannot be empty");
    }
    if label == "." || label == ".." {
        bail!("Snapshot label cannot be '.' or '..'");
    }
    if label
        .chars()
        .any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control() || c.is_whitespace())
    {
        bail!(
            "Snapshot label '{}' contains invalid characters (path separators, whitespace, or control characters are not allowed)",
            label
        );
    }
    Ok(())
}

pub fn cmd_snapshot_home(cfg: &RasaConfig, label: Option<&str>) -> Result<()> {
    let home = cfg.pool_mnt.join("@home");
    if !home.is_dir() {
        bail!("@home does not exist in pool");
    }
    let suffix = match label {
        Some(l) => {
            validate_snapshot_label(l)?;
            l.to_string()
        }
        None => crate::config::utc_timestamp_compact(),
    };
    let snap_name = format!("@snapshots_home_{}", suffix);
    let dst = cfg.pool_mnt.join(&snap_name);
    btrfs::snapshot_rw(&home, &dst)?;
    btrfs::set_ro(&dst, true)?;
    println!("[rasa] @home snapshot created: {}", snap_name);
    Ok(())
}

fn resolve_user_from_passwd(
    passwd_path: &Path,
    username: &str,
) -> Result<(u32, u32, std::path::PathBuf)> {
    let content = fs::read_to_string(passwd_path).map_err(|e| {
        RasaError::msg(format!(
            "Failed to read {} to resolve user '{}': {}",
            passwd_path.display(),
            username,
            e
        ))
    })?;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 6 && fields[0] == username {
            let uid: u32 = fields[2].parse().map_err(|_| {
                RasaError::msg(format!("Invalid UID in passwd for user '{}'", username))
            })?;
            let gid: u32 = fields[3].parse().map_err(|_| {
                RasaError::msg(format!("Invalid GID in passwd for user '{}'", username))
            })?;
            let home_dir = fields[5];
            if home_dir.is_empty() {
                bail!("Empty home directory in passwd for user '{}'", username);
            }
            return Ok((uid, gid, std::path::PathBuf::from(home_dir)));
        }
    }
    Err(RasaError::msg(format!(
        "User '{}' not found in {}",
        username,
        passwd_path.display()
    )))
}

fn validate_relative_path(rel: &str) -> Result<&Path> {
    let p = Path::new(rel);
    if rel.is_empty()
        || !p
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        bail!(
            "Invalid volatile restore path '{}': must be a relative path with normal components only",
            rel
        );
    }
    Ok(p)
}

fn restore_volatile_entry(
    src: &Path,
    dst_dir: &Path,
    clean_rel: &Path,
    uid: u32,
    gid: u32,
) -> Result<PathBuf> {
    let dst_dir_fd = fs_copy::open_dir_nofollow(dst_dir, true)?;
    let target_parent_fd = match clean_rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs_copy::open_or_create_rel_dir_owned(dst_dir_fd.as_raw_fd(), p, uid, gid)?
        }
        _ => dst_dir_fd,
    };
    let file_name = clean_rel
        .file_name()
        .ok_or_else(|| RasaError::msg("Invalid path"))?;
    let dst = dst_dir.join(clean_rel);
    fs_copy::copy_preserving_owner_at(src, target_parent_fd.as_raw_fd(), file_name, uid, gid)?;
    Ok(dst)
}

pub fn cmd_restore_volatile(cfg: &RasaConfig, target: Option<&str>, list_only: bool) -> Result<()> {
    let vol_prev = cfg.pool_mnt.join("@vol_prev");
    if !vol_prev.is_dir() {
        bail!("@vol_prev does not exist (no backup from previous boot)");
    }

    let user = read_boot_env_user(&cfg.pool_mnt)?;
    let (uid, gid, home_dir) = resolve_user_from_passwd(Path::new("/etc/passwd"), &user)?;

    if list_only || target.is_none() {
        println!("Contents of @vol_prev:");
        if let Ok(entries) = fs::read_dir(&vol_prev) {
            for e in entries.flatten() {
                if e.path().is_dir() {
                    list_recursive(&e.path(), &vol_prev);
                }
            }
        }
        return Ok(());
    }

    let rel = target.unwrap();
    let clean = validate_relative_path(rel)?;
    let src = if vol_prev.join(clean).exists() {
        vol_prev.join(clean)
    } else {
        let mut found = None;
        if let Ok(entries) = fs::read_dir(&vol_prev) {
            for e in entries.flatten() {
                let cand = e.path().join(clean);
                if cand.exists() {
                    found = Some(cand);
                    break;
                }
            }
        }
        found.ok_or_else(|| RasaError::msg(format!("'{}' does not exist in @vol_prev", rel)))?
    };

    let dst_dir = home_dir.join(&cfg.volatile_restore_subdir);
    let dst = restore_volatile_entry(&src, &dst_dir, clean, uid, gid)?;
    println!(
        "[rasa] Restored '{}' to {} (UID:GID={}:{})",
        rel,
        dst.display(),
        uid,
        gid
    );
    Ok(())
}

fn list_recursive(dir: &Path, base: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let rel = p.strip_prefix(base).unwrap_or(&p);
            println!("  {}", rel.display());
            if p.is_dir() {
                list_recursive(&p, base);
            }
        }
    }
}

#[cfg(test)]
fn copy_preserving_owner(src: &Path, dst: &Path, uid: u32, gid: u32) -> Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| RasaError::msg("Invalid destination path"))?;
    let file_name = dst
        .file_name()
        .ok_or_else(|| RasaError::msg("Invalid destination file name"))?;
    let parent_fd = fs_copy::open_dir_nofollow(parent, false)?;
    fs_copy::copy_preserving_owner_at(src, parent_fd.as_raw_fd(), file_name, uid, gid)
}

fn read_boot_env_user(pool_mnt: &Path) -> Result<String> {
    let path = pool_mnt.join("@rasa_meta/boot.env");
    let content = fs::read_to_string(&path)?;
    for line in content.lines() {
        if let Some(v) = line.trim().strip_prefix("RASA_USER=") {
            return Ok(v.trim_matches('"').trim_matches('\'').to_string());
        }
    }
    Err(RasaError::msg(
        "RASA_USER not defined in @rasa_meta/boot.env",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rasa_history_test_{}_{}", name, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_qgroup_standard_output() {
        let out = "\
Qgroupid    Referenced    Exclusive   Path
--------    ----------    ---------   ----
0/5           16.00KiB     16.00KiB   <toplevel>
0/256          4.12GiB     12.34MiB   @core_20250101_120000
0/257          4.50GiB    256.00MiB   @core_20250102_120000
";
        let sizes = parse_qgroup_exclusive_sizes(out);
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes.get("20250101_120000").map(String::as_str), Some("12.34MiB"));
        assert_eq!(sizes.get("20250102_120000").map(String::as_str), Some("256.00MiB"));
    }

    #[test]
    fn parse_qgroup_reordered_and_short_headers() {
        let out = "\
# warning: qgroup data may be out of date
path qgroupid rfer excl
---- -------- ---- ----
@core_abc 0/300 1.00GiB 42.00MiB
@home 0/301 2.00GiB 2.00GiB
";
        let sizes = parse_qgroup_exclusive_sizes(out);
        assert_eq!(sizes.len(), 1);
        assert_eq!(sizes.get("abc").map(String::as_str), Some("42.00MiB"));
    }

    #[test]
    fn validate_relative_path_rejects_traversal_and_absolute() {
        assert!(validate_relative_path("").is_err());
        assert!(validate_relative_path(".").is_err());
        assert!(validate_relative_path("./foo").is_err());
        assert!(validate_relative_path("..").is_err());
        assert!(validate_relative_path("../etc/passwd").is_err());
        assert!(validate_relative_path("a/../b").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert_eq!(
            validate_relative_path("foo/bar.txt").unwrap(),
            Path::new("foo/bar.txt")
        );
    }

    #[test]
    fn resolve_user_from_passwd_parses_and_errors() {
        let dir = temp_test_dir("passwd");
        let passwd = dir.join("passwd");
        fs::write(
            &passwd,
            "root:x:0:0:root:/root:/bin/bash\n\
             alice:x:1005:1006:Alice:/srv/users/alice:/bin/zsh\n",
        )
        .unwrap();

        let (uid, gid, home) = resolve_user_from_passwd(&passwd, "alice").unwrap();
        assert_eq!(uid, 1005);
        assert_eq!(gid, 1006);
        assert_eq!(home, Path::new("/srv/users/alice"));
        assert!(resolve_user_from_passwd(&passwd, "missing").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_preserving_owner_rejects_symlink_dst_and_intermediate() {
        let dir = temp_test_dir("symlink_dst");
        let src = dir.join("src.txt");
        fs::write(&src, "hello").unwrap();

        let real_target = dir.join("real.txt");
        fs::write(&real_target, "keep").unwrap();

        let dst_link = dir.join("dst_link");
        std::os::unix::fs::symlink(&real_target, &dst_link).unwrap();
        assert!(copy_preserving_owner(&src, &dst_link, 1000, 1000).is_err());
        assert_eq!(fs::read_to_string(&real_target).unwrap(), "keep");

        let real_dir = dir.join("real_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = dir.join("sym_dir");
        std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
        let nested_dst = sym_dir.join("nested.txt");
        assert!(copy_preserving_owner(&src, &nested_dst, 1000, 1000).is_err());
        assert!(!real_dir.join("nested.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_snapshot_label_accepts_valid_and_rejects_invalid() {
        assert!(validate_snapshot_label("pre-upgrade").is_ok());
        assert!(validate_snapshot_label("2025_01_01").is_ok());
        assert!(validate_snapshot_label("v1.2").is_ok());
        assert!(validate_snapshot_label("backup..1").is_ok());

        assert!(validate_snapshot_label("").is_err());
        assert!(validate_snapshot_label(".").is_err());
        assert!(validate_snapshot_label("..").is_err());
        assert!(validate_snapshot_label("a/b").is_err());
        assert!(validate_snapshot_label("../escape").is_err());
        assert!(validate_snapshot_label("a\\b").is_err());
        assert!(validate_snapshot_label("a\0b").is_err());
        assert!(validate_snapshot_label("a\nb").is_err());
        assert!(validate_snapshot_label("a b").is_err());
        assert!(validate_snapshot_label("a\tb").is_err());
    }

    #[test]
    fn load_manifests_fails_on_corrupt_json() {
        let dir = temp_test_dir("corrupt_manifest");
        let manifests_dir = dir.join("@rasa_meta/manifests");
        fs::create_dir_all(&manifests_dir).unwrap();
        fs::write(manifests_dir.join("bad.json"), "{not valid json").unwrap();

        let err = load_manifests(&dir).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("bad.json"), "unexpected error: {}", msg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_volatile_entry_preserves_relative_subdirs() {
        let dir = temp_test_dir("restore_subdirs");
        let src = dir.join("vol_prev/etc/app/sub/cfg.toml");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "key = 1\n").unwrap();

        let dst_dir = dir.join("home/user/volatile_restore");
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let clean_rel = Path::new("etc/app/sub/cfg.toml");

        let dst = restore_volatile_entry(&src, &dst_dir, clean_rel, uid, gid).unwrap();
        assert_eq!(dst, dst_dir.join("etc/app/sub/cfg.toml"));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "key = 1\n");
        assert!(!dst_dir.join("cfg.toml").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
