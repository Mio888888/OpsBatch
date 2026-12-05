use crate::ctx::Ctx;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::ssh;
use ops_core::db::Database;
use ops_core::security::{clamp_execution_concurrency, reject_suspicious_local_path};

const TRANSFER_CHUNK_SIZE: usize = 128 * 1024;
const DEFAULT_TRANSFER_CONCURRENCY: usize = 4;

#[derive(Deserialize)]
pub struct TransferRequest {
    pub task_id: Option<String>,
    pub direction: String,
    pub host_ids: Vec<String>,
    pub local_path: String,
    pub remote_path: String,
    pub remote_paths: Option<HashMap<String, String>>,
    pub timeout: Option<u64>,
    #[serde(default)]
    pub concurrency: Option<usize>,
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TransferProgressRecord {
    host_id: String,
    host_name: String,
    success: bool,
    file_size: i64,
    duration: i64,
    error: Option<String>,
}

fn firstdir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{firstdir:([^{}]+)\}").expect("valid firstdir regex"))
}

fn clamp_transfer_concurrency(requested: Option<usize>) -> usize {
    let raw = requested.unwrap_or(DEFAULT_TRANSFER_CONCURRENCY);
    clamp_execution_concurrency(raw.min(u32::MAX as usize) as u32) as usize
}

/// Sanitize a host name so it can safely be used as a single local subdirectory segment.
fn sanitize_host_dir_segment(host_name: &str, host_id: &str) -> String {
    let clean = |raw: &str| -> String {
        let s: String = raw
            .trim()
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c == '\0' || c.is_control() || c == ':' {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let trimmed = s.trim_matches('.');
        if trimmed.is_empty() {
            String::new()
        } else {
            trimmed.replace("..", "_")
        }
    };

    let candidate = clean(host_name);
    if !candidate.is_empty() {
        return candidate;
    }
    let fallback = clean(host_id);
    if !fallback.is_empty() {
        return fallback;
    }
    "host".to_string()
}

/// 清洗远端路径模板中的 `{host}` 主机名段，拒绝目录分隔符、`..` 与控制字符注入。
fn sanitize_remote_host_segment(host_name: &str) -> String {
    let mut cleaned: String = host_name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "");
    }
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "host".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 生成本次批量下载互不碰撞的本地主机子目录映射：无同名冲突时保持 `sanitize_host_dir_segment` 原值，
/// 存在多台主机映射至同一目录名时附加短 `host_id` 后缀避免并发覆写。
fn build_unique_host_dirs(
    hosts: &[crate::hosts::ResolvedHostBatchItem],
) -> HashMap<String, String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (hid, host_name, _, _) in hosts {
        let base = sanitize_host_dir_segment(host_name, hid);
        *counts.entry(base).or_insert(0) += 1;
    }
    let mut used = std::collections::HashSet::new();
    let mut result = HashMap::with_capacity(hosts.len());
    for (hid, host_name, _, _) in hosts {
        let base = sanitize_host_dir_segment(host_name, hid);
        let mut candidate = if counts.get(&base).copied().unwrap_or(0) > 1 {
            let short_id: String = hid
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(8)
                .collect();
            let suffix = if short_id.is_empty() {
                "dup".to_string()
            } else {
                short_id
            };
            format!("{}-{}", base, suffix)
        } else {
            base.clone()
        };
        if !used.insert(candidate.clone()) {
            let mut idx = 2usize;
            loop {
                let next = format!("{}-{}", candidate, idx);
                if used.insert(next.clone()) {
                    candidate = next;
                    break;
                }
                idx += 1;
            }
        }
        result.insert(hid.clone(), candidate);
    }
    result
}

