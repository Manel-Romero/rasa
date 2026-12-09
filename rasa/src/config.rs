use crate::error::{RasaError, Result};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct RasaConfig {
    pub lock_path: PathBuf,
    pub pool_mnt: PathBuf,
    pub efi_mnt: PathBuf,
    pub audit_mnt: PathBuf,
    pub btrfs_opts: String,
    pub pool_label: String,
    pub esp_label: String,
    pub esp_partlabel: String,
    pub esp_min_margin_bytes: u64,
    pub repo_url: Option<String>,
    pub arch: String,
    pub shell: String,
    pub volatile_restore_subdir: String,
    pub keyframe_max_inc: usize,
    pub keyframe_max_pct: u64,
}

fn parse_env_or_default<T: std::str::FromStr>(var: &str, default: T) -> T {
    match env::var(var) {
        Ok(raw) => match raw.parse::<T>() {
            Ok(val) => val,
            Err(_) => {
                eprintln!("[rasa WARN] Invalid {} value '{}', using default", var, raw);
                default
            }
        },
        Err(env::VarError::NotUnicode(_)) => {
            eprintln!("[rasa WARN] Non-UTF-8 {} value, using default", var);
            default
        }
        Err(env::VarError::NotPresent) => default,
    }
}

impl Default for RasaConfig {
    fn default() -> Self {
        let ns_root = PathBuf::from(env::var("RASA_NS_ROOT").unwrap_or_else(|_| "/run/rasa_ns".into()));
        let pool_mnt = PathBuf::from(
            env::var("RASA_POOL_MNT").unwrap_or_else(|_| ns_root.join("pool").to_string_lossy().into()),
        );
        let efi_mnt = PathBuf::from(
            env::var("RASA_EFI_MNT").unwrap_or_else(|_| ns_root.join("efi").to_string_lossy().into()),
        );
        let audit_mnt = ns_root.join("audit");
        let margin_mib: u64 = parse_env_or_default("RASA_ESP_MIN_MARGIN_MIB", 100);

        Self {
            lock_path: PathBuf::from(
                env::var("RASA_LOCK_PATH").unwrap_or_else(|_| "/run/rasa.lock".into()),
            ),
            pool_mnt,
            efi_mnt,
            audit_mnt,
            btrfs_opts: env::var("RASA_BTRFS_OPTS")
                .unwrap_or_else(|_| "compress=zstd:3,noatime,space_cache=v2".into()),
            pool_label: env::var("RASA_POOL_LABEL").unwrap_or_else(|_| "rasa_pool".into()),
            esp_label: env::var("RASA_ESP_LABEL").unwrap_or_else(|_| "RASA_ESP".into()),
            esp_partlabel: env::var("RASA_ESP_PARTLABEL").unwrap_or_else(|_| "RASA_ESP".into()),
            esp_min_margin_bytes: margin_mib.saturating_mul(1024 * 1024),
            repo_url: env::var("RASA_REPO").ok(),
            arch: env::var("RASA_ARCH").unwrap_or_else(|_| env::consts::ARCH.to_string()),
            shell: env::var("RASA_SHELL").unwrap_or_else(|_| "/bin/bash".into()),
            volatile_restore_subdir: env::var("RASA_VOL_RESTORE_SUBDIR")
                .unwrap_or_else(|_| "Downloads".into()),
            keyframe_max_inc: parse_env_or_default("RASA_KEYFRAME_MAX_INC", 8),
            keyframe_max_pct: parse_env_or_default("RASA_KEYFRAME_MAX_PCT", 40),
        }
    }
}

