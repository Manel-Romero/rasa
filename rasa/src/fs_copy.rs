use crate::bail;
use crate::error::{RasaError, Result};
use std::ffi::{CString, OsStr};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct CopyOptions {
    pub preserve_owner: bool,
    pub preserve_mode: bool,
    pub preserve_times: bool,
    pub create_parents: bool,
    pub replace_existing: bool,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self {
            preserve_owner: true,
            preserve_mode: true,
            preserve_times: true,
            create_parents: true,
            replace_existing: true,
        }
    }
}

/// Tracks a directory whose final mode/timestamps must be restored after
/// all child entries have been populated.
pub struct DeferredDirMeta {
    path: PathBuf,
    mode: Option<u32>,
    times: Option<[libc::timespec; 2]>,
}

/// Restores deferred directory modes and timestamps in reverse creation order
/// (deepest directories first) so parent mtimes are not perturbed by child updates.
pub fn restore_deferred_dir_meta(deferred: Vec<DeferredDirMeta>) -> Result<()> {
    for entry in deferred.into_iter().rev() {
        if let Some(mode) = entry.mode {
            fs::set_permissions(&entry.path, fs::Permissions::from_mode(mode))?;
        }
        if let Some(times) = entry.times {
            let parent = entry.path.parent().unwrap_or_else(|| Path::new("/"));
            let name = entry
                .path
                .file_name()
                .ok_or_else(|| RasaError::msg(format!("Invalid deferred dir path: {}", entry.path.display())))?;
            let parent_fd = open_dir_nofollow(parent, false)?;
            let c_name = osstr_to_cstring(name)?;
            utimensat_nofollow(parent_fd.as_raw_fd(), &c_name, &times, &entry.path)?;
        }
    }
    Ok(())
}

fn osstr_to_cstring(s: &OsStr) -> Result<CString> {
    CString::new(s.as_bytes())
        .map_err(|_| RasaError::msg(format!("Path contains NUL byte: {}", s.to_string_lossy())))
}

fn metadata_timespecs(meta: &Metadata) -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec() as libc::c_long,
        },
        libc::timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec() as libc::c_long,
        },
    ]
}

fn fstat_fd(fd: RawFd) -> Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(st)
}

fn fstatat_nofollow(parent_fd: RawFd, c_name: &CString) -> Result<Option<libc::stat>> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent_fd,
            c_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(Some(st));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(err.into())
    }
}

