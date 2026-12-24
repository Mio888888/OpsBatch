//! RDP 文件传输状态管理
//!
//! 负责上传（本地→远程）和下载（远程→本地）两个方向的文件传输状态跟踪。
//! 上传方向：当本地文件通过拖拽或显式上传被广告到远程后，远程通过
//! FileContentsRequest 拉取文件数据；本模块负责读取本地文件块并构造响应。
//! 下载方向：当用户显式触发下载远程文件后，本模块逐文件、逐块（SIZE→RANGE）拉取
//! 数据并安全写入 per-session 隔离目录。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};

/// 单次 RANGE 请求的默认字节数（1 MiB），兼顾吞吐与内存占用
pub(super) const FILE_TRANSFER_CHUNK_SIZE: u32 = 1_048_576;
/// 允许的最大单 chunk 字节数（4 MiB），防止恶意请求/响应导致 OOM
pub(super) const MAX_FILE_TRANSFER_CHUNK_SIZE: u32 = 4 * 1024 * 1024;
/// 单文件传输大小上限（512 MiB）
pub(super) const MAX_SINGLE_FILE_SIZE: u64 = 512 * 1024 * 1024;
/// 单次批量传输总大小上限（1 GiB）
pub(super) const MAX_TOTAL_TRANSFER_SIZE: u64 = 1024 * 1024 * 1024;
/// 允许的最大文件名长度（字节）
const MAX_FILENAME_BYTES: usize = 255;
/// 单次批量下载允许的最大文件数量，防止恶意多零字节文件列表耗尽 inode
const MAX_BATCH_FILES: usize = 1024;

/// 本地待上传文件元数据
#[derive(Debug, Clone)]
pub(super) struct UploadFile {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub last_write_time: u64,
}

/// 远程→本地下载进度跟踪
#[derive(Debug)]
pub(super) struct DownloadProgress {
    pub files: Vec<FileDescriptor>,
    pub current_index: usize,
    pub file_handle: Option<File>,
    pub file_path: PathBuf,
    pub file_size: u64,
    pub bytes_written: u64,
    pub total_bytes_written: u64,
    pub max_file_size: u64,
    pub max_total_size: u64,
    pub current_stream_id: u32,
    pub awaiting_size: bool,
    pub clip_data_id: Option<u32>,
    pub completed: Vec<String>,
    pub failed: Vec<String>,
}

/// 文件传输全局状态
#[derive(Debug)]
pub(super) struct FileTransferState {
    pub upload_files: Vec<UploadFile>,
    pub download_dir: PathBuf,
    pub next_stream_id: u32,
    pub download_progress: Option<DownloadProgress>,
    pub auto_paste_position: Option<(u16, u16)>,
}

impl FileTransferState {
    pub(super) fn new(download_dir: PathBuf) -> Self {
        Self {
            upload_files: Vec::new(),
            download_dir,
            next_stream_id: 1,
            download_progress: None,
            auto_paste_position: None,
        }
    }
}

/// 计算按用户隔离的 per-session 接收目录路径（惰性创建，连接时不提前落盘空目录）。
pub(super) fn session_download_dir(session_id: &str) -> PathBuf {
    let base = user_isolated_download_root();
    let safe_sid: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let prefix = if safe_sid.is_empty() {
        "session".to_string()
    } else {
        safe_sid
    };
    base.join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()))
}

fn user_isolated_download_root() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("opsbatch").join("rdp-downloads");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join(".cache")
                .join("opsbatch")
                .join("rdp-downloads");
        }
        // 兜底在临时目录下使用当前用户 UID 隔离，避免跨用户目录抢占。
        // SAFETY: geteuid 无副作用且始终返回有效用户 ID。
        let uid = unsafe { libc_geteuid() };
        std::env::temp_dir().join(format!("opsbatch-rdp-downloads-{uid}"))
    }
    #[cfg(not(unix))]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("OpsBatch").join("rdp-downloads");
        }
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".opsbatch").join("rdp-downloads");
        }
        std::env::temp_dir().join("opsbatch-rdp-downloads")
    }
}

#[cfg(unix)]
unsafe fn libc_geteuid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    geteuid()
}

