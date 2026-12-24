use crate::ctx::Ctx;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use dashmap::DashMap;
use russh_sftp::protocol::FileAttributes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

use crate::ssh;
use ops_core::db::Database;
use ops_core::security::{shell_quote, MAX_SFTP_TREE_NODES};

const SFTP_TRANSFER_CHUNK_SIZE: usize = 128 * 1024;
const SFTP_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_SFTP_TREE_DEPTH: u32 = 16;
const TREE_LIMIT_ERROR: &str = "目录树节点过多，请缩小范围后重试";

/// 校验远端目录项文件名是否安全，拒绝空串、`.`、`..`、路径分隔符、控制字符及包含 `..` 的名称。
pub(crate) fn is_safe_remote_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.chars().any(|c| c == '\0' || c.is_control())
}

fn remove_entry_if_same(manager: &SftpManager, host_id: &str, entry: &Arc<SftpSessionEntry>) {
    manager
        .sessions
        .remove_if(host_id, |_, current| Arc::ptr_eq(current, entry));
}

async fn with_sftp_timeout<T, Fut>(
    manager: &SftpManager,
    host_id: &str,
    entry: &Arc<SftpSessionEntry>,
    op_name: &str,
    fut: Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, String>>,
{
    entry.lease.touch();
    match tokio::time::timeout(SFTP_OP_TIMEOUT, fut).await {
        Ok(res) => {
            entry.lease.touch();
            res
        }
        Err(_) => {
            // 超时后立即移除损坏会话，防止单次远端挂死锁死整机 SFTP
            remove_entry_if_same(manager, host_id, entry);
            Err(format!("{} timed out (30s)", op_name))
        }
    }
}

struct SftpSessionEntry {
    sftp: AsyncMutex<russh_sftp::client::SftpSession>,
    lease: ssh::SharedSshChannelLease,
}

pub struct SftpManager {
    sessions: DashMap<String, Arc<SftpSessionEntry>>,
}

impl Default for SftpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SftpManager {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }
}