fn fchown_fd(fd: RawFd, uid: u32, gid: u32) -> Result<()> {
    let rc = unsafe { libc::fchown(fd, uid as libc::uid_t, gid as libc::gid_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn fchmod_fd(fd: RawFd, mode: u32) -> Result<()> {
    let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn lchown_at(parent_fd: RawFd, c_name: &CString, uid: u32, gid: u32) -> Result<()> {
    let rc = unsafe {
        libc::fchownat(
            parent_fd,
            c_name.as_ptr(),
            uid as libc::uid_t,
            gid as libc::gid_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn utimensat_nofollow(
    parent_fd: RawFd,
    c_name: &CString,
    times: &[libc::timespec; 2],
    display_path: &Path,
) -> Result<()> {
    let rc = unsafe {
        libc::utimensat(
            parent_fd,
            c_name.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(RasaError::io(
            format!("utimensat({})", display_path.display()),
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn openat_dir_nofollow_cstr(parent: RawFd, c_name: &CString, create: bool) -> Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent, c_name.as_ptr(), flags) };
    if fd >= 0 {
        return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    let err = io::Error::last_os_error();
    if create && err.kind() == io::ErrorKind::NotFound {
        let rc = unsafe { libc::mkdirat(parent, c_name.as_ptr(), 0o755) };
        if rc != 0 {
            let mk_err = io::Error::last_os_error();
            if mk_err.raw_os_error() != Some(libc::EEXIST) {
                return Err(mk_err.into());
            }
        }
        let fd2 = unsafe { libc::openat(parent, c_name.as_ptr(), flags) };
        if fd2 >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd2) });
        }
        let err2 = io::Error::last_os_error();
        if err2.raw_os_error() == Some(libc::ELOOP) || err2.raw_os_error() == Some(libc::ENOTDIR) {
            bail!(
                "Refusing to traverse symlink or non-directory intermediate path: {}",
                c_name.to_string_lossy()
            );
        }
        return Err(err2.into());
    }
    if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
        bail!(
            "Refusing to traverse symlink or non-directory intermediate path: {}",
            c_name.to_string_lossy()
        );
    }
    Err(err.into())
}

/// Opens a single directory component relative to `parent` without following symlinks.
#[allow(dead_code)]
pub fn openat_dir_nofollow(parent: RawFd, name: &str, create: bool) -> Result<OwnedFd> {
    let c_name = CString::new(name)
        .map_err(|_| RasaError::msg(format!("Path component contains NUL byte: {}", name)))?;
    openat_dir_nofollow_cstr(parent, &c_name, create)
}

/// Opens `path` component-by-component without following symlinks.
pub fn open_dir_nofollow(path: &Path, create: bool) -> Result<OwnedFd> {
    let mut cur = if path.is_absolute() {
        openat_dir_nofollow_cstr(libc::AT_FDCWD, &CString::new("/").unwrap(), false)?
    } else {
        openat_dir_nofollow_cstr(libc::AT_FDCWD, &CString::new(".").unwrap(), false)?
    };

    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                bail!("Refusing '..' in path: {}", path.display());
            }
            Component::Prefix(_) => {
                bail!("Unsupported path prefix in: {}", path.display());
            }
            Component::Normal(seg) => {
                let c_seg = osstr_to_cstring(seg)?;
                cur = openat_dir_nofollow_cstr(cur.as_raw_fd(), &c_seg, create)?;
            }
        }
    }
    Ok(cur)
}

fn validate_supported_file_type(meta: &Metadata, src_path: &Path) -> Result<()> {
    let ft = meta.file_type();
    if ft.is_file() || ft.is_dir() || ft.is_symlink() {
        return Ok(());
    }
    let kind = if ft.is_fifo() {
        "FIFO (named pipe)"
    } else if ft.is_socket() {
        "Unix domain socket"
    } else if ft.is_char_device() {
        "character device"
    } else if ft.is_block_device() {
        "block device"
    } else {
        "unsupported special file"
    };
    bail!(
        "Cannot copy {} '{}': special files are not supported",
        kind,
        src_path.display()
    );
}

fn remove_dir_all_at(parent_fd: RawFd, c_name: &CString) -> Result<()> {
    let dir_fd = openat_dir_nofollow_cstr(parent_fd, c_name, false)?;
    let st = fstat_fd(dir_fd.as_raw_fd())?;
    if (st.st_mode & 0o200) == 0 {
        let _ = fchmod_fd(dir_fd.as_raw_fd(), (st.st_mode as u32) | 0o200);
    }
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        unsafe { libc::close(dup_fd) };
        return Err(io::Error::last_os_error().into());
    }
    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0) };
        }
    }
    let _guard = DirGuard(dirp);

    loop {
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let name_cstr = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = name_cstr.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let child_c = CString::new(bytes).map_err(|_| RasaError::msg("Invalid directory entry name"))?;
        if let Some(child_st) = fstatat_nofollow(dir_fd.as_raw_fd(), &child_c)? {
            if (child_st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                remove_dir_all_at(dir_fd.as_raw_fd(), &child_c)?;
            } else if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), child_c.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
    }

    if unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn remove_existing_at(parent_fd: RawFd, c_name: &CString, st: &libc::stat) -> Result<()> {
    if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
        remove_dir_all_at(parent_fd, c_name)
    } else if unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), 0) } != 0 {
        Err(io::Error::last_os_error().into())
    } else {
        Ok(())
    }
}

