use crate::btrfs;
use crate::config::{CmdlineInfo, RasaConfig, discover_esp_device, discover_pool_device};
use crate::error::{RasaError, Result};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;

pub struct RasaContext {
    _lock_file: Option<File>,
    pub cfg: RasaConfig,
    pub btrfs_uuid: String,
    pub luks_uuid: Option<String>,
    #[allow(dead_code)]
    pub booted_commit: Option<String>,
    pub esp_mounted: bool,
}

impl Drop for RasaContext {
    fn drop(&mut self) {
        if self.esp_mounted {
            if let Ok(dir) = File::open(&self.cfg.efi_mnt) {
                unsafe { libc::syncfs(dir.as_raw_fd()) };
            }
            let _ = umount_path(&self.cfg.efi_mnt, false);
        }
        let _ = umount_path(&self.cfg.pool_mnt, false);
    }
}

impl RasaContext {
    pub fn enter(cmdline: &CmdlineInfo, mount_esp: bool) -> Result<Self> {
        Self::enter_inner(cmdline, mount_esp, false)
    }

    /// Enters an isolated mount namespace in read-only mode, acquiring a shared
    /// flock (`LOCK_SH | LOCK_NB`) without mutating state via cleanup_orphans.
    pub fn enter_readonly(cmdline: &CmdlineInfo, mount_esp: bool) -> Result<Self> {
        Self::enter_inner(cmdline, mount_esp, true)
    }

    fn enter_inner(cmdline: &CmdlineInfo, mount_esp: bool, readonly: bool) -> Result<Self> {
        let mut cfg = RasaConfig::default();

        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&cfg.lock_path)?;

        let lock_op = if readonly {
            libc::LOCK_SH | libc::LOCK_NB
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        let rc = unsafe { libc::flock(f.as_raw_fd(), lock_op) };
        if rc != 0 {
            let kind = if readonly { "shared" } else { "exclusive" };
            return Err(RasaError::msg(format!(
                "Could not acquire {} lock on {} (is another rasa instance running?)",
                kind,
                cfg.lock_path.display()
            )));
        }
        let lock_file = Some(f);

        if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
            return Err(RasaError::io(
                "unshare(CLONE_NEWNS)",
                std::io::Error::last_os_error(),
            ));
        }

        let root_c = CString::new("/").unwrap();
        if unsafe {
            libc::mount(
                ptr::null(),
                root_c.as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            )
        } != 0
        {
            return Err(RasaError::io(
                "mount(MS_REC|MS_PRIVATE)",
                std::io::Error::last_os_error(),
            ));
        }

        let (pool_dev, btrfs_uuid) = discover_pool_device(cmdline, &cfg)?;
        fs::create_dir_all(&cfg.pool_mnt)?;
        let ro_flag = if readonly { libc::MS_RDONLY } else { 0 };
        let rw_suffix = if readonly { "" } else { ",rw" };
        let pool_opts = format!("{},subvolid=5{}", cfg.btrfs_opts, rw_suffix);
        mount_fs(Path::new(&pool_dev), &cfg.pool_mnt, "btrfs", ro_flag, &pool_opts)?;

        let default_btrfs_opts = cfg.btrfs_opts.clone();
        // Load overrides from @rasa_meta/config.toml once the pool is mounted
        cfg.load_from_pool()?;
        if cfg.btrfs_opts != default_btrfs_opts {
            let remount_opts = format!("{},subvolid=5{}", cfg.btrfs_opts, rw_suffix);
            mount_fs(
                Path::new(&pool_dev),
                &cfg.pool_mnt,
                "btrfs",
                libc::MS_REMOUNT | ro_flag,
                &remount_opts,
            )?;
        }

        if mount_esp {
            let esp_dev = discover_esp_device(&cfg)?;
            fs::create_dir_all(&cfg.efi_mnt)?;
            mount_fs(
                Path::new(&esp_dev),
                &cfg.efi_mnt,
                "vfat",
                ro_flag,
                "umask=0077",
            )?;
        }