fn get_session_entry(
    manager: &SftpManager,
    host_id: &str,
) -> Result<Arc<SftpSessionEntry>, String> {
    manager
        .sessions
        .get(host_id)
        .map(|entry| Arc::clone(entry.value()))
        .ok_or_else(|| "sftp session not found".to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<String>,
    pub permissions: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SftpCapabilities {
    pub can_write: bool,
    pub home_dir: String,
}

async fn ensure_sftp_session_async(
    app: &Arc<Ctx>,
    host_id: &str,
) -> Result<Arc<SftpSessionEntry>, String> {
    if let Some(entry) = app
        .sftp
        .sessions
        .get(host_id)
        .map(|e| Arc::clone(e.value()))
    {
        if !entry.lease.is_closed() {
            return Ok(entry);
        }
        eprintln!(
            "[SFTP] Session for {} exists but connection is closed, removing stale session",
            host_id
        );
        let _ = app.sftp.sessions.remove(host_id);
    }

    let db_clone = app.core.db.clone();
    let pool_clone = app.registry.clone();
    let hid = host_id.to_string();
    let batch = ops_core::rt::run_blocking(move || {
        crate::hosts::load_hosts_batch(&db_clone, &pool_clone, std::slice::from_ref(&hid))
    })
    .await??;
    let (config, jump_configs) = batch
        .into_iter()
        .find(|(id, _, _, _)| id == host_id)
        .map(|(_, _, cfg, jumps)| (cfg, jumps))
        .ok_or_else(|| format!("host not found: {}", host_id))?;

    let ssh::PooledSftpSession { sftp, lease } = if jump_configs.is_empty() {
        app.registry
            .open_sftp_session_async(host_id, &config, 10)
            .await?
    } else {
        app.registry
            .open_sftp_session_via_jump_async(host_id, &config, &jump_configs, 10)
            .await?
    };

    let entry = Arc::new(SftpSessionEntry {
        sftp: AsyncMutex::new(sftp),
        lease,
    });
    app.sftp
        .sessions
        .insert(host_id.to_string(), Arc::clone(&entry));
    Ok(entry)
}

fn ensure_sftp_session_blocking(
    db: &Database,
    manager: &SftpManager,
    pool: &ssh::SshConnectionRegistry,
    host_id: &str,
) -> Result<Arc<SftpSessionEntry>, String> {
    if let Some(entry) = manager.sessions.get(host_id).map(|e| Arc::clone(e.value())) {
        if !entry.lease.is_closed() {
            return Ok(entry);
        }
        let _ = manager.sessions.remove(host_id);
    }

    let batch = crate::hosts::load_hosts_batch(db, pool, &[host_id.to_string()])?;
    let (config, jump_configs) = batch
        .into_iter()
        .find(|(id, _, _, _)| id == host_id)
        .map(|(_, _, cfg, jumps)| (cfg, jumps))
        .ok_or_else(|| format!("host not found: {}", host_id))?;
    let ssh::PooledSftpSession { sftp, lease } = if jump_configs.is_empty() {
        pool.open_sftp_session(host_id, &config, 10)?
    } else {
        pool.open_sftp_session_via_jump(host_id, &config, &jump_configs, 10)?
    };
    let entry = Arc::new(SftpSessionEntry {
        sftp: AsyncMutex::new(sftp),
        lease,
    });
    manager
        .sessions
        .insert(host_id.to_string(), Arc::clone(&entry));
    Ok(entry)
}

pub async fn sftp_open(app: Arc<Ctx>, host_id: String) -> Result<SftpCapabilities, String> {
    ops_core::rt::run(async move {
        let entry = ensure_sftp_session_async(&app, &host_id).await?;
        let home = with_sftp_timeout(&app.sftp, &host_id, &entry, "sftp_open", async {
            let sftp = entry.sftp.lock().await;
            Ok(sftp
                .canonicalize(".")
                .await
                .unwrap_or_else(|_| "/".to_string()))
        })
        .await?;
        Ok(SftpCapabilities {
            can_write: true,
            home_dir: home,
        })
    })
    .await?
}

pub fn sftp_close(manager: &SftpManager, host_id: String) -> Result<(), String> {
    manager.sessions.remove(&host_id);
    Ok(())
}

pub async fn sftp_warmup(app: Arc<Ctx>, host_id: String) -> Result<(), String> {
    ops_core::rt::run(async move {
        let _ = ensure_sftp_session_async(&app, &host_id).await?;
        Ok(())
    })
    .await?
}

fn format_file_attributes(name: String, path: String, m: &FileAttributes) -> FileEntry {
    let is_dir = m.is_dir();
    let is_symlink = m.is_symlink();
    let size = m.len();
    let modified = m.modified().ok().and_then(|t| {
        let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
        chrono::DateTime::from_timestamp(secs, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
    });
    let permissions = {
        let p = m.permissions();
        let mut mode: u32 = 0;
        if p.owner_read {
            mode |= 0o400;
        }
        if p.owner_write {
            mode |= 0o200;
        }
        if p.owner_exec {
            mode |= 0o100;
        }
        if p.group_read {
            mode |= 0o040;
        }
        if p.group_write {
            mode |= 0o020;
        }
        if p.group_exec {
            mode |= 0o010;
        }
        if p.other_read {
            mode |= 0o004;
        }
        if p.other_write {
            mode |= 0o002;
        }
        if p.other_exec {
            mode |= 0o001;
        }
        Some(mode)
    };

    FileEntry {
        name,
        path: if path.is_empty() {
            "/".to_string()
        } else {
            path
        },
        is_dir,
        is_symlink,
        size,
        modified,
        permissions,
    }
}

pub async fn sftp_list_dir(
    app: Arc<Ctx>,
    host_id: String,
    path: String,
) -> Result<Vec<FileEntry>, String> {
    ops_core::rt::run(async move {
        let entry = get_session_entry(&app.sftp, &host_id)?;
        with_sftp_timeout(&app.sftp, &host_id, &entry, "read_dir", async {
            let sftp = entry.sftp.lock().await;
            let read_dir = sftp
                .read_dir(&path)
                .await
                .map_err(|e| format!("read_dir failed: {}", e))?;

            let mut result: Vec<FileEntry> = read_dir
                .filter_map(|item| {
                    let name = item.file_name();
                    if !is_safe_remote_entry_name(&name) {
                        return None;
                    }
                    let path = item.path();
                    Some(format_file_attributes(name, path, &item.metadata()))
                })
                .collect();

            result.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));

            Ok(result)
        })
        .await
    })
    .await?
}

pub fn sftp_stat(
    manager: &SftpManager,
    host_id: String,
    path: String,
) -> Result<FileEntry, String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "stat",
        async {
            let sftp = entry.sftp.lock().await;
            let metadata = sftp
                .metadata(&path)
                .await
                .map_err(|e| format!("stat failed: {}", e))?;
            let name = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            Ok(format_file_attributes(name, path, &metadata))
        },
    ))
}

