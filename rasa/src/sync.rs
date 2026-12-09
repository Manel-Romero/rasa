use crate::boot;
use crate::btrfs;
use crate::config::{CommitManifest, RasaConfig};
use crate::error::{RasaError, Result};
use crate::lock_ns::RasaContext;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub remote: String,
    pub age_pubkey: String,
    pub age_identity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCommitEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub btrfs_uuid: String,
    pub received_uuid: Option<String>,
    pub is_full: bool,
    pub kernel_version: String,
    pub sha256_encrypted: String,
    pub stream_file: String,
    pub size_encrypted: u64,
    pub created_at: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoteManifestDag {
    pub commits: Vec<RemoteCommitEntry>,
}

impl RemoteManifestDag {
    fn find(&self, id: &str) -> Option<&RemoteCommitEntry> {
        self.commits.iter().find(|c| c.id == id)
    }

    fn upsert(&mut self, entry: RemoteCommitEntry) {
        if let Some(pos) = self.commits.iter().position(|c| c.id == entry.id) {
            self.commits[pos] = entry;
        } else {
            self.commits.push(entry);
        }
    }
}

pub fn load_remote_config(pool_mnt: &Path) -> Result<RemoteConfig> {
    let path = pool_mnt.join("@rasa_meta/remote.json");
    if !path.exists() {
        crate::bail!(
            "Missing @rasa_meta/remote.json (configure with `rasa remote-init` or create it)"
        );
    }
    let raw = fs::read_to_string(&path)?;
    serde_json::from_str(&raw).map_err(|e| RasaError::json("parsing @rasa_meta/remote.json", e))
}

pub fn cmd_remote_init(cfg: &RasaConfig, remote: &str, pubkey: &str, identity: &str) -> Result<()> {
    let rcfg = RemoteConfig {
        remote: remote.trim_end_matches('/').to_string(),
        age_pubkey: pubkey.to_string(),
        age_identity: identity.to_string(),
    };
    let meta_dir = cfg.pool_mnt.join("@rasa_meta");
    fs::create_dir_all(&meta_dir)?;
    let path = meta_dir.join("remote.json");
    let json = serde_json::to_string_pretty(&rcfg)
        .map_err(|e| RasaError::json("serializing remote config", e))?;
    crate::config::write_atomic_with_dir_fsync(&path, json.as_bytes())?;
    println!("[rasa] Remote configuration saved to @rasa_meta/remote.json");
    Ok(())
}

fn rclone_target(remote: &str, rel: &str) -> String {
    format!("{}/{}", remote.trim_end_matches('/'), rel.trim_start_matches('/'))
}

/// Checks whether a file exists on the remote without swallowing transport or auth errors.
fn remote_file_exists(target: &str) -> Result<bool> {
    let out = Command::new("rclone")
        .args(["lsf", "--", target])
        .output()?;
    if out.status.success() {
        return Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty());
    }
    // rclone exit codes 3 (directory not found) and 4 (file not found) indicate absence.
    if matches!(out.status.code(), Some(3) | Some(4)) {
        return Ok(false);
    }
    crate::bail!(
        "Failed checking remote path {}: {}",
        target,
        String::from_utf8_lossy(&out.stderr).trim()
    );
}

/// RAII guard for `<remote>/.rasa.push.lock` to prevent concurrent pushes from clobbering `manifest.json`.
struct RemotePushLock {
    target: String,
}

fn current_hostname() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unknown".to_string())
}

impl RemotePushLock {
    fn acquire(remote: &str) -> Result<Self> {
        let target = rclone_target(remote, ".rasa.push.lock");
        if remote_file_exists(&target)? {
            crate::bail!(
                "Remote push lock {} already exists (another push may be in progress, or a previous push crashed e.g. via SIGKILL; inspect or remove the stale lock at {} with `rclone deletefile -- {}`)",
                target,
                target,
                target
            );
        }
        let payload = format!(
            "hostname={}\npid={}\ntimestamp={}\n",
            current_hostname(),
            std::process::id(),
            crate::config::utc_timestamp()
        );
        let mut child = Command::new("rclone")
            .args(["rcat", "--", &target])
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.as_bytes())?;
        }
        let st = child.wait()?;
        if !st.success() {
            crate::bail!("Failed creating remote push lock {}", target);
        }
        Ok(Self { target })
    }
}