/// 惰性创建并校验 per-session 接收目录；Unix 下强制使用 `0o700` 权限并拒绝符号链接。
pub(super) fn ensure_session_download_dir(dir: &Path) -> Result<(), String> {
    if let Some(base) = dir.parent() {
        if let Ok(meta) = std::fs::symlink_metadata(base) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "RDP 下载根目录存在不安全符号链接: {}",
                    base.display()
                ));
            }
        }
        let mut base_builder = std::fs::DirBuilder::new();
        base_builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            base_builder.mode(0o700);
        }
        base_builder
            .create(base)
            .map_err(|e| format!("创建 RDP 下载根目录失败 {}: {e}", base.display()))?;
    }

    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("RDP 会话下载路径不安全: {}", dir.display()));
        }
        return Ok(());
    }

    let builder = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            b
        }
        #[cfg(not(unix))]
        {
            std::fs::DirBuilder::new()
        }
    };
    builder
        .create(dir)
        .map_err(|e| format!("创建 RDP 会话下载目录失败 {}: {e}", dir.display()))?;
    Ok(())
}

/// 立即创建 per-session 隔离接收目录（供单元测试使用）。
#[cfg(test)]
pub(super) fn create_session_download_dir(session_id: &str) -> Result<PathBuf, String> {
    let dir = session_download_dir(session_id);
    ensure_session_download_dir(&dir)?;
    Ok(dir)
}

/// 判断名称（或其扩展名前的主干）是否命中 Windows 保留设备名。
fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// 按 UTF-8 字符边界安全截断字符串使其字节长度不超过 `max_bytes`。
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 严格净化远端文件名：拒绝控制字符、去除所有目录段、拒绝空名/`.`/`..`/尾随句点/Windows 保留名/冒号及超长名称。
pub(super) fn sanitize_remote_filename(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("远端文件名包含非法控制字符".to_string());
    }
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." || base.ends_with('.') {
        return Err(format!("远端文件名非法: {raw:?}"));
    }
    if is_windows_reserved_name(base) {
        return Err(format!("远端文件名包含保留设备名: {raw:?}"));
    }
    if base.contains(':') {
        return Err(format!("远端文件名包含非法冒号: {raw:?}"));
    }
    if base.len() > MAX_FILENAME_BYTES {
        return Err(format!(
            "远端文件名过长（{} > {} 字节）",
            base.len(),
            MAX_FILENAME_BYTES
        ));
    }
    Ok(base.to_string())
}

/// 以 `create_new(true)`（Unix 下 `0o600`）原子创建下载文件，冲突时自动重命名绝不覆盖。
pub(super) fn create_unique_download_file(
    dir: &Path,
    safe_name: &str,
) -> Result<(PathBuf, File), String> {
    let open_new = |path: &Path| -> std::io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)
    };

    let try_create = |name: &str| -> Result<Option<(PathBuf, File)>, String> {
        let candidate = dir.join(name);
        if candidate.parent() != Some(dir) {
            return Err(format!("下载路径越界: {}", candidate.display()));
        }
        match open_new(&candidate) {
            Ok(file) => Ok(Some((candidate, file))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(format!("创建下载文件失败 {}: {e}", candidate.display())),
        }
    };

    if let Some(created) = try_create(safe_name)? {
        return Ok(created);
    }

    let stem = Path::new(safe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| safe_name.to_string());
    let ext = Path::new(safe_name)
        .extension()
        .map(|s| s.to_string_lossy().into_owned());

    for counter in 1..10_000u32 {
        let suffix = match &ext {
            Some(ext) => format!(" ({counter}).{ext}"),
            None => format!(" ({counter})"),
        };
        let max_stem = MAX_FILENAME_BYTES.saturating_sub(suffix.len());
        let new_name = if max_stem == 0 {
            truncate_utf8_bytes(&suffix, MAX_FILENAME_BYTES).to_string()
        } else {
            format!("{}{}", truncate_utf8_bytes(&stem, max_stem), suffix)
        };
        if let Some(created) = try_create(&new_name)? {
            return Ok(created);
        }
    }

    let uuid_suffix = match &ext {
        Some(ext) => format!("_{}.{ext}", uuid::Uuid::new_v4().simple()),
        None => format!("_{}", uuid::Uuid::new_v4().simple()),
    };
    let max_stem = MAX_FILENAME_BYTES.saturating_sub(uuid_suffix.len());
    let fallback = if max_stem == 0 {
        truncate_utf8_bytes(&uuid_suffix, MAX_FILENAME_BYTES).to_string()
    } else {
        format!("{}{}", truncate_utf8_bytes(&stem, max_stem), uuid_suffix)
    };
    try_create(&fallback)?.ok_or_else(|| format!("无法为下载文件生成唯一名称: {safe_name}"))
}

