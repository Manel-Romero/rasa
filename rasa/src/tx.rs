use crate::bail;
use crate::boot;
use crate::btrfs;
use crate::config::RasaConfig;
use crate::error::{RasaError, Result};
use crate::lock_ns::RasaContext;
use crate::spec;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

fn run_tx_in_tmp(
    ctx: &RasaContext,
    cmd_args: &[String],
) -> Result<(String, PathBuf, String, PathBuf)> {
    let (_, head_id, head_path) = btrfs::head_commit(&ctx.cfg.pool_mnt)?;
    let next_id = btrfs::next_commit_id(&ctx.cfg.pool_mnt)?;
    let tmp_path = ctx.cfg.pool_mnt.join(format!("@core_{}.tmp", next_id));

    eprintln!("[rasa] Cloning {} -> @core_{}.tmp...", head_id, next_id);
    btrfs::snapshot_rw(&head_path, &tmp_path)?;

    match run_in_isolated_chroot(&ctx.cfg, &tmp_path, cmd_args) {
        Ok(0) => Ok((head_id, head_path, next_id, tmp_path)),
        Ok(code) => {
            eprintln!(
                "[rasa] Transaction aborted (exit code={}), deleting {}...",
                code,
                tmp_path.display()
            );
            btrfs::delete_subvolume(&tmp_path)?;
            Err(RasaError::msg(format!(
                "tx command returned exit code {}",
                code
            )))
        }
        Err(e) => {
            eprintln!(
                "[rasa] Error executing tx ({}), deleting {}...",
                e,
                tmp_path.display()
            );
            let _ = btrfs::delete_subvolume(&tmp_path);
            Err(e)
        }
    }
}

pub fn cmd_tx(
    ctx: &RasaContext,
    cmd_args: &[String],
    message: Option<String>,
    rebuild_initramfs: bool,
) -> Result<()> {
    if cmd_args.is_empty() {
        bail!("Usage: rasa tx [--rebuild-initramfs] [-m msg] <cmd... | shell>");
    }

    let (head_id, head_path, next_id, tmp_path) = run_tx_in_tmp(ctx, cmd_args)?;
    let msg = message.unwrap_or_else(|| format!("tx: {}", cmd_args.join(" ")));
    if let Err(e) = boot::finalize_commit(
        ctx,
        Some(&head_id),
        Some(&head_path),
        &next_id,
        &tmp_path,
        &msg,
        rebuild_initramfs,
        false,
    ) {
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }
    Ok(())
}

fn update_custom_list_atomic(pool_mnt: &Path, pkgs: &[String]) -> Result<()> {
    let pkg_dir = spec::spec_dir(pool_mnt).join("packages");
    fs::create_dir_all(&pkg_dir)?;
    let custom_list_path = pkg_dir.join("custom.list");

    let mut set = std::collections::BTreeSet::new();
    match fs::read_to_string(&custom_list_path) {
        Ok(content) => {
            for line in content.lines() {
                let trimmed = line.split('#').next().unwrap_or("").trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_string());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    for pkg in pkgs {
        set.insert(pkg.clone());
    }

    let mut out = String::new();
    for item in &set {
        out.push_str(item);
        out.push('\n');
    }
    crate::config::write_atomic_with_dir_fsync(&custom_list_path, out.as_bytes())
}

pub fn cmd_add(ctx: &RasaContext, pkgs: &[String]) -> Result<()> {
    if pkgs.is_empty() {
        bail!("Usage: rasa add <pkg...>");
    }
    let mut tx_cmd = vec!["xbps-install".into(), "-Sy".into(), "--".into()];
    tx_cmd.extend(pkgs.iter().cloned());
    let msg = format!("add: {}", pkgs.join(" "));

    let (head_id, head_path, next_id, tmp_path) = run_tx_in_tmp(ctx, &tx_cmd)?;

    if let Err(e) = boot::finalize_commit(
        ctx,
        Some(&head_id),
        Some(&head_path),
        &next_id,
        &tmp_path,
        &msg,
        false,
        false,
    ) {
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    update_custom_list_atomic(&ctx.cfg.pool_mnt, pkgs)?;
    Ok(())
}

fn path_to_cstr(p: &Path, label: &str) -> Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|e| RasaError::msg(format!("Invalid {} path ({}): {}", label, p.display(), e)))
}

unsafe fn write_stderr_raw(msg: &[u8]) {
    let mut off = 0;
    while off < msg.len() {
        let n = unsafe {
            libc::write(
                2,
                msg[off..].as_ptr() as *const libc::c_void,
                msg.len() - off,
            )
        };
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
}

unsafe fn mount_bind_slave(
    src: &CString,
    dst: &CString,
    recursive: bool,
    slave: bool,
) -> std::result::Result<(), ()> {
    let flags = libc::MS_BIND | if recursive { libc::MS_REC } else { 0 };
    if unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), ptr::null(), flags, ptr::null()) } != 0 {
        return Err(());
    }
    if slave
        && unsafe {
            libc::mount(
                ptr::null(),
                dst.as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_SLAVE,
                ptr::null(),
            )
        } != 0
    {
        return Err(());
    }
    Ok(())
}

