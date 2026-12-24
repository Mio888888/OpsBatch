use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use dashmap::DashMap;

use crate::sftp::FileEntry;
use ops_core::security::reject_suspicious_local_path;

pub struct LocalFsManager {
    roots: DashMap<String, PathBuf>,
}

impl Default for LocalFsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalFsManager {
    pub fn new() -> Self {
        Self {
            roots: DashMap::new(),
        }
    }

    pub fn authorize_root(&self, path: impl Into<PathBuf>) -> Result<String, String> {
        let path = path.into();
        let canonical = canonicalize_existing_or_parent(&path)?;
        let token = uuid::Uuid::new_v4().to_string();
        self.roots.insert(token.clone(), canonical);
        Ok(token)
    }

    pub fn is_authorized(&self, path: &str) -> Result<bool, String> {
        reject_suspicious_local_path(path)?;
        let candidate = canonicalize_existing_or_parent(Path::new(path))?;
        Ok(self
            .roots
            .iter()
            .any(|root| candidate.starts_with(root.value())))
    }

    pub fn ensure_authorized(&self, path: &str) -> Result<(), String> {
        reject_suspicious_local_path(path)?;
        let candidate = canonicalize_existing_or_parent(Path::new(path))?;
        if self
            .roots
            .iter()
            .any(|root| candidate.starts_with(root.value()))
        {
            return Ok(());
        }
        Err("local path is outside authorized roots".to_string())
    }
}
/// The UI shows the folder picker (GPUI `prompt_for_paths`) and hands the chosen folder here.
pub fn local_authorize_directory(manager: &LocalFsManager, path: &Path) -> Result<String, String> {
    let canonical = canonicalize_existing_or_parent(path)?;
    manager.authorize_root(&canonical)?;
    Ok(canonical.to_string_lossy().to_string())
}

const MAX_SYMLINK_DEPTH: usize = 40;

/// 校验本地传输路径基础安全性：结合 `reject_suspicious_local_path` 与
/// `canonicalize_existing_or_parent` 防御控制字符、悬空软链环路及路径穿越逃逸。
pub(crate) fn validate_local_path_safety(path: &str) -> Result<PathBuf, String> {
    reject_suspicious_local_path(path)?;
    let raw = Path::new(path);
    if raw.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("path traversal is not allowed".to_string());
    }
    canonicalize_existing_or_parent(raw)
}

/// 逐段解析本地路径（使用 `symlink_metadata` 识别真实/悬空符号链接、限制最多 40 跳防环路，
/// 并递归展开目标链接后重构标准路径），彻底防止悬空符号链接逃逸授权根目录。
pub(crate) fn canonicalize_existing_or_parent(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("current_dir: {}", e))?
            .join(path)
    };

    let mut queue: std::collections::VecDeque<std::ffi::OsString> = abs
        .components()
        .filter_map(|c| match c {
            Component::Prefix(p) => Some(p.as_os_str().to_os_string()),
            Component::RootDir => Some(std::ffi::OsString::from(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => None,
            Component::ParentDir => Some(std::ffi::OsString::from("..")),
            Component::Normal(s) => Some(s.to_os_string()),
        })
        .collect();

    let mut resolved = PathBuf::new();
    let mut missing_mode = false;
    let mut symlink_hops = 0usize;

    while let Some(part) = queue.pop_front() {
        if part == std::path::MAIN_SEPARATOR_STR {
            resolved.push(std::path::MAIN_SEPARATOR_STR);
            continue;
        }
        if part == ".." {
            if missing_mode || !resolved.pop() {
                return Err("path traversal is not allowed".to_string());
            }
            continue;
        }
        // 处理 Windows 盘符/UNC 前缀首段
        let candidate = if resolved.as_os_str().is_empty() {
            PathBuf::from(&part)
        } else {
            resolved.join(&part)
        };
        if missing_mode {
            resolved = candidate;
            continue;
        }

        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                symlink_hops += 1;
                if symlink_hops > MAX_SYMLINK_DEPTH {
                    return Err("too many levels of symbolic links".to_string());
                }
                let target =
                    fs::read_link(&candidate).map_err(|e| format!("read_link failed: {}", e))?;
                let mut rebuilt: std::collections::VecDeque<std::ffi::OsString> =
                    std::collections::VecDeque::new();
                if !target.is_absolute() {
                    // 相对符号链接以当前所在父目录为基准
                    for comp in resolved.components() {
                        match comp {
                            Component::Prefix(p) => rebuilt.push_back(p.as_os_str().to_os_string()),
                            Component::RootDir => {
                                rebuilt.push_back(std::ffi::OsString::from(
                                    std::path::MAIN_SEPARATOR_STR,
                                ));
                            }
                            Component::Normal(s) => rebuilt.push_back(s.to_os_string()),
                            _ => {}
                        }
                    }
                }
                for comp in target.components() {
                    match comp {
                        Component::Prefix(p) => rebuilt.push_back(p.as_os_str().to_os_string()),
                        Component::RootDir => {
                            rebuilt
                                .push_back(std::ffi::OsString::from(std::path::MAIN_SEPARATOR_STR));
                        }
                        Component::CurDir => {}
                        Component::ParentDir => rebuilt.push_back(std::ffi::OsString::from("..")),
                        Component::Normal(s) => rebuilt.push_back(s.to_os_string()),
                    }
                }
                rebuilt.append(&mut queue);
                queue = rebuilt;
                resolved.clear();
            }
            Ok(_) => {
                resolved = candidate;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 首次进入不存在尾段：对最后一个真实存在祖先规范化以兼容大小写/系统根链接（如 /var -> /private/var）
                if !resolved.as_os_str().is_empty() && fs::symlink_metadata(&resolved).is_ok() {
                    resolved = fs::canonicalize(&resolved)
                        .map_err(|e| format!("canonicalize ancestor: {}", e))?;
                }
                resolved.push(part);
                missing_mode = true;
            }
            Err(e) => {
                return Err(format!("stat path failed: {}", e));
            }
        }
    }

    if !missing_mode && fs::symlink_metadata(&resolved).is_ok() {
        resolved = fs::canonicalize(&resolved).map_err(|e| format!("canonicalize: {}", e))?;
    }
    Ok(resolved)
}
pub async fn local_list_dir(
    manager: &LocalFsManager,
    path: String,
) -> Result<Vec<FileEntry>, String> {
    let dir_path = if path.trim().is_empty() {
        home_dir()
    } else {
        path
    };
    manager.ensure_authorized(&dir_path)?;
    ops_core::rt::run_blocking(move || local_list_dir_blocking(dir_path)).await?
}