impl DownloadProgress {
    pub(super) fn new(files: Vec<FileDescriptor>, clip_data_id: Option<u32>) -> Self {
        Self::with_limits(
            files,
            clip_data_id,
            MAX_SINGLE_FILE_SIZE,
            MAX_TOTAL_TRANSFER_SIZE,
        )
    }

    pub(super) fn with_limits(
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
        max_file_size: u64,
        max_total_size: u64,
    ) -> Self {
        Self {
            files,
            current_index: 0,
            file_handle: None,
            file_path: PathBuf::new(),
            file_size: 0,
            bytes_written: 0,
            total_bytes_written: 0,
            max_file_size,
            max_total_size,
            current_stream_id: 0,
            awaiting_size: false,
            clip_data_id,
            completed: Vec::new(),
            failed: Vec::new(),
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.current_index >= self.files.len()
    }

    pub(super) fn build_size_request(
        &mut self,
        next_stream_id: &mut u32,
    ) -> Option<FileContentsRequest> {
        if self.current_index >= self.files.len() {
            return None;
        }
        self.awaiting_size = true;
        self.current_stream_id = allocate_stream_id(next_stream_id);
        Some(FileContentsRequest {
            stream_id: self.current_stream_id,
            index: self.current_index as i32,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: self.clip_data_id,
        })
    }

    fn cleanup_current_file(&mut self) {
        self.file_handle = None;
        if !self.file_path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file_path);
            self.file_path.clear();
        }
    }

    pub(super) fn handle_response(
        &mut self,
        response: &FileContentsResponse<'_>,
        download_dir: &Path,
        next_stream_id: &mut u32,
    ) -> Result<Option<FileContentsRequest>, String> {
        if self.files.len() > MAX_BATCH_FILES {
            return Err(format!(
                "单次下载文件数量过多（{} > {}）",
                self.files.len(),
                MAX_BATCH_FILES
            ));
        }
        if response.stream_id() != self.current_stream_id {
            return Ok(None);
        }

        if response.is_error() {
            let name = self
                .files
                .get(self.current_index)
                .map(|f| f.name.clone())
                .unwrap_or_default();
            self.failed.push(name);
            self.cleanup_current_file();
            self.current_index += 1;
            return Ok(self.build_size_request(next_stream_id));
        }

        if self.awaiting_size {
            let size = response
                .data_as_size()
                .map_err(|e| format!("解析文件大小失败: {e}"))?;
            self.awaiting_size = false;
            self.file_size = size;
            self.bytes_written = 0;

            if size > self.max_file_size {
                return Err(format!(
                    "远端文件超过单文件大小上限（{} > {} 字节）",
                    size, self.max_file_size
                ));
            }
            let projected_total = self
                .total_bytes_written
                .checked_add(size)
                .ok_or_else(|| "远端下载总字节数溢出".to_string())?;
            if projected_total > self.max_total_size {
                return Err(format!(
                    "远端文件传输超过总大小上限（{} > {} 字节）",
                    projected_total, self.max_total_size
                ));
            }

            let raw_name = &self.files[self.current_index].name;
            let safe_name = sanitize_remote_filename(raw_name)?;
            ensure_session_download_dir(download_dir)?;
            let (output_path, file) = create_unique_download_file(download_dir, &safe_name)?;
            self.file_path = output_path;
            self.file_handle = Some(file);

            if size == 0 {
                self.file_handle = None;
                let actual_name = self
                    .file_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(safe_name);
                self.completed.push(actual_name);
                self.file_path.clear();
                self.current_index += 1;
                return Ok(self.build_size_request(next_stream_id));
            }

            let chunk = size.min(u64::from(FILE_TRANSFER_CHUNK_SIZE)) as u32;
            self.current_stream_id = allocate_stream_id(next_stream_id);
            return Ok(Some(FileContentsRequest {
                stream_id: self.current_stream_id,
                index: self.current_index as i32,
                flags: FileContentsFlags::RANGE,
                position: 0,
                requested_size: chunk,
                data_id: self.clip_data_id,
            }));
        }

        let data = response.data();
        if data.len() > MAX_FILE_TRANSFER_CHUNK_SIZE as usize {
            self.cleanup_current_file();
            return Err(format!(
                "远端文件分块过大（{} > {} 字节）",
                data.len(),
                MAX_FILE_TRANSFER_CHUNK_SIZE
            ));
        }
        if data.is_empty() && self.bytes_written < self.file_size {
            self.cleanup_current_file();
            return Err("远端返回空文件分块，下载中止".to_string());
        }

        let new_file_written = self
            .bytes_written
            .checked_add(data.len() as u64)
            .ok_or_else(|| "单文件写入字节数溢出".to_string())?;
        if new_file_written > self.file_size || new_file_written > self.max_file_size {
            self.cleanup_current_file();
            return Err(format!(
                "远端返回数据超出声明或允许的单文件上限（{} > {} 字节）",
                new_file_written,
                self.file_size.min(self.max_file_size)
            ));
        }

        let new_total_written = self
            .total_bytes_written
            .checked_add(data.len() as u64)
            .ok_or_else(|| "总下载字节数溢出".to_string())?;
        if new_total_written > self.max_total_size {
            self.cleanup_current_file();
            return Err(format!(
                "远端文件传输超过总大小上限（{} > {} 字节）",
                new_total_written, self.max_total_size
            ));
        }

        if let Some(ref mut file) = self.file_handle {
            if let Err(e) = file.write_all(data) {
                self.cleanup_current_file();
                return Err(format!("写入下载文件失败: {e}"));
            }
        }
        self.bytes_written = new_file_written;
        self.total_bytes_written = new_total_written;

        if self.bytes_written >= self.file_size {
            self.file_handle = None;
            let name = self
                .file_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.files[self.current_index].name.clone());
            self.completed.push(name);
            self.file_path.clear();
            self.current_index += 1;
            return Ok(self.build_size_request(next_stream_id));
        }

        let remaining = self.file_size - self.bytes_written;
        let chunk = remaining.min(u64::from(FILE_TRANSFER_CHUNK_SIZE)) as u32;
        self.current_stream_id = allocate_stream_id(next_stream_id);
        Ok(Some(FileContentsRequest {
            stream_id: self.current_stream_id,
            index: self.current_index as i32,
            flags: FileContentsFlags::RANGE,
            position: self.bytes_written,
            requested_size: chunk,
            data_id: self.clip_data_id,
        }))
    }
}