fn copy_regular_file_at(
    src_path: &Path,
    src_meta: &Metadata,
    dst_parent_fd: RawFd,
    c_name: &CString,
    dst_display: &Path,
    opts: CopyOptions,
    override_owner: Option<(u32, u32)>,
) -> Result<()> {
    if let Some(st) = fstatat_nofollow(dst_parent_fd, c_name)? {
        let fmt = st.st_mode & libc::S_IFMT;
        if fmt == libc::S_IFLNK && override_owner.is_some() {
            bail!("Refusing to follow or overwrite symlink: {}", dst_display.display());
        }
        if !opts.replace_existing {
            bail!("Destination already exists: {}", dst_display.display());
        }
        if fmt == libc::S_IFDIR || fmt == libc::S_IFLNK {
            remove_existing_at(dst_parent_fd, c_name, &st)?;
        }
    }

    let mut src_file = fs::File::open(src_path)?;
    let fd = unsafe {
        libc::openat(
            dst_parent_fd,
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!("Refusing to follow or overwrite symlink: {}", dst_display.display());
        }
        return Err(err.into());
    }
    let mut dst_file = unsafe { fs::File::from_raw_fd(fd) };
    io::copy(&mut src_file, &mut dst_file)?;

    if let Some((uid, gid)) = override_owner {
        fchown_fd(dst_file.as_raw_fd(), uid, gid)?;
    } else if opts.preserve_owner {
        fchown_fd(dst_file.as_raw_fd(), src_meta.uid(), src_meta.gid())?;
    }
    if opts.preserve_mode {
        fchmod_fd(dst_file.as_raw_fd(), src_meta.permissions().mode())?;
    }
    if opts.preserve_times {
        let times = metadata_timespecs(src_meta);
        utimensat_nofollow(dst_parent_fd, c_name, &times, dst_display)?;
    }
    Ok(())
}

fn copy_symlink_at(
    src_path: &Path,
    src_meta: &Metadata,
    dst_parent_fd: RawFd,
    c_name: &CString,
    dst_display: &Path,
    opts: CopyOptions,
    override_owner: Option<(u32, u32)>,
) -> Result<()> {
    if let Some(st) = fstatat_nofollow(dst_parent_fd, c_name)? {
        if !opts.replace_existing {
            bail!("Destination already exists: {}", dst_display.display());
        }
        remove_existing_at(dst_parent_fd, c_name, &st)?;
    }

    let target = fs::read_link(src_path)?;
    let c_target = osstr_to_cstring(target.as_os_str())?;
    if unsafe { libc::symlinkat(c_target.as_ptr(), dst_parent_fd, c_name.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if let Some((uid, gid)) = override_owner {
        lchown_at(dst_parent_fd, c_name, uid, gid)?;
    } else if opts.preserve_owner {
        lchown_at(dst_parent_fd, c_name, src_meta.uid(), src_meta.gid())?;
    }
    if opts.preserve_times {
        let times = metadata_timespecs(src_meta);
        utimensat_nofollow(dst_parent_fd, c_name, &times, dst_display)?;
    }
    Ok(())
}

fn copy_tree_inner(
    src_dir: &Path,
    src_meta: &Metadata,
    dst_parent_fd: RawFd,
    c_name: &CString,
    dst_display: &Path,
    opts: CopyOptions,
    override_owner: Option<(u32, u32)>,
) -> Result<()> {
    if let Some(st) = fstatat_nofollow(dst_parent_fd, c_name)? {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            if !opts.replace_existing {
                bail!("Destination exists and is not a directory: {}", dst_display.display());
            }
            remove_existing_at(dst_parent_fd, c_name, &st)?;
        }
    }

    let dst_fd = openat_dir_nofollow_cstr(dst_parent_fd, c_name, true)?;
    let existing_st = fstat_fd(dst_fd.as_raw_fd())?;
    let existing_mode = existing_st.st_mode as u32;
    if (existing_mode & 0o200) == 0 {
        fchmod_fd(dst_fd.as_raw_fd(), existing_mode | 0o200)?;
    }

    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let child_src = entry.path();
        let child_meta = fs::symlink_metadata(&child_src)?;
        validate_supported_file_type(&child_meta, &child_src)?;

        let child_name = entry.file_name();
        let c_child = osstr_to_cstring(&child_name)?;
        let child_dst = dst_display.join(&child_name);
        let ft = child_meta.file_type();

        if ft.is_dir() {
            copy_tree_inner(
                &child_src,
                &child_meta,
                dst_fd.as_raw_fd(),
                &c_child,
                &child_dst,
                opts,
                override_owner,
            )?;
        } else if ft.is_symlink() {
            copy_symlink_at(
                &child_src,
                &child_meta,
                dst_fd.as_raw_fd(),
                &c_child,
                &child_dst,
                opts,
                override_owner,
            )?;
        } else {
            copy_regular_file_at(
                &child_src,
                &child_meta,
                dst_fd.as_raw_fd(),
                &c_child,
                &child_dst,
                opts,
                override_owner,
            )?;
        }
    }

    if let Some((uid, gid)) = override_owner {
        fchown_fd(dst_fd.as_raw_fd(), uid, gid)?;
    } else if opts.preserve_owner {
        fchown_fd(dst_fd.as_raw_fd(), src_meta.uid(), src_meta.gid())?;
    }

    if opts.preserve_mode {
        fchmod_fd(dst_fd.as_raw_fd(), src_meta.permissions().mode())?;
    } else if (existing_mode & 0o200) == 0 {
        fchmod_fd(dst_fd.as_raw_fd(), existing_mode)?;
    }

    if opts.preserve_times {
        let times = metadata_timespecs(src_meta);
        utimensat_nofollow(dst_parent_fd, c_name, &times, dst_display)?;
    }
    Ok(())
}