/// 读取远端文件原始字节（供同进程内部预览复用，避免先转 Base64 再解码的 3× 峰值内存）。
pub async fn sftp_read_file_bytes(
    app: Arc<Ctx>,
    host_id: String,
    path: String,
    max_size: Option<u64>,
) -> Result<Vec<u8>, String> {
    ops_core::rt::run(async move {
        let entry = ensure_sftp_session_async(&app, &host_id).await?;
        with_sftp_timeout(&app.sftp, &host_id, &entry, "read", async {
            let sftp = entry.sftp.lock().await;

            let limit = max_size.unwrap_or(10 * 1024 * 1024);
            let metadata = sftp
                .metadata(&path)
                .await
                .map_err(|e| format!("stat failed: {}", e))?;
            if metadata.is_dir() {
                return Err("无法将远端目录作为常规文件读取".to_string());
            }
            let file_size = metadata.len();
            if file_size > limit {
                return Err(format!(
                    "文件过大 ({} bytes)，预览限制 {} bytes",
                    file_size, limit
                ));
            }

            // Bounded read prevents TOCTOU memory exhaustion if the remote file grows after stat.
            let file = sftp
                .open(&path)
                .await
                .map_err(|e| format!("read failed: {}", e))?;
            let mut bytes = Vec::with_capacity((file_size.min(limit) as usize).min(1024 * 1024));
            let mut bounded = file.take(limit.saturating_add(1));
            bounded
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| format!("read failed: {}", e))?;
            if (bytes.len() as u64) > limit {
                return Err(format!(
                    "文件过大 (>{} bytes)，预览限制 {} bytes",
                    limit, limit
                ));
            }
            Ok(bytes)
        })
        .await
    })
    .await?
}

pub async fn sftp_read_file(
    app: Arc<Ctx>,
    host_id: String,
    path: String,
    max_size: Option<u64>,
) -> Result<String, String> {
    let bytes = sftp_read_file_bytes(app, host_id, path, max_size).await?;
    Ok(BASE64.encode(&bytes))
}

pub fn sftp_mkdir(
    db: &Database,
    manager: &SftpManager,
    pool: &ssh::SshConnectionRegistry,
    host_id: String,
    path: String,
) -> Result<(), String> {
    let mkdir_result = attempt_sftp_mkdir(db, manager, pool, &host_id, &path);
    if mkdir_result.is_ok() {
        return Ok(());
    }

    let first_error = mkdir_result.unwrap_err();
    let _ = manager.sessions.remove(&host_id);
    let retry_result = attempt_sftp_mkdir(db, manager, pool, &host_id, &path);
    retry_result.map_err(|e| format!("{} (重试后仍失败: {})", first_error, e))
}

fn attempt_sftp_mkdir(
    db: &Database,
    manager: &SftpManager,
    pool: &ssh::SshConnectionRegistry,
    host_id: &str,
    path: &str,
) -> Result<(), String> {
    let entry = ensure_sftp_session_blocking(db, manager, pool, host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        host_id,
        &entry,
        "mkdir",
        async {
            let sftp = entry.sftp.lock().await;
            sftp.create_dir(path)
                .await
                .map_err(|e| format!("mkdir failed: {}", e))
        },
    ))
}

pub fn sftp_rename(
    manager: &SftpManager,
    host_id: String,
    old_path: String,
    new_path: String,
) -> Result<(), String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "rename",
        async {
            let sftp = entry.sftp.lock().await;
            sftp.rename(&old_path, &new_path)
                .await
                .map_err(|e| format!("rename failed: {}", e))
        },
    ))
}

/// Sets the permission bits (`0o644` style) of a remote file or directory.
pub fn sftp_chmod(
    manager: &SftpManager,
    host_id: String,
    path: String,
    mode: u32,
) -> Result<(), String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "chmod",
        async {
            let sftp = entry.sftp.lock().await;
            let attrs = FileAttributes {
                permissions: Some(mode & 0o7777),
                ..Default::default()
            };
            sftp.set_metadata(&path, attrs)
                .await
                .map_err(|e| format!("chmod failed: {}", e))
        },
    ))
}

