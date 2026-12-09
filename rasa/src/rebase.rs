use crate::boot;
use crate::btrfs;
use crate::config::RasaConfig;
use crate::error::{RasaError, Result};
use crate::lock_ns::RasaContext;
use crate::spec;
use crate::tx::run_in_isolated_chroot;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

pub fn cmd_rebase(ctx: &RasaContext, profile: Option<&str>) -> Result<()> {
    let (_, head_id, head_path) = btrfs::head_commit(&ctx.cfg.pool_mnt)?;
    let next_id = btrfs::next_commit_id(&ctx.cfg.pool_mnt)?;
    let tmp_path = ctx.cfg.pool_mnt.join(format!("@core_{}.tmp", next_id));

    eprintln!(
        "[rasa rebase] Building clean {} from rasa-spec/ (base {}){}",
        next_id,
        head_id,
        profile.map(|p| format!(" [profile: {}]", p)).unwrap_or_default()
    );

    btrfs::create_subvolume(&tmp_path)?;

    let res = run_rebase_steps(&ctx.cfg, &head_path, &tmp_path, profile);
    if let Err(e) = res {
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    let msg = match profile {
        Some(p) => format!("rebase (profile: {})", p),
        None => "rebase".to_string(),
    };

    if let Err(e) = boot::finalize_commit(
        ctx,
        Some(&head_id),
        None,
        &next_id,
        &tmp_path,
        &msg,
        true,
        true,
    ) {
        let _ = btrfs::delete_subvolume(&tmp_path);
        return Err(e);
    }

    Ok(())
}

fn run_rebase_steps(
    cfg: &RasaConfig,
    head_path: &Path,
    tmp_path: &Path,
    profile: Option<&str>,
) -> Result<()> {
    let keys_src = head_path.join("var/db/xbps/keys");
    let keys_dst = tmp_path.join("var/db/xbps/keys");
    if keys_src.is_dir() {
        fs::create_dir_all(&keys_dst)?;
        for entry in fs::read_dir(&keys_src)? {
            let entry = entry?;
            if entry.path().is_file() {
                fs::copy(entry.path(), keys_dst.join(entry.file_name()))?;
            }
        }
    }

    let xbps_cache = cfg.pool_mnt.join("@state/xbps-cache");
    fs::create_dir_all(&xbps_cache)?;

    let repo = cfg.resolve_repo_url(Some(head_path));

    eprintln!("[rasa rebase] 1/5 Installing base-files...");
    let st_bf = Command::new("xbps-install")
        .env("XBPS_ARCH", &cfg.arch)
        .args(["-Sy", "-R", &repo, "-c"])
        .arg(&xbps_cache)
        .arg("-r")
        .arg(tmp_path)
        .arg("--")
        .arg("base-files")
        .status()?;
    if !st_bf.success() {
        return Err(RasaError::msg("xbps-install base-files failed in rebase"));
    }

    eprintln!("[rasa rebase] 2/5 Applying sysusers.conf...");
    apply_sysusers(&cfg.pool_mnt, tmp_path)?;

    let pkgs = spec::collect_packages(&cfg.pool_mnt, profile)?;
    if !pkgs.is_empty() {
        eprintln!("[rasa rebase] 3/5 Installing {} packages from rasa-spec...", pkgs.len());
        let mut cmd = Command::new("xbps-install");
        cmd.env("XBPS_ARCH", &cfg.arch)
            .args(["-Sy", "-R", &repo, "-c"])
            .arg(&xbps_cache)
            .arg("-r")
            .arg(tmp_path)
            .arg("--");
        for p in &pkgs {
            cmd.arg(p);
        }
        let st_pkgs = cmd.status()?;
        if !st_pkgs.success() {
            return Err(RasaError::msg("xbps-install of packages failed in rebase"));
        }
    }

    eprintln!("[rasa rebase] 4/5 Applying rasa-spec/overlay/ and services.list...");
    spec::copy_overlay_to_root(&cfg.pool_mnt, tmp_path)?;

    let rasa_dst = tmp_path.join("usr/local/bin/rasa");
    if !rasa_dst.exists() {
        let rasa_head = head_path.join("usr/local/bin/rasa");
        if rasa_head.exists() {
            if let Some(parent) = rasa_dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&rasa_head, &rasa_dst)?;
            fs::set_permissions(&rasa_dst, fs::Permissions::from_mode(0o755))?;
        }
    }

    let services = spec::read_services_list(&cfg.pool_mnt)?;
    let runsv_default = tmp_path.join("etc/runit/runsvdir/default");
    fs::create_dir_all(&runsv_default)?;
    for svc in services {
        if tmp_path.join("etc/sv").join(&svc).exists() {
            let link_path = runsv_default.join(&svc);
            if link_path.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link_path);
            }
            symlink(format!("/etc/sv/{}", svc), &link_path)?;
        }
    }

    eprintln!("[rasa rebase] 5/5 Running xbps-reconfigure -fa and migrating /etc/shadow...");
    let rc = run_in_isolated_chroot(cfg, tmp_path, &["xbps-reconfigure".into(), "-fa".into()])?;
    if rc != 0 {
        return Err(RasaError::msg(format!("xbps-reconfigure -fa failed (rc={})", rc)));
    }
    // Re-apply overlay after xbps-reconfigure -fa so package scripts cannot clobber user-managed configs.
    spec::copy_overlay_to_root(&cfg.pool_mnt, tmp_path)?;
    migrate_shadow(head_path, tmp_path)?;

    Ok(())
}