/// Recursively copies `src_dir` into `dst_dir` using `openat(..., O_NOFOLLOW)`,
/// rejecting special files and deferring directory mode/time restoration until
/// after children are copied.
pub fn copy_tree_safe(src_dir: &Path, dst_dir: &Path, opts: CopyOptions) -> Result<()> {
    let src_meta = fs::symlink_metadata(src_dir)?;
    if !src_meta.file_type().is_dir() {
        bail!("Source is not a directory: {}", src_dir.display());
    }
    let parent = dst_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = dst_dir
        .file_name()
        .ok_or_else(|| RasaError::msg(format!("Invalid destination directory: {}", dst_dir.display())))?;
    let parent_fd = open_dir_nofollow(parent, opts.create_parents)?;
    let c_name = osstr_to_cstring(name)?;
    copy_tree_inner(
        src_dir,
        &src_meta,
        parent_fd.as_raw_fd(),
        &c_name,
        dst_dir,
        opts,
        None,
    )
}

/// Ensures all intermediate directories for `rel_path` exist under `dst_root`
/// without traversing symlinks or non-directories, returning the `OwnedFd`
/// of the immediate parent directory.
fn ensure_parent_dirs_nofollow(
    src_path: &Path,
    dst_root: &Path,
    rel_path: &Path,
    opts: CopyOptions,
    deferred: &mut Vec<DeferredDirMeta>,
) -> Result<OwnedFd> {
    let mut cur_fd = open_dir_nofollow(dst_root, false)?;
    let parent_rel = match rel_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Ok(cur_fd),
    };

    let normal_count = parent_rel
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    let src_ancestors: Vec<&Path> = src_path.ancestors().skip(1).take(normal_count).collect();
    let mut src_idx = src_ancestors.len();
    let mut cur_dst_path = dst_root.to_path_buf();

    for comp in parent_rel.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Invalid relative path: {}", rel_path.display());
            }
            Component::Normal(seg) => {
                src_idx -= 1;
                let src_parent_dir = src_ancestors[src_idx];
                cur_dst_path.push(seg);
                let c_seg = osstr_to_cstring(seg)?;

                let existed = fstatat_nofollow(cur_fd.as_raw_fd(), &c_seg)?.is_some();
                if !existed && !opts.create_parents {
                    bail!(
                        "Destination parent directory does not exist: {}",
                        cur_dst_path.display()
                    );
                }
                let next_fd = openat_dir_nofollow_cstr(cur_fd.as_raw_fd(), &c_seg, opts.create_parents)?;
                let st = fstat_fd(next_fd.as_raw_fd())?;
                let current_mode = st.st_mode as u32;
                if (current_mode & 0o200) == 0 {
                    fchmod_fd(next_fd.as_raw_fd(), current_mode | 0o200)?;
                }

                if !existed {
                    let src_parent_meta = fs::symlink_metadata(src_parent_dir)?;
                    if opts.preserve_owner {
                        fchown_fd(
                            next_fd.as_raw_fd(),
                            src_parent_meta.uid(),
                            src_parent_meta.gid(),
                        )?;
                    }
                    let target_mode = if opts.preserve_mode {
                        let m = src_parent_meta.permissions().mode();
                        fchmod_fd(next_fd.as_raw_fd(), m | 0o200)?;
                        Some(m)
                    } else {
                        None
                    };
                    let target_times = if opts.preserve_times {
                        Some(metadata_timespecs(&src_parent_meta))
                    } else {
                        None
                    };
                    if target_mode.is_some() || target_times.is_some() {
                        deferred.push(DeferredDirMeta {
                            path: cur_dst_path.clone(),
                            mode: target_mode,
                            times: target_times,
                        });
                    }
                } else if (current_mode & 0o200) == 0 {
                    deferred.push(DeferredDirMeta {
                        path: cur_dst_path.clone(),
                        mode: Some(current_mode),
                        times: None,
                    });
                }

                cur_fd = next_fd;
            }
        }
    }
    Ok(cur_fd)
}