pub fn sftp_remove(manager: &SftpManager, host_id: String, path: String) -> Result<(), String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "remove",
        async {
            let sftp = entry.sftp.lock().await;
            sftp.remove_file(&path)
                .await
                .map_err(|e| format!("remove failed: {}", e))
        },
    ))
}

pub fn sftp_rmdir(manager: &SftpManager, host_id: String, path: String) -> Result<(), String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "rmdir",
        async {
            let sftp = entry.sftp.lock().await;
            sftp.remove_dir(&path)
                .await
                .map_err(|e| format!("rmdir failed: {}", e))
        },
    ))
}

const SFTP_TRANSFER_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// 生成与目标路径同目录的唯一 `.part` 临时文件路径，用于原子下载写入。
pub(crate) fn part_path_for(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("download");
    let part_name = format!(".{}.{}.part", file_name, uuid::Uuid::new_v4());
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(part_name),
        _ => PathBuf::from(part_name),
    }
}

/// 下载临时 `.part` 文件的 RAII 清理守卫：在未调用 `commit()` 前若提前返回、报错或 Future 被取消，
/// 析构时自动删除尚未完成提交的 `.part` 残余文件。
pub(crate) struct TempPartGuard {
    path: Option<PathBuf>,
}

impl TempPartGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn commit(&mut self) {
        self.path = None;
    }
}

impl Drop for TempPartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub async fn sftp_upload(
    app: Arc<Ctx>,
    host_id: String,
    local_path: String,
    remote_path: String,
    transfer_id: String,
) -> Result<(), String> {
    crate::local_fs::validate_local_path_safety(&local_path)?;
    ops_core::rt::run(async move {
        let local = PathBuf::from(&local_path);
        let metadata = tokio::fs::metadata(&local)
            .await
            .map_err(|_| format!("local file not found: {}", local_path))?;
        let file_size = metadata.len();

        let entry = get_session_entry(&app.sftp, &host_id)?;
        entry.lease.touch();
        // 在共享传输上开启独立 SFTP 通道，避免大文件上传长持会话锁阻塞目录浏览
        let sftp = entry.lease.open_sftp_session().await?;

        app.emit(
            &format!("sftp-transfer:{}:start", transfer_id),
            serde_json::json!({ "fileSize": file_size }),
        );

        let start = Instant::now();
        let result: Result<(), String> = async {
            let mut local_file = tokio::fs::File::open(&local)
                .await
                .map_err(|e| format!("open local: {}", e))?;
            let mut file =
                tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, sftp.create(&remote_path))
                    .await
                    .map_err(|_| "create remote file timed out".to_string())?
                    .map_err(|e| format!("{}", e))?;
            let mut buffer = vec![0u8; SFTP_TRANSFER_CHUNK_SIZE];

            loop {
                let read_bytes = local_file
                    .read(&mut buffer)
                    .await
                    .map_err(|e| format!("read local: {}", e))?;
                if read_bytes == 0 {
                    break;
                }
                entry.lease.touch();
                tokio::time::timeout(
                    SFTP_TRANSFER_IO_TIMEOUT,
                    file.write_all(&buffer[..read_bytes]),
                )
                .await
                .map_err(|_| "write remote chunk timed out".to_string())?
                .map_err(|e| format!("{}", e))?;
            }

            tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, file.flush())
                .await
                .map_err(|_| "flush remote file timed out".to_string())?
                .map_err(|e| format!("{}", e))?;
            tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, file.shutdown())
                .await
                .map_err(|_| "close remote file timed out".to_string())?
                .map_err(|e| format!("{}", e))?;
            entry.lease.touch();
            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                app.emit(
                    &format!("sftp-transfer:{}:done", transfer_id),
                    serde_json::json!({
                        "success": true,
                        "fileSize": file_size,
                        "durationMs": start.elapsed().as_millis() as u64,
                    }),
                );
                Ok(())
            }
            Err(e) => {
                app.emit(
                    &format!("sftp-transfer:{}:done", transfer_id),
                    serde_json::json!({ "success": false, "error": e }),
                );
                Err(format!("upload failed: {}", e))
            }
        }
    })
    .await?
}

