use crate::btrfs;
use crate::config::{CmdlineInfo, RasaConfig};
use crate::error::Result;
use crate::spec;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

struct MountGuard {
    mounts: Vec<PathBuf>,
}

impl MountGuard {
    fn new() -> Self {
        Self { mounts: Vec::new() }
    }

    fn mount(
        &mut self,
        source: &Path,
        target: &Path,
        fstype: &str,
        flags: libc::c_ulong,
        data: &str,
    ) -> Result<()> {
        crate::lock_ns::mount_fs(source, target, fstype, flags, data)?;
        self.mounts.push(target.to_path_buf());
        Ok(())
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        for path in self.mounts.drain(..).rev() {
            let _ = crate::lock_ns::umount_path(&path, false);
        }
    }
}

pub fn cmd_status(cfg: &RasaConfig, cmdline: &CmdlineInfo) -> Result<()> {
    let (_, head_id, _) = btrfs::head_commit(&cfg.pool_mnt)?;
    let booted = cmdline
        .booted_commit
        .as_deref()
        .unwrap_or("(not detected)");
    let mode = if cmdline.restore_mode {
        "Restore (rasa.restore=1)"
    } else {
        "Normal (rasa.restore=0)"
    };

    println!("Booted commit    : {}", booted);
    println!("Current HEAD     : {}", head_id);
    println!("Boot mode        : {}", mode);

    let upper = cfg.pool_mnt.join("@temp_active/upper");
    let mut etc_changes = 0usize;
    let mut usr_local_changes = 0usize;
    let mut whiteouts = 0usize;
    count_upper(&upper.join("etc"), &mut etc_changes, &mut whiteouts)?;
    count_upper(&upper.join("usr/local"), &mut usr_local_changes, &mut whiteouts)?;

    println!(
        "Changes in @temp_active/upper: /etc={}, /usr/local={}, whiteouts(0/0)={}",
        etc_changes, usr_local_changes, whiteouts
    );
    Ok(())
}

fn count_upper(dir: &Path, files: &mut usize, whiteouts: &mut usize) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        if m.file_type().is_char_device() && m.rdev() == 0 {
            *whiteouts += 1;
        } else if m.is_dir() {
            count_upper(&p, files, whiteouts)?;
        } else {
            *files += 1;
        }
    }
    Ok(())
}

pub fn cmd_audit(cfg: &RasaConfig) -> Result<()> {
    let (_, head_id, head_path) = btrfs::head_commit(&cfg.pool_mnt)?;
    println!("[rasa audit] Verifying Core ro ({})...", head_id);

    let audit_base = &cfg.audit_mnt;
    let audit_tmp = audit_base.join("tmp");
    let audit_mnt = audit_base.join("mnt");
    fs::create_dir_all(&audit_tmp)?;
    fs::create_dir_all(&audit_mnt)?;

    let mut guard = MountGuard::new();
    guard.mount(Path::new("tmpfs"), &audit_tmp, "tmpfs", 0, "size=64M")?;
    let upper = audit_tmp.join("upper");
    let work = audit_tmp.join("work");
    fs::create_dir_all(&upper)?;
    fs::create_dir_all(&work)?;

    let ov_opts = format!(
        "lowerdir={},upperdir={},workdir={},metacopy=off,redirect_dir=off,index=off",
        head_path.display(),
        upper.display(),
        work.display()
    );
    guard.mount(Path::new("overlay"), &audit_mnt, "overlay", 0, &ov_opts)?;

    let out = Command::new("xbps-pkgdb")
        .args(["-r"])
        .arg(&audit_mnt)
        .arg("-a")
        .output()?;

    drop(guard);

    if out.status.success() {
        println!("[OK] xbps-pkgdb -a passed with no errors on {}.", head_id);
    } else {
        println!("[WARN] xbps-pkgdb -a reported differences:");
        println!("{}", String::from_utf8_lossy(&out.stdout));
        println!("{}", String::from_utf8_lossy(&out.stderr));
    }

    let overlay_dir = spec::spec_dir(&cfg.pool_mnt).join("overlay");
    if overlay_dir.is_dir() {
        let mut issues = 0usize;
        check_overlay_against_core(&overlay_dir, &overlay_dir, &head_path, &mut issues)?;
        if issues == 0 {
            println!("[OK] All entries from rasa-spec/overlay/ match {}.", head_id);
        } else {
            println!(
                "[WARN] {} entries from rasa-spec/overlay/ are missing or differ in {}.",
                issues, head_id
            );
        }
    } else {
        println!("[INFO] rasa-spec/overlay/ is empty or not yet initialized.");
    }
    Ok(())
}