/// Find the first actual subdirectory under `parent_path` via SFTP `read_dir` (no shell execution).
async fn resolve_firstdir_sftp(
    sftp: &russh_sftp::client::SftpSession,
    parent_path: &str,
    io_timeout: Duration,
) -> Result<String, String> {
    let read_dir = tokio::time::timeout(io_timeout, sftp.read_dir(parent_path))
        .await
        .map_err(|_| format!("read_dir {} timed out", parent_path))?
        .map_err(|e| format!("read_dir {} failed: {}", parent_path, e))?;
    let mut dirs: Vec<String> = Vec::new();
    for entry in read_dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        if entry.metadata().is_dir() {
            if name.contains('/')
                || name.contains('\\')
                || name.contains("..")
                || name.chars().any(|c| c == '\0' || c.is_control())
            {
                return Err(format!("unsafe remote directory entry: {}", name));
            }
            dirs.push(name);
        }
    }
    dirs.sort();
    dirs.into_iter()
        .next()
        .ok_or_else(|| format!("no directories found under {}", parent_path))
}

async fn resolve_remote_path_template(
    sftp: &russh_sftp::client::SftpSession,
    path_template: &str,
    host_name: &str,
    io_timeout: Duration,
) -> Result<String, String> {
    const MAX_TEMPLATE_PASSES: usize = 16;
    let safe_host = sanitize_remote_host_segment(host_name);
    let mut result = path_template.replace("{host}", &safe_host);

    for _ in 0..MAX_TEMPLATE_PASSES {
        let captures: Vec<(String, String)> = firstdir_re()
            .captures_iter(&result)
            .filter_map(|cap| {
                Some((
                    cap.get(0)?.as_str().to_string(),
                    cap.get(1)?.as_str().to_string(),
                ))
            })
            .collect();
        if captures.is_empty() {
            break;
        }
        for (full_match, parent) in captures {
            let dir_name = resolve_firstdir_sftp(sftp, &parent, io_timeout).await?;
            result = result.replace(&full_match, &dir_name);
        }
    }

    if firstdir_re().is_match(&result) || result.contains("{firstdir:") {
        return Err(
            "remote path template exceeded maximum nesting depth or had unclosed placeholder"
                .to_string(),
        );
    }

    Ok(result)
}

fn resolve_upload_target_path(local_path: &str, remote_path: &str) -> Result<String, String> {
    let normalized = remote_path.trim();
    if normalized.is_empty() {
        return Err("remote path is empty".to_string());
    }

    let local_name = Path::new(local_path)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid local file name: {}", local_path))?;

    if normalized.ends_with('/') {
        return Ok(format!("{}{}", normalized, local_name));
    }

    Ok(normalized.to_string())
}

/// Create missing remote parent directories purely over SFTP (no shell commands).
async fn ensure_remote_parent_dirs_sftp(
    sftp: &russh_sftp::client::SftpSession,
    remote_file: &str,
    io_timeout: Duration,
) {
    let Some(parent) = Path::new(remote_file).parent() else {
        return;
    };
    let parent_str = parent.to_string_lossy();
    if parent_str.is_empty() || parent_str == "/" {
        return;
    }
    // 先检查完整父目录是否已存在，避免逐级串行发起多轮 SFTP try_exists RTT。
    let parent_exists = tokio::time::timeout(io_timeout, sftp.try_exists(parent_str.as_ref()))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(false);
    if parent_exists {
        return;
    }
    let is_abs = parent_str.starts_with('/');
    let mut current = if is_abs {
        String::from("/")
    } else {
        String::new()
    };
    for part in parent_str.split('/').filter(|p| !p.is_empty()) {
        if !current.is_empty() && !current.ends_with('/') {
            current.push('/');
        }
        current.push_str(part);
        let exists = tokio::time::timeout(io_timeout, sftp.try_exists(&current))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false);
        if !exists {
            let _ = tokio::time::timeout(io_timeout, sftp.create_dir(&current)).await;
        }
    }
}

async fn open_sftp_for_host(
    pool: &ssh::SshConnectionRegistry,
    host_id: &str,
    config: &ssh::SshConfig,
    jump_configs: &[(String, ssh::SshConfig)],
    timeout_secs: u64,
) -> Result<ssh::PooledSftpSession, String> {
    if jump_configs.is_empty() {
        pool.open_sftp_session_async(host_id, config, timeout_secs)
            .await
    } else {
        pool.open_sftp_session_via_jump_async(host_id, config, jump_configs, timeout_secs)
            .await
    }
}