pub(super) fn collect_upload_files(paths: &[PathBuf]) -> Vec<UploadFile> {
    let mut total_bytes: u64 = 0;
    let mut out = Vec::new();
    for path in paths {
        let Ok(metadata) = std::fs::metadata(path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let size = metadata.len();
        if size > MAX_SINGLE_FILE_SIZE {
            continue;
        }
        let Some(next_total) = total_bytes.checked_add(size) else {
            continue;
        };
        if next_total > MAX_TOTAL_TRANSFER_SIZE {
            continue;
        }
        total_bytes = next_total;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".to_string());
        out.push(UploadFile {
            path: path.clone(),
            name,
            size,
            last_write_time: system_time_to_filetime(metadata.modified().ok()),
        });
    }
    out
}

pub(super) fn build_file_descriptors(files: &[UploadFile]) -> Vec<FileDescriptor> {
    files
        .iter()
        .map(|f| {
            FileDescriptor::new(f.name.clone())
                .with_attributes(ClipboardFileAttributes::NORMAL)
                .with_file_size(f.size)
                .with_last_write_time(f.last_write_time)
        })
        .collect()
}

pub(super) fn read_upload_file_chunk(
    request: &FileContentsRequest,
    upload_files: &[UploadFile],
) -> FileContentsResponse<'static> {
    let stream_id = request.stream_id;
    let index = match usize::try_from(request.index) {
        Ok(i) if i < upload_files.len() => i,
        _ => return FileContentsResponse::new_error(stream_id),
    };
    let file = &upload_files[index];

    if request.flags.contains(FileContentsFlags::SIZE) {
        return FileContentsResponse::new_size_response(stream_id, file.size);
    }

    if request.flags.contains(FileContentsFlags::RANGE) {
        if request.requested_size > MAX_FILE_TRANSFER_CHUNK_SIZE {
            return FileContentsResponse::new_error(stream_id);
        }
        if request.position > file.size {
            return FileContentsResponse::new_error(stream_id);
        }
        let to_read =
            (u64::from(request.requested_size)).min(file.size - request.position) as usize;
        let read_result = || -> Result<Vec<u8>, std::io::Error> {
            let mut f = File::open(&file.path)?;
            f.seek(SeekFrom::Start(request.position))?;
            let mut buf = vec![0u8; to_read];
            let n = f.read(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        };
        return match read_result() {
            Ok(data) => FileContentsResponse::new_data_response(stream_id, data),
            Err(_) => FileContentsResponse::new_error(stream_id),
        };
    }

    FileContentsResponse::new_error(stream_id)
}

fn allocate_stream_id(counter: &mut u32) -> u32 {
    let id = *counter;
    *counter = counter.wrapping_add(1);
    if *counter == 0 {
        *counter = 1;
    }
    id
}

fn system_time_to_filetime(time: Option<SystemTime>) -> u64 {
    let Some(time) = time else {
        return 0;
    };
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return 0;
    };
    let unix_seconds = duration.as_secs();
    (unix_seconds + 11_644_473_600) * 10_000_000 + u64::from(duration.subsec_nanos()) / 100
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_remote_filename_strips_dirs_and_rejects_bad_names() {
        assert_eq!(
            sanitize_remote_filename("report.txt").unwrap(),
            "report.txt"
        );
        assert_eq!(
            sanitize_remote_filename("dir\\sub\\report.txt").unwrap(),
            "report.txt"
        );
        assert_eq!(
            sanitize_remote_filename("../../etc/passwd").unwrap(),
            "passwd"
        );
        assert!(sanitize_remote_filename(".").is_err());
        assert!(sanitize_remote_filename("..").is_err());
        assert!(sanitize_remote_filename("a/b/..").is_err());
        assert!(sanitize_remote_filename("a\\.").is_err());
        assert!(sanitize_remote_filename("bad\0name.txt").is_err());
        assert!(sanitize_remote_filename("bad\nname.txt").is_err());
        assert!(sanitize_remote_filename("C:evil.txt").is_err());
        assert!(sanitize_remote_filename("   ").is_err());
    }

    #[test]
    fn session_download_dir_and_unique_files_use_safe_permissions_without_overwrite() {
        let dir = create_session_download_dir("rdp/../sess-1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        let (p1, mut f1) = create_unique_download_file(&dir, "a.txt").unwrap();
        f1.write_all(b"first").unwrap();
        drop(f1);

        let (p2, mut f2) = create_unique_download_file(&dir, "a.txt").unwrap();
        f2.write_all(b"second").unwrap();
        drop(f2);

        assert_ne!(p1, p2);
        assert_eq!(std::fs::read(&p1).unwrap(), b"first");
        assert_eq!(std::fs::read(&p2).unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_enforces_single_file_total_and_chunk_limits() {
        let dir = create_session_download_dir("limits-test").unwrap();
        let mut nsid = 1u32;

        // 单文件超限
        let mut dp = DownloadProgress::with_limits(
            vec![FileDescriptor::new("big.bin".to_string())],
            None,
            10,
            100,
        );
        let req = dp.build_size_request(&mut nsid).unwrap();
        let resp = FileContentsResponse::new_size_response(req.stream_id, 11);
        assert!(dp.handle_response(&resp, &dir, &mut nsid).is_err());

        // 总大小超限
        let mut dp = DownloadProgress::with_limits(
            vec![
                FileDescriptor::new("a.bin".to_string()),
                FileDescriptor::new("b.bin".to_string()),
            ],
            None,
            10,
            15,
        );
        let req = dp.build_size_request(&mut nsid).unwrap();
        let req = dp
            .handle_response(
                &FileContentsResponse::new_size_response(req.stream_id, 10),
                &dir,
                &mut nsid,
            )
            .unwrap()
            .unwrap();
        let req = dp
            .handle_response(
                &FileContentsResponse::new_data_response(req.stream_id, vec![1u8; 10]),
                &dir,
                &mut nsid,
            )
            .unwrap()
            .unwrap();
        assert!(dp
            .handle_response(
                &FileContentsResponse::new_size_response(req.stream_id, 6),
                &dir,
                &mut nsid
            )
            .is_err());

        // 单 chunk 超过 4 MiB 被拒绝
        let mut dp = DownloadProgress::with_limits(
            vec![FileDescriptor::new("chunk.bin".to_string())],
            None,
            MAX_SINGLE_FILE_SIZE,
            MAX_TOTAL_TRANSFER_SIZE,
        );
        let req = dp.build_size_request(&mut nsid).unwrap();
        let req = dp
            .handle_response(
                &FileContentsResponse::new_size_response(req.stream_id, 5 * 1024 * 1024),
                &dir,
                &mut nsid,
            )
            .unwrap()
            .unwrap();
        let oversized = vec![0u8; MAX_FILE_TRANSFER_CHUNK_SIZE as usize + 1];
        assert!(dp
            .handle_response(
                &FileContentsResponse::new_data_response(req.stream_id, oversized),
                &dir,
                &mut nsid,
            )
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_rejects_oversized_chunk_request() {
        let dir = create_session_download_dir("upload-test").unwrap();
        let path = dir.join("hello.txt");
        std::fs::write(&path, b"hello").unwrap();
        let files = collect_upload_files(&[path]);
        let req = FileContentsRequest {
            stream_id: 7,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: MAX_FILE_TRANSFER_CHUNK_SIZE + 1,
            data_id: None,
        };
        let resp = read_upload_file_chunk(&req, &files);
        assert!(resp.is_error());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_byte_file_is_not_deleted_when_next_file_fails_and_names_are_sanitized() {
        assert!(sanitize_remote_filename("CON.txt").is_err());
        assert!(sanitize_remote_filename("file.").is_err());

        let dir = create_session_download_dir("zero-byte-test").unwrap();
        let mut nsid = 1u32;
        let mut dp = DownloadProgress::new(
            vec![
                FileDescriptor::new("empty.txt".to_string()),
                FileDescriptor::new("bad.txt".to_string()),
            ],
            None,
        );
        let req0 = dp.build_size_request(&mut nsid).unwrap();
        let req1 = dp
            .handle_response(
                &FileContentsResponse::new_size_response(req0.stream_id, 0),
                &dir,
                &mut nsid,
            )
            .unwrap()
            .unwrap();
        assert!(dir.join("empty.txt").exists());

        let err_resp = FileContentsResponse::new_error(req1.stream_id);
        let next = dp.handle_response(&err_resp, &dir, &mut nsid).unwrap();
        assert!(next.is_none());
        assert!(
            dir.join("empty.txt").exists(),
            "后续文件失败不得误删已完成的 0 字节文件"
        );
        assert_eq!(dp.completed, vec!["empty.txt".to_string()]);
        assert_eq!(dp.failed, vec!["bad.txt".to_string()]);

        // 255 字节同名冲突仍不超限
        let long_name = format!("{}.txt", "a".repeat(251));
        assert_eq!(long_name.len(), 255);
        let (p1, f1) = create_unique_download_file(&dir, &long_name).unwrap();
        drop(f1);
        let (p2, f2) = create_unique_download_file(&dir, &long_name).unwrap();
        drop(f2);
        assert_ne!(p1, p2);
        assert!(p2.file_name().unwrap().to_string_lossy().len() <= MAX_FILENAME_BYTES);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