fn local_list_dir_blocking(path: String) -> Result<Vec<FileEntry>, String> {
    let dir_path = if path.is_empty() { home_dir() } else { path };
    reject_suspicious_local_path(&dir_path)?;

    let dir = Path::new(&dir_path);
    if !dir.exists() || !dir.is_dir() {
        return Err(format!("directory not found: {}", dir_path));
    }

    let mut entries: Vec<FileEntry> = Vec::new();
    let read_dir = fs::read_dir(dir).map_err(|e| format!("read dir: {}", e))?;

    for entry in read_dir {
        let entry = entry.map_err(|e| format!("dir entry: {}", e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "." {
            continue;
        }

        let file_path = entry.path();
        let symlink_meta = file_path.symlink_metadata().ok();
        let is_symlink = symlink_meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        let metadata = if is_symlink {
            entry.metadata().unwrap_or_else(|_| symlink_meta.unwrap())
        } else {
            entry.metadata().map_err(|e| format!("metadata: {}", e))?
        };

        let modified = metadata.modified().ok().and_then(|t| {
            let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
            chrono::DateTime::from_timestamp(secs, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        });

        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            Some(metadata.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let permissions: Option<u32> = None;

        entries.push(FileEntry {
            name,
            path: file_path.to_string_lossy().to_string(),
            is_dir: metadata.is_dir(),
            is_symlink,
            size: if metadata.is_dir() { 0 } else { metadata.len() },
            modified,
            permissions,
        });
    }

    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));

    Ok(entries)
}

/// 读取已授权本地文件原始字节（带大小上限，防止 TOCTOU OOM）。
pub async fn local_read_file_bytes(
    manager: &LocalFsManager,
    path: String,
    max_size: Option<u64>,
) -> Result<Vec<u8>, String> {
    manager.ensure_authorized(&path)?;
    let limit = max_size.unwrap_or(10 * 1024 * 1024);
    ops_core::rt::run_blocking(move || {
        let file_path = Path::new(&path);
        let file = fs::File::open(file_path).map_err(|e| format!("open failed: {}", e))?;
        let mut buf = Vec::new();
        // Read at most limit + 1 bytes to prevent stat-then-read TOCTOU OOM.
        file.take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| format!("read failed: {}", e))?;
        if buf.len() as u64 > limit {
            return Err(format!(
                "文件过大 (> {} bytes)，预览限制 {} bytes",
                limit, limit
            ));
        }
        Ok(buf)
    })
    .await?
}

pub async fn local_read_file(
    manager: &LocalFsManager,
    path: String,
    max_size: Option<u64>,
) -> Result<String, String> {
    let buf = local_read_file_bytes(manager, path, max_size).await?;
    Ok(BASE64.encode(&buf))
}
pub fn local_mkdir(manager: &LocalFsManager, path: String) -> Result<(), String> {
    manager.ensure_authorized(&path)?;
    fs::create_dir_all(&path).map_err(|e| format!("mkdir failed: {}", e))
}
pub fn local_rename(
    manager: &LocalFsManager,
    old_path: String,
    new_path: String,
) -> Result<(), String> {
    manager.ensure_authorized(&old_path)?;
    manager.ensure_authorized(&new_path)?;
    fs::rename(&old_path, &new_path).map_err(|e| format!("rename failed: {}", e))
}
pub fn local_remove(manager: &LocalFsManager, path: String) -> Result<(), String> {
    manager.ensure_authorized(&path)?;
    let p = Path::new(&path);
    if p.is_dir() {
        fs::remove_dir(p).map_err(|e| format!("rmdir failed: {}", e))
    } else {
        fs::remove_file(p).map_err(|e| format!("remove failed: {}", e))
    }
}

fn home_dir() -> String {
    ops_core::paths::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_nonexistent_paths_are_authorized_without_allowing_traversal() {
        let root = std::env::temp_dir().join(format!("opsbatch-lfs-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let mgr = LocalFsManager::new();
        mgr.authorize_root(&root).unwrap();

        let nested = root.join("a").join("b").join("c.txt");
        assert!(mgr.ensure_authorized(&nested.to_string_lossy()).is_ok());

        let escaped = format!("{}/../outside-new.txt", root.display());
        assert!(mgr.ensure_authorized(&escaped).is_err());

        #[cfg(unix)]
        {
            let outside_missing =
                std::env::temp_dir().join(format!("opsbatch-lfs-outside-{}", uuid::Uuid::new_v4()));
            let dangling = root.join("escape");
            std::os::unix::fs::symlink(&outside_missing, &dangling).unwrap();
            let sub = dangling.join("sub").join("pwn.txt");
            assert!(
                mgr.ensure_authorized(&sub.to_string_lossy()).is_err(),
                "悬空符号链接不可绕过授权目录边界"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