        if !readonly {
            cleanup_orphans(&cfg, cmdline.booted_commit.as_deref(), mount_esp)?;
        }

        Ok(Self {
            _lock_file: lock_file,
            cfg,
            btrfs_uuid,
            luks_uuid: cmdline.luks_uuid.clone(),
            booted_commit: cmdline.booted_commit.clone(),
            esp_mounted: mount_esp,
        })
    }
}

fn path_to_cstring(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|e| RasaError::msg(format!("Path contains NUL byte ({}): {}", p.display(), e)))
}

fn parse_mount_opts(opts: &str) -> (libc::c_ulong, String) {
    let mut flags: libc::c_ulong = 0;
    let mut data_parts = Vec::new();
    for tok in opts.split(',').filter(|s| !s.is_empty()) {
        match tok {
            "ro" => flags |= libc::MS_RDONLY,
            "rw" => flags &= !libc::MS_RDONLY,
            "remount" => flags |= libc::MS_REMOUNT,
            "noatime" => flags |= libc::MS_NOATIME,
            "atime" => flags &= !libc::MS_NOATIME,
            "relatime" => flags |= libc::MS_RELATIME,
            "norelatime" => flags &= !libc::MS_RELATIME,
            "strictatime" => flags |= libc::MS_STRICTATIME,
            "nostrictatime" => flags &= !libc::MS_STRICTATIME,
            "nodiratime" => flags |= libc::MS_NODIRATIME,
            "diratime" => flags &= !libc::MS_NODIRATIME,
            "lazytime" => flags |= libc::MS_LAZYTIME,
            "nolazytime" => flags &= !libc::MS_LAZYTIME,
            "nodev" => flags |= libc::MS_NODEV,
            "dev" => flags &= !libc::MS_NODEV,
            "nosuid" => flags |= libc::MS_NOSUID,
            "suid" => flags &= !libc::MS_NOSUID,
            "noexec" => flags |= libc::MS_NOEXEC,
            "exec" => flags &= !libc::MS_NOEXEC,
            "sync" => flags |= libc::MS_SYNCHRONOUS,
            "async" => flags &= !libc::MS_SYNCHRONOUS,
            "dirsync" => flags |= libc::MS_DIRSYNC,
            "silent" => flags |= libc::MS_SILENT,
            "loud" => flags &= !libc::MS_SILENT,
            "mand" => flags |= libc::MS_MANDLOCK,
            "nomand" => flags &= !libc::MS_MANDLOCK,
            "iversion" => flags |= libc::MS_I_VERSION,
            "noiversion" => flags &= !libc::MS_I_VERSION,
            "defaults" => {}
            other => data_parts.push(other),
        }
    }
    (flags, data_parts.join(","))
}