/// Copies a single entry (`src_path`) to `dst_root/rel_path` for overlay promotion,
/// deferring directory mode/time restoration into `deferred`.
pub fn copy_entry_safe_deferred(
    src_path: &Path,
    dst_root: &Path,
    rel_path: &Path,
    opts: CopyOptions,
    deferred: &mut Vec<DeferredDirMeta>,
) -> Result<()> {
    let src_meta = fs::symlink_metadata(src_path)?;
    validate_supported_file_type(&src_meta, src_path)?;

    let file_name = rel_path
        .file_name()
        .ok_or_else(|| RasaError::msg(format!("Invalid relative path: {}", rel_path.display())))?;
    let c_name = osstr_to_cstring(file_name)?;
    let dst_path = dst_root.join(rel_path);

    let parent_fd = ensure_parent_dirs_nofollow(src_path, dst_root, rel_path, opts, deferred)?;
    let ft = src_meta.file_type();

    if ft.is_symlink() {
        copy_symlink_at(
            src_path,
            &src_meta,
            parent_fd.as_raw_fd(),
            &c_name,
            &dst_path,
            opts,
            None,
        )
    } else if ft.is_dir() {
        if let Some(st) = fstatat_nofollow(parent_fd.as_raw_fd(), &c_name)? {
            if !opts.replace_existing {
                bail!("Destination already exists: {}", dst_path.display());
            }
            remove_existing_at(parent_fd.as_raw_fd(), &c_name, &st)?;
        }
        let dir_fd = openat_dir_nofollow_cstr(parent_fd.as_raw_fd(), &c_name, true)?;
        if opts.preserve_owner {
            fchown_fd(dir_fd.as_raw_fd(), src_meta.uid(), src_meta.gid())?;
        }
        let target_mode = if opts.preserve_mode {
            let m = src_meta.permissions().mode();
            fchmod_fd(dir_fd.as_raw_fd(), m | 0o200)?;
            Some(m)
        } else {
            None
        };
        let target_times = if opts.preserve_times {
            Some(metadata_timespecs(&src_meta))
        } else {
            None
        };
        if target_mode.is_some() || target_times.is_some() {
            deferred.push(DeferredDirMeta {
                path: dst_path,
                mode: target_mode,
                times: target_times,
            });
        }
        Ok(())
    } else {
        copy_regular_file_at(
            src_path,
            &src_meta,
            parent_fd.as_raw_fd(),
            &c_name,
            &dst_path,
            opts,
            None,
        )
    }
}

/// Copies a single entry (`src_path`) to `dst_root/rel_path`, rejecting intermediate
/// symlinks/non-directories and restoring deferred directory metadata before returning.
#[allow(dead_code)]
pub fn copy_entry_safe(
    src_path: &Path,
    dst_root: &Path,
    rel_path: &Path,
    opts: CopyOptions,
) -> Result<()> {
    let mut deferred = Vec::new();
    copy_entry_safe_deferred(src_path, dst_root, rel_path, opts, &mut deferred)?;
    restore_deferred_dir_meta(deferred)
}

