use crate::boot;
use crate::btrfs;
use crate::error::{RasaError, Result};
use crate::fs_copy::{self, CopyOptions, DeferredDirMeta};
use crate::lock_ns::RasaContext;
use crate::spec;
use crate::tx::run_in_isolated_chroot;
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
enum FileOp {
    Put(String, PathBuf),       // rel_path (e.g. "etc/foo"), src_in_upper
    OpaqueDir(String, PathBuf), // rel_path of opaque upper dir, src_in_upper
    Whiteout(String),           // rel_path to delete
}

/// Extracts the package name from an XBPS `pkgver` string (e.g. `"foo-bar-1.0_1"` -> `"foo-bar"`).
pub fn parse_pkgver_name(pkgver: &str) -> &str {
    pkgver
        .rsplit_once('-')
        .map(|(name, _)| name)
        .unwrap_or(pkgver)
}

fn explicit_packages(root: Option<&Path>) -> Result<BTreeSet<String>> {
    let mut cmd = Command::new("xbps-query");
    if let Some(r) = root {
        cmd.arg("-r").arg(r);
    }
    cmd.arg("-m");
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(RasaError::msg("xbps-query -m failed"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut pkgs = BTreeSet::new();
    for line in stdout.lines() {
        let pkgver = line.trim();
        if pkgver.is_empty() {
            continue;
        }
        let name = parse_pkgver_name(pkgver);
        if !name.is_empty() {
            pkgs.insert(name.to_string());
        }
    }
    Ok(pkgs)
}

fn is_opaque_dir(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let Ok(c_attr) = CString::new("trusted.overlay.opaque") else {
        return false;
    };
    let mut buf = [0u8; 8];
    let len = unsafe {
        libc::lgetxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if len <= 0 {
        return false;
    }
    let val = &buf[..len as usize];
    val == b"y" || val == b"y\0"
}

fn scan_upper_dir(upper_root: &Path, sub: &str, out: &mut Vec<FileOp>) -> Result<()> {
    let dir = upper_root.join(sub);
    if !dir.exists() {
        return Ok(());
    }
    walk_upper(upper_root, &dir, out)
}

fn walk_upper(upper_root: &Path, cur: &Path, out: &mut Vec<FileOp>) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)?
        .map(|res| res.map(|e| e.path()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        let rel = path
            .strip_prefix(upper_root)
            .unwrap()
            .to_string_lossy()
            .to_string();

        // Ignore ephemeral network/xbps files in /etc if not relevant
        if rel == "etc/resolv.conf" || rel == "etc/.pwd.lock" {
            continue;
        }

        let ft = meta.file_type();
        if ft.is_char_device() && meta.rdev() == 0 {
            out.push(FileOp::Whiteout(rel));
        } else if ft.is_dir() {
            if is_opaque_dir(&path) {
                out.push(FileOp::OpaqueDir(rel, path.clone()));
            }
            walk_upper(upper_root, &path, out)?;
        } else {
            out.push(FileOp::Put(rel, path));
        }
    }
    Ok(())
}

fn ask_confirm(prompt: &str, auto_yes: bool) -> Result<Option<bool>> {
    if auto_yes {
        println!("{} [auto-yes]", prompt);
        return Ok(Some(true));
    }
    loop {
        print!("{} [y/n/q]: ", prompt);
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => return Ok(Some(true)),
            "n" | "no" | "" => return Ok(Some(false)),
            "q" | "quit" => return Ok(None),
            _ => println!("Please answer 'y', 'n', or 'q'."),
        }
    }
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

const PROMOTE_COPY_OPTS: CopyOptions = CopyOptions {
    preserve_owner: true,
    preserve_mode: true,
    preserve_times: true,
    create_parents: true,
    replace_existing: true,
};

fn apply_file_ops_to_root(approved_files: &[FileOp], dst_root: &Path) -> Result<()> {
    let mut deferred_dir_meta: Vec<DeferredDirMeta> = Vec::new();
    for op in approved_files {
        match op {
            FileOp::Put(rel, src) | FileOp::OpaqueDir(rel, src) => {
                fs_copy::copy_entry_safe_deferred(
                    src,
                    dst_root,
                    Path::new(rel),
                    PROMOTE_COPY_OPTS,
                    &mut deferred_dir_meta,
                )?;
            }
            FileOp::Whiteout(rel) => {
                remove_path_if_exists(&dst_root.join(rel))?;
            }
        }
    }
    fs_copy::restore_deferred_dir_meta(deferred_dir_meta)
}

fn apply_file_ops_to_spec_overlay(
    approved_files: &[FileOp],
    overlay_dir: &Path,
) -> Result<(Vec<String>, Vec<String>, bool)> {
    let mut svc_add = Vec::new();
    let mut svc_rem = Vec::new();
    let mut clear_services = false;
    let mut deferred_dir_meta: Vec<DeferredDirMeta> = Vec::new();
    for op in approved_files {
        match op {
            FileOp::Put(rel, src) => {
                if let Some(svc) = rel.strip_prefix("etc/runit/runsvdir/default/") {
                    svc_add.push(svc.to_string());
                } else {
                    fs_copy::copy_entry_safe_deferred(
                        src,
                        overlay_dir,
                        Path::new(rel),
                        PROMOTE_COPY_OPTS,
                        &mut deferred_dir_meta,
                    )?;
                }
            }
            FileOp::OpaqueDir(rel, src) => {
                if rel == "etc/runit/runsvdir/default" {
                    clear_services = true;
                    svc_add.clear();
                    svc_rem.clear();
                } else if !rel.starts_with("etc/runit/runsvdir/default/") {
                    fs_copy::copy_entry_safe_deferred(
                        src,
                        overlay_dir,
                        Path::new(rel),
                        PROMOTE_COPY_OPTS,
                        &mut deferred_dir_meta,
                    )?;
                }
            }
            FileOp::Whiteout(rel) => {
                if let Some(svc) = rel.strip_prefix("etc/runit/runsvdir/default/") {
                    svc_rem.push(svc.to_string());
                } else {
                    remove_path_if_exists(&overlay_dir.join(rel))?;
                }
            }
        }
    }
    fs_copy::restore_deferred_dir_meta(deferred_dir_meta)?;
    Ok((svc_add, svc_rem, clear_services))
}

fn rollback_spec_dir(spec_dir: &Path, spec_bak: &Path, spec_existed: bool) {
    let mut failed_os = spec_dir.as_os_str().to_os_string();
    failed_os.push(".failed");
    let spec_failed = PathBuf::from(failed_os);

    if spec_failed.exists() {
        let _ = fs::remove_dir_all(&spec_failed);
    }
    if spec_dir.exists() {
        let _ = fs::rename(spec_dir, &spec_failed);
    }
    if spec_existed && spec_bak.exists() {
        let _ = fs::rename(spec_bak, spec_dir);
    }
    if spec_failed.exists() {
        let _ = fs::remove_dir_all(&spec_failed);
    }
}

pub fn cmd_promote(ctx: &RasaContext, auto_yes: bool) -> Result<()> {
    let (_, head_id, head_path) = btrfs::head_commit(&ctx.cfg.pool_mnt)?;
    let cmdline = crate::config::parse_cmdline();
    if let Some(ref booted) = cmdline.booted_commit
        && booted != &head_id
    {
        return Err(RasaError::msg(format!(
            "Cannot promote while booted into non-HEAD commit '{}' (HEAD is '{}'); reboot into HEAD or rollback first",
            booted, head_id
        )));
    }

    let upper_root = ctx.cfg.pool_mnt.join("@temp_active/upper");
    if !upper_root.is_dir() {
        return Err(RasaError::msg("@temp_active/upper does not exist"));
    }

    let head_pkgs = explicit_packages(Some(&head_path))?;
    let live_pkgs = explicit_packages(None)?;
    let added_pkgs: Vec<String> = live_pkgs.difference(&head_pkgs).cloned().collect();
    let removed_pkgs: Vec<String> = head_pkgs.difference(&live_pkgs).cloned().collect();

    let mut file_ops = Vec::new();
    scan_upper_dir(&upper_root, "etc", &mut file_ops)?;
    scan_upper_dir(&upper_root, "usr/local", &mut file_ops)?;

    if added_pkgs.is_empty() && removed_pkgs.is_empty() && file_ops.is_empty() {
        println!("[rasa] No changes to promote in @temp_active.");
        return Ok(());
    }

    let mut approved_add = Vec::new();
    let mut approved_rem = Vec::new();
    let mut approved_files = Vec::new();

    for p in &added_pkgs {
        match ask_confirm(&format!("+ Package added: {}", p), auto_yes)? {
            Some(true) => approved_add.push(p.clone()),
            Some(false) => {}
            None => return Err(RasaError::msg("Promote canceled by user")),
        }
    }
    for p in &removed_pkgs {
        match ask_confirm(&format!("- Package removed: {}", p), auto_yes)? {
            Some(true) => approved_rem.push(p.clone()),
            Some(false) => {}
            None => return Err(RasaError::msg("Promote canceled by user")),
        }
    }
    for op in &file_ops {
        let label = match op {
            FileOp::Put(rel, _) => format!("~ Added/modified file: /{}", rel),
            FileOp::OpaqueDir(rel, _) => format!("~ Replaced directory (opaque): /{}", rel),
            FileOp::Whiteout(rel) => format!("- Deleted file (whiteout 0/0): /{}", rel),
        };
        match ask_confirm(&label, auto_yes)? {
            Some(true) => approved_files.push(op.clone()),
            Some(false) => {}
            None => return Err(RasaError::msg("Promote canceled by user")),
        }
    }

    if approved_add.is_empty() && approved_rem.is_empty() && approved_files.is_empty() {
        println!("[rasa] No changes approved; no commit created.");
        return Ok(());
    }

    // Build clean transaction on a pristine clone of HEAD
    let next_id = btrfs::next_commit_id(&ctx.cfg.pool_mnt)?;
    let tmp_path = ctx.cfg.pool_mnt.join(format!("@core_{}.tmp", next_id));
    eprintln!("[rasa] Applying approved changes onto pristine clone of {}...", head_id);
    btrfs::snapshot_rw(&head_path, &tmp_path)?;

    let apply_res = (|| -> Result<()> {
        if !approved_add.is_empty() {
            let mut cmd = vec!["xbps-install".into(), "-Sy".into(), "--".into()];
            cmd.extend(approved_add.iter().cloned());
            let rc = run_in_isolated_chroot(&ctx.cfg, &tmp_path, &cmd)?;
            if rc != 0 {
                return Err(RasaError::msg(format!(
                    "xbps-install in promote failed (rc={})",
                    rc
                )));
            }
        }
        if !approved_rem.is_empty() {
            let mut cmd = vec!["xbps-remove".into(), "-Ry".into(), "--".into()];
            cmd.extend(approved_rem.iter().cloned());
            let rc = run_in_isolated_chroot(&ctx.cfg, &tmp_path, &cmd)?;
            if rc != 0 {
                return Err(RasaError::msg(format!(
                    "xbps-remove in promote failed (rc={})",
                    rc
                )));
            }
        }
        apply_file_ops_to_root(&approved_files, &tmp_path)?;
        Ok(())
    })();

    if let Err(e) = apply_res {
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    // Stage rasa-spec updates before commit finalization, with rollback on failure
    let spec_dir = spec::spec_dir(&ctx.cfg.pool_mnt);
    let spec_bak = ctx.cfg.pool_mnt.join("@rasa_meta/rasa-spec.bak");
    let spec_existed = spec_dir.exists();
    if spec_bak.exists() {
        fs::remove_dir_all(&spec_bak)?;
    }
    if spec_existed {
        if let Err(e) = fs_copy::copy_tree_safe(&spec_dir, &spec_bak, PROMOTE_COPY_OPTS) {
            let _ = fs::remove_dir_all(&spec_bak);
            let _ = btrfs::delete_subvolume(&tmp_path);
            return Err(e);
        }
    }

    let spec_res = (|| -> Result<()> {
        spec::ensure_spec_layout(&ctx.cfg.pool_mnt)?;
        if !approved_add.is_empty() {
            spec::add_packages_to_spec(&ctx.cfg.pool_mnt, &approved_add)?;
        }
        if !approved_rem.is_empty() {
            spec::remove_packages_from_spec(&ctx.cfg.pool_mnt, &approved_rem)?;
        }

        let overlay_dir = spec_dir.join("overlay");
        let (svc_add, svc_rem, clear_services) =
            apply_file_ops_to_spec_overlay(&approved_files, &overlay_dir)?;
        if clear_services {
            spec::write_lines_set(&spec_dir.join("services.list"), &BTreeSet::new())?;
        }
        if !svc_add.is_empty() || !svc_rem.is_empty() {
            spec::update_services_spec(&ctx.cfg.pool_mnt, &svc_add, &svc_rem)?;
        }
        Ok(())
    })();

    if let Err(e) = spec_res {
        rollback_spec_dir(&spec_dir, &spec_bak, spec_existed);
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    if let Err(e) = boot::finalize_commit(
        ctx,
        Some(&head_id),
        Some(&head_path),
        &next_id,
        &tmp_path,
        "promote",
        false,
        false,
    ) {
        rollback_spec_dir(&spec_dir, &spec_bak, spec_existed);
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    let _ = fs::remove_dir_all(&spec_bak);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        FileOp, apply_file_ops_to_root, apply_file_ops_to_spec_overlay, parse_pkgver_name,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn make_temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rasa_promote_test_{}_{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_parse_pkgver_name() {
        assert_eq!(parse_pkgver_name("bash-5.2.026_1"), "bash");
        assert_eq!(parse_pkgver_name("base-system-0.114_1"), "base-system");
        assert_eq!(parse_pkgver_name("linux6.6-6.6.30_1"), "linux6.6");
        assert_eq!(parse_pkgver_name("nopkgver"), "nopkgver");
    }

    #[test]
    fn test_opaque_dir_approved_replaces_target_and_spec_overlay_preserving_metadata() {
        let base = make_temp_dir("opaque_approved");
        let upper_dir = base.join("upper/etc/app");
        fs::create_dir_all(&upper_dir).unwrap();
        fs::write(upper_dir.join("new.conf"), "new\n").unwrap();
        fs::write(upper_dir.join("rejected.conf"), "rejected\n").unwrap();
        fs::set_permissions(&upper_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let dst_root = base.join("dst_root");
        fs::create_dir_all(dst_root.join("etc/app")).unwrap();
        fs::write(dst_root.join("etc/app/old.conf"), "old\n").unwrap();

        let spec_overlay = base.join("spec_overlay");
        fs::create_dir_all(spec_overlay.join("etc/app")).unwrap();
        fs::write(spec_overlay.join("etc/app/stale.conf"), "stale\n").unwrap();

        let approved = vec![
            FileOp::OpaqueDir("etc/app".to_string(), upper_dir.clone()),
            FileOp::Put("etc/app/new.conf".to_string(), upper_dir.join("new.conf")),
        ];

        apply_file_ops_to_root(&approved, &dst_root).unwrap();
        apply_file_ops_to_spec_overlay(&approved, &spec_overlay).unwrap();

        // Restore writable mode on upper_dir so cleanup succeeds
        fs::set_permissions(&upper_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!dst_root.join("etc/app/old.conf").exists());
        assert!(!dst_root.join("etc/app/rejected.conf").exists());
        assert_eq!(
            fs::read_to_string(dst_root.join("etc/app/new.conf")).unwrap(),
            "new\n"
        );
        assert_eq!(
            fs::symlink_metadata(dst_root.join("etc/app"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        assert!(!spec_overlay.join("etc/app/stale.conf").exists());
        assert!(!spec_overlay.join("etc/app/rejected.conf").exists());
        assert_eq!(
            fs::read_to_string(spec_overlay.join("etc/app/new.conf")).unwrap(),
            "new\n"
        );
        assert_eq!(
            fs::symlink_metadata(spec_overlay.join("etc/app"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        fs::set_permissions(dst_root.join("etc/app"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            spec_overlay.join("etc/app"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_opaque_dir_rejected_skips_wiping_target_and_spec_overlay() {
        let base = make_temp_dir("opaque_rejected");
        let upper_dir = base.join("upper/etc/app");
        fs::create_dir_all(&upper_dir).unwrap();
        fs::write(upper_dir.join("new.conf"), "new\n").unwrap();

        let dst_root = base.join("dst_root");
        fs::create_dir_all(dst_root.join("etc/app")).unwrap();
        fs::write(dst_root.join("etc/app/existing.conf"), "existing\n").unwrap();

        let spec_overlay = base.join("spec_overlay");
        fs::create_dir_all(spec_overlay.join("etc/app")).unwrap();
        fs::write(spec_overlay.join("etc/app/existing_ov.conf"), "existing_ov\n").unwrap();

        // Only child Put approved; OpaqueDir was rejected
        let approved = vec![FileOp::Put(
            "etc/app/new.conf".to_string(),
            upper_dir.join("new.conf"),
        )];

        apply_file_ops_to_root(&approved, &dst_root).unwrap();
        apply_file_ops_to_spec_overlay(&approved, &spec_overlay).unwrap();

        assert_eq!(
            fs::read_to_string(dst_root.join("etc/app/existing.conf")).unwrap(),
            "existing\n"
        );
        assert_eq!(
            fs::read_to_string(dst_root.join("etc/app/new.conf")).unwrap(),
            "new\n"
        );
        assert_eq!(
            fs::read_to_string(spec_overlay.join("etc/app/existing_ov.conf")).unwrap(),
            "existing_ov\n"
        );
        assert_eq!(
            fs::read_to_string(spec_overlay.join("etc/app/new.conf")).unwrap(),
            "new\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_preserves_mtime_and_intermediate_dir_metadata() {
        use std::ffi::CString;
        use std::os::unix::fs::MetadataExt;

        fn set_mtime(path: &std::path::Path, sec: i64, nsec: i64) {
            let c_path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            let times = [
                libc::timespec {
                    tv_sec: sec,
                    tv_nsec: nsec as libc::c_long,
                },
                libc::timespec {
                    tv_sec: sec,
                    tv_nsec: nsec as libc::c_long,
                },
            ];
            let rc = unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    c_path.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            assert_eq!(rc, 0);
        }

        let base = make_temp_dir("mtime_and_parents");
        let upper = base.join("upper");
        let nested_dir = upper.join("etc/nested/ro_dir");
        fs::create_dir_all(&nested_dir).unwrap();
        let file_path = nested_dir.join("app.conf");
        fs::write(&file_path, "cfg\n").unwrap();

        set_mtime(&file_path, 1_700_000_111, 123_000_000);
        fs::set_permissions(&nested_dir, fs::Permissions::from_mode(0o555)).unwrap();
        set_mtime(&nested_dir, 1_700_000_222, 0);
        set_mtime(&upper.join("etc/nested"), 1_700_000_333, 0);
        set_mtime(&upper.join("etc"), 1_700_000_444, 0);

        let dst_root = base.join("dst_root");
        fs::create_dir_all(&dst_root).unwrap();

        let approved = vec![FileOp::Put(
            "etc/nested/ro_dir/app.conf".to_string(),
            file_path,
        )];
        apply_file_ops_to_root(&approved, &dst_root).unwrap();

        let dst_file_meta = fs::symlink_metadata(dst_root.join("etc/nested/ro_dir/app.conf")).unwrap();
        assert_eq!(dst_file_meta.mtime(), 1_700_000_111);
        assert_eq!(dst_file_meta.mtime_nsec(), 123_000_000);

        let dst_ro_meta = fs::symlink_metadata(dst_root.join("etc/nested/ro_dir")).unwrap();
        assert_eq!(dst_ro_meta.permissions().mode() & 0o777, 0o555);
        assert_eq!(dst_ro_meta.mtime(), 1_700_000_222);

        let dst_nested_meta = fs::symlink_metadata(dst_root.join("etc/nested")).unwrap();
        assert_eq!(dst_nested_meta.mtime(), 1_700_000_333);

        let dst_etc_meta = fs::symlink_metadata(dst_root.join("etc")).unwrap();
        assert_eq!(dst_etc_meta.mtime(), 1_700_000_444);

        fs::set_permissions(&nested_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            dst_root.join("etc/nested/ro_dir"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_special_file_fifo_returns_clear_error() {
        use std::ffi::CString;

        let base = make_temp_dir("special_fifo");
        let fifo_path = base.join("upper/etc/my.fifo");
        fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
        let c_fifo = CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0);

        let dst_root = base.join("dst_root");
        fs::create_dir_all(dst_root.join("etc")).unwrap();
        fs::write(dst_root.join("etc/my.fifo"), "keep\n").unwrap();

        let approved = vec![FileOp::Put("etc/my.fifo".to_string(), fifo_path)];
        let err = apply_file_ops_to_root(&approved, &dst_root).unwrap_err();
        let msg = format!("{:?}", err);
        assert!(msg.contains("FIFO"), "unexpected error: {}", msg);
        assert_eq!(
            fs::read_to_string(dst_root.join("etc/my.fifo")).unwrap(),
            "keep\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ensure_parent_dirs_rejects_symlink_and_non_dir() {
        use std::os::unix::fs::symlink;

        let base = make_temp_dir("parent_symlink");
        let src_file = base.join("upper/etc/sub/app.conf");
        fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        fs::write(&src_file, "hello\n").unwrap();

        let outside_dir = base.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();

        let dst_root = base.join("dst_root");
        fs::create_dir_all(dst_root.join("etc")).unwrap();
        symlink(&outside_dir, dst_root.join("etc/sub")).unwrap();

        let approved = vec![FileOp::Put("etc/sub/app.conf".to_string(), src_file.clone())];
        let err = apply_file_ops_to_root(&approved, &dst_root).unwrap_err();
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("non-directory intermediate path"),
            "unexpected error: {}",
            msg
        );
        assert!(!outside_dir.join("app.conf").exists());

        // Also reject a regular file in place of an intermediate directory
        let dst_root_file = base.join("dst_root_file");
        fs::create_dir_all(dst_root_file.join("etc")).unwrap();
        fs::write(dst_root_file.join("etc/sub"), "not a dir\n").unwrap();

        let err2 = apply_file_ops_to_root(&approved, &dst_root_file).unwrap_err();
        let msg2 = format!("{:?}", err2);
        assert!(
            msg2.contains("non-directory intermediate path"),
            "unexpected error: {}",
            msg2
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_opaque_runsvdir_clears_services_list() {
        let base = make_temp_dir("opaque_runsvdir");
        let upper_dir = base.join("upper/etc/runit/runsvdir/default");
        fs::create_dir_all(&upper_dir).unwrap();
        let svc_dir = upper_dir.join("sshd");
        fs::create_dir_all(&svc_dir).unwrap();

        let overlay_dir = base.join("overlay");
        fs::create_dir_all(&overlay_dir).unwrap();

        let approved = vec![
            FileOp::OpaqueDir("etc/runit/runsvdir/default".to_string(), upper_dir),
            FileOp::Put("etc/runit/runsvdir/default/sshd".to_string(), svc_dir),
        ];
        let (svc_add, svc_rem, clear_services) =
            apply_file_ops_to_spec_overlay(&approved, &overlay_dir).unwrap();
        assert!(clear_services);
        assert_eq!(svc_add, vec!["sshd".to_string()]);
        assert!(svc_rem.is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_rollback_spec_dir_restores_backup_and_cleans_failed() {
        let base = make_temp_dir("rollback_spec");
        let spec_dir = base.join("rasa-spec");
        let spec_bak = base.join("rasa-spec.bak");
        let spec_failed = base.join("rasa-spec.failed");

        fs::create_dir_all(&spec_dir).unwrap();
        fs::write(spec_dir.join("marker"), "broken\n").unwrap();
        fs::create_dir_all(&spec_bak).unwrap();
        fs::write(spec_bak.join("marker"), "good\n").unwrap();

        super::rollback_spec_dir(&spec_dir, &spec_bak, true);

        assert_eq!(fs::read_to_string(spec_dir.join("marker")).unwrap(), "good\n");
        assert!(!spec_bak.exists());
        assert!(!spec_failed.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