fn apply_sysusers(pool_mnt: &Path, root: &Path) -> Result<()> {
    let sysusers_path = spec::spec_dir(pool_mnt).join("sysusers.conf");
    if !sysusers_path.exists() {
        return Ok(());
    }
    let content = fs::read_to_string(&sysusers_path)?;
    for raw_line in content.lines() {
        let tokens = tokenize_sysusers_line(raw_line)?;
        if tokens.is_empty() {
            continue;
        }
        apply_sysusers_line(root, &tokens, raw_line)?;
    }
    Ok(())
}

/// Tokenizes a `sysusers.conf` line, supporting `#` comments outside quotes,
/// double-quoted strings, and `\"` / `\\` escapes inside quotes.
fn tokenize_sysusers_line(line: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut in_token = false;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => in_quotes = false,
                '\\' => match chars.next() {
                    Some(esc @ ('"' | '\\')) => cur.push(esc),
                    Some(other) => {
                        cur.push('\\');
                        cur.push(other);
                    }
                    None => {
                        return Err(RasaError::msg("Unterminated escape in sysusers.conf"));
                    }
                },
                c => cur.push(c),
            }
        } else {
            match ch {
                '#' => break,
                '"' => {
                    in_quotes = true;
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        out.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                c => {
                    in_token = true;
                    cur.push(c);
                }
            }
        }
    }

    if in_quotes {
        return Err(RasaError::msg("Unterminated quote in sysusers.conf"));
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

fn apply_sysusers_line(root: &Path, tokens: &[String], raw_line: &str) -> Result<()> {
    match tokens[0].as_str() {
        "g" => {
            if tokens.len() < 2 {
                return Err(RasaError::msg(format!(
                    "Invalid group directive in sysusers.conf: {}",
                    raw_line.trim()
                )));
            }
            let name = &tokens[1];
            let gid = match tokens.get(2).map(String::as_str) {
                Some(spec) => resolve_group_id(root, spec)?,
                None => allocate_system_id(root)?,
            };
            ensure_group(root, name, gid, &[])?;
        }
        "u" => {
            if tokens.len() < 2 {
                return Err(RasaError::msg(format!(
                    "Invalid user directive in sysusers.conf: {}",
                    raw_line.trim()
                )));
            }
            let name = &tokens[1];
            let id_spec = tokens.get(2).map(String::as_str).unwrap_or("-");
            let (uid, gid) = resolve_user_ids(root, id_spec)?;
            let gecos = tokens
                .get(3)
                .map(String::as_str)
                .filter(|&s| s != "-")
                .unwrap_or("");
            let home = tokens
                .get(4)
                .map(String::as_str)
                .filter(|&s| s != "-")
                .unwrap_or("/");
            let shell = tokens
                .get(5)
                .map(String::as_str)
                .filter(|&s| s != "-")
                .unwrap_or("/sbin/nologin");
            let extra_groups: Vec<&str> = tokens
                .get(6)
                .map(String::as_str)
                .filter(|&s| s != "-")
                .map(|s| s.split(',').filter(|x| !x.is_empty()).collect())
                .unwrap_or_default();

            let has_explicit_gid = id_spec.contains(':');
            if !has_explicit_gid || !group_exists_by_gid(root, gid)? {
                ensure_group(root, name, gid, &[])?;
            }
            for grp in extra_groups {
                add_member_to_group(root, grp, name)?;
            }
            ensure_user(root, name, uid, gid, gecos, home, shell)?;
        }
        "m" => {
            if tokens.len() < 3 {
                return Err(RasaError::msg(format!(
                    "Invalid membership directive in sysusers.conf: {}",
                    raw_line.trim()
                )));
            }
            add_member_to_group(root, &tokens[2], &tokens[1])?;
        }
        "r" => {
            eprintln!(
                "[rasa rebase] sysusers.conf: ignoring range directive: {}",
                raw_line.trim()
            );
        }
        _ => {}
    }
    Ok(())
}

/// Reads a file if present, returning an empty string only when it does not exist.
fn read_optional_file(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

fn collect_used_ids(path: &Path, field_index: usize) -> Result<std::collections::HashSet<u32>> {
    let mut ids = std::collections::HashSet::new();
    let content = read_optional_file(path)?;
    for line in content.lines() {
        if let Some(id_str) = line.split(':').nth(field_index)
            && let Ok(id) = id_str.parse::<u32>()
        {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn allocate_system_id(root: &Path) -> Result<u32> {
    let mut used = collect_used_ids(&root.join("etc/passwd"), 2)?;
    used.extend(collect_used_ids(&root.join("etc/group"), 2)?);
    (100..=999)
        .find(|id| !used.contains(id))
        .ok_or_else(|| RasaError::msg("No free system UID/GID available in 100..=999"))
}

fn resolve_group_id(root: &Path, spec: &str) -> Result<u32> {
    if spec == "-" {
        return allocate_system_id(root);
    }
    if let Ok(gid) = spec.parse::<u32>() {
        return Ok(gid);
    }
    let group_content = read_optional_file(&root.join("etc/group"))?;
    for line in group_content.lines() {
        let mut parts = line.split(':');
        if parts.next() == Some(spec)
            && let Some(gid_str) = parts.nth(1)
            && let Ok(gid) = gid_str.parse::<u32>()
        {
            return Ok(gid);
        }
    }
    Err(RasaError::msg(format!(
        "Invalid GID or unknown group in sysusers.conf: {}",
        spec
    )))
}

fn resolve_user_ids(root: &Path, spec: &str) -> Result<(u32, u32)> {
    if spec == "-" {
        let id = allocate_system_id(root)?;
        return Ok((id, id));
    }
    if let Some((u, g)) = spec.split_once(':') {
        let uid = if u == "-" || u.is_empty() {
            allocate_system_id(root)?
        } else {
            u.parse::<u32>()
                .map_err(|_| RasaError::msg(format!("Invalid UID in sysusers.conf: {}", u)))?
        };
        let gid = resolve_group_id(root, g)?;
        Ok((uid, gid))
    } else {
        let id = spec
            .parse::<u32>()
            .map_err(|_| RasaError::msg(format!("Invalid UID in sysusers.conf: {}", spec)))?;
        Ok((id, id))
    }
}

fn group_exists_by_gid(root: &Path, gid: u32) -> Result<bool> {
    let content = read_optional_file(&root.join("etc/group"))?;
    for line in content.lines() {
        if let Some(gid_str) = line.split(':').nth(2)
            && gid_str.parse::<u32>().ok() == Some(gid)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_group(root: &Path, name: &str, gid: u32, members: &[&str]) -> Result<()> {
    let path = root.join("etc/group");
    let content = read_optional_file(&path)?;
    let mut lines: Vec<String> = Vec::new();
    let mut found = false;
    for line in content.lines() {
        let mut parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 4 && parts[0] == name {
            found = true;
            let gid_s = gid.to_string();
            parts[2] = &gid_s;
            lines.push(parts.join(":"));
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        lines.push(format!("{}:x:{}:{}", name, gid, members.join(",")));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out = lines.join("\n") + "\n";
    crate::config::write_atomic_with_dir_fsync(&path, out.as_bytes())?;
    Ok(())
}

fn add_member_to_group(root: &Path, group_name: &str, user_name: &str) -> Result<()> {
    let path = root.join("etc/group");
    let content = read_optional_file(&path)?;
    let mut lines: Vec<String> = Vec::new();
    let mut found = false;
    for line in content.lines() {
        let mut parts: Vec<String> = line.split(':').map(|s| s.to_string()).collect();
        if parts.len() >= 4 && parts[0] == group_name {
            found = true;
            let mut mems: Vec<String> = parts[3]
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            if !mems.iter().any(|m| m == user_name) {
                mems.push(user_name.to_string());
            }
            parts[3] = mems.join(",");
            lines.push(parts.join(":"));
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        return Err(RasaError::msg(format!(
            "Group '{}' not found in {}",
            group_name,
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out = lines.join("\n") + "\n";
    crate::config::write_atomic_with_dir_fsync(&path, out.as_bytes())?;
    Ok(())
}

fn ensure_user(
    root: &Path,
    name: &str,
    uid: u32,
    gid: u32,
    gecos: &str,
    home: &str,
    shell: &str,
) -> Result<()> {
    let passwd_path = root.join("etc/passwd");
    let content = read_optional_file(&passwd_path)?;
    let mut lines: Vec<String> = Vec::new();
    let mut found = false;
    for line in content.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if !parts.is_empty() && parts[0] == name {
            found = true;
            lines.push(format!("{}:x:{}:{}:{}:{}:{}", name, uid, gid, gecos, home, shell));
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        lines.push(format!("{}:x:{}:{}:{}:{}:{}", name, uid, gid, gecos, home, shell));
    }
    if let Some(parent) = passwd_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let passwd_out = lines.join("\n") + "\n";
    crate::config::write_atomic_with_dir_fsync(&passwd_path, passwd_out.as_bytes())?;

    let shadow_path = root.join("etc/shadow");
    let sh_content = read_optional_file(&shadow_path)?;
    let has_shadow = sh_content
        .lines()
        .any(|l| l.split(':').next() == Some(name));
    if !has_shadow {
        let mut out = sh_content;
        if !out.ends_with('\n') && !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("{}:!:20000:0:99999:7:::\n", name));
        write_shadow_atomic(&shadow_path, &out)?;
    }
    Ok(())
}

fn write_shadow_atomic(shadow_path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = shadow_path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::config::write_atomic_with_dir_fsync(shadow_path, content.as_bytes())?;
    fs::set_permissions(shadow_path, fs::Permissions::from_mode(0o400))?;
    Ok(())
}

fn is_preserved_shadow_field(field: &str) -> bool {
    field.starts_with('$') || field.starts_with('!') || field == "*"
}

fn migrate_shadow(head_path: &Path, tmp_path: &Path) -> Result<()> {
    let mut preserved_users: HashSet<String> = HashSet::new();
    let mut preserved_gids: HashSet<u32> = HashSet::new();

    let head_passwd = head_path.join("etc/passwd");
    let tmp_passwd = tmp_path.join("etc/passwd");
    if head_passwd.exists() && tmp_passwd.exists() {
        let mut tmp_passwd_lines: Vec<String> = fs::read_to_string(&tmp_passwd)?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect();
        let mut tmp_passwd_users: HashSet<String> = tmp_passwd_lines
            .iter()
            .filter_map(|l| l.split(':').next().map(|s| s.to_string()))
            .collect();
        let mut modified = false;
        for line in fs::read_to_string(&head_passwd)?.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4
                && let Ok(uid) = parts[2].parse::<u32>()
                && uid >= 1000
            {
                let name = parts[0];
                if !tmp_passwd_users.contains(name) {
                    tmp_passwd_lines.push(line.to_string());
                    tmp_passwd_users.insert(name.to_string());
                    preserved_users.insert(name.to_string());
                    if let Ok(gid) = parts[3].parse::<u32>() {
                        preserved_gids.insert(gid);
                    }
                    modified = true;
                }
            }
        }
        if modified {
            let out = tmp_passwd_lines.join("\n") + "\n";
            crate::config::write_atomic_with_dir_fsync(&tmp_passwd, out.as_bytes())?;
        }
    }

    let head_group = head_path.join("etc/group");
    let tmp_group = tmp_path.join("etc/group");
    if head_group.exists() && tmp_group.exists() {
        let head_group_content = fs::read_to_string(&head_group)?;
        let mut head_group_members: HashMap<String, Vec<String>> = HashMap::new();
        for line in head_group_content.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4 {
                let mems = parts[3]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                head_group_members.insert(parts[0].to_string(), mems);
            }
        }

        let mut tmp_group_lines: Vec<String> = Vec::new();
        let mut tmp_group_names: HashSet<String> = HashSet::new();
        let mut modified = false;

        for line in fs::read_to_string(&tmp_group)?.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts: Vec<String> = line.split(':').map(|s| s.to_string()).collect();
            if !parts.is_empty() {
                tmp_group_names.insert(parts[0].clone());
            }
            if parts.len() >= 4
                && let Some(head_mems) = head_group_members.get(&parts[0])
            {
                let mut mems: Vec<String> = parts[3]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                for m in head_mems {
                    if preserved_users.contains(m) && !mems.iter().any(|x| x == m) {
                        mems.push(m.clone());
                        modified = true;
                    }
                }
                parts[3] = mems.join(",");
            }
            tmp_group_lines.push(parts.join(":"));
        }

        for line in head_group_content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 3
                && !tmp_group_names.contains(parts[0])
                && let Ok(gid) = parts[2].parse::<u32>()
                && (gid >= 1000 || preserved_gids.contains(&gid))
            {
                tmp_group_lines.push(line.to_string());
                tmp_group_names.insert(parts[0].to_string());
                modified = true;
            }
        }

        if modified {
            let out = tmp_group_lines.join("\n") + "\n";
            crate::config::write_atomic_with_dir_fsync(&tmp_group, out.as_bytes())?;
        }
    }

    let head_shadow = head_path.join("etc/shadow");
    let tmp_shadow = tmp_path.join("etc/shadow");
    if !head_shadow.exists() || !tmp_shadow.exists() {
        return Ok(());
    }

    let head_shadow_content = fs::read_to_string(&head_shadow)?;
    let mut head_hashes: HashMap<String, String> = HashMap::new();
    for line in head_shadow_content.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 2 && is_preserved_shadow_field(parts[1]) {
            head_hashes.insert(parts[0].to_string(), parts[1].to_string());
        }
    }

    let mut tmp_shadow_users: HashSet<String> = HashSet::new();
    let mut out_lines = Vec::new();
    for line in fs::read_to_string(&tmp_shadow)?.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts: Vec<String> = line.split(':').map(|s| s.to_string()).collect();
        if !parts.is_empty() {
            tmp_shadow_users.insert(parts[0].clone());
        }
        if parts.len() >= 2
            && let Some(hash) = head_hashes.get(&parts[0])
        {
            parts[1] = hash.clone();
        }
        out_lines.push(parts.join(":"));
    }

    for line in head_shadow_content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(user) = line.split(':').next()
            && preserved_users.contains(user)
            && !tmp_shadow_users.contains(user)
        {
            out_lines.push(line.to_string());
            tmp_shadow_users.insert(user.to_string());
        }
    }

    write_shadow_atomic(&tmp_shadow, &(out_lines.join("\n") + "\n"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rasa_test_{}_{}_{}", name, std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tokenize_handles_quotes_escapes_and_comments() {
        let line = r#"u svc 200 "Service \"Alpha\" #1" "" /var/lib/svc /bin/sh # trailing"#;
        let tokens = tokenize_sysusers_line(line).unwrap();
        assert_eq!(
            tokens,
            vec![
                "u",
                "svc",
                "200",
                r#"Service "Alpha" #1"#,
                "",
                "/var/lib/svc",
                "/bin/sh",
            ]
        );
        assert!(tokenize_sysusers_line(r#"u bad 100 "unterminated"#).is_err());
    }

    #[test]
    fn apply_sysusers_supports_u_g_m_r_and_dashes() {
        let base = make_temp_dir("sysusers");
        let pool = base.join("pool");
        let root = base.join("root");
        fs::create_dir_all(spec::spec_dir(&pool)).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();

        let conf = r#"
# Range directive should be safely ignored
r - 500-999
g wheel 10
u alice - "Alice \"Admin\"" - /bin/bash
u bob 150:10 - /home/bob -
m alice wheel
"#;
        fs::write(spec::spec_dir(&pool).join("sysusers.conf"), conf).unwrap();

        apply_sysusers(&pool, &root).unwrap();

        let group = fs::read_to_string(root.join("etc/group")).unwrap();
        assert!(group.contains("wheel:x:10:alice\n"));
        assert!(group.contains("alice:x:100:\n"));
        assert!(!group.contains("bob:x:10:"));

        let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap();
        assert!(passwd.contains("alice:x:100:100:Alice \"Admin\":/:/bin/bash\n"));
        assert!(passwd.contains("bob:x:150:10::/home/bob:/sbin/nologin\n"));

        assert!(add_member_to_group(&root, "nonexistent", "alice").is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unreadable_existing_passwd_or_group_returns_err() {
        let base = make_temp_dir("unreadable_etc");
        fs::create_dir_all(base.join("etc/group")).unwrap();
        fs::create_dir_all(base.join("etc/passwd")).unwrap();

        assert!(ensure_group(&base, "wheel", 10, &[]).is_err());
        assert!(add_member_to_group(&base, "wheel", "alice").is_err());
        assert!(ensure_user(&base, "alice", 100, 100, "", "/", "/bin/sh").is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_shadow_preserves_hashes_and_locked_accounts() {
        let base = make_temp_dir("shadow");
        let head = base.join("head");
        let tmp = base.join("tmp");
        fs::create_dir_all(head.join("etc")).unwrap();
        fs::create_dir_all(tmp.join("etc")).unwrap();

        fs::write(
            head.join("etc/shadow"),
            "root:$6$abc$xyz:20000:0:99999:7:::\n\
             locked:!:20000:0:99999:7:::\n\
             disabled:*:20000:0:99999:7:::\n\
             doublelocked:!!:20000:0:99999:7:::\n\
             lockedhash:!$6$old:20000:0:99999:7:::\n",
        )
        .unwrap();

        fs::write(
            tmp.join("etc/shadow"),
            "root:*:20000:0:99999:7:::\n\
             locked::20000:0:99999:7:::\n\
             disabled::20000:0:99999:7:::\n\
             doublelocked::20000:0:99999:7:::\n\
             lockedhash::20000:0:99999:7:::\n",
        )
        .unwrap();

        migrate_shadow(&head, &tmp).unwrap();

        let out = fs::read_to_string(tmp.join("etc/shadow")).unwrap();
        assert!(out.contains("root:$6$abc$xyz:20000:0:99999:7:::\n"));
        assert!(out.contains("locked:!:20000:0:99999:7:::\n"));
        assert!(out.contains("disabled:*:20000:0:99999:7:::\n"));
        assert!(out.contains("doublelocked:!!:20000:0:99999:7:::\n"));
        assert!(out.contains("lockedhash:!$6$old:20000:0:99999:7:::\n"));

        let mode = fs::metadata(tmp.join("etc/shadow"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400);
        assert!(!tmp.join("etc/.shadow.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_shadow_preserves_human_users_and_sets_0400_permissions() {
        let base = make_temp_dir("shadow_human");
        let head = base.join("head");
        let tmp = base.join("tmp");
        fs::create_dir_all(head.join("etc")).unwrap();
        fs::create_dir_all(tmp.join("etc")).unwrap();

        fs::write(
            head.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\n\
             svc:x:100:100:svc:/:/sbin/nologin\n\
             alice:x:1000:1000:Alice:/home/alice:/bin/bash\n\
             bob:x:1001:1001:Bob:/home/bob:/bin/zsh\n",
        )
        .unwrap();
        fs::write(
            tmp.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\n\
             svc:x:100:100:svc:/:/sbin/nologin\n\
             alice:x:1000:1000:Alice:/home/alice:/bin/bash\n",
        )
        .unwrap();

        fs::write(
            head.join("etc/group"),
            "root:x:0:\n\
             wheel:x:10:alice,bob\n\
             svc:x:100:\n\
             alice:x:1000:\n\
             bob:x:1001:\n",
        )
        .unwrap();
        fs::write(
            tmp.join("etc/group"),
            "root:x:0:\n\
             wheel:x:10:alice\n\
             svc:x:100:\n\
             alice:x:1000:\n",
        )
        .unwrap();

        fs::write(
            head.join("etc/shadow"),
            "root:$6$root:20000:0:99999:7:::\n\
             svc:$6$svc:20000:0:99999:7:::\n\
             alice:$6$alice:20000:0:99999:7:::\n\
             bob:$6$bob:20000:0:99999:7:::\n",
        )
        .unwrap();
        fs::write(
            tmp.join("etc/shadow"),
            "root:*:20000:0:99999:7:::\n\
             svc:!:20000:0:99999:7:::\n\
             alice:!:20000:0:99999:7:::\n",
        )
        .unwrap();

        migrate_shadow(&head, &tmp).unwrap();

        let passwd_out = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert!(passwd_out.contains("bob:x:1001:1001:Bob:/home/bob:/bin/zsh\n"));
        assert_eq!(passwd_out.matches("alice:x:1000:").count(), 1);

        let group_out = fs::read_to_string(tmp.join("etc/group")).unwrap();
        assert!(group_out.contains("bob:x:1001:\n"));
        assert!(group_out.contains("wheel:x:10:alice,bob\n"));
        assert_eq!(group_out.matches("alice:x:1000:").count(), 1);

        let shadow_out = fs::read_to_string(tmp.join("etc/shadow")).unwrap();
        assert!(shadow_out.contains("root:$6$root:20000:0:99999:7:::\n"));
        assert!(shadow_out.contains("svc:$6$svc:20000:0:99999:7:::\n"));
        assert!(shadow_out.contains("alice:$6$alice:20000:0:99999:7:::\n"));
        assert!(shadow_out.contains("bob:$6$bob:20000:0:99999:7:::\n"));

        let mode = fs::metadata(tmp.join("etc/shadow"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400);
        assert!(!tmp.join("etc/.shadow.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