impl RasaConfig {
    /// Loads optional overrides from `@rasa_meta/config.toml` (without overriding explicit env vars).
    pub fn load_from_pool(&mut self) -> Result<()> {
        let toml_path = self.pool_mnt.join("@rasa_meta/config.toml");
        let content = match fs::read_to_string(&toml_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(RasaError::io(format!("reading {}", toml_path.display()), e)),
        };
        let mut current_section: Option<String> = None;
        for (idx, raw_line) in content.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                if line.ends_with(']') && line.len() > 2 {
                    let sec = line[1..line.len() - 1].trim();
                    if sec.is_empty() {
                        return Err(RasaError::msg(format!(
                            "{}:{} empty TOML section header: {}",
                            toml_path.display(),
                            idx + 1,
                            line
                        )));
                    }
                    current_section = Some(sec.to_string());
                } else {
                    return Err(RasaError::msg(format!(
                        "{}:{} invalid TOML section header: {}",
                        toml_path.display(),
                        idx + 1,
                        line
                    )));
                }
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(RasaError::msg(format!(
                    "{}:{} invalid TOML line: {}",
                    toml_path.display(),
                    idx + 1,
                    line
                )));
            };
            let key = k.trim();
            if key.is_empty() {
                return Err(RasaError::msg(format!(
                    "{}:{} empty TOML key: {}",
                    toml_path.display(),
                    idx + 1,
                    line
                )));
            }
            if !matches!(current_section.as_deref(), None | Some("rasa")) {
                eprintln!(
                    "[rasa WARN] {}:{} skipping key '{}' in unsupported section [{}]",
                    toml_path.display(),
                    idx + 1,
                    key,
                    current_section.as_deref().unwrap_or("")
                );
                continue;
            }
            let Some(val_str) = parse_toml_value(v) else {
                return Err(RasaError::msg(format!(
                    "{}:{} invalid TOML value: {}",
                    toml_path.display(),
                    idx + 1,
                    v.trim()
                )));
            };
            let val = val_str.as_str();
            match key {
                "repo" | "repo_url" if env::var("RASA_REPO").is_err() => {
                    self.repo_url = Some(val.to_string());
                }
                "arch" if env::var("RASA_ARCH").is_err() => {
                    self.arch = val.to_string();
                }
                "btrfs_opts" if env::var("RASA_BTRFS_OPTS").is_err() => {
                    self.btrfs_opts = val.to_string();
                }
                "shell" if env::var("RASA_SHELL").is_err() => {
                    self.shell = val.to_string();
                }
                "volatile_restore_subdir" if env::var("RASA_VOL_RESTORE_SUBDIR").is_err() => {
                    self.volatile_restore_subdir = val.to_string();
                }
                "esp_min_margin_mib" if env::var("RASA_ESP_MIN_MARGIN_MIB").is_err() => {
                    let m = val.parse::<u64>().map_err(|_| {
                        RasaError::msg(format!(
                            "{}:{} invalid esp_min_margin_mib value: {}",
                            toml_path.display(),
                            idx + 1,
                            val
                        ))
                    })?;
                    self.esp_min_margin_bytes = m.saturating_mul(1024 * 1024);
                }
                "keyframe_max_inc" if env::var("RASA_KEYFRAME_MAX_INC").is_err() => {
                    let n = val.parse::<usize>().map_err(|_| {
                        RasaError::msg(format!(
                            "{}:{} invalid keyframe_max_inc value: {}",
                            toml_path.display(),
                            idx + 1,
                            val
                        ))
                    })?;
                    self.keyframe_max_inc = n;
                }
                "keyframe_max_pct" if env::var("RASA_KEYFRAME_MAX_PCT").is_err() => {
                    let n = val.parse::<u64>().map_err(|_| {
                        RasaError::msg(format!(
                            "{}:{} invalid keyframe_max_pct value: {}",
                            toml_path.display(),
                            idx + 1,
                            val
                        ))
                    })?;
                    self.keyframe_max_pct = n;
                }
                "repo" | "repo_url" | "arch" | "btrfs_opts" | "shell"
                | "volatile_restore_subdir" | "esp_min_margin_mib"
                | "keyframe_max_inc" | "keyframe_max_pct" => {}
                other => {
                    eprintln!("[rasa WARN] Unknown key in {}: {}", toml_path.display(), other);
                }
            }
        }
        Ok(())
    }
}

