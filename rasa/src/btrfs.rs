use crate::error::{RasaError, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn parse_commit_num(id: &str) -> Option<u32> {
    let num_str = id.strip_prefix("commit-")?;
    if num_str.len() < 4 || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num_str.parse::<u32>().ok()
}

pub fn validate_commit_id(id: &str) -> Result<()> {
    if parse_commit_num(id).is_none() {
        return Err(RasaError::msg(format!(
            "Invalid commit ID '{}' (expected commit-NNNN)",
            id
        )));
    }
    Ok(())
}

pub fn format_commit_id(num: u32) -> String {
    format!("commit-{:04}", num)
}

pub fn normalize_commit_id(raw: &str) -> Result<String> {
    let id = if raw.starts_with("commit-") {
        raw.to_string()
    } else if let Ok(n) = raw.parse::<u32>() {
        format_commit_id(n)
    } else {
        raw.to_string()
    };
    validate_commit_id(&id)?;
    Ok(id)
}

#[cfg(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong =
    (2 << 29) | ((std::mem::size_of::<u64>() as libc::c_ulong) << 16) | (0x94 << 8) | 25;

#[cfg(not(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong =
    (2 << 30) | ((std::mem::size_of::<u64>() as libc::c_ulong) << 16) | (0x94 << 8) | 25;

const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;

/// Returns `true` if `subvol` is a read-only Btrfs subvolume (`BTRFS_SUBVOL_RDONLY`).
pub fn is_ro(subvol: &Path) -> Result<bool> {
    use std::os::unix::io::AsRawFd;
    let file = fs::File::open(subvol)?;
    let mut flags: u64 = 0;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BTRFS_IOC_SUBVOL_GETFLAGS as _, &mut flags) };
    if rc != 0 {
        return Err(RasaError::io(
            format!("BTRFS_IOC_SUBVOL_GETFLAGS on {}", subvol.display()),
            std::io::Error::last_os_error(),
        ));
    }
    Ok((flags & BTRFS_SUBVOL_RDONLY) != 0)
}

/// Lists all sealed commits (`@core_commit-NNNN`, ro=true) sorted in ascending numerical order.
pub fn list_core_commits(pool_mnt: &Path) -> Result<Vec<(u32, String, PathBuf)>> {
    let mut commits = Vec::new();
    for entry in fs::read_dir(pool_mnt)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(id) = name.strip_prefix("@core_")
            && !id.ends_with(".tmp")
            && parse_commit_num(id).is_some()
        {
            let path = entry.path();
            let ro = match is_ro(&path) {
                Ok(ro) => ro,
                Err(RasaError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            if ro && let Some(num) = parse_commit_num(id) {
                commits.push((num, id.to_string(), path));
            }
        }
    }
    commits.sort_by_key(|(num, _, _)| *num);
    Ok(commits)
}

pub fn head_commit(pool_mnt: &Path) -> Result<(u32, String, PathBuf)> {
    list_core_commits(pool_mnt)?
        .into_iter()
        .last()
        .ok_or_else(|| RasaError::msg("No @core_commit-NNNN found in pool"))
}

pub fn next_commit_id(pool_mnt: &Path) -> Result<String> {
    let (num, _, _) = head_commit(pool_mnt)?;
    Ok(format_commit_id(num + 1))
}

fn run_btrfs<I, S>(args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let arg_vec: Vec<std::ffi::OsString> =
        args.into_iter().map(|s| s.as_ref().to_os_string()).collect();
    let out = Command::new("btrfs").args(&arg_vec).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        let cmd_str = arg_vec
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        return Err(RasaError::msg(format!(
            "btrfs {} failed (rc={:?}): {}",
            cmd_str,
            out.status.code(),
            detail
        )));
    }
    Ok(())
}

pub fn create_subvolume(path: &Path) -> Result<()> {
    run_btrfs([
        std::ffi::OsStr::new("subvolume"),
        std::ffi::OsStr::new("create"),
        std::ffi::OsStr::new("--"),
        path.as_os_str(),
    ])
}

pub fn snapshot_rw(src: &Path, dst: &Path) -> Result<()> {
    run_btrfs([
        std::ffi::OsStr::new("subvolume"),
        std::ffi::OsStr::new("snapshot"),
        std::ffi::OsStr::new("--"),
        src.as_os_str(),
        dst.as_os_str(),
    ])
}

pub fn set_ro(subvol: &Path, ro: bool) -> Result<()> {
    let val = if ro { "true" } else { "false" };
    run_btrfs([
        std::ffi::OsStr::new("property"),
        std::ffi::OsStr::new("set"),
        std::ffi::OsStr::new("-ts"),
        std::ffi::OsStr::new("--"),
        subvol.as_os_str(),
        std::ffi::OsStr::new("ro"),
        std::ffi::OsStr::new(val),
    ])
}

pub fn delete_subvolume(subvol: &Path) -> Result<()> {
    if is_ro(subvol)? {
        set_ro(subvol, false)?;
    }
    run_btrfs([
        std::ffi::OsStr::new("subvolume"),
        std::ffi::OsStr::new("delete"),
        std::ffi::OsStr::new("--"),
        subvol.as_os_str(),
    ])
}

pub fn filesystem_sync(path: &Path) -> Result<()> {
    run_btrfs([
        std::ffi::OsStr::new("filesystem"),
        std::ffi::OsStr::new("sync"),
        std::ffi::OsStr::new("--"),
        path.as_os_str(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_commit_id_roundtrip() {
        assert_eq!(parse_commit_num("commit-0001"), Some(1));
        assert_eq!(parse_commit_num("commit-0042"), Some(42));
        assert_eq!(parse_commit_num("commit-12345"), Some(12345));
        assert_eq!(parse_commit_num("bad-0001"), None);
        assert_eq!(parse_commit_num("commit-abc"), None);
        assert_eq!(format_commit_id(1), "commit-0001");
        assert_eq!(format_commit_id(10), "commit-0010");
    }
}