pub async fn sftp_download(
    app: Arc<Ctx>,
    host_id: String,
    remote_path: String,
    local_path: String,
    transfer_id: String,
) -> Result<(), String> {
    crate::local_fs::validate_local_path_safety(&local_path)?;
    ops_core::rt::run(async move {
        let entry = get_session_entry(&app.sftp, &host_id)?;
        entry.lease.touch();
        // 开启独立 SFTP 通道避免下载期间阻塞同一主机的目录操作
        let sftp = entry.lease.open_sftp_session().await?;

        let metadata = tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, sftp.metadata(&remote_path))
            .await
            .map_err(|_| "stat timed out".to_string())?
            .map_err(|e| format!("stat failed: {}", e))?;
        if metadata.is_dir() {
            return Err("无法将远端目录作为常规文件下载".to_string());
        }
        let file_size = metadata.len();

        let local_target = PathBuf::from(&local_path);
        if let Some(parent) = local_target.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("create local parent: {}", e))?;
            }
        }

        app.emit(
            &format!("sftp-transfer:{}:start", transfer_id),
            serde_json::json!({ "fileSize": file_size }),
        );

        let start = Instant::now();
        let part_path = part_path_for(&local_target);
        let mut part_guard = TempPartGuard::new(part_path.clone());
        let result: Result<(), String> = async {
            let mut remote_file =
                tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, sftp.open(&remote_path))
                    .await
                    .map_err(|_| "open remote file timed out".to_string())?
                    .map_err(|e| format!("{}", e))?;
            let mut local_file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part_path)
                .await
                .map_err(|e| format!("create local temp: {}", e))?;
            let mut buffer = vec![0u8; SFTP_TRANSFER_CHUNK_SIZE];

            loop {
                let read_bytes =
                    tokio::time::timeout(SFTP_TRANSFER_IO_TIMEOUT, remote_file.read(&mut buffer))
                        .await
                        .map_err(|_| "read remote chunk timed out".to_string())?
                        .map_err(|e| format!("{}", e))?;
                if read_bytes == 0 {
                    break;
                }
                entry.lease.touch();
                local_file
                    .write_all(&buffer[..read_bytes])
                    .await
                    .map_err(|e| format!("write local: {}", e))?;
            }

            local_file
                .flush()
                .await
                .map_err(|e| format!("flush local: {}", e))?;
            local_file
                .sync_all()
                .await
                .map_err(|e| format!("sync local: {}", e))?;
            drop(local_file);
            tokio::fs::rename(&part_path, &local_target)
                .await
                .map_err(|e| format!("rename local target: {}", e))?;
            part_guard.commit();
            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                app.emit(
                    &format!("sftp-transfer:{}:done", transfer_id),
                    serde_json::json!({
                        "success": true,
                        "fileSize": file_size,
                        "durationMs": start.elapsed().as_millis() as u64,
                    }),
                );
                Ok(())
            }
            Err(e) => {
                app.emit(
                    &format!("sftp-transfer:{}:done", transfer_id),
                    serde_json::json!({ "success": false, "error": e }),
                );
                Err(format!("download failed: {}", e))
            }
        }
    })
    .await?
}

pub fn sftp_home_dir(manager: &SftpManager, host_id: String) -> Result<String, String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "home dir",
        async {
            let sftp = entry.sftp.lock().await;
            sftp.canonicalize(".")
                .await
                .map_err(|e| format!("home dir failed: {}", e))
        },
    ))
}

pub fn sftp_exists(manager: &SftpManager, host_id: String, path: String) -> Result<bool, String> {
    let entry = get_session_entry(manager, &host_id)?;
    entry.lease.block_on(with_sftp_timeout(
        manager,
        &host_id,
        &entry,
        "exists",
        async {
            let sftp = entry.sftp.lock().await;
            // `try_exists` already maps SFTP NoSuchFile to Ok(false) and propagates transport errors.
            sftp.try_exists(&path)
                .await
                .map_err(|e| format!("exists failed: {}", e))
        },
    ))
}

/// 安全包装远端 CLI 路径：对相对路径中可能触发选项注入（`-` 开头）或 GNU `tar` 远程主机解析（含 `:`）的路径添加 `./` 前缀。
fn safe_remote_cli_path(path: &str) -> String {
    if !path.starts_with('/')
        && !path.starts_with("./")
        && (path.starts_with('-') || path.contains(':'))
    {
        format!("./{}", path)
    } else {
        path.to_string()
    }
}

