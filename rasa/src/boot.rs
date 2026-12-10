use crate::bail;
use crate::btrfs;
use crate::config::{CommitManifest, RasaConfig, utc_timestamp, write_atomic_with_dir_fsync};
use crate::error::{RasaError, Result};
use crate::lock_ns::RasaContext;
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub fn select_kernel(root: &Path) -> Result<(String, PathBuf)> {
    let boot_dir = root.join("boot");
    let mut kernels: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&boot_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(kver) = name.strip_prefix("vmlinuz-")
            && entry.path().is_file()
        {
            kernels.push((kver.to_string(), entry.path()));
        }
    }
    if kernels.is_empty() {
        bail!("No vmlinuz-* found in {}", boot_dir.display());
    }
    kernels.sort_by(|a, b| cmp_versions(&a.0, &b.0));
    Ok(kernels.pop().unwrap())
}

fn is_prerelease_token(tok: &str) -> bool {
    tok.starts_with('-')
        || tok.starts_with('~')
        || tok.starts_with(|c: char| c.is_ascii_alphabetic())
}

fn cmp_numeric_str(a: &str, b: &str) -> std::cmp::Ordering {
    let ta = a.trim_start_matches('0');
    let tb = b.trim_start_matches('0');
    ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb))
}

fn cmp_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |s: &str| -> Vec<(bool, String)> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut is_num = false;
        for ch in s.chars() {
            let ch_num = ch.is_ascii_digit();
            if cur.is_empty() {
                is_num = ch_num;
                cur.push(ch);
            } else if ch_num == is_num {
                cur.push(ch);
            } else {
                out.push((is_num, cur.clone()));
                cur.clear();
                cur.push(ch);
                is_num = ch_num;
            }
        }
        if !cur.is_empty() {
            out.push((is_num, cur));
        }
        out
    };
    let pa = split(a);
    let pb = split(b);
    for (xa, xb) in pa.iter().zip(pb.iter()) {
        let ord = match (xa.0, xb.0) {
            (true, true) => cmp_numeric_str(&xa.1, &xb.1),
            _ => xa.1.cmp(&xb.1),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    match (pa.get(pb.len()), pb.get(pa.len())) {
        (Some(extra), None) => {
            if is_prerelease_token(&extra.1) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        (None, Some(extra)) => {
            if is_prerelease_token(&extra.1) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
        _ => std::cmp::Ordering::Equal,
    }
}

fn hash_entry(hasher: &mut Sha256, rel: &Path, path: &Path, meta: &fs::Metadata) -> Result<()> {
    hasher.update(rel.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(meta.mode().to_le_bytes());

    if meta.is_dir() {
        hasher.update(b"d\0");
        let rd = match fs::read_dir(path) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut entries = Vec::new();
        for entry in rd {
            entries.push(entry?);
        }
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child_path = entry.path();
            let child_rel = rel.join(entry.file_name());
            match fs::symlink_metadata(&child_path) {
                Ok(child_meta) => hash_entry(hasher, &child_rel, &child_path, &child_meta)?,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
    } else if meta.file_type().is_symlink() {
        hasher.update(b"l\0");
        let target = fs::read_link(path)?;
        hasher.update(target.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
    } else if meta.file_type().is_file() {
        hasher.update(b"f\0");
        hasher.update(meta.size().to_le_bytes());
        let mut file = File::open(path)?;
        let mut buf = [0u8; 65536];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.update(b"\0");
    } else {
        hasher.update(b"o\0");
        hasher.update(meta.size().to_le_bytes());
        hasher.update(b"\0");
    }
    Ok(())
}

fn dir_fingerprint(path: &Path) -> Result<Option<[u8; 32]>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut hasher = Sha256::new();
    hash_entry(&mut hasher, Path::new(""), path, &meta)?;
    Ok(Some(hasher.finalize().into()))
}

pub fn needs_initramfs_rebuild(head: &Path, next: &Path, kver: &str, force: bool) -> bool {
    if force {
        return true;
    }
    let initramfs_path = next.join(format!("boot/initramfs-{}.img", kver));
    if !initramfs_path.exists() {
        return true;
    }
    let triggers = [
        format!("boot/vmlinuz-{}", kver),
        "usr/lib/modules".into(),
        "usr/lib/dracut/modules.d/90rasa".into(),
        "etc/dracut.conf".into(),
        "etc/dracut.conf.d".into(),
        "etc/crypttab".into(),
        "etc/fstab".into(),
        "etc/cmdline.d".into(),
        "usr/bin/btrfs".into(),
        "usr/bin/cryptsetup".into(),
        "boot/intel-ucode.img".into(),
        "boot/amd-ucode.img".into(),
    ];
    for rel in &triggers {
        let fp_head = match dir_fingerprint(&head.join(rel)) {
            Ok(fp) => fp,
            Err(e) => {
                eprintln!(
                    "[rasa] Warning: fingerprint failed for {}: {}",
                    head.join(rel).display(),
                    e
                );
                return true;
            }
        };
        let fp_next = match dir_fingerprint(&next.join(rel)) {
            Ok(fp) => fp,
            Err(e) => {
                eprintln!(
                    "[rasa] Warning: fingerprint failed for {}: {}",
                    next.join(rel).display(),
                    e
                );
                return true;
            }
        };
        if fp_head != fp_next {
            return true;
        }
    }
    false
}

pub fn rebuild_initramfs_in_chroot(cfg: &RasaConfig, root: &Path, kver: &str) -> Result<()> {
    eprintln!("[rasa] Rebuilding initramfs (--no-hostonly --kver {})...", kver);
    let out_img = format!("/boot/initramfs-{}.img", kver);
    let args = vec![
        "dracut".to_string(),
        "--force".to_string(),
        "--no-hostonly".to_string(),
        "--kver".to_string(),
        kver.to_string(),
        out_img,
    ];
    let rc = crate::tx::run_in_isolated_chroot(cfg, root, &args)?;
    if rc != 0 {
        bail!("dracut failed (rc={})", rc);
    }
    Ok(())
}

fn esp_free_bytes(esp_path: &Path) -> Result<u64> {
    let c_path = CString::new(esp_path.to_string_lossy().as_bytes())
        .map_err(|e| RasaError::msg(e.to_string()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        bail!(
            "statvfs({}) failed: {}",
            esp_path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

fn fsync_dir(dir: &Path) -> Result<()> {
    let f = File::open(dir)?;
    if unsafe { libc::fsync(f.as_raw_fd()) } != 0 {
        bail!(
            "fsync({}) failed: {}",
            dir.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

pub fn stage_esp_commit(
    cfg: &RasaConfig,
    efi_mnt: &Path,
    commit_id: &str,
    vmlinuz_src: &Path,
    initramfs_src: &Path,
) -> Result<()> {
    btrfs::validate_commit_id(commit_id)?;

    let need_bytes = fs::metadata(vmlinuz_src)?.len() + fs::metadata(initramfs_src)?.len();
    let free_bytes = esp_free_bytes(efi_mnt)?;
    if free_bytes < need_bytes + cfg.esp_min_margin_bytes {
        bail!(
            "Insufficient space on ESP: free {} MiB, required {} MiB + {} MiB margin",
            free_bytes / (1024 * 1024),
            need_bytes / (1024 * 1024),
            cfg.esp_min_margin_bytes / (1024 * 1024)
        );
    }

    let esp_base = efi_mnt.join("rasa");
    fs::create_dir_all(&esp_base)?;
    let esp_staging = esp_base.join(format!("{}.tmp", commit_id));
    let esp_commit_dir = esp_base.join(commit_id);
    if esp_staging.exists() {
        let _ = fs::remove_dir_all(&esp_staging);
    }
    if esp_commit_dir.exists() {
        bail!(
            "Target ESP commit directory {} already exists",
            esp_commit_dir.display()
        );
    }

    let stage_res = (|| -> Result<()> {
        fs::create_dir_all(&esp_staging)?;
        let dst_vmlinuz = esp_staging.join("vmlinuz");
        let dst_initramfs = esp_staging.join("initramfs");
        fs::copy(vmlinuz_src, &dst_vmlinuz)?;
        File::open(&dst_vmlinuz)?.sync_all()?;
        fs::copy(initramfs_src, &dst_initramfs)?;
        File::open(&dst_initramfs)?.sync_all()?;
        fsync_dir(&esp_staging)?;
        fs::rename(&esp_staging, &esp_commit_dir)?;
        fsync_dir(&esp_base)?;
        Ok(())
    })();
    if let Err(e) = stage_res {
        let _ = fs::remove_dir_all(&esp_staging);
        let _ = fs::remove_dir_all(&esp_commit_dir);
        return Err(e);
    }
    Ok(())
}

fn is_rasa_managed_cmdline_token(tok: &str) -> bool {
    tok.starts_with("root=")
        || tok.starts_with("rasa.commit=")
        || tok.starts_with("rasa.restore=")
        || tok.starts_with("rd.luks.uuid=")
        || tok.starts_with("BOOT_IMAGE=")
        || tok.starts_with("initrd=")
}

fn collect_extra_cmdline(commit_root: &Path) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let cmdline_dir = commit_root.join("etc/cmdline.d");
    if cmdline_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&cmdline_dir)
    {
        let mut conf_paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("conf"))
            .collect();
        conf_paths.sort();

        for path in conf_paths {
            if let Ok(content) = fs::read_to_string(&path) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    for tok in trimmed.split_whitespace() {
                        if !is_rasa_managed_cmdline_token(tok) && seen.insert(tok.to_string()) {
                            tokens.push(tok.to_string());
                        }
                    }
                }
            }
        }
    }

    if tokens.is_empty() {
        String::new()
    } else {
        format!(" {}", tokens.join(" "))
    }
}

pub fn regenerate_limine_conf(ctx: &RasaContext, default_commit: &str) -> Result<()> {
    let commits = btrfs::list_core_commits(&ctx.cfg.pool_mnt)?;
    let mut newest_first: Vec<String> = commits.into_iter().map(|(_, id, _)| id).collect();
    newest_first.reverse();

    let primary = if newest_first.iter().any(|c| c == default_commit) {
        default_commit.to_string()
    } else {
        newest_first
            .first()
            .cloned()
            .ok_or_else(|| RasaError::msg("No commits available for limine.conf"))?
    };

    let luks_prefix = match &ctx.luks_uuid {
        Some(u) => format!("rd.luks.uuid={} ", u),
        None => String::new(),
    };
    let primary_extra = collect_extra_cmdline(&ctx.cfg.pool_mnt.join(format!("@core_{}", primary)));

    let limine_conf = ctx.cfg.efi_mnt.join("limine/limine.conf");
    let preserved_theme = read_limine_theme_lines(&limine_conf);

    let mut conf = format!("timeout: 3\ndefault_entry: 1\n{}\n", preserved_theme);
    conf.push_str(&format!(
        "/Rasa Linux ({} - Normal)\n\
         \x20   protocol: linux\n\
         \x20   kernel_path: boot():/rasa/{}/vmlinuz\n\
         \x20   module_path: boot():/rasa/{}/initramfs\n\
         \x20   cmdline: {}root=UUID={} rasa.commit={} rasa.restore=0{}\n\n",
        primary, primary, primary, luks_prefix, ctx.btrfs_uuid, primary, primary_extra
    ));
    conf.push_str(&format!(
        "/Rasa Linux ({} - RESTORE Volatile)\n\
         \x20   protocol: linux\n\
         \x20   kernel_path: boot():/rasa/{}/vmlinuz\n\
         \x20   module_path: boot():/rasa/{}/initramfs\n\
         \x20   cmdline: {}root=UUID={} rasa.commit={} rasa.restore=1{}\n\n",
        primary, primary, primary, luks_prefix, ctx.btrfs_uuid, primary, primary_extra
    ));

    let history: Vec<String> = newest_first.into_iter().filter(|c| c != &primary).collect();
    if !history.is_empty() {
        conf.push_str("/+Commit History\n");
        for c in history {
            let extra = collect_extra_cmdline(&ctx.cfg.pool_mnt.join(format!("@core_{}", c)));
            conf.push_str(&format!(
                "    //{} (Normal)\n\
                 \x20       protocol: linux\n\
                 \x20       kernel_path: boot():/rasa/{}/vmlinuz\n\
                 \x20       module_path: boot():/rasa/{}/initramfs\n\
                 \x20       cmdline: {}root=UUID={} rasa.commit={} rasa.restore=0{}\n",
                c, c, c, luks_prefix, ctx.btrfs_uuid, c, extra
            ));
        }
    }

    write_atomic_with_dir_fsync(&limine_conf, conf.as_bytes())?;
    Ok(())
}

/// Preserves top-level Limine wallpaper/backdrop directives across `limine.conf` regenerations.
fn read_limine_theme_lines(limine_conf: &Path) -> String {
    let Ok(content) = fs::read_to_string(limine_conf) else {
        return String::new();
    };
    let mut out = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('/') {
            break;
        }
        if trimmed.starts_with("wallpaper:")
            || trimmed.starts_with("wallpaper_style:")
            || trimmed.starts_with("backdrop:")
            || trimmed.starts_with("term_background:")
            || trimmed.starts_with("term_foreground:")
            || trimmed.starts_with("term_palette:")
            || trimmed.starts_with("term_palette_bright:")
        {
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

fn extract_rasa_commit_from_line(trimmed: &str) -> Option<String> {
    if let Some(idx) = trimmed.find("/rasa/") {
        let rest = &trimmed[idx + "/rasa/".len()..];
        if let Some(seg) = rest.split(['/', ' ', '\t']).next()
            && btrfs::validate_commit_id(seg).is_ok()
        {
            return Some(seg.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("cmdline:") {
        for tok in rest.split_whitespace() {
            if let Some(c) = tok.strip_prefix("rasa.commit=")
                && btrfs::validate_commit_id(c).is_ok()
            {
                return Some(c.to_string());
            }
        }
    }
    None
}

pub fn read_limine_default_commit(cfg: &RasaConfig) -> Option<String> {
    let limine_conf = cfg.efi_mnt.join("limine/limine.conf");
    let content = fs::read_to_string(limine_conf).ok()?;

    let mut default_entry: usize = 1;
    let mut entry_commits: Vec<Option<String>> = Vec::new();
    let mut in_entry = false;
    let mut seen_menu_item = false;
    let mut current_commit: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('/') {
            if in_entry {
                entry_commits.push(current_commit.take());
                in_entry = false;
            }
            seen_menu_item = true;
            let name = trimmed.trim_start_matches('/');
            if !name.starts_with('+') {
                in_entry = true;
                current_commit = None;
            }
        } else if !seen_menu_item {
            if let Some(rest) = trimmed.strip_prefix("default_entry:")
                && let Ok(n) = rest.trim().parse::<usize>()
            {
                default_entry = n;
            }
        } else if in_entry && current_commit.is_none() {
            current_commit = extract_rasa_commit_from_line(trimmed);
        }
    }
    if in_entry {
        entry_commits.push(current_commit);
    }

    let idx = default_entry.checked_sub(1)?;
    entry_commits.get(idx).and_then(|c| c.clone())
}

/// Common Phase B: kernel, initramfs, ESP, ro seal, manifest, limine.conf, and btrfs sync.
#[allow(clippy::too_many_arguments)]
pub fn finalize_commit(
    ctx: &RasaContext,
    head_id: Option<&str>,
    head_path: Option<&Path>,
    next_id: &str,
    tmp_path: &Path,
    message: &str,
    force_rebuild_initramfs: bool,
    is_full: bool,
) -> Result<()> {
    btrfs::validate_commit_id(next_id)?;

    let (kver, vmlinuz_src) = select_kernel(tmp_path)?;
    let rebuild = match head_path {
        Some(hp) => needs_initramfs_rebuild(hp, tmp_path, &kver, force_rebuild_initramfs),
        None => true,
    };
    if rebuild {
        rebuild_initramfs_in_chroot(&ctx.cfg, tmp_path, &kver)?;
    }
    let initramfs_src = tmp_path.join(format!("boot/initramfs-{}.img", kver));
    if !initramfs_src.exists() {
        bail!("Missing {} after Phase B", initramfs_src.display());
    }

    stage_esp_commit(&ctx.cfg, &ctx.cfg.efi_mnt, next_id, &vmlinuz_src, &initramfs_src)?;
    let esp_commit_dir = ctx.cfg.efi_mnt.join("rasa").join(next_id);

    let final_path = ctx.cfg.pool_mnt.join(format!("@core_{}", next_id));
    if final_path.exists() {
        let _ = fs::remove_dir_all(&esp_commit_dir);
        bail!("Target subvolume {} already exists", final_path.display());
    }
    if let Err(e) = fs::rename(tmp_path, &final_path) {
        let _ = fs::remove_dir_all(&esp_commit_dir);
        return Err(e.into());
    }

    let manifests_dir = ctx.cfg.pool_mnt.join("@rasa_meta/manifests");
    let manifest_path = manifests_dir.join(format!("{}.json", next_id));
    let limine_conf_path = ctx.cfg.efi_mnt.join("limine/limine.conf");
    let mut prev_limine_conf: Option<Option<Vec<u8>>> = None;

    let post_rename = (|| -> Result<()> {
        btrfs::set_ro(&final_path, true)?;

        let manifest = CommitManifest {
            id: next_id.to_string(),
            parent_id: head_id.map(|s| s.to_string()),
            kernel_version: kver,
            created_at: utc_timestamp(),
            message: message.to_string(),
            is_full,
            pinned: false,
            btrfs_uuid: ctx.btrfs_uuid.clone(),
        };
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| RasaError::json("serialize commit manifest", e))?;
        write_atomic_with_dir_fsync(&manifest_path, manifest_json.as_bytes())?;

        prev_limine_conf = Some(match fs::read(&limine_conf_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        });
        regenerate_limine_conf(ctx, next_id)?;
        btrfs::filesystem_sync(&ctx.cfg.pool_mnt)?;
        Ok(())
    })();

    if let Err(e) = post_rename {
        if let Some(prev) = prev_limine_conf {
            match prev {
                Some(bytes) => {
                    let _ = write_atomic_with_dir_fsync(&limine_conf_path, &bytes);
                }
                None => {
                    let _ = fs::remove_file(&limine_conf_path);
                }
            }
        }
        let _ = fs::remove_file(&manifest_path);
        let _ = fs::remove_dir_all(&esp_commit_dir);
        let _ = btrfs::set_ro(&final_path, false);
        let _ = btrfs::delete_subvolume(&final_path);
        return Err(e);
    }

    eprintln!("[rasa] Commit {} sealed successfully.", next_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn cmp_versions_orders_prerelease_older_than_release() {
        assert_eq!(cmp_versions("6.6.0-rc1", "6.6.0"), Ordering::Less);
        assert_eq!(cmp_versions("6.6.0", "6.6.0-rc1"), Ordering::Greater);
        assert_eq!(cmp_versions("6.6.0-rc1", "6.6.0-rc2"), Ordering::Less);
        assert_eq!(cmp_versions("6.6.0-rc2", "6.6.0-rc10"), Ordering::Less);
        assert_eq!(cmp_versions("6.6.0~rc1", "6.6.0"), Ordering::Less);
        assert_eq!(cmp_versions("6.6.1_1", "6.6.1"), Ordering::Greater);
        assert_eq!(cmp_versions("6.6.10_1", "6.6.2_1"), Ordering::Greater);
        assert_eq!(cmp_versions("6.7.0-rc1", "6.6.99"), Ordering::Greater);
        assert_eq!(
            cmp_versions("6.6.99999999999999999999999999", "6.6.1"),
            Ordering::Greater
        );
        assert_eq!(
            cmp_versions("6.6.0002", "6.6.10"),
            Ordering::Less
        );
        assert_eq!(
            cmp_versions("6.6.01", "6.6.1"),
            Ordering::Equal
        );
    }

    #[test]
    fn read_limine_default_commit_respects_default_entry_2() {
        let tmp = std::env::temp_dir().join(format!(
            "rasa_test_limine_{}_{}",
            std::process::id(),
            "entry2"
        ));
        let _ = fs::remove_dir_all(&tmp);
        let limine_dir = tmp.join("limine");
        fs::create_dir_all(&limine_dir).unwrap();
        let conf = "\
timeout: 3
default_entry: 2

/Rasa Linux (commit-0001 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0001/vmlinuz
    module_path: boot():/rasa/commit-0001/initramfs
    cmdline: root=UUID=abc rasa.commit=commit-0001 rasa.restore=0

/Rasa Linux (commit-0002 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0002/vmlinuz
    module_path: boot():/rasa/commit-0002/initramfs
    cmdline: root=UUID=abc rasa.commit=commit-0002 rasa.restore=0
";
        fs::write(limine_dir.join("limine.conf"), conf).unwrap();

        let mut cfg = RasaConfig::default();
        cfg.efi_mnt = tmp.clone();

        assert_eq!(
            read_limine_default_commit(&cfg).as_deref(),
            Some("commit-0002")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_limine_default_commit_parses_entry_blocks_without_cmdline() {
        let tmp = std::env::temp_dir().join(format!(
            "rasa_test_limine_{}_{}",
            std::process::id(),
            "nocmdline"
        ));
        let _ = fs::remove_dir_all(&tmp);
        let limine_dir = tmp.join("limine");
        fs::create_dir_all(&limine_dir).unwrap();
        let conf = "\
timeout: 3
default_entry: 2

/Windows
    protocol: efi
    path: boot():/EFI/Microsoft/Boot/bootmgfw.efi

/Rasa Linux (commit-0007 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0007/vmlinuz
    module_path: boot():/rasa/commit-0007/initramfs
";
        fs::write(limine_dir.join("limine.conf"), conf).unwrap();

        let mut cfg = RasaConfig::default();
        cfg.efi_mnt = tmp.clone();

        assert_eq!(
            read_limine_default_commit(&cfg).as_deref(),
            Some("commit-0007")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_limine_default_commit_handles_commit_history_submenu() {
        let tmp = std::env::temp_dir().join(format!(
            "rasa_test_limine_{}_{}",
            std::process::id(),
            "submenu"
        ));
        let _ = fs::remove_dir_all(&tmp);
        let limine_dir = tmp.join("limine");
        fs::create_dir_all(&limine_dir).unwrap();
        let conf = "\
timeout: 3
default_entry: 3

/Rasa Linux (commit-0003 - Normal)
    protocol: linux
    kernel_path: boot():/rasa/commit-0003/vmlinuz
    module_path: boot():/rasa/commit-0003/initramfs
    cmdline: root=UUID=abc rasa.commit=commit-0003 rasa.restore=0

/Rasa Linux (commit-0003 - RESTORE Volatile)
    protocol: linux
    kernel_path: boot():/rasa/commit-0003/vmlinuz
    module_path: boot():/rasa/commit-0003/initramfs
    cmdline: root=UUID=abc rasa.commit=commit-0003 rasa.restore=1

/+Commit History
    //commit-0002 (Normal)
        protocol: linux
        kernel_path: boot():/rasa/commit-0002/vmlinuz
        module_path: boot():/rasa/commit-0002/initramfs
        cmdline: root=UUID=abc rasa.commit=commit-0002 rasa.restore=0
    //commit-0001 (Normal)
        protocol: linux
        kernel_path: boot():/rasa/commit-0001/vmlinuz
        module_path: boot():/rasa/commit-0001/initramfs
        cmdline: root=UUID=abc rasa.commit=commit-0001 rasa.restore=0
";
        fs::write(limine_dir.join("limine.conf"), conf).unwrap();

        let mut cfg = RasaConfig::default();
        cfg.efi_mnt = tmp.clone();

        assert_eq!(
            read_limine_default_commit(&cfg).as_deref(),
            Some("commit-0002")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dir_fingerprint_detects_content_change_with_same_size_and_mtime() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = std::env::temp_dir().join(format!(
            "rasa_test_fp_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let dir_a = tmp.join("a");
        let dir_b = tmp.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let file_a = dir_a.join("conf");
        let file_b = dir_b.join("conf");
        fs::write(&file_a, b"AAAA").unwrap();
        fs::write(&file_b, b"BBBB").unwrap();

        // Force identical mtime on both files
        let ts = [
            libc::timespec {
                tv_sec: 1_700_000_000,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: 1_700_000_000,
                tv_nsec: 0,
            },
        ];
        for p in [&file_a, &file_b] {
            let c_p = CString::new(p.as_os_str().as_bytes()).unwrap();
            let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_p.as_ptr(), ts.as_ptr(), 0) };
            assert_eq!(rc, 0);
        }

        let fp_a = super::dir_fingerprint(&dir_a).unwrap();
        let fp_b = super::dir_fingerprint(&dir_b).unwrap();
        assert_ne!(fp_a, fp_b);

        let _ = fs::remove_dir_all(&tmp);
    }
}
