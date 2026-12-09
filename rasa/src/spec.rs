use crate::error::Result;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub fn spec_dir(pool_mnt: &Path) -> PathBuf {
    pool_mnt.join("@rasa_meta/rasa-spec")
}

pub fn ensure_spec_layout(pool_mnt: &Path) -> Result<()> {
    let base = spec_dir(pool_mnt);
    fs::create_dir_all(base.join("packages"))?;
    fs::create_dir_all(base.join("overlay/etc"))?;
    let svc = base.join("services.list");
    if !svc.exists() {
        fs::write(&svc, "")?;
    }
    let custom_pkg = base.join("packages/custom.list");
    if !custom_pkg.exists() {
        fs::write(&custom_pkg, "")?;
    }
    Ok(())
}

pub fn add_packages_to_spec(pool_mnt: &Path, pkgs: &[String]) -> Result<()> {
    ensure_spec_layout(pool_mnt)?;
    let list_path = spec_dir(pool_mnt).join("packages/custom.list");
    let mut set = read_lines_set(&list_path)?;
    for p in pkgs {
        set.insert(p.clone());
    }
    write_lines_set(&list_path, &set)
}

pub fn remove_packages_from_spec(pool_mnt: &Path, pkgs: &[String]) -> Result<()> {
    ensure_spec_layout(pool_mnt)?;
    let pkg_dir = spec_dir(pool_mnt).join("packages");
    if !pkg_dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&pkg_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("list") {
            let mut set = read_lines_set(&path)?;
            let mut changed = false;
            for p in pkgs {
                if set.remove(p) {
                    changed = true;
                }
            }
            if changed {
                write_lines_set(&path, &set)?;
            }
        }
    }
    Ok(())
}

pub fn update_services_spec(pool_mnt: &Path, add: &[String], remove: &[String]) -> Result<()> {
    ensure_spec_layout(pool_mnt)?;
    let svc_path = spec_dir(pool_mnt).join("services.list");
    let mut set = read_lines_set(&svc_path)?;
    for s in add {
        set.insert(s.clone());
    }
    for s in remove {
        set.remove(s);
    }
    write_lines_set(&svc_path, &set)
}

pub fn read_lines_set(path: &Path) -> Result<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    if path.exists() {
        let content = fs::read_to_string(path)?;
        for line in content.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if !trimmed.is_empty() {
                set.insert(trimmed.to_string());
            }
        }
    }
    Ok(set)
}

pub fn write_lines_set(path: &Path, set: &BTreeSet<String>) -> Result<()> {
    let mut out = String::new();
    for item in set {
        out.push_str(item);
        out.push('\n');
    }
    crate::config::write_atomic_with_dir_fsync(path, out.as_bytes())
}

pub fn collect_packages(pool_mnt: &Path, profile: Option<&str>) -> Result<Vec<String>> {
    let pkg_dir = spec_dir(pool_mnt).join("packages");
    let mut all = BTreeSet::new();
    if pkg_dir.is_dir() {
        for entry in fs::read_dir(&pkg_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("list") {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if stem.starts_with("desktop-") || stem.starts_with("profile-") {
                if let Some(p) = profile
                    && (stem == p
                        || stem == format!("desktop-{}", p)
                        || stem == format!("profile-{}", p))
                {
                    all.extend(read_lines_set(&path)?);
                }
            } else {
                all.extend(read_lines_set(&path)?);
            }
        }
    }
    all.remove("base-files");
    Ok(all.into_iter().collect())
}

pub fn read_services_list(pool_mnt: &Path) -> Result<Vec<String>> {
    let set = read_lines_set(&spec_dir(pool_mnt).join("services.list"))?;
    Ok(set.into_iter().collect())
}

pub fn copy_overlay_to_root(pool_mnt: &Path, dst_root: &Path) -> Result<()> {
    let ov = spec_dir(pool_mnt).join("overlay");
    if !ov.is_dir() {
        return Ok(());
    }
    crate::fs_copy::copy_tree_safe(
        &ov,
        dst_root,
        crate::fs_copy::CopyOptions {
            preserve_owner: true,
            preserve_mode: true,
            preserve_times: true,
            create_parents: true,
            replace_existing: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_copy::{CopyOptions, copy_tree_safe};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rasa_spec_test_{}_{}_{}", name, std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_dir_recursive_handles_symlinks_permissions_and_collisions() {
        let base = make_temp_dir("overlay_copy");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("dir_over_file")).unwrap();
        fs::write(src.join("dir_over_file/inner"), b"hello").unwrap();
        fs::set_permissions(src.join("dir_over_file/inner"), fs::Permissions::from_mode(0o640))
            .unwrap();
        fs::write(src.join("file_over_dir"), b"replaced").unwrap();
        symlink("/nonexistent/target", src.join("dangling_link")).unwrap();

        // Pre-populate colliding targets in dst
        fs::create_dir_all(dst.join("file_over_dir/nested")).unwrap();
        fs::write(dst.join("file_over_dir/nested/old"), b"old").unwrap();
        fs::write(dst.join("dir_over_file"), b"was_a_file").unwrap();

        copy_tree_safe(
            &src,
            &dst,
            CopyOptions {
                preserve_owner: false,
                preserve_mode: true,
                preserve_times: true,
                create_parents: true,
                replace_existing: true,
            },
        )
        .unwrap();

        assert!(dst.join("dir_over_file").is_dir());
        assert_eq!(fs::read(dst.join("dir_over_file/inner")).unwrap(), b"hello");
        let mode = fs::symlink_metadata(dst.join("dir_over_file/inner"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640);
        assert!(dst.join("file_over_dir").is_file());
        assert_eq!(fs::read(dst.join("file_over_dir")).unwrap(), b"replaced");
        let link_meta = fs::symlink_metadata(dst.join("dangling_link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(dst.join("dangling_link")).unwrap(),
            PathBuf::from("/nonexistent/target")
        );

        let _ = fs::remove_dir_all(&base);
    }
}