pub fn mount_fs(
    src: &Path,
    dst: &Path,
    fstype: &str,
    extra_flags: libc::c_ulong,
    opts: &str,
) -> Result<()> {
    let (parsed_flags, data_str) = parse_mount_opts(opts);
    let flags = parsed_flags | extra_flags;
    let src_c = path_to_cstring(src)?;
    let dst_c = path_to_cstring(dst)?;
    let fstype_c = CString::new(fstype)
        .map_err(|e| RasaError::msg(format!("Invalid fstype '{}': {}", fstype, e)))?;
    let data_c = if data_str.is_empty() {
        None
    } else {
        Some(
            CString::new(data_str.as_str())
                .map_err(|e| RasaError::msg(format!("Invalid mount opts '{}': {}", data_str, e)))?,
        )
    };
    let data_ptr = data_c
        .as_ref()
        .map_or(ptr::null(), |c| c.as_ptr() as *const libc::c_void);

    let rc = unsafe {
        libc::mount(
            src_c.as_ptr(),
            dst_c.as_ptr(),
            fstype_c.as_ptr(),
            flags,
            data_ptr,
        )
    };
    if rc != 0 {
        return Err(RasaError::io(
            format!(
                "mount({}, {}, {}, opts='{}')",
                src.display(),
                dst.display(),
                fstype,
                opts
            ),
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

pub fn umount_path(dst: &Path, detach: bool) -> Result<()> {
    let dst_c = path_to_cstring(dst)?;
    let flags = if detach { libc::MNT_DETACH } else { 0 };
    let rc = unsafe { libc::umount2(dst_c.as_ptr(), flags) };
    if rc != 0 {
        return Err(RasaError::io(
            format!("umount2({})", dst.display()),
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn cleanup_orphans(cfg: &RasaConfig, booted_commit: Option<&str>, esp_mounted: bool) -> Result<()> {
    let pool = &cfg.pool_mnt;
    if let Ok(entries) = fs::read_dir(pool) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("@core_commit-") && name.ends_with(".tmp") {
                eprintln!("[rasa] Cleaning up orphan subvolume: {}", name);
                if let Err(e) = btrfs::delete_subvolume(&entry.path()) {
                    eprintln!("[rasa WARN] Failed to delete orphan subvolume {}: {}", name, e);
                }
            }
        }
    }

    if esp_mounted {
        let efi_rasa = cfg.efi_mnt.join("rasa");
        let manifests_dir = pool.join("@rasa_meta/manifests");
        if efi_rasa.is_dir()
            && let Ok(entries) = fs::read_dir(&efi_rasa)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("commit-") {
                    continue;
                }
                if name.ends_with(".tmp") {
                    eprintln!("[rasa] Cleaning up orphan ESP temp entry: {}", name);
                    let path = entry.path();
                    let res = if path.is_dir() {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_file(&path)
                    };
                    if let Err(e) = res {
                        eprintln!("[rasa WARN] Failed to remove orphan ESP temp {}: {}", name, e);
                    }
                    continue;
                }
                if booted_commit == Some(name.as_str()) {
                    continue;
                }
                let manifest_path = manifests_dir.join(format!("{}.json", name));
                let subvol_path = pool.join(format!("@core_{}", name));
                if !manifest_path.exists() && !subvol_path.exists() {
                    eprintln!("[rasa] Cleaning up orphan ESP directory: {}", name);
                    if let Err(e) = fs::remove_dir_all(entry.path()) {
                        eprintln!("[rasa WARN] Failed to remove orphan ESP directory {}: {}", name, e);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mount_opts_vfs_flags() {
        let (flags, data) = parse_mount_opts(
            "compress=zstd:3,noatime,sync,dirsync,lazytime,strictatime,silent,mand,iversion,subvolid=5",
        );
        assert_ne!(flags & libc::MS_NOATIME, 0);
        assert_ne!(flags & libc::MS_SYNCHRONOUS, 0);
        assert_ne!(flags & libc::MS_DIRSYNC, 0);
        assert_ne!(flags & libc::MS_LAZYTIME, 0);
        assert_ne!(flags & libc::MS_STRICTATIME, 0);
        assert_ne!(flags & libc::MS_SILENT, 0);
        assert_ne!(flags & libc::MS_MANDLOCK, 0);
        assert_ne!(flags & libc::MS_I_VERSION, 0);
        assert_eq!(data, "compress=zstd:3,subvolid=5");
    }

    #[test]
    fn test_parse_mount_opts_ro_rw_override() {
        let (flags_rw, data_rw) = parse_mount_opts("compress=zstd:3,ro,subvolid=5,rw");
        assert_eq!(flags_rw & libc::MS_RDONLY, 0);
        assert_eq!(data_rw, "compress=zstd:3,subvolid=5");

        let (flags_ro, _) = parse_mount_opts("compress=zstd:3,rw,subvolid=5,ro");
        assert_ne!(flags_ro & libc::MS_RDONLY, 0);
    }
}