/// Recursively copies `src` (file, symlink, or directory) into `parent_fd/name`,
/// forcing ownership of all created entries to `uid:gid` and preserving mode.
pub fn copy_preserving_owner_at(
    src: &Path,
    parent_fd: RawFd,
    name: &OsStr,
    uid: u32,
    gid: u32,
) -> Result<()> {
    let src_meta = fs::symlink_metadata(src)?;
    validate_supported_file_type(&src_meta, src)?;
    let c_name = osstr_to_cstring(name)?;
    let display = Path::new(name);
    let opts = CopyOptions {
        preserve_owner: false,
        preserve_mode: true,
        preserve_times: false,
        create_parents: true,
        replace_existing: true,
    };

    let ft = src_meta.file_type();
    if ft.is_symlink() {
        copy_symlink_at(src, &src_meta, parent_fd, &c_name, display, opts, Some((uid, gid)))
    } else if ft.is_dir() {
        copy_tree_inner(
            src,
            &src_meta,
            parent_fd,
            &c_name,
            display,
            opts,
            Some((uid, gid)),
        )
    } else {
        copy_regular_file_at(src, &src_meta, parent_fd, &c_name, display, opts, Some((uid, gid)))
    }
}

/// Opens or creates `rel_dir` under `base_fd` without following symlinks,
/// `fchown`ing any newly created intermediate directories to `uid:gid`.
pub fn open_or_create_rel_dir_owned(
    base_fd: RawFd,
    rel_dir: &Path,
    uid: u32,
    gid: u32,
) -> Result<OwnedFd> {
    let dup_fd = unsafe { libc::fcntl(base_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    for comp in rel_dir.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Invalid relative directory path: {}", rel_dir.display());
            }
            Component::Normal(seg) => {
                let c_seg = osstr_to_cstring(seg)?;
                let existed = fstatat_nofollow(cur.as_raw_fd(), &c_seg)?.is_some();
                let next = openat_dir_nofollow_cstr(cur.as_raw_fd(), &c_seg, true)?;
                if !existed {
                    fchown_fd(next.as_raw_fd(), uid, gid)?;
                }
                cur = next;
            }
        }
    }
    Ok(cur)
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
            "rasa_fscopy_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn openat_dir_nofollow_creates_and_rejects_symlinks() {
        let base = make_temp_dir("openat_dir");
        let base_fd = open_dir_nofollow(&base, false).unwrap();
        let sub_fd = openat_dir_nofollow(base_fd.as_raw_fd(), "sub", true).unwrap();
        assert!(base.join("sub").is_dir());
        drop(sub_fd);

        let target = base.join("target");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, base.join("sym")).unwrap();
        assert!(openat_dir_nofollow(base_fd.as_raw_fd(), "sym", false).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_entry_safe_and_tree_handle_readonly_dirs() {
        let base = make_temp_dir("ro_dirs");
        let src_root = base.join("src");
        let ro_src = src_root.join("etc/ro");
        fs::create_dir_all(&ro_src).unwrap();
        fs::write(ro_src.join("a.conf"), "a=1\n").unwrap();
        fs::set_permissions(&ro_src, fs::Permissions::from_mode(0o555)).unwrap();

        let dst_entry_root = base.join("dst_entry");
        fs::create_dir_all(&dst_entry_root).unwrap();
        copy_entry_safe(
            &ro_src.join("a.conf"),
            &dst_entry_root,
            Path::new("etc/ro/a.conf"),
            CopyOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dst_entry_root.join("etc/ro/a.conf")).unwrap(),
            "a=1\n"
        );
        assert_eq!(
            fs::symlink_metadata(dst_entry_root.join("etc/ro"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        let dst_tree = base.join("dst_tree");
        fs::create_dir_all(dst_tree.join("etc/ro")).unwrap();
        fs::set_permissions(dst_tree.join("etc/ro"), fs::Permissions::from_mode(0o555)).unwrap();
        copy_tree_safe(&src_root, &dst_tree, CopyOptions::default()).unwrap();
        assert_eq!(
            fs::read_to_string(dst_tree.join("etc/ro/a.conf")).unwrap(),
            "a=1\n"
        );

        let _ = fs::set_permissions(&ro_src, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(
            dst_entry_root.join("etc/ro"),
            fs::Permissions::from_mode(0o755),
        );
        let _ = fs::set_permissions(dst_tree.join("etc/ro"), fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&base);
    }
}