impl Drop for RemotePushLock {
    fn drop(&mut self) {
        let _ = Command::new("rclone")
            .args(["deletefile", "--", &self.target])
            .status();
    }
}

fn fetch_remote_manifest(remote: &str) -> Result<RemoteManifestDag> {
    let target = rclone_target(remote, "manifest.json");
    if !remote_file_exists(&target)? {
        return Ok(RemoteManifestDag::default());
    }
    let out = Command::new("rclone")
        .args(["cat", "--", &target])
        .output()?;
    if !out.status.success() {
        crate::bail!(
            "Failed reading remote manifest.json: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    if raw.trim().is_empty() {
        return Ok(RemoteManifestDag::default());
    }
    let dag: RemoteManifestDag = serde_json::from_str(&raw)
        .map_err(|e| RasaError::json("parsing remote manifest.json", e))?;
    for entry in &dag.commits {
        btrfs::validate_commit_id(&entry.id)?;
        if let Some(ref pid) = entry.parent_id {
            btrfs::validate_commit_id(pid)?;
        }
    }
    Ok(dag)
}

fn upload_remote_manifest(remote: &str, dag: &RemoteManifestDag) -> Result<()> {
    let json = serde_json::to_string_pretty(dag)
        .map_err(|e| RasaError::json("serializing remote manifest", e))?;
    let part = rclone_target(remote, "manifest.json.part");
    let final_t = rclone_target(remote, "manifest.json");

    let mut child = Command::new("rclone")
        .args(["rcat", "--", &part])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(json.as_bytes())?;
    }
    let st = child.wait()?;
    if !st.success() {
        let _ = Command::new("rclone")
            .args(["deletefile", "--", &part])
            .status();
        crate::bail!("Failed uploading manifest.json.part");
    }
    let mv = Command::new("rclone")
        .args(["moveto", "--", &part, &final_t])
        .status()?;
    if !mv.success() {
        crate::bail!("Failed renaming manifest.json");
    }
    Ok(())
}