pub fn sftp_extract_archive(
    db: &Database,
    pool: &crate::ssh::SshConnectionRegistry,
    host_id: String,
    archive_path: String,
    target_dir: String,
) -> Result<String, String> {
    let ext = Path::new(&archive_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let archive_basename = Path::new(&archive_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("extracted");

    let base = if ext == "gz" || ext == "bz2" || ext == "xz" {
        Path::new(archive_basename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(archive_basename)
            .to_string()
    } else {
        archive_basename.to_string()
    };

    let target = if target_dir.is_empty() {
        let parent = Path::new(&archive_path)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|p| !p.is_empty())
            .unwrap_or(".");
        format!("{}/{}", parent, base)
    } else {
        target_dir
    };

    let safe_target = safe_remote_cli_path(&target);
    let safe_archive = safe_remote_cli_path(&archive_path);
    let quoted_target = shell_quote(&safe_target)?;
    let quoted_archive = shell_quote(&safe_archive)?;
    let command = match ext.as_str() {
        "gz" | "tgz" => format!(
            "mkdir -p -- {} && tar -xzf {} -C {}",
            quoted_target, quoted_archive, quoted_target
        ),
        "bz2" | "tbz2" => format!(
            "mkdir -p -- {} && tar -xjf {} -C {}",
            quoted_target, quoted_archive, quoted_target
        ),
        "xz" | "txz" => format!(
            "mkdir -p -- {} && tar -xJf {} -C {}",
            quoted_target, quoted_archive, quoted_target
        ),
        "tar" => format!(
            "mkdir -p -- {} && tar -xf {} -C {}",
            quoted_target, quoted_archive, quoted_target
        ),
        "zip" => format!(
            "mkdir -p -- {} && unzip -o -d {} -- {}",
            quoted_target, quoted_target, quoted_archive
        ),
        "7z" => format!(
            "mkdir -p -- {} && 7z x -y -o{} -- {}",
            quoted_target, quoted_target, quoted_archive
        ),
        _ => return Err(format!("不支持的压缩格式: .{}", ext)),
    };

    let batch = crate::hosts::load_hosts_batch(db, pool, std::slice::from_ref(&host_id))?;
    let (config, jump_configs) = batch
        .into_iter()
        .find(|(id, _, _, _)| id == &host_id)
        .map(|(_, _, cfg, jumps)| (cfg, jumps))
        .ok_or_else(|| format!("host not found: {}", host_id))?;
    let output = if jump_configs.is_empty() {
        pool.execute(&host_id, &config, &command, 60)?
    } else {
        pool.execute_with_jump(&host_id, &config, &jump_configs, &command, 60)?
    };
    Ok(output)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeNode {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub children: Vec<TreeNode>,
}

pub async fn sftp_read_file_tree(
    app: Arc<Ctx>,
    host_id: String,
    path: String,
    max_depth: Option<u32>,
) -> Result<TreeNode, String> {
    ops_core::rt::run(async move {
        // 限制最大递归深度，防止异步递归栈溢出
        let depth = max_depth.unwrap_or(3).min(MAX_SFTP_TREE_DEPTH);
        let entry = get_session_entry(&app.sftp, &host_id)?;
        with_sftp_timeout(&app.sftp, &host_id, &entry, "read_file_tree", async {
            let sftp = entry.sftp.lock().await;
            let name = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let mut visited = 0usize;
            read_tree_node(&sftp, &path, &name, depth, 0, None, &mut visited).await
        })
        .await
    })
    .await?
}

fn read_tree_node<'a>(
    sftp: &'a russh_sftp::client::SftpSession,
    path: &'a str,
    name: &'a str,
    max_depth: u32,
    current_depth: u32,
    known_is_dir: Option<bool>,
    visited: &'a mut usize,
) -> Pin<Box<dyn Future<Output = Result<TreeNode, String>> + Send + 'a>> {
    Box::pin(async move {
        *visited += 1;
        if *visited > MAX_SFTP_TREE_NODES {
            return Err(TREE_LIMIT_ERROR.to_string());
        }
        // 子节点直接复用父级 `read_dir` 返回的目录项类型（排除软链循环），仅根节点执行一次 lstat RTT。
        let is_dir = match known_is_dir {
            Some(is_dir) => is_dir,
            None => {
                let metadata = sftp
                    .symlink_metadata(path)
                    .await
                    .map_err(|e| format!("stat {} failed: {}", path, e))?;
                metadata.is_dir() && !metadata.is_symlink()
            }
        };

        if !is_dir || current_depth >= max_depth {
            return Ok(TreeNode {
                name: name.to_string(),
                path: path.to_string(),
                is_dir,
                children: vec![],
            });
        }

        struct TreeChild {
            name: String,
            path: String,
            is_dir: bool,
            is_symlink: bool,
        }

        // 文件树仅需名称、路径及目录/软链标记，跳过无用的权限位与日期字符串格式化。
        let mut entries: Vec<TreeChild> = sftp
            .read_dir(path)
            .await
            .map_err(|e| format!("read_dir {} failed: {}", path, e))?
            .filter_map(|item| {
                let item_name = item.file_name();
                if !is_safe_remote_entry_name(&item_name) {
                    return None;
                }
                let meta = item.metadata();
                let raw_path = item.path();
                Some(TreeChild {
                    name: item_name,
                    path: if raw_path.is_empty() {
                        "/".to_string()
                    } else {
                        raw_path
                    },
                    is_dir: meta.is_dir(),
                    is_symlink: meta.is_symlink(),
                })
            })
            .collect();

        entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));

        let mut child_nodes = Vec::with_capacity(entries.len());
        for child in &entries {
            let child_is_dir = child.is_dir && !child.is_symlink;
            match read_tree_node(
                sftp,
                &child.path,
                &child.name,
                max_depth,
                current_depth + 1,
                Some(child_is_dir),
                visited,
            )
            .await
            {
                Ok(node) => child_nodes.push(node),
                Err(err) if err == TREE_LIMIT_ERROR => return Err(err),
                Err(_) => {
                    // Skip unreadable child entries (e.g. permission denied) while still propagating node cap.
                }
            }
        }

        Ok(TreeNode {
            name: name.to_string(),
            path: path.to_string(),
            is_dir: true,
            children: child_nodes,
        })
    })
}