async fn upload_file_streaming(
    sftp: &russh_sftp::client::SftpSession,
    host_ip: &str,
    local_path: &str,
    remote_path: &str,
    io_timeout: Duration,
) -> Result<ssh::TransferResult, String> {
    let start = Instant::now();
    let upload_target = resolve_upload_target_path(local_path, remote_path)?;
    let metadata = tokio::fs::metadata(local_path)
        .await
        .map_err(|_| format!("local file not found: {}", local_path))?;
    let file_size = metadata.len();

    ensure_remote_parent_dirs_sftp(sftp, &upload_target, io_timeout).await;

    let mut local_file = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| format!("read local file failed: {}", e))?;
    let mut remote_file = tokio::time::timeout(io_timeout, sftp.create(&upload_target))
        .await
        .map_err(|_| "create remote file timed out".to_string())?
        .map_err(|e| format!("create file failed: {}", e))?;

    let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
    loop {
        let n = local_file
            .read(&mut buf)
            .await
            .map_err(|e| format!("read local file failed: {}", e))?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(io_timeout, remote_file.write_all(&buf[..n]))
            .await
            .map_err(|_| "write remote chunk timed out".to_string())?
            .map_err(|e| format!("write failed: {}", e))?;
    }
    tokio::time::timeout(io_timeout, remote_file.flush())
        .await
        .map_err(|_| "flush remote file timed out".to_string())?
        .map_err(|e| format!("flush failed: {}", e))?;
    tokio::time::timeout(io_timeout, remote_file.shutdown())
        .await
        .map_err(|_| "close remote file timed out".to_string())?
        .map_err(|e| format!("close file failed: {}", e))?;

    Ok(ssh::TransferResult {
        host: host_ip.to_string(),
        success: true,
        error: None,
        file_size,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

async fn download_file_streaming(
    sftp: &russh_sftp::client::SftpSession,
    host_ip: &str,
    remote_path: &str,
    local_dir: &Path,
    io_timeout: Duration,
) -> Result<ssh::TransferResult, String> {
    let start = Instant::now();

    let metadata = tokio::time::timeout(io_timeout, sftp.metadata(remote_path))
        .await
        .map_err(|_| "stat remote file timed out".to_string())?
        .map_err(|e| format!("stat remote file failed: {}", e))?;
    let file_size = metadata.len();

    tokio::fs::create_dir_all(local_dir)
        .await
        .map_err(|e| format!("create local dir failed: {}", e))?;
    let file_name = Path::new(remote_path)
        .file_name()
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .unwrap_or_else(|| std::ffi::OsStr::new("downloaded"));
    let local_file_path = local_dir.join(file_name);
    let part_path = crate::sftp::part_path_for(&local_file_path);
    let mut part_guard = crate::sftp::TempPartGuard::new(part_path.clone());

    let mut remote_file = tokio::time::timeout(io_timeout, sftp.open(remote_path))
        .await
        .map_err(|_| "open remote file timed out".to_string())?
        .map_err(|e| format!("open remote file failed: {}", e))?;
    let mut local_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .await
        .map_err(|e| format!("write local temp file failed: {}", e))?;

    let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
    loop {
        let n = tokio::time::timeout(io_timeout, remote_file.read(&mut buf))
            .await
            .map_err(|_| "read remote chunk timed out".to_string())?
            .map_err(|e| format!("read failed: {}", e))?;
        if n == 0 {
            break;
        }
        local_file
            .write_all(&buf[..n])
            .await
            .map_err(|e| format!("write local file failed: {}", e))?;
    }
    local_file
        .flush()
        .await
        .map_err(|e| format!("flush local file failed: {}", e))?;
    local_file
        .sync_all()
        .await
        .map_err(|e| format!("sync local file failed: {}", e))?;
    drop(local_file);
    tokio::fs::rename(&part_path, &local_file_path)
        .await
        .map_err(|e| format!("rename local file failed: {}", e))?;
    part_guard.commit();

    Ok(ssh::TransferResult {
        host: host_ip.to_string(),
        success: true,
        error: None,
        file_size,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

pub fn file_transfer(
    app: Arc<Ctx>,
    db: &Database,
    request: TransferRequest,
) -> Result<String, String> {
    let concurrency = request.concurrency;
    file_transfer_with_concurrency(app, db, request, concurrency)
}

pub fn file_transfer_with_concurrency(
    app: Arc<Ctx>,
    db: &Database,
    request: TransferRequest,
    concurrency: Option<usize>,
) -> Result<String, String> {
    reject_suspicious_local_path(&request.local_path)?;
    let direction = request.direction.trim().to_string();
    if direction != "upload" && direction != "download" {
        return Err(format!(
            "unsupported transfer direction: {}",
            request.direction
        ));
    }

    let task_id = request
        .task_id
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Batch-load all hosts and jump chains in at most 2 SQL queries.
    let hosts = crate::hosts::load_hosts_batch(db, &app.registry, &request.host_ids)?;
    let unique_host_dirs = if direction == "download" {
        build_unique_host_dirs(&hosts)
    } else {
        HashMap::new()
    };

    let task_id_clone = task_id.clone();
    let local_path = request.local_path.clone();
    let remote_path = request.remote_path.clone();
    let remote_paths = request.remote_paths.clone();
    let timeout = request.timeout.unwrap_or(60);
    let concurrency = clamp_transfer_concurrency(concurrency);

    ops_core::rt::spawn(async move {
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut join_set: JoinSet<TransferProgressRecord> = JoinSet::new();

        for (hid, host_name, config, jump_configs) in hosts {
            let Ok(permit) = semaphore.clone().acquire_owned().await else {
                break;
            };
            let app_task = app.clone();
            let task_id_task = task_id_clone.clone();
            let direction_task = direction.clone();
            let local_path_task = local_path.clone();
            let remote_path_task = remote_path.clone();
            let explicit_remote = remote_paths.as_ref().and_then(|m| m.get(&hid)).cloned();
            let download_host_dir = unique_host_dirs
                .get(&hid)
                .cloned()
                .unwrap_or_else(|| sanitize_host_dir_segment(&host_name, &hid));

            join_set.spawn(async move {
                let _permit = permit;
                let io_timeout = Duration::from_secs(timeout.max(10));
                let op_result: Result<ssh::TransferResult, String> = async {
                    let pooled = open_sftp_for_host(
                        &app_task.registry,
                        &hid,
                        &config,
                        &jump_configs,
                        timeout,
                    )
                    .await?;
                    let sftp = pooled.sftp;
                    let _lease_guard = pooled.lease;

                    let resolved_remote = match explicit_remote {
                        Some(p) => p,
                        None => resolve_remote_path_template(
                            &sftp,
                            &remote_path_task,
                            &host_name,
                            io_timeout,
                        )
                        .await
                        .map_err(|e| format!("路径解析失败: {}", e))?,
                    };

                    if direction_task == "upload" {
                        upload_file_streaming(
                            &sftp,
                            &config.host,
                            &local_path_task,
                            &resolved_remote,
                            io_timeout,
                        )
                        .await
                    } else {
                        let local_dir = PathBuf::from(&local_path_task).join(download_host_dir);
                        download_file_streaming(
                            &sftp,
                            &config.host,
                            &resolved_remote,
                            &local_dir,
                            io_timeout,
                        )
                        .await
                    }
                }
                .await;

                let (success, file_size, duration, error) = match op_result {
                    Ok(r) => (r.success, r.file_size as i64, r.duration_ms as i64, None),
                    Err(e) => (false, 0, 0, Some(e)),
                };

                let record = TransferProgressRecord {
                    host_id: hid,
                    host_name,
                    success,
                    file_size,
                    duration,
                    error,
                };
                app_task.emit(&format!("transfer:{}:progress", task_id_task), &record);
                record
            });
        }

        let mut records: Vec<TransferProgressRecord> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(record) = res {
                records.push(record);
            }
        }

        app.emit(
            &format!("transfer:{}:done", task_id_clone),
            serde_json::json!({
                "direction": direction,
                "results": records,
            }),
        );
    });

    Ok(task_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_host_dir_segment_blocks_traversal_and_separators() {
        assert_eq!(sanitize_host_dir_segment("web-01", "id1"), "web-01");
        let escaped = sanitize_host_dir_segment("../../etc/passwd", "id1");
        assert!(!escaped.contains(".."));
        assert!(!escaped.contains('/'));
        assert!(!escaped.contains('\\'));
        assert_eq!(
            sanitize_host_dir_segment("...", "host-fallback"),
            "host-fallback"
        );
        assert_eq!(sanitize_host_dir_segment("", ""), "host");
    }

    #[test]
    fn clamp_transfer_concurrency_defaults_and_bounds() {
        assert_eq!(
            clamp_transfer_concurrency(None),
            DEFAULT_TRANSFER_CONCURRENCY
        );
        assert_eq!(clamp_transfer_concurrency(Some(0)), 1);
        assert!(
            clamp_transfer_concurrency(Some(10_000))
                <= ops_core::security::MAX_EXECUTION_CONCURRENCY as usize
        );
    }

    #[test]
    fn resolve_upload_target_path_handles_dir_and_file_targets() {
        assert_eq!(
            resolve_upload_target_path("/tmp/app.tar.gz", "/opt/releases/").unwrap(),
            "/opt/releases/app.tar.gz"
        );
        assert_eq!(
            resolve_upload_target_path("/tmp/app.tar.gz", "/opt/releases/custom.tgz").unwrap(),
            "/opt/releases/custom.tgz"
        );
    }

    #[test]
    fn sanitize_remote_host_segment_blocks_traversal_and_keeps_normal_names() {
        assert_eq!(sanitize_remote_host_segment("web-01.prod"), "web-01.prod");
        let sanitized = sanitize_remote_host_segment("../../etc\n/passwd");
        assert!(!sanitized.contains(".."));
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert!(!sanitized.chars().any(|c| c.is_control()));
        assert_eq!(sanitize_remote_host_segment("..."), "host");
    }

    #[test]
    fn build_unique_host_dirs_disambiguates_only_colliding_names() {
        let cfg = crate::ssh::SshConfig {
            host: "127.0.0.1".into(),
            port: 22,
            username: "root".into(),
            auth_type: "password".into(),
            password: None,
            private_key: None,
            proxy: None,
        };
        let hosts = vec![
            ("id-alpha-1111".into(), "web-1".into(), cfg.clone(), vec![]),
            ("id-beta-2222".into(), "web/2".into(), cfg.clone(), vec![]),
            ("id-gamma-3333".into(), "web_2".into(), cfg, vec![]),
        ];
        let dirs = build_unique_host_dirs(&hosts);
        assert_eq!(dirs.get("id-alpha-1111").map(String::as_str), Some("web-1"));
        let b = dirs.get("id-beta-2222").unwrap();
        let c = dirs.get("id-gamma-3333").unwrap();
        assert_ne!(b, c);
        assert!(b.starts_with("web_2-"));
        assert!(c.starts_with("web_2-"));
    }

    #[test]
    fn temp_part_guard_removes_uncommitted_file_on_drop() {
        let dir = std::env::temp_dir().join(format!("ops-ssh-part-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("artifact.bin");
        let part = crate::sftp::part_path_for(&target);
        std::fs::write(&part, b"partial").unwrap();
        {
            let _guard = crate::sftp::TempPartGuard::new(part.clone());
        }
        assert!(!part.exists());

        let part_kept = crate::sftp::part_path_for(&target);
        std::fs::write(&part_kept, b"complete").unwrap();
        {
            let mut guard = crate::sftp::TempPartGuard::new(part_kept.clone());
            guard.commit();
        }
        assert!(part_kept.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