fn subvol_uuids(subvol: &Path) -> Result<(String, Option<String>)> {
    let output = Command::new("btrfs")
        .args(["subvolume", "show", "--"])
        .arg(subvol)
        .output()?;
    if !output.status.success() {
        crate::bail!(
            "btrfs subvolume show {} failed: {}",
            subvol.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let out = String::from_utf8_lossy(&output.stdout);
    let mut uuid = String::new();
    let mut recv_uuid = None;
    for line in out.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("UUID:") {
            uuid = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("Received UUID:") {
            let rv = v.trim();
            if rv != "-" && !rv.is_empty() {
                recv_uuid = Some(rv.to_string());
            }
        }
    }
    if uuid.is_empty() {
        crate::bail!("Could not read UUID of {}", subvol.display());
    }
    Ok((uuid, recv_uuid))
}

fn load_local_manifest(pool_mnt: &Path, id: &str) -> Result<Option<CommitManifest>> {
    let p = pool_mnt
        .join("@rasa_meta/manifests")
        .join(format!("{}.json", id));
    let raw = match fs::read_to_string(&p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(RasaError::io(
                format!("reading local manifest {}", p.display()),
                e,
            ))
        }
    };
    let manifest = serde_json::from_str(&raw)
        .map_err(|e| RasaError::json(format!("parsing local manifest {}", p.display()), e))?;
    Ok(Some(manifest))
}

fn should_push_full(
    cfg: &RasaConfig,
    dag: &RemoteManifestDag,
    parent_id: Option<&str>,
    local_m: Option<&CommitManifest>,
) -> bool {
    if local_m.map(|m| m.is_full).unwrap_or(false) {
        return true;
    }
    let Some(pid) = parent_id else {
        return true;
    };
    let parent_subvol = cfg.pool_mnt.join(format!("@core_{}", pid));
    if !parent_subvol.is_dir() {
        return true;
    }
    let Some(remote_parent) = dag.find(pid) else {
        return true;
    };
    let Ok((local_uuid, local_recv_uuid)) = subvol_uuids(&parent_subvol) else {
        return true;
    };
    if local_uuid != remote_parent.btrfs_uuid
        && local_recv_uuid.as_deref() != Some(remote_parent.btrfs_uuid.as_str())
    {
        return true;
    }

    let mut visited = HashSet::new();
    let mut cur = Some(pid.to_string());
    let mut inc_count = 0usize;
    let mut inc_bytes = 0u64;
    let mut base_bytes = None;
    while let Some(id) = cur {
        if !visited.insert(id.clone()) {
            // Cycle detected in parent_id chain; force a full keyframe.
            return true;
        }
        let Some(entry) = dag.find(&id) else {
            return true;
        };
        if entry.is_full {
            base_bytes = Some(entry.size_encrypted);
            break;
        }
        inc_count += 1;
        inc_bytes += entry.size_encrypted;
        cur = entry.parent_id.clone();
    }

    if inc_count >= cfg.keyframe_max_inc {
        return true;
    }
    if let Some(b) = base_bytes
        && b > 0
        && inc_bytes * 100 > b * cfg.keyframe_max_pct
    {
        return true;
    }
    false
}

pub fn cmd_push(cfg: &RasaConfig, target_id: Option<&str>) -> Result<()> {
    let rcfg = load_remote_config(&cfg.pool_mnt)?;
    let _remote_lock = RemotePushLock::acquire(&rcfg.remote)?;
    let commits = btrfs::list_core_commits(&cfg.pool_mnt)?;
    let mut dag = fetch_remote_manifest(&rcfg.remote)?;

    let to_push: Vec<(u32, String, PathBuf)> = match target_id {
        Some(raw) => {
            let id = btrfs::normalize_commit_id(raw)?;
            commits
                .into_iter()
                .filter(|(_, cid, _)| cid == &id)
                .collect()
        }
        None => commits
            .into_iter()
            .filter(|(_, cid, _)| dag.find(cid).is_none())
            .collect(),
    };

    if to_push.is_empty() {
        println!("[rasa push] No pending commits to push.");
        return Ok(());
    }

    for (_, id, subvol_path) in &to_push {
        if dag.find(id).is_some() {
            println!("[rasa push] {} already exists on remote.", id);
            continue;
        }

        let local_m = load_local_manifest(&cfg.pool_mnt, id)?;
        let parent_id = local_m.as_ref().and_then(|m| m.parent_id.clone());

        let is_full = should_push_full(cfg, &dag, parent_id.as_deref(), local_m.as_ref());
        let kind = if is_full { "full" } else { "inc" };
        let stream_rel = format!("streams/{}.{}.btrfs.zst.age", id, kind);
        let part_target = rclone_target(&rcfg.remote, &format!("{}.part", stream_rel));
        let final_target = rclone_target(&rcfg.remote, &stream_rel);

        eprintln!(
            "[rasa push] Sending {} ({}{})...",
            id,
            kind,
            if !is_full {
                format!(" onto {}", parent_id.as_deref().unwrap_or("?"))
            } else {
                String::new()
            }
        );

        let (sha256_hex, size_enc) = push_stream_pipeline(
            subvol_path,
            if is_full {
                None
            } else {
                parent_id
                    .as_deref()
                    .map(|p| cfg.pool_mnt.join(format!("@core_{}", p)))
            }
            .as_deref(),
            &rcfg.age_pubkey,
            &part_target,
        )?;

        let mv_st = Command::new("rclone")
            .args(["moveto", "--", &part_target, &final_target])
            .status()?;
        if !mv_st.success() {
            let _ = Command::new("rclone")
                .args(["deletefile", "--", &part_target])
                .status();
            crate::bail!("Failed renaming {} on remote", stream_rel);
        }

        let (btrfs_uuid, recv_uuid) = subvol_uuids(subvol_path)?;
        let kver = match local_m.as_ref() {
            Some(m) => m.kernel_version.clone(),
            None => boot::select_kernel(subvol_path)?.0,
        };

        let entry = RemoteCommitEntry {
            id: id.clone(),
            parent_id: parent_id.clone(),
            btrfs_uuid,
            received_uuid: recv_uuid,
            is_full,
            kernel_version: kver,
            sha256_encrypted: sha256_hex,
            stream_file: stream_rel,
            size_encrypted: size_enc,
            created_at: local_m
                .as_ref()
                .map(|m| m.created_at.clone())
                .unwrap_or_else(crate::config::utc_timestamp),
            message: local_m
                .as_ref()
                .map(|m| m.message.clone())
                .unwrap_or_default(),
        };
        dag.upsert(entry);
        upload_remote_manifest(&rcfg.remote, &dag)?;
        crate::config::write_atomic_with_dir_fsync(
            &cfg.pool_mnt.join("@rasa_meta/last_synced"),
            format!("{}\n", id).as_bytes(),
        )?;
        println!("[rasa push] {} uploaded and verified.", id);
    }

    Ok(())
}

fn push_stream_pipeline(
    subvol: &Path,
    parent_subvol: Option<&Path>,
    pubkey: &str,
    part_target: &str,
) -> Result<(String, u64)> {
    let mut btrfs_cmd = Command::new("btrfs");
    btrfs_cmd.arg("send");
    if let Some(p) = parent_subvol {
        btrfs_cmd.arg("-p").arg(p);
    }
    btrfs_cmd.arg("--").arg(subvol).stdout(Stdio::piped());
    let mut btrfs_child = btrfs_cmd.spawn()?;
    let btrfs_out = btrfs_child.stdout.take().unwrap();

    let mut zstd_child = Command::new("zstd")
        .args(["-T0", "-6", "-c"])
        .stdin(Stdio::from(btrfs_out))
        .stdout(Stdio::piped())
        .spawn()?;
    let zstd_out = zstd_child.stdout.take().unwrap();

    let mut age_child = Command::new("age")
        .args(["-r", pubkey])
        .stdin(Stdio::from(zstd_out))
        .stdout(Stdio::piped())
        .spawn()?;
    let mut age_out = age_child.stdout.take().unwrap();

    let mut rclone_child = Command::new("rclone")
        .args(["rcat", "--", part_target])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut rclone_in = rclone_child.stdin.take().unwrap();

    let mut hasher = Sha256::new();
    let mut total_bytes = 0u64;
    let mut buf = [0u8; 65536];
    let mut io_err: Option<std::io::Error> = None;

    loop {
        match age_out.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total_bytes += n as u64;
                if let Err(e) = rclone_in.write_all(&buf[..n]) {
                    io_err = Some(e);
                    break;
                }
            }
            Err(e) => {
                io_err = Some(e);
                break;
            }
        }
    }
    drop(rclone_in);
    drop(age_out);

    if io_err.is_some() {
        let _ = btrfs_child.kill();
        let _ = zstd_child.kill();
        let _ = age_child.kill();
    }

    let st_btrfs = btrfs_child.wait()?;
    let st_zstd = zstd_child.wait()?;
    let st_age = age_child.wait()?;
    let st_rclone = rclone_child.wait()?;

    if io_err.is_some()
        || !st_btrfs.success()
        || !st_zstd.success()
        || !st_age.success()
        || !st_rclone.success()
    {
        let _ = Command::new("rclone")
            .args(["deletefile", "--", part_target])
            .status();
        crate::bail!(
            "Push pipeline failed (btrfs={:?}, zstd={:?}, age={:?}, rclone={:?}, io={:?}); .part deleted",
            st_btrfs.code(),
            st_zstd.code(),
            st_age.code(),
            st_rclone.code(),
            io_err
        );
    }

    let hash_hex = format!("{:x}", hasher.finalize());
    Ok((hash_hex, total_bytes))
}