pub fn sftp_write_file(
    db: &Database,
    manager: &SftpManager,
    pool: &ssh::SshConnectionRegistry,
    host_id: String,
    path: String,
    content: String,
) -> Result<(), String> {
    let data = content.into_bytes();
    let write_result = attempt_sftp_write(db, manager, pool, &host_id, &path, &data);
    if write_result.is_ok() {
        return Ok(());
    }

    let first_error = write_result.unwrap_err();
    eprintln!("[SFTP] Write failed, reconnecting: {}", first_error);
    let _ = manager.sessions.remove(&host_id);

    let retry_result = attempt_sftp_write(db, manager, pool, &host_id, &path, &data);
    retry_result.map_err(|e| format!("{} (重试后仍失败: {})", first_error, e))
}

fn attempt_sftp_write(
    db: &Database,
    manager: &SftpManager,
    pool: &ssh::SshConnectionRegistry,
    host_id: &str,
    path: &str,
    data: &[u8],
) -> Result<(), String> {
    let entry = ensure_sftp_session_blocking(db, manager, pool, host_id)?;
    entry
        .lease
        .block_on(with_sftp_timeout(
            manager,
            host_id,
            &entry,
            "write",
            async {
                let sftp = entry.sftp.lock().await;
                let mut file = sftp
                    .create(path)
                    .await
                    .map_err(|e| format!("create: {}", e))?;
                file.write_all(data)
                    .await
                    .map_err(|e| format!("write_all: {}", e))?;
                file.flush().await.map_err(|e| format!("flush: {}", e))?;
                file.shutdown().await.map_err(|e| format!("close: {}", e))?;
                Ok::<(), String>(())
            },
        ))
        .map_err(|e| format!("write failed: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_safe_remote_entry_name_filters_traversal_and_control_chars() {
        assert!(is_safe_remote_entry_name("normal.txt"));
        assert!(is_safe_remote_entry_name(".hidden"));
        assert!(is_safe_remote_entry_name("中文文件.log"));
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "foo..bar",
            "bad\0name",
            "bad\nname",
            "bad\rname",
        ] {
            assert!(
                !is_safe_remote_entry_name(bad),
                "expected {bad:?} to be rejected"
            );
        }
    }
}