fn files_equal(a: &Path, b: &Path, len_a: u64, len_b: u64) -> std::io::Result<bool> {
    if len_a != len_b {
        return Ok(false);
    }
    use std::io::Read;
    let mut fa = fs::File::open(a)?;
    let mut fb = fs::File::open(b)?;
    let mut buf_a = [0u8; 8192];
    let mut buf_b = [0u8; 8192];
    loop {
        let na = fa.read(&mut buf_a)?;
        let nb = fb.read(&mut buf_b)?;
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn check_overlay_against_core(
    base: &Path,
    cur: &Path,
    core: &Path,
    issues: &mut usize,
) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        let rel = p.strip_prefix(base).map_err(|e| {
            crate::error::RasaError::msg(format!("strip_prefix({}): {}", p.display(), e))
        })?;
        let target = core.join(rel);
        let tm = match fs::symlink_metadata(&target) {
            Ok(tm) => tm,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("  MISSING in Core: /{}", rel.display());
                *issues += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        let s_ft = m.file_type();
        let t_ft = tm.file_type();
        if (s_ft.is_dir(), s_ft.is_file(), s_ft.is_symlink())
            != (t_ft.is_dir(), t_ft.is_file(), t_ft.is_symlink())
        {
            println!("  TYPE MISMATCH in Core: /{}", rel.display());
            *issues += 1;
            continue;
        }

        if !s_ft.is_symlink() {
            let s_mode = m.mode() & 0o7777;
            let t_mode = tm.mode() & 0o7777;
            if s_mode != t_mode {
                println!(
                    "  MODE MISMATCH in Core: /{} (spec={:04o}, core={:04o})",
                    rel.display(),
                    s_mode,
                    t_mode
                );
                *issues += 1;
            }
        }

        if s_ft.is_symlink() {
            match (fs::read_link(&p), fs::read_link(&target)) {
                (Ok(sl), Ok(tl)) if sl == tl => {}
                (Ok(sl), Ok(tl)) => {
                    println!(
                        "  SYMLINK MISMATCH in Core: /{} (spec={}, core={})",
                        rel.display(),
                        sl.display(),
                        tl.display()
                    );
                    *issues += 1;
                }
                _ => {
                    println!("  SYMLINK READ ERROR in Core: /{}", rel.display());
                    *issues += 1;
                }
            }
        } else if s_ft.is_file() {
            match files_equal(&p, &target, m.len(), tm.len()) {
                Ok(true) => {}
                Ok(false) => {
                    println!("  CONTENT MISMATCH in Core: /{}", rel.display());
                    *issues += 1;
                }
                Err(e) => {
                    println!("  CONTENT READ ERROR in Core: /{} ({})", rel.display(), e);
                    *issues += 1;
                }
            }
        } else if s_ft.is_dir() {
            check_overlay_against_core(base, &p, core, issues)?;
        }
    }
    Ok(())
}

pub fn cmd_doctor(cfg: &RasaConfig, run_scrub: bool) -> Result<()> {
    let mut ok = true;
    println!("[rasa doctor] Checking unbreakable rules...");

    // 1. OverlayFS options on /
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    if let Some(root_line) = mounts.lines().find(|l| l.split_whitespace().nth(1) == Some("/")) {
        let fstype = root_line.split_whitespace().nth(2).unwrap_or("");
        let opts = root_line.split_whitespace().nth(3).unwrap_or("");
        if fstype == "overlay" && !opts.contains("metacopy=on") && !opts.contains("redirect_dir=on") {
            println!("[OK] / mounted with safe OverlayFS options ({})", opts);
        } else {
            println!("[FAIL] / unexpected mount: {} ({})", fstype, opts);
            ok = false;
        }
    }

    // 2. subvolid=5 and ESP not mounted outside rasa_ns
    let mut sensitive_found = false;
    for line in mounts.lines() {
        let mp = line.split_whitespace().nth(1).unwrap_or("");
        if mp == "/boot/efi" || mp == "/efi" || mp == "/run/rasa_pool" {
            println!("[FAIL] Sensitive mount point active in live system: {}", mp);
            ok = false;
            sensitive_found = true;
        }
    }
    if !sensitive_found {
        println!("[OK] subvolid=5 and ESP hidden from live system.");
    }

    // 3. Core HEAD sealed ro=true
    let (_, head_id, head_path) = btrfs::head_commit(&cfg.pool_mnt)?;
    match btrfs::is_ro(&head_path) {
        Ok(true) => println!("[OK] {} sealed ro=true.", head_id),
        Ok(false) => {
            println!("[FAIL] {} is NOT ro=true.", head_id);
            ok = false;
        }
        Err(e) => {
            println!("[FAIL] Could not check ro flag on {}: {}", head_id, e);
            ok = false;
        }
    }

    // 4. Static identity symlinks
    for (link, expected) in [
        ("/etc/hostname", "/var/lib/rasa-identity/hostname"),
        ("/etc/machine-id", "/var/lib/rasa-identity/machine-id"),
    ] {
        match fs::read_link(link) {
            Ok(t) if t.to_string_lossy() == expected => {
                println!("[OK] {} -> {}", link, expected);
            }
            _ => {
                println!("[FAIL] {} does not point to {}", link, expected);
                ok = false;
            }
        }
    }

    // 5. noextract protection in /etc/xbps.d/99-rasa.conf
    let xbps_conf = fs::read_to_string("/etc/xbps.d/99-rasa.conf").unwrap_or_default();
    let active_rules: Vec<&str> = xbps_conf
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .collect();
    let required = [
        "noextract=/etc/runit/core-services/03-filesystems.sh",
        "noextract=/etc/runit/shutdown.d/60-umount.sh",
        "noextract=/etc/kernel.d/post-install/20-dracut",
        "noextract=/etc/kernel.d/post-remove/20-dracut",
        "noextract=/etc/sv/sshd/run",
        "noextract=/etc/dracut.conf.d/90-rasa.conf",
    ];
    if required.iter().all(|r| active_rules.contains(r)) {
        println!("[OK] noextract= protection complete in /etc/xbps.d/99-rasa.conf.");
    } else {
        println!("[FAIL] Missing noextract= rules in /etc/xbps.d/99-rasa.conf.");
        ok = false;
    }

    // 6. Optional Btrfs scrub
    if run_scrub {
        println!("[rasa doctor] Running btrfs scrub start -B -r {}...", cfg.pool_mnt.display());
        let st = Command::new("btrfs")
            .args(["scrub", "start", "-B", "-r"])
            .arg(&cfg.pool_mnt)
            .status()?;
        if st.success() {
            println!("[OK] btrfs scrub completed with 0 errors.");
        } else {
            println!("[FAIL] btrfs scrub reported errors (rc={:?}).", st.code());
            ok = false;
        }
    }

    if !ok {
        crate::bail!("rasa doctor detected failures");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rasa_audit_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn count_upper_propagates_non_not_found_errors() {
        let dir = make_temp_dir("count_upper");
        let file_not_dir = dir.join("not_a_dir");
        fs::write(&file_not_dir, "x").unwrap();

        let mut files = 0;
        let mut whiteouts = 0;
        // Missing dir is ok
        count_upper(&dir.join("missing"), &mut files, &mut whiteouts).unwrap();
        // Regular file passed as dir triggers ENOTDIR -> Err
        assert!(count_upper(&file_not_dir, &mut files, &mut whiteouts).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_overlay_against_core_propagates_read_dir_errors() {
        let dir = make_temp_dir("overlay_err");
        let file_not_dir = dir.join("not_a_dir");
        fs::write(&file_not_dir, "x").unwrap();
        let core = dir.join("core");
        fs::create_dir_all(&core).unwrap();

        let mut issues = 0;
        assert!(check_overlay_against_core(&dir, &file_not_dir, &core, &mut issues).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