fn limine_efi_filename(arch: &str) -> Result<&'static str> {
    match arch {
        "x86_64" => Ok("BOOTX64.EFI"),
        "aarch64" => Ok("BOOTAA64.EFI"),
        "riscv64" => Ok("BOOTRISCV64.EFI"),
        "i686" => Ok("BOOTIA32.EFI"),
        other => crate::bail!("Unsupported UEFI architecture '{}'", other),
    }
}

#[derive(Default)]
struct PullRollback {
    subvols: Vec<PathBuf>,
    manifests: Vec<PathBuf>,
    esp_dirs: Vec<PathBuf>,
    tmp_dir: Option<PathBuf>,
}

impl PullRollback {
    fn cleanup(&self) {
        for esp_dir in self.esp_dirs.iter().rev() {
            let _ = fs::remove_dir_all(esp_dir);
        }
        for manifest in self.manifests.iter().rev() {
            let _ = fs::remove_file(manifest);
        }
        for subvol in self.subvols.iter().rev() {
            let _ = btrfs::delete_subvolume(subvol);
        }
        if let Some(tmp) = &self.tmp_dir {
            let _ = fs::remove_dir_all(tmp);
        }
    }
}

pub fn cmd_pull(ctx: &RasaContext, target_raw: &str) -> Result<()> {
    let rcfg = load_remote_config(&ctx.cfg.pool_mnt)?;
    let dag = fetch_remote_manifest(&rcfg.remote)?;
    let target_id = btrfs::normalize_commit_id(target_raw)?;

    // 1. Clean up partial rw @core_* subvolumes (including temp subvolumes)
    for entry in fs::read_dir(&ctx.cfg.pool_mnt)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("@core_") && matches!(btrfs::is_ro(&entry.path()), Ok(false)) {
            eprintln!("[rasa pull] Cleaning up partial rw subvolume: {}", name);
            let _ = btrfs::delete_subvolume(&entry.path());
        }
    }

    let tmp_dir = ctx.cfg.pool_mnt.join("@rasa_meta/pull_tmp");
    if tmp_dir.is_dir() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    let local_commits = btrfs::list_core_commits(&ctx.cfg.pool_mnt)?;
    let mut local_by_id: HashMap<String, PathBuf> = HashMap::new();
    for (_, id, p) in local_commits {
        local_by_id.insert(id, p);
    }

    // 2. Resolve minimal chain from the last full commit or an already-local ancestor
    let mut chain: Vec<RemoteCommitEntry> = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = Some(target_id.clone());
    while let Some(cid) = cur {
        if !visited.insert(cid.clone()) {
            crate::bail!(
                "Cycle detected in remote manifest parent_id chain at {}",
                cid
            );
        }
        let entry = dag
            .find(&cid)
            .ok_or_else(|| {
                RasaError::msg(format!("Commit {} not found in remote manifest.json", cid))
            })?
            .clone();
        if let Some(local_path) = local_by_id.get(&cid) {
            let (local_uuid, local_recv_uuid) = subvol_uuids(local_path)?;
            let uuid_matches = local_uuid == entry.btrfs_uuid
                || local_recv_uuid.as_deref() == Some(entry.btrfs_uuid.as_str());
            if !uuid_matches {
                crate::bail!(
                    "Local commit {} UUID mismatch with remote (local={}, received={:?}, remote={})",
                    cid,
                    local_uuid,
                    local_recv_uuid,
                    entry.btrfs_uuid
                );
            }
            break;
        }
        let is_full = entry.is_full;
        let next_parent = entry.parent_id.clone();
        chain.push(entry);
        if is_full {
            break;
        }
        cur = next_parent;
    }
    chain.reverse();

    let mut rollback = PullRollback {
        tmp_dir: Some(tmp_dir.clone()),
        ..Default::default()
    };

    let res: Result<()> = (|| {
        if chain.is_empty() {
            println!("[rasa pull] {} already exists locally.", target_id);
        } else {
            fs::create_dir_all(&tmp_dir)?;
            for entry in &chain {
                pull_and_receive_link(&ctx.cfg, &rcfg, entry, &tmp_dir)?;
                rollback
                    .subvols
                    .push(ctx.cfg.pool_mnt.join(format!("@core_{}", entry.id)));
                rollback.manifests.push(
                    ctx.cfg
                        .pool_mnt
                        .join(format!("@rasa_meta/manifests/{}.json", entry.id)),
                );
            }
            let _ = fs::remove_dir_all(&tmp_dir);
        }

        // 3. Extract vmlinuz and initramfs to local ESP for the entire received chain (and target_id)
        let mut esp_ids: Vec<String> = chain.iter().map(|e| e.id.clone()).collect();
        if !esp_ids.iter().any(|id| id == &target_id) {
            esp_ids.push(target_id.clone());
        }
        for cid in &esp_ids {
            let esp_dir = ctx.cfg.efi_mnt.join("rasa").join(cid);
            if esp_dir.join("vmlinuz").is_file() && esp_dir.join("initramfs").is_file() {
                continue;
            }
            if esp_dir.exists() {
                let _ = fs::remove_dir_all(&esp_dir);
            }
            let subvol = ctx.cfg.pool_mnt.join(format!("@core_{}", cid));
            let (kver, vmlinuz_src) = boot::select_kernel(&subvol)?;
            let initramfs_src = subvol.join(format!("boot/initramfs-{}.img", kver));
            if !initramfs_src.exists() {
                crate::bail!("Missing {} inside received commit", initramfs_src.display());
            }
            boot::stage_esp_commit(&ctx.cfg, &ctx.cfg.efi_mnt, cid, &vmlinuz_src, &initramfs_src)?;
            rollback.esp_dirs.push(esp_dir);
        }

        // Ensure Limine EFI binary exists on the ESP if missing
        let efi_filename = limine_efi_filename(&ctx.cfg.arch)?;
        let efi_boot_dir = ctx.cfg.efi_mnt.join("EFI/BOOT");
        let boot_efi_dst = efi_boot_dir.join(efi_filename);
        if !boot_efi_dst.exists() {
            let boot_efi_src = ctx
                .cfg
                .pool_mnt
                .join(format!("@core_{}", target_id))
                .join("usr/share/limine")
                .join(efi_filename);
            if boot_efi_src.is_file() {
                fs::create_dir_all(&efi_boot_dir)?;
                fs::copy(&boot_efi_src, &boot_efi_dst)?;
                File::open(&boot_efi_dst)?.sync_all()?;
                File::open(&efi_boot_dir)?.sync_all()?;
            }
        }

        // 4. Regenerate limine.conf injecting LOCAL UUIDs (ctx.btrfs_uuid and ctx.luks_uuid)
        boot::regenerate_limine_conf(ctx, &target_id)?;
        btrfs::filesystem_sync(&ctx.cfg.pool_mnt)?;
        Ok(())
    })();

    if res.is_err() {
        rollback.cleanup();
        return res;
    }

    println!(
        "[rasa pull] {} ready and registered in Limine with local UUID {}.",
        target_id, ctx.btrfs_uuid
    );
    Ok(())
}