fn parse_toml_value(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    _ => return None,
                },
                other => out.push(other),
            }
        }
        if !closed || !chars.as_str().trim().is_empty() {
            return None;
        }
        return Some(out);
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        if !rest[end + 1..].trim().is_empty() {
            return None;
        }
        return Some(rest[..end].to_string());
    }
    if s.contains(char::is_whitespace) {
        return None;
    }
    Some(s.to_string())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_double => escape = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

impl RasaConfig {
    pub fn resolve_repo_url(&self, head_path: Option<&Path>) -> String {
        if let Some(u) = &self.repo_url {
            return u.clone();
        }
        if let Some(hp) = head_path {
            for rel in [
                "etc/xbps.d/00-repository-main.conf",
                "usr/share/xbps.d/00-repository-main.conf",
            ] {
                if let Ok(raw) = fs::read_to_string(hp.join(rel)) {
                    for line in raw.lines() {
                        if let Some(u) = line.trim().strip_prefix("repository=") {
                            return u.trim().to_string();
                        }
                    }
                }
            }
        }
        "https://repo-default.voidlinux.org/current".to_string()
    }
}

#[derive(Debug, Clone)]
pub struct CmdlineInfo {
    pub booted_commit: Option<String>,
    pub restore_mode: bool,
    pub root_uuid: Option<String>,
    pub luks_uuid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitManifest {
    pub id: String,
    pub parent_id: Option<String>,
    pub kernel_version: String,
    pub created_at: String,
    pub message: String,
    pub is_full: bool,
    pub pinned: bool,
    pub btrfs_uuid: String,
}

pub fn parse_cmdline() -> CmdlineInfo {
    let raw = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut info = CmdlineInfo {
        booted_commit: None,
        restore_mode: false,
        root_uuid: None,
        luks_uuid: None,
    };
    for tok in raw.split_whitespace() {
        if let Some(v) = tok.strip_prefix("rasa.commit=") {
            info.booted_commit = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("rasa.restore=") {
            info.restore_mode = v == "1";
        } else if let Some(v) = tok.strip_prefix("root=UUID=") {
            info.root_uuid = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("rd.luks.uuid=") {
            info.luks_uuid = Some(v.to_string());
        }
    }
    info
}

pub fn write_atomic_with_dir_fsync(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| RasaError::msg(format!("Invalid target path for atomic write: {}", path.display())))?;
    let tmp_path = parent.join(format!(".{}.tmp.{}", fname, std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RasaError::io(format!("atomic write to {}", tmp_path.display()), e));
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RasaError::io(
            format!("rename {} -> {}", tmp_path.display(), path.display()),
            e,
        ));
    }

    File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn run_capture(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program).args(args).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(RasaError::msg(format!(
            "`{} {}` failed (rc={:?}): {}",
            program,
            args.join(" "),
            out.status.code(),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn discover_pool_device(cmdline: &CmdlineInfo, cfg: &RasaConfig) -> Result<(String, String)> {
    if let Some(uuid) = &cmdline.root_uuid {
        let by_uuid = format!("/dev/disk/by-uuid/{uuid}");
        if Path::new(&by_uuid).exists() {
            return Ok((by_uuid, uuid.clone()));
        }
    }
    if let Ok(dev) = run_capture("blkid", &["-L", &cfg.pool_label, "-o", "device"])
        && !dev.is_empty()
    {
        let uuid = run_capture("blkid", &["-s", "UUID", "-o", "value", &dev])?;
        return Ok((dev, uuid));
    }
    Err(RasaError::msg(format!(
        "Could not locate Btrfs pool device (neither UUID nor LABEL={})",
        cfg.pool_label
    )))
}

fn parent_block_device_sysfs(dev: &Path, depth: u8) -> Option<String> {
    if depth > 4 {
        return None;
    }
    let resolved = fs::canonicalize(dev).unwrap_or_else(|_| dev.to_path_buf());
    let name = resolved.file_name()?.to_str()?;
    let sys_block = PathBuf::from("/sys/class/block").join(name);
    if sys_block.join("partition").exists() {
        let real_sys = fs::canonicalize(&sys_block).ok()?;
        return real_sys.parent()?.file_name()?.to_str().map(str::to_string);
    }
    if let Ok(entries) = fs::read_dir(sys_block.join("slaves")) {
        for entry in entries.flatten() {
            if let Some(slave_name) = entry.file_name().to_str()
                && let Some(parent) = parent_block_device_sysfs(&PathBuf::from("/dev").join(slave_name), depth + 1)
            {
                return Some(parent);
            }
        }
    }
    None
}

fn parent_block_device(dev: &str) -> Option<String> {
    if let Some(parent) = parent_block_device_sysfs(Path::new(dev), 0) {
        return Some(parent);
    }
    if let Ok(pkname) = run_capture("lsblk", &["-no", "PKNAME", dev])
        && let Some(first) = pkname.lines().map(str::trim).find(|l| !l.is_empty())
    {
        return Some(first.to_string());
    }
    None
}

fn current_pool_device(cfg: &RasaConfig) -> Option<String> {
    let mnt = cfg.pool_mnt.to_string_lossy();
    if let Ok(src) = run_capture("findmnt", &["-n", "-o", "SOURCE", "--mountpoint", &mnt])
        && let Some(first) = src.lines().next()
        && !first.is_empty()
    {
        return Some(first.to_string());
    }
    discover_pool_device(&parse_cmdline(), cfg).ok().map(|(d, _)| d)
}

fn parse_single_blkid_device(output: &str, selector: &str) -> Result<Option<String>> {
    let candidates: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if candidates.len() > 1 {
        return Err(RasaError::msg(format!(
            "Multiple ESP devices matched {}: {}",
            selector,
            candidates.join(", ")
        )));
    }
    Ok(candidates.first().map(|s| (*s).to_string()))
}

pub fn discover_esp_device(cfg: &RasaConfig) -> Result<String> {
    let partlabel_arg = format!("PARTLABEL={}", cfg.esp_partlabel);
    if let Ok(dev) = run_capture("blkid", &["-t", &partlabel_arg, "-o", "device"])
        && let Some(single) = parse_single_blkid_device(&dev, &partlabel_arg)?
    {
        return Ok(single);
    }
    if let Ok(dev) = run_capture("blkid", &["-L", &cfg.esp_label, "-o", "device"])
        && let Some(single) = parse_single_blkid_device(&dev, &format!("LABEL={}", cfg.esp_label))?
    {
        return Ok(single);
    }
    if let Ok(dev) = run_capture(
        "blkid",
        &[
            "-t",
            "PARTTYPE=c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
            "-o",
            "device",
        ],
    ) {
        let candidates: Vec<&str> = dev.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if candidates.len() > 1
            && let Some(pool_dev) = current_pool_device(cfg)
            && let Some(pool_parent) = parent_block_device(&pool_dev)
            && let Some(matched) = candidates
                .iter()
                .find(|c| parent_block_device(c).as_deref() == Some(pool_parent.as_str()))
        {
            return Ok((*matched).to_string());
        }
        if let Some(first) = candidates.first() {
            return Ok((*first).to_string());
        }
    }
    Err(RasaError::msg("Could not locate FAT32 ESP partition"))
}

pub fn utc_timestamp() -> String {
    let tm = current_utc_tm();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn utc_timestamp_compact() -> String {
    let tm = current_utc_tm();
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn current_utc_tm() -> libc::tm {
    let secs: i64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);
    let t = secs as libc::c_long;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::gmtime_r(&t, &mut tm) };
    if res.is_null() {
        let zero: libc::c_long = 0;
        let res_zero = unsafe { libc::gmtime_r(&zero, &mut tm) };
        if res_zero.is_null() {
            tm.tm_year = 70;
            tm.tm_mon = 0;
            tm.tm_mday = 1;
        }
    }
    tm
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
            "rasa_cfg_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_default_config_and_repo_fallback() {
        let cfg = RasaConfig::default();
        assert_eq!(cfg.pool_mnt, PathBuf::from("/run/rasa_ns/pool"));
        assert_eq!(cfg.efi_mnt, PathBuf::from("/run/rasa_ns/efi"));
        assert!(!cfg.arch.is_empty());
        assert_eq!(
            cfg.resolve_repo_url(None),
            "https://repo-default.voidlinux.org/current"
        );
    }

    #[test]
    fn test_strip_toml_comment() {
        assert_eq!(strip_toml_comment("key = \"val\" # comment"), "key = \"val\" ");
        assert_eq!(strip_toml_comment("repo = \"https://host/#frag\" # end"), "repo = \"https://host/#frag\" ");
        assert_eq!(strip_toml_comment("key = 'a#b' # comment"), "key = 'a#b' ");
        assert_eq!(strip_toml_comment("# full comment"), "");
    }

    #[test]
    fn test_parse_toml_value() {
        assert_eq!(parse_toml_value(r#""hello \"world\"""#).as_deref(), Some("hello \"world\""));
        assert_eq!(parse_toml_value("'a\\b'").as_deref(), Some("a\\b"));
        assert_eq!(parse_toml_value("42").as_deref(), Some("42"));
        assert_eq!(parse_toml_value(r#""unclosed"#), None);
        assert_eq!(parse_toml_value(r#""ok" trailing"#), None);
    }

    #[test]
    fn test_utc_timestamp_format() {
        let ts = utc_timestamp();
        assert_eq!(ts.len(), 20);
        assert!(ts.ends_with('Z'));
        let compact = utc_timestamp_compact();
        assert_eq!(compact.len(), 15);
    }

    #[test]
    fn test_write_atomic_with_dir_fsync() {
        let dir = make_temp_dir("atomic_write");
        let target = dir.join("test.txt");
        write_atomic_with_dir_fsync(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomic_with_dir_fsync(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_from_pool_sections() {
        let dir = make_temp_dir("sections");
        let meta = dir.join("@rasa_meta");
        fs::create_dir_all(&meta).unwrap();
        fs::write(
            meta.join("config.toml"),
            r#"
shell = "/bin/zsh"

[other]
shell = "/bin/false"
arch = "mips"

[rasa]
arch = "aarch64"
"#,
        )
        .unwrap();
        let mut cfg = RasaConfig::default();
        cfg.pool_mnt = dir.clone();
        cfg.load_from_pool().unwrap();
        assert_eq!(cfg.shell, "/bin/zsh");
        assert_eq!(cfg.arch, "aarch64");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_from_pool_ignores_not_found_and_propagates_other_io_errors() {
        let dir = make_temp_dir("io_err");
        let mut cfg = RasaConfig::default();
        cfg.pool_mnt = dir.clone();

        // Missing config.toml is ignored
        cfg.load_from_pool().unwrap();

        // A directory at config.toml triggers a non-NotFound IO error (IsADirectory)
        fs::create_dir_all(dir.join("@rasa_meta/config.toml")).unwrap();
        assert!(cfg.load_from_pool().is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_from_pool_rejects_malformed_toml() {
        let dir = make_temp_dir("malformed_toml");
        let meta = dir.join("@rasa_meta");
        fs::create_dir_all(&meta).unwrap();
        let toml_path = meta.join("config.toml");

        for bad in [
            "[unclosed_section\n",
            "[]\n",
            "not_a_kv_line\n",
            "= \"no_key\"\n",
            "shell = \"unclosed\n",
            "keyframe_max_inc = \"not_a_number\"\n",
        ] {
            fs::write(&toml_path, bad).unwrap();
            let mut cfg = RasaConfig::default();
            cfg.pool_mnt = dir.clone();
            assert!(
                cfg.load_from_pool().is_err(),
                "Expected error for malformed TOML: {:?}",
                bad
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_single_blkid_device() {
        assert_eq!(parse_single_blkid_device("", "PARTLABEL=ESP").unwrap(), None);
        assert_eq!(
            parse_single_blkid_device("/dev/nvme0n1p1\n", "PARTLABEL=ESP").unwrap(),
            Some("/dev/nvme0n1p1".to_string())
        );
        assert!(parse_single_blkid_device("/dev/sda1\n/dev/sdb1\n", "PARTLABEL=ESP").is_err());
    }
}