pub fn run_in_isolated_chroot(cfg: &RasaConfig, root: &Path, cmd_args: &[String]) -> Result<i32> {
    let sys_dst = root.join("sys");
    let dev_dst = root.join("dev");
    let proc_dst = root.join("proc");
    let run_dst = root.join("run");
    let xbps_cache_dst = root.join("var/cache/xbps");
    let xbps_cache_src = cfg.pool_mnt.join("@state/xbps-cache");
    let resolv_src = Path::new("/etc/resolv.conf");
    let resolv_dst = root.join("etc/resolv.conf");
    let has_resolv = resolv_src.exists();

    let exec_argv: Vec<String> = if cmd_args.len() == 1 && cmd_args[0] == "shell" {
        vec![cfg.shell.clone(), "-l".into()]
    } else {
        cmd_args.to_vec()
    };

    // Pre-allocate all CStrings and argv pointer table before fork() for async-signal-safety.
    let c_root = path_to_cstr(root, "root")?;
    let c_slash = CString::new("/").map_err(|e| RasaError::msg(format!("Invalid slash path: {}", e)))?;
    let c_sys_src = path_to_cstr(Path::new("/sys"), "sys source")?;
    let c_sys_dst = path_to_cstr(&sys_dst, "sys")?;
    let c_dev_src = path_to_cstr(Path::new("/dev"), "dev source")?;
    let c_dev_dst = path_to_cstr(&dev_dst, "dev")?;
    let c_xbps_src = path_to_cstr(&xbps_cache_src, "xbps-cache source")?;
    let c_xbps_dst = path_to_cstr(&xbps_cache_dst, "xbps-cache")?;
    let c_tmpfs = CString::new("tmpfs").map_err(|e| RasaError::msg(format!("Invalid tmpfs: {}", e)))?;
    let c_tmpfs_opts =
        CString::new("mode=0755").map_err(|e| RasaError::msg(format!("Invalid tmpfs opts: {}", e)))?;
    let c_run_dst = path_to_cstr(&run_dst, "run")?;
    let c_resolv_src = path_to_cstr(resolv_src, "resolv.conf source")?;
    let c_resolv_dst = path_to_cstr(&resolv_dst, "resolv.conf")?;
    let c_proc_src = CString::new("proc").map_err(|e| RasaError::msg(format!("Invalid proc source: {}", e)))?;
    let c_proc_dst = path_to_cstr(&proc_dst, "proc")?;
    let c_args: Vec<CString> = exec_argv
        .iter()
        .map(|s| {
            CString::new(s.as_bytes())
                .map_err(|e| RasaError::msg(format!("Invalid NUL byte in command argument: {}", e)))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(ptr::null());

    fs::create_dir_all(&sys_dst)?;
    fs::create_dir_all(&dev_dst)?;
    fs::create_dir_all(&proc_dst)?;
    fs::create_dir_all(&run_dst)?;
    fs::create_dir_all(&xbps_cache_dst)?;
    fs::create_dir_all(&xbps_cache_src)?;
    if let Some(p) = resolv_dst.parent() {
        fs::create_dir_all(p)?;
    }
    ensure_regular_resolv_dst(&resolv_dst)?;

    let mid_pid = unsafe { libc::fork() };
    if mid_pid < 0 {
        return Err(RasaError::io("fork()", std::io::Error::last_os_error()));
    }

    if mid_pid == 0 {
        let flags = libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS;
        if unsafe { libc::unshare(flags) } != 0 {
            unsafe {
                write_stderr_raw(b"[rasa] chroot child: unshare failed\n");
                libc::_exit(125);
            }
        }

        // Perform all chroot mounts inside the private mount namespace so SIGKILL
        // can never leak mounts onto the host.
        unsafe {
            if libc::mount(
                ptr::null(),
                c_slash.as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            ) != 0
            {
                write_stderr_raw(b"[rasa] chroot child: mount / MS_PRIVATE failed\n");
                libc::_exit(126);
            }

            if mount_bind_slave(&c_sys_src, &c_sys_dst, true, true).is_err() {
                write_stderr_raw(b"[rasa] chroot child: bind mount /sys failed\n");
                libc::_exit(126);
            }
            if mount_bind_slave(&c_dev_src, &c_dev_dst, true, true).is_err() {
                write_stderr_raw(b"[rasa] chroot child: bind mount /dev failed\n");
                libc::_exit(126);
            }
            if mount_bind_slave(&c_xbps_src, &c_xbps_dst, false, false).is_err() {
                write_stderr_raw(b"[rasa] chroot child: bind mount xbps-cache failed\n");
                libc::_exit(126);
            }

            if libc::mount(
                c_tmpfs.as_ptr(),
                c_run_dst.as_ptr(),
                c_tmpfs.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                c_tmpfs_opts.as_ptr() as *const libc::c_void,
            ) != 0
            {
                write_stderr_raw(b"[rasa] chroot child: mount tmpfs /run failed\n");
                libc::_exit(126);
            }

            if has_resolv {
                if mount_bind_slave(&c_resolv_src, &c_resolv_dst, false, false).is_err() {
                    write_stderr_raw(b"[rasa] chroot child: bind mount /etc/resolv.conf failed\n");
                    libc::_exit(126);
                }
                if libc::mount(
                    ptr::null(),
                    c_resolv_dst.as_ptr(),
                    ptr::null(),
                    libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                    ptr::null(),
                ) != 0
                {
                    write_stderr_raw(b"[rasa] chroot child: remount ro /etc/resolv.conf failed\n");
                    libc::_exit(126);
                }
            }
        }

        let inner_pid = unsafe { libc::fork() };
        if inner_pid < 0 {
            unsafe {
                write_stderr_raw(b"[rasa] chroot child: inner fork failed\n");
                libc::_exit(125);
            }
        }

        if inner_pid == 0 {
            unsafe {
                if libc::mount(
                    c_proc_src.as_ptr(),
                    c_proc_dst.as_ptr(),
                    c_proc_src.as_ptr(),
                    0,
                    ptr::null(),
                ) != 0
                {
                    write_stderr_raw(b"[rasa] chroot child: mount /proc failed\n");
                    libc::_exit(126);
                }
                if libc::chroot(c_root.as_ptr()) != 0 || libc::chdir(c_slash.as_ptr()) != 0 {
                    write_stderr_raw(b"[rasa] chroot child: chroot/chdir failed\n");
                    libc::_exit(126);
                }
                libc::execvp(argv_ptrs[0], argv_ptrs.as_ptr());
                write_stderr_raw(b"[rasa] chroot child: execvp failed\n");
                libc::_exit(127);
            }
        }

        let mut inner_status: libc::c_int = 0;
        let w_inner = unsafe { libc::waitpid(inner_pid, &mut inner_status, 0) };
        if w_inner < 0 {
            unsafe {
                write_stderr_raw(b"[rasa] chroot child: waitpid failed\n");
                libc::_exit(125);
            }
        }
        if libc::WIFEXITED(inner_status) {
            unsafe { libc::_exit(libc::WEXITSTATUS(inner_status)) };
        } else if libc::WIFSIGNALED(inner_status) {
            unsafe { libc::_exit(128 + libc::WTERMSIG(inner_status)) };
        } else {
            unsafe { libc::_exit(1) };
        }
    }

    let mut status: libc::c_int = 0;
    let w = unsafe { libc::waitpid(mid_pid, &mut status, 0) };

    if w < 0 {
        return Err(RasaError::io("waitpid", std::io::Error::last_os_error()));
    }
    if libc::WIFEXITED(status) {
        Ok(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Ok(128 + libc::WTERMSIG(status))
    } else {
        Ok(1)
    }
}

fn ensure_regular_resolv_dst(resolv_dst: &Path) -> Result<()> {
    match resolv_dst.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::remove_file(resolv_dst)?;
            fs::write(resolv_dst, "")?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::write(resolv_dst, "")?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rasa_tx_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ensure_regular_resolv_dst_replaces_dangling_and_live_symlinks() {
        let dir = make_temp_dir("resolv");
        let dangling = dir.join("dangling_resolv.conf");
        symlink("/nonexistent/target/resolv.conf", &dangling).unwrap();
        ensure_regular_resolv_dst(&dangling).unwrap();
        assert!(!dangling.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(dangling.is_file());

        let target = dir.join("real.conf");
        fs::write(&target, "nameserver 1.1.1.1\n").unwrap();
        let live = dir.join("live_resolv.conf");
        symlink(&target, &live).unwrap();
        ensure_regular_resolv_dst(&live).unwrap();
        assert!(!live.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(live.is_file());

        let missing = dir.join("missing_resolv.conf");
        ensure_regular_resolv_dst(&missing).unwrap();
        assert!(missing.is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_custom_list_atomic_merges_and_dedups() {
        let pool = make_temp_dir("custom_list");
        let pkg_dir = spec::spec_dir(&pool).join("packages");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("custom.list"), "vim\n# comment\ngit\n").unwrap();

        update_custom_list_atomic(&pool, &["tmux".into(), "vim".into()]).unwrap();
        let out = fs::read_to_string(pkg_dir.join("custom.list")).unwrap();
        assert_eq!(out, "git\ntmux\nvim\n");

        let _ = fs::remove_dir_all(&pool);
    }
}