fn pull_and_receive_link(
    cfg: &RasaConfig,
    rcfg: &RemoteConfig,
    entry: &RemoteCommitEntry,
    tmp_dir: &Path,
) -> Result<()> {
    btrfs::validate_commit_id(&entry.id)?;
    eprintln!("[rasa pull] Downloading and verifying {}...", entry.id);
    let remote_src = rclone_target(&rcfg.remote, &entry.stream_file);
    let tmp_enc = tmp_dir.join(format!("{}.enc.part", entry.id));

    let mut rclone_child = Command::new("rclone")
        .args(["cat", "--", &remote_src])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut rclone_out = rclone_child.stdout.take().unwrap();
    let mut enc_file = File::create(&tmp_enc)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = rclone_out.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        enc_file.write_all(&buf[..n])?;
    }
    drop(enc_file);
    let st_rclone = rclone_child.wait()?;
    if !st_rclone.success() {
        let _ = fs::remove_file(&tmp_enc);
        crate::bail!("Failed downloading {}", entry.stream_file);
    }

    let got_sha = format!("{:x}", hasher.finalize());
    if got_sha != entry.sha256_encrypted {
        let _ = fs::remove_file(&tmp_enc);
        crate::bail!(
            "Invalid SHA-256 for {}: expected {}, got {}",
            entry.id,
            entry.sha256_encrypted,
            got_sha
        );
    }

    let enc_read = File::open(&tmp_enc)?;
    let mut age_child = Command::new("age")
        .args(["-d", "-i", &rcfg.age_identity])
        .stdin(Stdio::from(enc_read))
        .stdout(Stdio::piped())
        .spawn()?;
    let age_out = age_child.stdout.take().unwrap();

    let mut zstd_child = Command::new("zstd")
        .args(["-d", "-c"])
        .stdin(Stdio::from(age_out))
        .stdout(Stdio::piped())
        .spawn()?;
    let zstd_out = zstd_child.stdout.take().unwrap();

    let mut recv_child = Command::new("btrfs")
        .args(["receive", "--"])
        .arg(&cfg.pool_mnt)
        .stdin(Stdio::from(zstd_out))
        .spawn()?;

    let st_age = age_child.wait()?;
    let st_zstd = zstd_child.wait()?;
    let st_recv = recv_child.wait()?;
    let _ = fs::remove_file(&tmp_enc);

    let final_subvol = cfg.pool_mnt.join(format!("@core_{}", entry.id));
    if !st_age.success() || !st_zstd.success() || !st_recv.success() {
        if final_subvol.exists() {
            let _ = btrfs::delete_subvolume(&final_subvol);
        }
        crate::bail!(
            "Pull pipeline failed for {} (age={:?}, zstd={:?}, btrfs_receive={:?})",
            entry.id,
            st_age.code(),
            st_zstd.code(),
            st_recv.code()
        );
    }

    if !final_subvol.is_dir() {
        crate::bail!("btrfs receive did not produce {}", final_subvol.display());
    }

    let (_, received_uuid) = subvol_uuids(&final_subvol).inspect_err(|_| {
        let _ = btrfs::delete_subvolume(&final_subvol);
    })?;
    if received_uuid.as_deref() != Some(entry.btrfs_uuid.as_str()) {
        let _ = btrfs::delete_subvolume(&final_subvol);
        crate::bail!(
            "Received UUID mismatch for {}: expected {:?}, got {:?}",
            entry.id,
            Some(&entry.btrfs_uuid),
            received_uuid
        );
    }

    let local_m = CommitManifest {
        id: entry.id.clone(),
        parent_id: entry.parent_id.clone(),
        kernel_version: entry.kernel_version.clone(),
        created_at: entry.created_at.clone(),
        message: entry.message.clone(),
        is_full: entry.is_full,
        pinned: false,
        btrfs_uuid: entry.btrfs_uuid.clone(),
    };
    let manifests_dir = cfg.pool_mnt.join("@rasa_meta/manifests");
    fs::create_dir_all(&manifests_dir)?;
    let manifest_json = serde_json::to_string_pretty(&local_m)
        .map_err(|e| RasaError::json(format!("serializing manifest for {}", entry.id), e))?;
    crate::config::write_atomic_with_dir_fsync(
        &manifests_dir.join(format!("{}.json", entry.id)),
        manifest_json.as_bytes(),
    )?;
    crate::config::write_atomic_with_dir_fsync(
        &cfg.pool_mnt.join("@rasa_meta/last_synced"),
        format!("{}\n", entry.id).as_bytes(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pull_rollback_cleanup_removes_manifests_esp_and_tmp() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rasa_sync_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let manifest = dir.join("manifests/commit-1.json");
        let esp_dir = dir.join("efi/rasa/commit-1");
        let tmp_dir = dir.join("pull_tmp");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::create_dir_all(&esp_dir).unwrap();
        fs::create_dir_all(&tmp_dir).unwrap();
        fs::write(&manifest, "{}").unwrap();
        fs::write(esp_dir.join("vmlinuz"), "k").unwrap();
        fs::write(tmp_dir.join("part"), "p").unwrap();

        let rb = PullRollback {
            subvols: vec![dir.join("@core_commit-1")],
            manifests: vec![manifest.clone()],
            esp_dirs: vec![esp_dir.clone()],
            tmp_dir: Some(tmp_dir.clone()),
        };
        rb.cleanup();

        assert!(!manifest.exists());
        assert!(!esp_dir.exists());
        assert!(!tmp_dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
