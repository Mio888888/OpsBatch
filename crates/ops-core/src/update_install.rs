//! 跨平台应用内更新安装、重启拉起、Windows 提权更新助手与残留清理。

use std::path::{Path, PathBuf};

#[cfg(target_os = "windows")]
use super::configured_pubkey;
#[cfg(any(target_os = "windows", test))]
use super::{decode_minisign_text, extract_minisign_trusted_file};
use super::{is_remote_version_newer, open_installer, validate_release_tag};

/// 应用内安装准备阶段的结果，决定 UI 提示文案及点击「重启应用」后的行为。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedUpdate {
    /// macOS `.app` 或 Linux AppImage 已原地原子替换完成，重启即可进入新版本。
    InstalledInPlace {
        launch_target: PathBuf,
        installer_path: PathBuf,
    },
    /// Windows 安装包已校验就绪，点击重启后由更新助手在主进程退出后静默安装并拉起新版。
    InstallOnRestart {
        installer_path: PathBuf,
        launch_target: PathBuf,
    },
    /// 当前环境不支持自动原地替换，已回退系统打开安装包供用户手动完成。
    ManualInstall {
        installer_path: PathBuf,
        reason: String,
    },
}

impl PreparedUpdate {
    /// 返回本次更新对应的安装包文件路径。
    pub fn installer_path(&self) -> &Path {
        match self {
            Self::InstalledInPlace { installer_path, .. }
            | Self::InstallOnRestart { installer_path, .. }
            | Self::ManualInstall { installer_path, .. } => installer_path,
        }
    }

    /// 是否支持在软件内自动重启并完成新版切换。
    pub fn supports_auto_restart(&self) -> bool {
        matches!(
            self,
            Self::InstalledInPlace { .. } | Self::InstallOnRestart { .. }
        )
    }
}

/// 通过在目标目录内原子新建隐藏探针文件来准确探测真实写权限。
fn dir_is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".opsbatch-write-probe-{}", uuid::Uuid::new_v4()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(any(target_os = "macos", test))]
struct TempDirGuard {
    path: Option<PathBuf>,
}

#[cfg(any(target_os = "macos", test))]
impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    #[cfg(any(target_os = "macos", all(unix, test)))]
    fn commit(&mut self) {
        self.path = None;
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(any(target_os = "linux", all(unix, test)))]
struct TempFileGuard {
    path: Option<PathBuf>,
}

#[cfg(any(target_os = "linux", all(unix, test)))]
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn commit(&mut self) {
        self.path = None;
    }
}

#[cfg(any(target_os = "linux", all(unix, test)))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 校验并定位 macOS `.app` 应用包根目录，拒绝只读镜像、AppTranslocation 与无写权限路径。
#[cfg(any(target_os = "macos", test))]
fn detect_macos_app_bundle(exe: &Path) -> Result<PathBuf, String> {
    let Some(macos_dir) = exe.parent() else {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    };
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    }
    let Some(contents_dir) = macos_dir.parent() else {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    };
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    }
    let Some(app_dir) = contents_dir.parent() else {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    };
    let is_app = app_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".app"));
    if !is_app {
        return Err("当前未从 macOS .app 应用包运行，已打开安装包供手动安装".to_string());
    }
    if app_dir.starts_with("/Volumes") {
        return Err("应用正在只读磁盘镜像中运行，请先拖入「应用程序」或手动安装".to_string());
    }
    if app_dir
        .components()
        .any(|c| c.as_os_str().to_string_lossy() == "AppTranslocation")
    {
        return Err(
            "应用正处于 macOS 安全隔离路径 (AppTranslocation)，无法原地替换，请手动安装"
                .to_string(),
        );
    }
    let Some(parent) = app_dir.parent() else {
        return Err("无法定位 .app 所在目录，已打开安装包供手动安装".to_string());
    };
    if !dir_is_writable(parent) {
        return Err(format!(
            "当前应用目录无写权限 ({})，已打开安装包供手动安装",
            parent.display()
        ));
    }
    Ok(app_dir.to_path_buf())
}

/// 校验并定位正在运行的 Linux AppImage 文件，确认其为可写目录中的常规文件。
#[cfg(any(target_os = "linux", all(unix, test)))]
fn detect_linux_appimage(appimage_env: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    let Some(raw) = appimage_env.filter(|v| !v.is_empty()) else {
        return Err("当前非 AppImage 运行环境，请手动完成更新安装".to_string());
    };
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err("APPIMAGE 路径无效，已打开更新包所在目录供手动替换".to_string());
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|e| format!("无法访问当前 AppImage 文件 ({e})，请手动完成替换"))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("无法读取当前 AppImage 信息 ({e})，请手动完成替换"))?;
    if !meta.is_file() {
        return Err("APPIMAGE 目标不是常规文件，已打开目录供手动替换".to_string());
    }
    let Some(parent) = canonical.parent() else {
        return Err("无法定位 AppImage 所在目录，请手动完成替换".to_string());
    };
    if !dir_is_writable(parent) {
        return Err(format!(
            "当前 AppImage 所在目录无写权限 ({})，请手动完成替换",
            parent.display()
        ));
    }
    Ok(canonical)
}

/// 剥离 Windows `canonicalize` 生成的 `\\?\` 或 `\\?\UNC\` 扩展前缀，避免传给 Inno Setup `/DIR=` 或 `current_dir` 时解析失败。
#[cfg(any(target_os = "windows", test))]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_dev_target_exe(exe: &Path) -> bool {
    let lower = exe
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    lower.contains("\\target\\debug\\") || lower.contains("\\target\\release\\")
}

/// 校验 Windows 当前可执行文件路径；开发调试产物目录自动回退手动安装以免覆盖开发构建。
#[cfg(any(target_os = "windows", test))]
fn detect_windows_exe(exe: &Path) -> Result<PathBuf, String> {
    let is_exe = exe
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err("当前可执行文件非 .exe 安装版本，已打开安装程序供手动安装".to_string());
    }
    let meta = std::fs::metadata(exe)
        .map_err(|e| format!("无法读取当前可执行文件 ({e})，已打开安装程序供手动安装"))?;
    if !meta.is_file() {
        return Err("当前可执行文件路径无效，已打开安装程序供手动安装".to_string());
    }
    if cfg!(debug_assertions) && is_dev_target_exe(exe) {
        return Err("当前处于开发调试构建目录，已打开安装程序供手动安装".to_string());
    }
    Ok(exe.to_path_buf())
}

#[cfg(any(target_os = "macos", test))]
fn validate_tar_list_entry(
    raw_line: &str,
    expected_root: &mut Option<String>,
) -> Result<(), String> {
    if raw_line.chars().any(|c| c.is_control()) {
        return Err("更新归档包含非法控制字符或换行路径".to_string());
    }
    let line = raw_line;
    if line.is_empty() {
        return Ok(());
    }
    let stripped = line.strip_prefix("./").unwrap_or(line);
    if stripped.is_empty() || stripped == "." {
        return Ok(());
    }
    if stripped.starts_with('/') || stripped.starts_with('\\') {
        return Err(format!("更新归档包含非法绝对路径: {line}"));
    }
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("更新归档包含非法盘符路径: {line}"));
    }
    let parts: Vec<&str> = stripped.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }
    if parts.iter().any(|p| *p == ".." || *p == ".") {
        return Err(format!("更新归档包含路径穿越条目: {line}"));
    }
    let root = parts[0];
    if !root.ends_with(".app") {
        return Err(format!("更新归档包含非 .app 顶层条目: {root}"));
    }
    match expected_root {
        Some(existing) if existing != root => {
            return Err(format!(
                "更新归档包含多个顶层应用目录: {existing} 与 {root}"
            ));
        }
        None => *expected_root = Some(root.to_string()),
        _ => {}
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn validate_tar_symlink_target(link_path: &str, target: &str) -> Result<(), String> {
    use std::path::Component;
    if target.is_empty() || target.chars().any(|c| c.is_control()) {
        return Err(format!("更新归档符号链接目标包含非法字符: {link_path}"));
    }
    if target.starts_with('/') || target.starts_with('\\') {
        return Err(format!(
            "更新归档包含绝对路径符号链接: {link_path} -> {target}"
        ));
    }
    let bytes = target.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "更新归档包含盘符路径符号链接: {link_path} -> {target}"
        ));
    }
    let norm_link = link_path.strip_prefix("./").unwrap_or(link_path);
    let mut stack: Vec<&str> = norm_link.split('/').filter(|s| !s.is_empty()).collect();
    // 弹出符号链接自身文件名，保留其父目录深度
    if !stack.is_empty() {
        stack.pop();
    }
    if stack.is_empty() {
        return Err(format!("更新归档顶层禁止符号链接: {link_path}"));
    }
    for comp in Path::new(target).components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!(
                    "更新归档包含绝对路径符号链接: {link_path} -> {target}"
                ));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.len() <= 1 {
                    return Err(format!(
                        "更新归档符号链接目标越界出应用包: {link_path} -> {target}"
                    ));
                }
                stack.pop();
            }
            Component::Normal(seg) => {
                if let Some(s) = seg.to_str() {
                    stack.push(s);
                }
            }
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn validate_tar_verbose_entry(raw_line: &str) -> Result<(), String> {
    if raw_line.chars().any(|c| c.is_control()) {
        return Err("更新归档详情包含非法控制字符或换行".to_string());
    }
    let line = raw_line;
    if line.trim().is_empty() {
        return Ok(());
    }
    let mut chars = line.chars();
    let first = chars.next().ok_or_else(|| "空的归档条目".to_string())?;
    if !matches!(first, '-' | 'd' | 'l') {
        return Err(format!("更新归档包含不允许的文件类型 ({first}): {line}"));
    }
    // 校验 9 位 POSIX 权限位格式，防止嵌入换行符的恶意文件名拆行绕过预检。
    for _ in 0..9 {
        let Some(perm) = chars.next() else {
            return Err(format!("更新归档条目格式异常: {line}"));
        };
        if !matches!(perm, 'r' | 'w' | 'x' | 's' | 'S' | 't' | 'T' | '-') {
            return Err(format!("更新归档条目格式异常（可能含换行注入）: {line}"));
        }
    }
    if first == 'l' {
        if let Some((left, target)) = line.split_once(" -> ") {
            let link_path = left.split_whitespace().last().unwrap_or_default();
            validate_tar_symlink_target(link_path, target)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn extract_macos_app_tar_gz(archive: &Path, staging_dir: &Path) -> Result<PathBuf, String> {
    use std::process::Command;

    let list_out = Command::new("/usr/bin/tar")
        .arg("-tzf")
        .arg(archive)
        .output()
        .map_err(|e| format!("检查更新归档目录失败: {e}"))?;
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr);
        return Err(format!("更新归档无效: {}", stderr.trim()));
    }
    let list_text = String::from_utf8(list_out.stdout)
        .map_err(|_| "更新归档文件名不是有效 UTF-8".to_string())?;
    let mut app_root: Option<String> = None;
    for line in list_text.lines() {
        validate_tar_list_entry(line, &mut app_root)?;
    }
    let app_root = app_root.ok_or_else(|| "更新归档中未找到 .app 应用目录".to_string())?;

    let verbose_out = Command::new("/usr/bin/tar")
        .arg("-tvzf")
        .arg(archive)
        .output()
        .map_err(|e| format!("校验更新归档条目类型失败: {e}"))?;
    if !verbose_out.status.success() {
        let stderr = String::from_utf8_lossy(&verbose_out.stderr);
        return Err(format!("读取更新归档详情失败: {}", stderr.trim()));
    }
    let verbose_text = String::from_utf8(verbose_out.stdout)
        .map_err(|_| "更新归档详情包含无效 UTF-8".to_string())?;
    for line in verbose_text.lines() {
        validate_tar_verbose_entry(line)?;
    }

    let extract_out = Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(staging_dir)
        .arg("--no-same-owner")
        .output()
        .map_err(|e| format!("解压更新归档失败: {e}"))?;
    if !extract_out.status.success() {
        let stderr = String::from_utf8_lossy(&extract_out.stderr);
        return Err(format!("解压更新归档失败: {}", stderr.trim()));
    }

    let app_dir = staging_dir.join(&app_root);
    let meta = std::fs::symlink_metadata(&app_dir)
        .map_err(|_| format!("解压后未找到应用目录: {app_root}"))?;
    if !meta.is_dir() {
        return Err(format!("解压后的 {app_root} 不是有效目录"));
    }
    Ok(app_dir)
}

#[cfg(target_os = "macos")]
struct DmgMountGuard {
    mount_point: Option<PathBuf>,
}

#[cfg(target_os = "macos")]
impl DmgMountGuard {
    fn new(mount_point: PathBuf) -> Self {
        Self {
            mount_point: Some(mount_point),
        }
    }

    fn detach(&mut self) {
        if let Some(mount) = self.mount_point.take() {
            let _ = std::process::Command::new("/usr/bin/hdiutil")
                .args(["detach"])
                .arg(&mount)
                .arg("-force")
                .output();
            let _ = std::fs::remove_dir(&mount);
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for DmgMountGuard {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(target_os = "macos")]
fn extract_macos_app_dmg(dmg: &Path, staging_dir: &Path) -> Result<PathBuf, String> {
    use std::process::Command;

    let mount_dir = staging_dir.join("mount");
    std::fs::create_dir_all(&mount_dir).map_err(|e| format!("创建磁盘镜像挂载点失败: {e}"))?;
    let mut guard = DmgMountGuard::new(mount_dir.clone());

    let attach = Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(&mount_dir)
        .arg(dmg)
        .output()
        .map_err(|e| format!("挂载更新镜像失败: {e}"))?;
    if !attach.status.success() {
        let stderr = String::from_utf8_lossy(&attach.stderr);
        return Err(format!("挂载更新镜像失败: {}", stderr.trim()));
    }

    let preferred = mount_dir.join("OpsBatch.app");
    let src_app = if std::fs::symlink_metadata(&preferred)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        preferred
    } else {
        let mut candidates = Vec::new();
        let entries =
            std::fs::read_dir(&mount_dir).map_err(|e| format!("读取更新镜像内容失败: {e}"))?;
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".app")
                && std::fs::symlink_metadata(&p)
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
            {
                candidates.push(p);
            }
        }
        if candidates.len() != 1 {
            return Err("更新镜像中未找到唯一的 .app 应用目录".to_string());
        }
        candidates.remove(0)
    };

    let app_name = src_app
        .file_name()
        .ok_or_else(|| "无法解析镜像中的应用目录名".to_string())?;
    let dest_app = staging_dir.join(app_name);
    let copy_out = Command::new("/usr/bin/ditto")
        .arg(&src_app)
        .arg(&dest_app)
        .output()
        .map_err(|e| format!("复制应用包内容失败: {e}"))?;
    if !copy_out.status.success() {
        let stderr = String::from_utf8_lossy(&copy_out.stderr);
        return Err(format!("复制应用包内容失败: {}", stderr.trim()));
    }
    guard.detach();
    Ok(dest_app)
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn verify_symlink_within_bundle(
    app_dir: &Path,
    canonical_app: &Path,
    link_path: &Path,
) -> Result<(), String> {
    use std::path::Component;

    let link_target =
        std::fs::read_link(link_path).map_err(|e| format!("读取包内符号链接失败: {e}"))?;
    if link_target.is_absolute() {
        return Err(format!(
            "应用包内禁止使用绝对路径符号链接: {}",
            link_path.display()
        ));
    }

    let rel_parent = link_path
        .parent()
        .and_then(|p| p.strip_prefix(app_dir).ok())
        .ok_or_else(|| "符号链接不在应用包目录树内".to_string())?;
    let mut stack: Vec<std::ffi::OsString> = rel_parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();

    for comp in link_target.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!(
                    "应用包内禁止使用绝对路径符号链接: {}",
                    link_path.display()
                ));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(format!("应用包内符号链接路径越界: {}", link_path.display()));
                }
            }
            Component::Normal(seg) => stack.push(seg.to_os_string()),
        }
    }

    let mut resolved = app_dir.to_path_buf();
    for seg in &stack {
        resolved.push(seg);
    }

    // 顺着已存在的前缀做 canonicalize，阻止经过包内多级符号链接链式跳转到包外。
    let mut probe = resolved.as_path();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    if probe.exists() {
        let canonical_target =
            std::fs::canonicalize(probe).map_err(|e| format!("解析符号链接真实目标失败: {e}"))?;
        if !canonical_target.starts_with(canonical_app) {
            return Err(format!(
                "应用包内符号链接指向包外目录: {}",
                link_path.display()
            ));
        }
    }
    Ok(())
}

/// 校验解压后的 macOS `.app` 结构完整、核心可执行文件到位，且所有符号链接均不逃逸出应用包。
#[cfg(any(target_os = "macos", all(unix, test)))]
fn verify_macos_app_bundle(app_dir: &Path) -> Result<(), String> {
    let dir_meta =
        std::fs::symlink_metadata(app_dir).map_err(|e| format!("无法读取新应用包信息: {e}"))?;
    if !dir_meta.is_dir() {
        return Err("更新后的应用包不是有效目录".to_string());
    }
    let canonical_app =
        std::fs::canonicalize(app_dir).map_err(|e| format!("解析应用包真实路径失败: {e}"))?;

    let info_plist = app_dir.join("Contents").join("Info.plist");
    let plist_meta = std::fs::symlink_metadata(&info_plist)
        .map_err(|_| "更新包缺少 Contents/Info.plist".to_string())?;
    if !plist_meta.is_file() {
        return Err("更新包的 Contents/Info.plist 不是常规文件".to_string());
    }

    let exe = app_dir.join("Contents").join("MacOS").join("opsbatch");
    let exe_meta = std::fs::symlink_metadata(&exe)
        .map_err(|_| "更新包缺少 Contents/MacOS/opsbatch 可执行文件".to_string())?;
    if !exe_meta.is_file() {
        return Err("更新包的 Contents/MacOS/opsbatch 不是常规文件".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = exe_meta.permissions().mode();
        if mode & 0o111 == 0 {
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(mode | 0o755))
                .map_err(|e| format!("设置新版可执行权限失败: {e}"))?;
        }
    }

    let mut stack = vec![app_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("扫描新应用包内容失败: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("读取应用包目录项失败: {e}"))?;
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| format!("读取文件类型失败: {e}"))?;
            if ft.is_symlink() {
                verify_symlink_within_bundle(app_dir, &canonical_app, &path)?;
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", all(unix, test)))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug)]
enum SwapError {
    PermissionDenied(String),
    Fatal(String),
}

#[cfg(any(target_os = "macos", all(unix, test)))]
impl SwapError {
    fn from_io(action: &str, err: std::io::Error) -> Self {
        let msg = format!("{action}: {err}");
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            Self::PermissionDenied(msg)
        } else {
            Self::Fatal(msg)
        }
    }
}

#[cfg(all(unix, not(target_os = "macos"), test))]
fn copy_dir_preserving_symlinks(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_dir_preserving_symlinks(&entry.path(), &dst.join(entry.file_name()))?;
        }
        std::fs::set_permissions(dst, meta.permissions())?;
    } else {
        std::fs::copy(src, dst)?;
        std::fs::set_permissions(dst, meta.permissions())?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn move_or_copy_bundle_into_sibling(src: &Path, dst: &Path) -> Result<(), SwapError> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Err(
            SwapError::PermissionDenied(format!("没有权限写入应用安装目录: {err}")),
        ),
        Err(_) => {
            #[cfg(target_os = "macos")]
            {
                let out = std::process::Command::new("/usr/bin/ditto")
                    .arg(src)
                    .arg(dst)
                    .output()
                    .map_err(|e| SwapError::Fatal(format!("复制新应用包失败: {e}")))?;
                if out.status.success() {
                    Ok(())
                } else {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let _ = std::fs::remove_dir_all(dst);
                    if stderr.to_ascii_lowercase().contains("permission denied")
                        || stderr
                            .to_ascii_lowercase()
                            .contains("operation not permitted")
                    {
                        Err(SwapError::PermissionDenied(format!(
                            "没有权限写入应用安装目录: {}",
                            stderr.trim()
                        )))
                    } else {
                        Err(SwapError::Fatal(format!(
                            "复制新应用包失败: {}",
                            stderr.trim()
                        )))
                    }
                }
            }
            #[cfg(all(unix, not(target_os = "macos"), test))]
            {
                copy_dir_preserving_symlinks(src, dst).map_err(|e| {
                    let _ = std::fs::remove_dir_all(dst);
                    SwapError::from_io("复制新应用包失败", e)
                })
            }
        }
    }
}

/// 将已校验的新版 `.app` 原子替换到 `target_app`，失败时回滚备份并在权限不足时上报 `PermissionDenied`。
#[cfg(any(target_os = "macos", all(unix, test)))]
fn swap_macos_app_bundle(staged_app: &Path, target_app: &Path) -> Result<(), SwapError> {
    let parent = target_app
        .parent()
        .ok_or_else(|| SwapError::Fatal("无法确定目标 .app 的父目录".to_string()))?;
    let app_name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("OpsBatch.app");
    let suffix = uuid::Uuid::new_v4();
    let staged_sibling = parent.join(format!(".{app_name}.new.{suffix}"));
    let backup = parent.join(format!(".{app_name}.backup.{suffix}"));

    move_or_copy_bundle_into_sibling(staged_app, &staged_sibling)?;
    let mut sibling_guard = TempDirGuard::new(staged_sibling.clone());

    let had_existing = std::fs::symlink_metadata(target_app).is_ok();
    if had_existing {
        if let Err(err) = std::fs::rename(target_app, &backup) {
            return Err(SwapError::from_io("备份旧版应用包失败", err));
        }
        if let Err(err) = std::fs::rename(&staged_sibling, target_app) {
            let _ = std::fs::rename(&backup, target_app);
            return Err(SwapError::from_io("替换新版应用包失败", err));
        }
        sibling_guard.commit();
        let _ = std::fs::remove_dir_all(&backup);
    } else {
        if let Err(err) = std::fs::rename(&staged_sibling, target_app) {
            return Err(SwapError::from_io("安装新版应用包失败", err));
        }
        sibling_guard.commit();
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(target_app)
            .output();
        let _ = std::process::Command::new("/usr/bin/touch")
            .arg(target_app)
            .output();
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_macos_app_into(
    installer_path: &Path,
    target_app: &Path,
    download_dir: &Path,
) -> Result<PreparedUpdate, String> {
    std::fs::create_dir_all(download_dir).map_err(|e| format!("创建更新暂存目录失败: {e}"))?;
    let staging_dir = download_dir.join(format!("staging-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&staging_dir).map_err(|e| format!("创建更新解压目录失败: {e}"))?;
    let _staging_guard = TempDirGuard::new(staging_dir.clone());

    let lower_name = installer_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let staged_app = if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        extract_macos_app_tar_gz(installer_path, &staging_dir)?
    } else if lower_name.ends_with(".dmg") {
        extract_macos_app_dmg(installer_path, &staging_dir)?
    } else {
        return Err(format!("不支持的 macOS 更新包格式: {lower_name}"));
    };

    verify_macos_app_bundle(&staged_app)?;

    match swap_macos_app_bundle(&staged_app, target_app) {
        Ok(()) => {
            let _ = std::fs::remove_file(installer_path);
            Ok(PreparedUpdate::InstalledInPlace {
                launch_target: target_app.to_path_buf(),
                installer_path: installer_path.to_path_buf(),
            })
        }
        Err(SwapError::PermissionDenied(reason)) => {
            open_installer(installer_path)?;
            Ok(PreparedUpdate::ManualInstall {
                installer_path: installer_path.to_path_buf(),
                reason,
            })
        }
        Err(SwapError::Fatal(err)) => Err(err),
    }
}

/// 将新下载校验完成的 AppImage 原子替换到 `target_appimage`，无写权限时回退系统打开目录。
#[cfg(any(target_os = "linux", all(unix, test)))]
fn install_linux_appimage_into(
    installer_path: &Path,
    target_appimage: &Path,
) -> Result<PreparedUpdate, String> {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    let Some(parent) = target_appimage.parent() else {
        let reason = "无法定位 AppImage 所在目录，请手动完成替换".to_string();
        open_installer(installer_path)?;
        return Ok(PreparedUpdate::ManualInstall {
            installer_path: installer_path.to_path_buf(),
            reason,
        });
    };
    let target_name = target_appimage
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("OpsBatch.AppImage");
    let staged = parent.join(format!(".{target_name}.new.{}", uuid::Uuid::new_v4()));
    let mut staged_guard = TempFileGuard::new(staged.clone());

    let copy_and_sync = || -> std::io::Result<()> {
        let mut src = std::fs::File::open(installer_path)?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        let base_mode = std::fs::metadata(target_appimage)
            .map(|m| m.permissions().mode())
            .unwrap_or(0o755);
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(base_mode | 0o111))?;
        Ok(())
    };

    if let Err(err) = copy_and_sync() {
        if err.kind() == ErrorKind::PermissionDenied {
            drop(staged_guard);
            open_installer(installer_path)?;
            return Ok(PreparedUpdate::ManualInstall {
                installer_path: installer_path.to_path_buf(),
                reason: format!("写入 AppImage 目录权限不足: {err}"),
            });
        }
        return Err(format!("写入新版 AppImage 失败: {err}"));
    }

    if let Err(err) = std::fs::rename(&staged, target_appimage) {
        if err.kind() == ErrorKind::PermissionDenied {
            drop(staged_guard);
            open_installer(installer_path)?;
            return Ok(PreparedUpdate::ManualInstall {
                installer_path: installer_path.to_path_buf(),
                reason: format!("替换 AppImage 权限不足: {err}"),
            });
        }
        return Err(format!("原子替换 AppImage 失败: {err}"));
    }

    staged_guard.commit();
    let _ = std::fs::remove_file(installer_path);
    Ok(PreparedUpdate::InstalledInPlace {
        launch_target: target_appimage.to_path_buf(),
        installer_path: installer_path.to_path_buf(),
    })
}

/// 安装已校验的更新包：在受支持环境执行应用内就地替换或调度重启安装，否则降级手动安装。
pub fn install_update(
    installer_path: &Path,
    download_dir: &Path,
) -> Result<PreparedUpdate, String> {
    #[cfg(target_os = "macos")]
    {
        let current_exe =
            std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        let canonical_exe = std::fs::canonicalize(&current_exe).unwrap_or(current_exe);
        match detect_macos_app_bundle(&canonical_exe) {
            Ok(app_dir) => install_macos_app_into(installer_path, &app_dir, download_dir),
            Err(reason) => {
                open_installer(installer_path)?;
                Ok(PreparedUpdate::ManualInstall {
                    installer_path: installer_path.to_path_buf(),
                    reason,
                })
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = download_dir;
        match detect_linux_appimage(std::env::var_os("APPIMAGE").as_deref()) {
            Ok(appimage) => install_linux_appimage_into(installer_path, &appimage),
            Err(reason) => {
                open_installer(installer_path)?;
                Ok(PreparedUpdate::ManualInstall {
                    installer_path: installer_path.to_path_buf(),
                    reason,
                })
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = download_dir;
        let current_exe =
            std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        let canonical_exe = strip_windows_verbatim_prefix(
            &std::fs::canonicalize(&current_exe).unwrap_or(current_exe),
        );
        let installer_path = strip_windows_verbatim_prefix(installer_path);
        match detect_windows_exe(&canonical_exe) {
            Ok(launch_target) => {
                let is_setup = installer_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
                if !is_setup || !installer_path.is_file() {
                    return Err("已下载的 Windows 更新安装程序无效".to_string());
                }
                Ok(PreparedUpdate::InstallOnRestart {
                    installer_path,
                    launch_target,
                })
            }
            Err(reason) => {
                open_installer(&installer_path)?;
                Ok(PreparedUpdate::ManualInstall {
                    installer_path,
                    reason,
                })
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = download_dir;
        open_installer(installer_path)?;
        Ok(PreparedUpdate::ManualInstall {
            installer_path: installer_path.to_path_buf(),
            reason: "当前操作系统暂不支持软件内自动替换，已打开安装包".to_string(),
        })
    }
}

/// 计算字节流 SHA-256 十六进制摘要（小写）。
#[cfg(any(target_os = "windows", test))]
fn sha256_hex_from_reader<R: std::io::Read>(reader: &mut R) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("读取安装包校验失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// 在持有安装包只读共享锁句柄期间校验 SHA-256 与（如配置公钥）同目录 `<installer>.sig` minisign 签名。
#[cfg(any(target_os = "windows", test))]
fn verify_locked_installer_stream(
    file: &mut std::fs::File,
    installer_path: &Path,
    expected_sha256: Option<&str>,
    pubkey: Option<&str>,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};

    let inst_name = installer_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "安装程序文件名无效".to_string())?;

    let verifier_bundle = match pubkey {
        Some(key_b64) => {
            let public = minisign_verify::PublicKey::decode(&decode_minisign_text(key_b64)?)
                .map_err(|e| format!("更新公钥无效: {e}"))?;
            let sig_path = PathBuf::from(format!("{}.sig", installer_path.display()));
            let sig_b64 = std::fs::read_to_string(&sig_path)
                .map_err(|e| format!("读取同目录签名文件失败 ({}): {e}", sig_path.display()))?;
            let sig = minisign_verify::Signature::decode(&decode_minisign_text(&sig_b64)?)
                .map_err(|e| format!("同目录签名文件无效: {e}"))?;
            let signed_file = extract_minisign_trusted_file(sig.trusted_comment())
                .ok_or_else(|| "签名文件缺少受信任文件名注释 (file:...)".to_string())?;
            if signed_file != inst_name {
                return Err(format!(
                    "签名绑定文件名与当前安装包不匹配（签名: {signed_file}，预期: {inst_name}）"
                ));
            }
            Some((public, sig))
        }
        None => None,
    };

    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("定位安装包文件头失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut stream_verifier = match &verifier_bundle {
        Some((public, sig)) => Some(
            public
                .verify_stream(sig)
                .map_err(|e| format!("初始化签名流校验失败: {e}"))?,
        ),
        None => None,
    };
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取安装包失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(v) = stream_verifier.as_mut() {
            v.update(&buf[..n]);
        }
    }

    if let Some(v) = stream_verifier.as_mut() {
        v.finalize()
            .map_err(|e| format!("安装包二次 minisign 验签失败: {e}"))?;
    }

    if let Some(expected) = expected_sha256 {
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "安装包 SHA-256 二次校验不匹配（实际: {actual}，预期: {expected}）"
            ));
        }
    }
    Ok(())
}

/// 在当前进程退出前启动脱离等待进程，待主进程退出并释放文件锁后自动重启（Windows 上先运行安装器）。
pub fn spawn_restart_after_exit(
    prepared: &PreparedUpdate,
    download_dir: &Path,
    data_dir: &Path,
) -> Result<(), String> {
    match prepared {
        PreparedUpdate::ManualInstall { .. } => Ok(()),
        PreparedUpdate::InstalledInPlace { launch_target, .. } => {
            let _ = (download_dir, data_dir);
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::process::CommandExt;
                if !launch_target.join("Contents").join("Info.plist").is_file() {
                    return Err("新版应用包缺少 Contents/Info.plist，无法自动重启".to_string());
                }
                let pid = std::process::id().to_string();
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("pid=\"$1\"; app=\"$2\"; i=0; while kill -0 \"$pid\" 2>/dev/null && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i+1)); done; if kill -0 \"$pid\" 2>/dev/null; then exit 0; fi; exec /usr/bin/open -n \"$app\"")
                    .arg("opsbatch-relaunch")
                    .arg(&pid)
                    .arg(launch_target)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                // SAFETY: `pre_exec` 仅调用 POSIX 异步信号安全的 `setsid()` 使等待脚本脱离当前会话。
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                cmd.spawn()
                    .map(|_| ())
                    .map_err(|e| format!("启动自动重启进程失败: {e}"))
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                if !launch_target.is_file() {
                    return Err("新版 AppImage 不存在，无法自动重启".to_string());
                }
                let pid = std::process::id().to_string();
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("pid=\"$1\"; app=\"$2\"; i=0; while kill -0 \"$pid\" 2>/dev/null && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i+1)); done; if kill -0 \"$pid\" 2>/dev/null; then exit 0; fi; exec \"$app\"")
                    .arg("opsbatch-relaunch")
                    .arg(&pid)
                    .arg(launch_target)
                    // 清除旧 AppImage 运行时注入的环境，保证拉起新版时挂载新的镜像。
                    .env_remove("APPIMAGE")
                    .env_remove("APPDIR")
                    .env_remove("ARGV0")
                    .env_remove("OWD")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                // SAFETY: `pre_exec` 仅调用 POSIX 异步信号安全的 `setsid()` 使等待脚本脱离当前会话。
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                cmd.spawn()
                    .map(|_| ())
                    .map_err(|e| format!("启动自动重启进程失败: {e}"))
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = launch_target;
                Err("当前平台不支持就地重启流程".to_string())
            }
        }
        PreparedUpdate::InstallOnRestart {
            installer_path,
            launch_target,
        } => {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

                if !installer_path.is_file() {
                    return Err("更新安装程序文件缺失，请重新下载".to_string());
                }
                if !launch_target.is_file() {
                    return Err("当前应用程序可执行文件不存在".to_string());
                }
                std::fs::create_dir_all(download_dir)
                    .map_err(|e| format!("创建更新助手目录失败: {e}"))?;
                let current_exe =
                    std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
                let helper_exe =
                    download_dir.join(format!("opsbatch-updater-{}.exe", uuid::Uuid::new_v4()));
                std::fs::copy(&current_exe, &helper_exe)
                    .map_err(|e| format!("复制更新助手程序失败: {e}"))?;

                let mut installer_file = std::fs::File::open(installer_path)
                    .map_err(|e| format!("读取更新安装程序失败: {e}"))?;
                let expected_sha256 = sha256_hex_from_reader(&mut installer_file)?;
                drop(installer_file);

                let mut cmd = std::process::Command::new(&helper_exe);
                cmd.arg("--apply-update")
                    .arg("--wait-pid")
                    .arg(std::process::id().to_string())
                    .arg("--installer")
                    .arg(installer_path)
                    .arg("--launch")
                    .arg(launch_target)
                    .arg("--data-dir")
                    .arg(data_dir)
                    .arg("--expected-sha256")
                    .arg(expected_sha256)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
                if let Err(e) = cmd.spawn() {
                    let _ = std::fs::remove_file(&helper_exe);
                    return Err(format!("启动 Windows 更新助手失败: {e}"));
                }
                Ok(())
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (installer_path, launch_target, download_dir, data_dir);
                Err("仅 Windows 使用重启后安装流程".to_string())
            }
        }
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
struct ApplyUpdateArgs {
    wait_pid: u32,
    installer: PathBuf,
    launch: PathBuf,
    data_dir: PathBuf,
    expected_sha256: Option<String>,
}

/// 解析并校验 `--apply-update` 助手参数，仅接受合法 `data_dir/updates` 内的安装程序与 `opsbatch.exe` 目标。
#[cfg(any(target_os = "windows", test))]
fn parse_and_validate_helper_args(args: &[std::ffi::OsString]) -> Result<ApplyUpdateArgs, String> {
    let mut wait_pid: Option<u32> = None;
    let mut installer: Option<PathBuf> = None;
    let mut launch: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut expected_sha256: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let key = args[i].to_string_lossy();
        if i == 0 && !key.starts_with("--") {
            i += 1;
            continue;
        }
        match key.as_ref() {
            "--apply-update" => i += 1,
            "--wait-pid" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "缺少 --wait-pid 参数值".to_string())?;
                let parsed = val
                    .to_string_lossy()
                    .parse::<u32>()
                    .map_err(|_| "无效的 --wait-pid 进程号".to_string())?;
                if parsed == 0 {
                    return Err("--wait-pid 必须大于 0".to_string());
                }
                wait_pid = Some(parsed);
                i += 2;
            }
            "--installer" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "缺少 --installer 参数值".to_string())?;
                installer = Some(PathBuf::from(val));
                i += 2;
            }
            "--launch" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "缺少 --launch 参数值".to_string())?;
                launch = Some(PathBuf::from(val));
                i += 2;
            }
            "--data-dir" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "缺少 --data-dir 参数值".to_string())?;
                data_dir = Some(PathBuf::from(val));
                i += 2;
            }
            "--expected-sha256" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "缺少 --expected-sha256 参数值".to_string())?;
                let hex = val.to_string_lossy().trim().to_ascii_lowercase();
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("无效的 --expected-sha256 哈希值".to_string());
                }
                expected_sha256 = Some(hex);
                i += 2;
            }
            other => return Err(format!("未知的更新助手参数: {other}")),
        }
    }

    let wait_pid = wait_pid.ok_or_else(|| "缺少 --wait-pid 参数".to_string())?;
    let installer = installer.ok_or_else(|| "缺少 --installer 参数".to_string())?;
    let launch = launch.ok_or_else(|| "缺少 --launch 参数".to_string())?;
    let data_dir = data_dir.ok_or_else(|| "缺少 --data-dir 参数".to_string())?;

    let updates_dir = std::fs::canonicalize(data_dir.join("updates"))
        .map_err(|e| format!("更新目录无效: {e}"))?;
    let canonical_installer =
        std::fs::canonicalize(&installer).map_err(|e| format!("安装程序路径无效: {e}"))?;
    if !canonical_installer.starts_with(&updates_dir) || !canonical_installer.is_file() {
        return Err("安装程序不在受信任的 updates 目录中".to_string());
    }
    let inst_name = canonical_installer
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "安装程序文件名无效".to_string())?;
    let lower_inst = inst_name.to_ascii_lowercase();
    if inst_name.contains("..")
        || inst_name.contains('/')
        || inst_name.contains('\\')
        || !lower_inst.starts_with("opsbatch-")
        || !lower_inst.ends_with("-setup.exe")
    {
        return Err(format!("安装程序文件名不符合白名单规则: {inst_name}"));
    }

    let launch_name = launch
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "启动目标文件名无效".to_string())?;
    if !launch_name.eq_ignore_ascii_case("opsbatch.exe") {
        return Err(format!("禁止启动非 OpsBatch 可执行文件: {launch_name}"));
    }
    if !launch.parent().is_some_and(|p| p.is_dir()) {
        return Err("启动目标所在目录不存在".to_string());
    }

    Ok(ApplyUpdateArgs {
        wait_pid,
        installer: strip_windows_verbatim_prefix(&canonical_installer),
        launch: strip_windows_verbatim_prefix(&launch),
        data_dir: strip_windows_verbatim_prefix(&data_dir),
        expected_sha256,
    })
}

/// 按 Windows `CommandLineToArgvW` 规则将参数列表安全转义为命令行字符串。
#[cfg(any(target_os = "windows", test))]
fn format_windows_cmd_args(args: &[String]) -> String {
    let mut out = String::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let needs_quotes = arg.is_empty()
            || arg
                .chars()
                .any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n' || c == '\x0b');
        if !needs_quotes {
            out.push_str(arg);
            continue;
        }
        out.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(ch);
                backslashes = 0;
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
        out.push('"');
    }
    out
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const WAIT_OBJECT_0: u32 = 0;
    pub const WAIT_TIMEOUT: u32 = 0x0000_0102;
    pub const INFINITE: u32 = 0xFFFF_FFFF;
    pub const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    pub const SW_SHOWNORMAL: i32 = 1;
    pub const ERROR_INVALID_PARAMETER: u32 = 87;

    /// 完整匹配 Win32 `SHELLEXECUTEINFOW` C ABI 布局，未读取字段保留占位于此。
    #[allow(dead_code)]
    #[repr(C)]
    pub struct ShellExecuteInfoW {
        pub cb_size: u32,
        pub f_mask: u32,
        pub hwnd: *mut c_void,
        pub lp_verb: *const u16,
        pub lp_file: *const u16,
        pub lp_parameters: *const u16,
        pub lp_directory: *const u16,
        pub n_show: i32,
        pub h_inst_app: *mut c_void,
        pub lp_id_list: *mut c_void,
        pub lp_class: *const u16,
        pub hkey_class: *mut c_void,
        pub dw_hot_key: u32,
        pub h_icon_or_monitor: *mut c_void,
        pub h_process: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        pub fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        pub fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        pub fn CloseHandle(h_object: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
    }

    #[link(name = "shell32")]
    extern "system" {
        pub fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    pub struct HandleGuard(pub *mut c_void);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 为 Win32 API 返回的有效非空进程句柄，析构时仅释放一次。
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn wait_for_pid_exit(pid: u32, timeout_ms: u32) -> Result<(), String> {
        // SAFETY: `OpenProcess` 仅请求 `SYNCHRONIZE` 等待权限并检查空句柄返回。
        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // SAFETY: 读取当前线程上一次 Win32 错误码。
            let err = unsafe { GetLastError() };
            if err == ERROR_INVALID_PARAMETER {
                return Ok(());
            }
            return Err(format!("打开旧进程句柄失败 (error={err})"));
        }
        let _guard = HandleGuard(handle);
        // SAFETY: `handle` 为刚打开且持有至本作用域结束的有效进程句柄。
        let rc = unsafe { WaitForSingleObject(handle, timeout_ms) };
        match rc {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err("等待旧进程退出超时 (30s)".to_string()),
            other => Err(format!("等待旧进程退出异常: {other:#x}")),
        }
    }

    pub fn run_elevated_installer(
        installer: &Path,
        cmd_args: &str,
        work_dir: &Path,
    ) -> Result<u32, String> {
        let verb = to_wide_null(std::ffi::OsStr::new("runas"));
        let file = to_wide_null(installer.as_os_str());
        let params = to_wide_null(std::ffi::OsStr::new(cmd_args));
        let dir = to_wide_null(work_dir.as_os_str());
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: dir.as_ptr(),
            n_show: SW_SHOWNORMAL,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        // SAFETY: `info` 中所有宽字符串指针均指向本函数栈上存活至返回后的 `Vec<u16>`。
        let ok = unsafe { ShellExecuteExW(&mut info) };
        if ok == 0 {
            // SAFETY: 读取当前线程上一次 Win32 错误码。
            let err = unsafe { GetLastError() };
            return Err(format!("请求管理员提权运行安装程序失败 (error={err})"));
        }
        if info.h_process.is_null() {
            return Err("提权安装进程未返回进程句柄".to_string());
        }
        let _guard = HandleGuard(info.h_process);
        // SAFETY: `info.h_process` 为非空进程句柄，等待其安装结束并读取退出码。
        let wait_rc = unsafe { WaitForSingleObject(info.h_process, INFINITE) };
        if wait_rc != WAIT_OBJECT_0 {
            return Err(format!("等待提权安装进程结束失败: {wait_rc:#x}"));
        }
        let mut exit_code = 1u32;
        // SAFETY: `info.h_process` 仍有效，`exit_code` 为栈上可写 `u32`。
        let code_ok = unsafe { GetExitCodeProcess(info.h_process, &mut exit_code) };
        if code_ok == 0 {
            return Err("读取提权安装进程退出码失败".to_string());
        }
        Ok(exit_code)
    }
}

/// Windows `--apply-update` 离线更新助手主入口：等待旧进程退出 -> 静默安装（按需 UAC 提权）-> 拉起新版。
pub fn run_apply_update_helper(args: &[std::ffi::OsString]) -> i32 {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const ERROR_ELEVATION_REQUIRED: i32 = 740;
        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let parsed = match parse_and_validate_helper_args(args) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("invalid --apply-update arguments: {err}");
                return 1;
            }
        };
        let log_dir = &parsed.data_dir;
        crate::log::append_diagnostic_log(
            log_dir,
            "updater",
            &format!(
                "helper started wait_pid={} installer={} launch={}",
                parsed.wait_pid,
                parsed.installer.display(),
                parsed.launch.display()
            ),
        );

        if let Err(err) = win32::wait_for_pid_exit(parsed.wait_pid, 30_000) {
            crate::log::append_diagnostic_log(log_dir, "updater", &format!("abort: {err}"));
            return 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));

        // 仅允许共享读模式打开安装包并保持句柄存活至提权安装完成，阻止并发写或重命名替换（消除 TOCTOU）。
        let mut locked_installer = match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&parsed.installer)
        {
            Ok(file) => file,
            Err(err) => {
                crate::log::append_diagnostic_log(
                    log_dir,
                    "updater",
                    &format!("abort: lock installer failed: {err}"),
                );
                return 1;
            }
        };
        let pubkey = configured_pubkey();
        if let Err(err) = verify_locked_installer_stream(
            &mut locked_installer,
            &parsed.installer,
            parsed.expected_sha256.as_deref(),
            pubkey.as_deref(),
        ) {
            crate::log::append_diagnostic_log(
                log_dir,
                "updater",
                &format!("abort: verify installer failed: {err}"),
            );
            return 1;
        }

        let launch_dir = parsed
            .launch
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let inno_args = vec![
            "/SILENT".to_string(),
            "/SUPPRESSMSGBOXES".to_string(),
            "/NORESTART".to_string(),
            "/CLOSEAPPLICATIONS".to_string(),
            "/SP-".to_string(),
            format!("/DIR={}", launch_dir.display()),
        ];

        let install_code: Result<u32, String> = if dir_is_writable(&launch_dir) {
            match std::process::Command::new(&parsed.installer)
                .args(&inno_args)
                .status()
            {
                Ok(status) => Ok(status.code().unwrap_or(1) as u32),
                Err(err) if err.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED) => {
                    let arg_line = format_windows_cmd_args(&inno_args);
                    win32::run_elevated_installer(&parsed.installer, &arg_line, &launch_dir)
                }
                Err(err) => Err(format!("启动安装程序失败: {err}")),
            }
        } else {
            let arg_line = format_windows_cmd_args(&inno_args);
            win32::run_elevated_installer(&parsed.installer, &arg_line, &launch_dir)
        };
        // 安装进程结束后释放共享读句柄，再进行安装包及签名文件清理。
        drop(locked_installer);

        let relaunch = || {
            let _ = std::process::Command::new(&parsed.launch)
                .current_dir(&launch_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NEW_PROCESS_GROUP)
                .spawn();
        };

        match install_code {
            Ok(0) => {
                crate::log::append_diagnostic_log(
                    log_dir,
                    "updater",
                    "installer succeeded; relaunching OpsBatch",
                );
                let _ = std::fs::remove_file(&parsed.installer);
                let _ = std::fs::remove_file(format!("{}.sig", parsed.installer.display()));
                relaunch();
                0
            }
            Ok(code) => {
                crate::log::append_diagnostic_log(
                    log_dir,
                    "updater",
                    &format!("installer exited with code={code}; relaunching existing binary"),
                );
                relaunch();
                1
            }
            Err(err) => {
                crate::log::append_diagnostic_log(
                    log_dir,
                    "updater",
                    &format!("installer failed: {err}; relaunching existing binary"),
                );
                relaunch();
                1
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = args;
        eprintln!("--apply-update is only supported on Windows");
        1
    }
}

fn extract_version_from_asset_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("OpsBatch-")?;
    let end = rest
        .find("-macos-")
        .or_else(|| rest.find("-windows-"))
        .or_else(|| rest.find("-linux-"))?;
    let ver = &rest[..end];
    validate_release_tag(ver).ok()
}

#[cfg(any(target_os = "macos", test))]
fn cleanup_macos_bundle_siblings(app_dir: &Path) {
    let Some(parent) = app_dir.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".OpsBatch.app.backup.") || name.starts_with(".OpsBatch.app.new."))
            && entry.file_type().is_ok_and(|ft| ft.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// 启动时清理 `download_dir` 下遗留的更新助手、临时分片、解压暂存目录及不高于当前版本的旧安装包。
pub fn cleanup_update_artifacts(download_dir: &Path, current_version: &str) {
    if let Ok(entries) = std::fs::read_dir(download_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ft.is_dir() {
                if name.starts_with("staging-") || name.starts_with("mount-") {
                    let _ = std::fs::remove_dir_all(&path);
                }
            } else if ft.is_file() {
                if (name.starts_with("opsbatch-updater-") && name.ends_with(".exe"))
                    || name.ends_with(".part")
                {
                    let _ = std::fs::remove_file(&path);
                } else if let Some(ver) = extract_version_from_asset_name(&name) {
                    if !is_remote_version_newer(ver, current_version) {
                        let _ = std::fs::remove_file(&path);
                        let _ = std::fs::remove_file(format!("{}.sig", path.display()));
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    if let Ok(exe) = std::env::current_exe() {
        let canonical = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Ok(app_dir) = detect_macos_app_bundle(&canonical) {
            cleanup_macos_bundle_siblings(&app_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn make_temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "opsbatch-install-test-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn macos_bundle_detection_accepts_writable_app_and_rejects_unsafe_paths() {
        let root = make_temp_root("macos-detect");
        let _guard = TempDirGuard::new(root.clone());
        let exe = root
            .join("OpsBatch.app")
            .join("Contents")
            .join("MacOS")
            .join("opsbatch");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"bin").unwrap();

        let detected = detect_macos_app_bundle(&exe).unwrap();
        assert_eq!(detected, root.join("OpsBatch.app"));

        assert!(detect_macos_app_bundle(Path::new(
            "/Volumes/OpsBatch 1.1.0/OpsBatch.app/Contents/MacOS/opsbatch"
        ))
        .is_err());
        assert!(detect_macos_app_bundle(Path::new(
            "/private/var/folders/xx/AppTranslocation/1234/d/OpsBatch.app/Contents/MacOS/opsbatch"
        ))
        .is_err());
        assert!(detect_macos_app_bundle(Path::new("/usr/local/bin/opsbatch")).is_err());
    }

    #[test]
    fn tar_preflight_checks_reject_traversal_absolute_multi_root_and_hardlinks() {
        let mut root = None;
        validate_tar_list_entry("OpsBatch.app/", &mut root).unwrap();
        validate_tar_list_entry("./OpsBatch.app/Contents/Info.plist", &mut root).unwrap();
        assert_eq!(root.as_deref(), Some("OpsBatch.app"));

        let mut bad = None;
        assert!(validate_tar_list_entry("OpsBatch.app/../evil", &mut bad).is_err());
        let mut abs = None;
        assert!(validate_tar_list_entry("/etc/passwd", &mut abs).is_err());
        let mut non_app = None;
        assert!(validate_tar_list_entry("evil.txt", &mut non_app).is_err());
        let mut multi = Some("OpsBatch.app".to_string());
        assert!(validate_tar_list_entry("Other.app/Contents/Info.plist", &mut multi).is_err());

        assert!(validate_tar_verbose_entry("-rwxr-xr-x 0 user staff 100 OpsBatch.app/bin").is_ok());
        assert!(validate_tar_verbose_entry("drwxr-xr-x 0 user staff 0 OpsBatch.app/").is_ok());
        assert!(validate_tar_verbose_entry(
            "lrwxr-xr-x 0 user staff 0 OpsBatch.app/Contents/Resources/link -> ../MacOS/bin"
        )
        .is_ok());
        // 拒绝控制字符/换行注入与越界符号链接目标
        assert!(validate_tar_list_entry("OpsBatch.app/bad\nname", &mut None).is_err());
        assert!(validate_tar_list_entry("OpsBatch.app/bad\rname", &mut None).is_err());
        assert!(validate_tar_verbose_entry("smuggled-line-after-newline").is_err());
        assert!(validate_tar_verbose_entry(
            "lrwxr-xr-x 0 user staff 0 OpsBatch.app/Contents/evil -> ../../../etc/passwd"
        )
        .is_err());
        assert!(validate_tar_verbose_entry(
            "lrwxr-xr-x 0 user staff 0 OpsBatch.app/Contents/abs -> /etc/passwd"
        )
        .is_err());
        assert!(validate_tar_verbose_entry("hrw-r--r-- 0 user staff 0 a link to b").is_err());
        assert!(validate_tar_verbose_entry("crw-r--r-- 0 root wheel 0 dev").is_err());
        assert!(validate_tar_verbose_entry("prw-r--r-- 0 user staff 0 fifo").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn verify_macos_bundle_rejects_escaping_symlinks_and_missing_core_files() {
        let root = make_temp_root("bundle-verify");
        let _guard = TempDirGuard::new(root.clone());
        let app = root.join("OpsBatch.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        std::fs::write(app.join("Contents/Info.plist"), b"<plist/>").unwrap();
        std::fs::write(app.join("Contents/MacOS/opsbatch"), b"new-bin").unwrap();
        // 包内合法相对符号链接可通过校验
        std::os::unix::fs::symlink("../MacOS/opsbatch", app.join("Contents/Resources/runner"))
            .unwrap();
        verify_macos_app_bundle(&app).unwrap();

        // 逃逸出 .app 的相对符号链接必须被拒绝
        let evil_rel = app.join("Contents/Resources/escape");
        std::os::unix::fs::symlink("../../../outside", &evil_rel).unwrap();
        assert!(verify_macos_app_bundle(&app).is_err());
        let _ = std::fs::remove_file(&evil_rel);

        // 绝对路径符号链接必须被拒绝
        let evil_abs = app.join("Contents/Resources/abs");
        std::os::unix::fs::symlink("/etc/passwd", &evil_abs).unwrap();
        assert!(verify_macos_app_bundle(&app).is_err());
        let _ = std::fs::remove_file(&evil_abs);

        // 缺少 Info.plist 必须被拒绝
        std::fs::remove_file(app.join("Contents/Info.plist")).unwrap();
        assert!(verify_macos_app_bundle(&app).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn swap_macos_app_bundle_replaces_existing_and_cleans_backup() {
        let root = make_temp_root("bundle-swap");
        let _guard = TempDirGuard::new(root.clone());
        let apps_dir = root.join("Apps");
        let staging_dir = root.join("staging");
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::create_dir_all(&staging_dir).unwrap();

        let target_app = apps_dir.join("OpsBatch.app");
        std::fs::create_dir_all(target_app.join("Contents/MacOS")).unwrap();
        std::fs::write(target_app.join("Contents/MacOS/opsbatch"), b"v1").unwrap();

        let staged_app = staging_dir.join("OpsBatch.app");
        std::fs::create_dir_all(staged_app.join("Contents/MacOS")).unwrap();
        std::fs::write(staged_app.join("Contents/MacOS/opsbatch"), b"v2").unwrap();

        swap_macos_app_bundle(&staged_app, &target_app).unwrap();
        assert_eq!(
            std::fs::read(target_app.join("Contents/MacOS/opsbatch")).unwrap(),
            b"v2"
        );
        assert_eq!(std::fs::read_dir(&apps_dir).unwrap().count(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_app_tar_gz_installs_in_place_and_rejects_corrupt_or_escaping_archives() {
        let root = make_temp_root("macos-install");
        let _guard = TempDirGuard::new(root.clone());
        let apps_dir = root.join("Apps");
        let download_dir = root.join("updates");
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::create_dir_all(&download_dir).unwrap();

        // 安装旧版本 OpsBatch.app
        let target_app = apps_dir.join("OpsBatch.app");
        std::fs::create_dir_all(target_app.join("Contents/MacOS")).unwrap();
        std::fs::write(target_app.join("Contents/Info.plist"), b"old-plist").unwrap();
        std::fs::write(target_app.join("Contents/MacOS/opsbatch"), b"old-bin").unwrap();

        // 构建合法新版 .app.tar.gz
        let src_stage = root.join("src_good");
        let new_app = src_stage.join("OpsBatch.app");
        std::fs::create_dir_all(new_app.join("Contents/MacOS")).unwrap();
        std::fs::write(new_app.join("Contents/Info.plist"), b"new-plist").unwrap();
        std::fs::write(new_app.join("Contents/MacOS/opsbatch"), b"new-bin").unwrap();
        let archive = download_dir.join("OpsBatch-9.9.9-macos-aarch64.app.tar.gz");
        let status = std::process::Command::new("/usr/bin/tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["-C"])
            .arg(&src_stage)
            .arg("-czf")
            .arg(&archive)
            .arg("OpsBatch.app")
            .status()
            .unwrap();
        assert!(status.success());

        let prepared = install_macos_app_into(&archive, &target_app, &download_dir).unwrap();
        assert_eq!(
            prepared,
            PreparedUpdate::InstalledInPlace {
                launch_target: target_app.clone(),
                installer_path: archive.clone(),
            }
        );
        assert_eq!(
            std::fs::read(target_app.join("Contents/MacOS/opsbatch")).unwrap(),
            b"new-bin"
        );
        assert!(!archive.exists(), "成功安装后应删除源更新包");
        assert!(
            std::fs::read_dir(&apps_dir).unwrap().count() == 1,
            "替换后不应遗留 .backup/.new 目录"
        );
        assert!(
            std::fs::read_dir(&download_dir).unwrap().count() == 0,
            "替换后不应遗留 staging 目录"
        );

        // 含包外 symlink 逃逸的归档应被拒绝且不影响现有版本
        let src_evil = root.join("src_evil");
        let evil_app = src_evil.join("OpsBatch.app");
        std::fs::create_dir_all(evil_app.join("Contents/MacOS")).unwrap();
        std::fs::write(evil_app.join("Contents/Info.plist"), b"evil-plist").unwrap();
        std::fs::write(evil_app.join("Contents/MacOS/opsbatch"), b"evil-bin").unwrap();
        std::os::unix::fs::symlink("../../../etc/passwd", evil_app.join("Contents/bad_link"))
            .unwrap();
        let evil_archive = download_dir.join("OpsBatch-9.9.9-macos-aarch64.app.tar.gz");
        let status = std::process::Command::new("/usr/bin/tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["-C"])
            .arg(&src_evil)
            .arg("-czf")
            .arg(&evil_archive)
            .arg("OpsBatch.app")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(install_macos_app_into(&evil_archive, &target_app, &download_dir).is_err());
        assert_eq!(
            std::fs::read(target_app.join("Contents/MacOS/opsbatch")).unwrap(),
            b"new-bin",
            "失败时现有版本应保持原样"
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_appimage_detection_and_atomic_replacement_work() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_root("linux-appimage");
        let _guard = TempDirGuard::new(root.clone());
        assert!(detect_linux_appimage(None).is_err());
        assert!(detect_linux_appimage(Some(std::ffi::OsStr::new("relative.AppImage"))).is_err());

        let appimage = root.join("OpsBatch.AppImage");
        std::fs::write(&appimage, b"old-appimage").unwrap();
        std::fs::set_permissions(&appimage, std::fs::Permissions::from_mode(0o644)).unwrap();

        let detected = detect_linux_appimage(Some(appimage.as_os_str())).unwrap();
        assert_eq!(detected, std::fs::canonicalize(&appimage).unwrap());

        let downloaded = root.join("OpsBatch-9.9.9-linux-x86_64.AppImage");
        std::fs::write(&downloaded, b"new-appimage").unwrap();
        let prepared = install_linux_appimage_into(&downloaded, &detected).unwrap();
        assert!(matches!(prepared, PreparedUpdate::InstalledInPlace { .. }));
        assert_eq!(std::fs::read(&detected).unwrap(), b"new-appimage");
        let mode = std::fs::metadata(&detected).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, "替换后的 AppImage 必须保留可执行位");
        assert!(!downloaded.exists(), "成功替换后应删除已下载的更新包");
    }

    #[test]
    fn windows_detection_helper_arg_validation_and_cmdline_escaping_work() {
        let root = make_temp_root("win-helper");
        let _guard = TempDirGuard::new(root.clone());
        let data_dir = root.join("data dir");
        let updates_dir = data_dir.join("updates");
        let install_dir = root.join("Program Files").join("OpsBatch");
        std::fs::create_dir_all(&updates_dir).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        let installer = updates_dir.join("OpsBatch-9.9.9-windows-x86_64-setup.exe");
        let launch = install_dir.join("opsbatch.exe");
        std::fs::write(&installer, b"setup").unwrap();
        std::fs::write(&launch, b"exe").unwrap();

        assert_eq!(detect_windows_exe(&launch).unwrap(), launch);
        assert!(is_dev_target_exe(Path::new(
            r"C:\repo\target\debug\opsbatch.exe"
        )));

        let valid_args = vec![
            OsString::from("opsbatch-updater.exe"),
            OsString::from("--apply-update"),
            OsString::from("--wait-pid"),
            OsString::from("4242"),
            OsString::from("--installer"),
            installer.as_os_str().to_os_string(),
            OsString::from("--launch"),
            launch.as_os_str().to_os_string(),
            OsString::from("--data-dir"),
            data_dir.as_os_str().to_os_string(),
        ];
        let parsed = parse_and_validate_helper_args(&valid_args).unwrap();
        assert_eq!(parsed.wait_pid, 4242);
        assert_eq!(
            parsed.installer,
            strip_windows_verbatim_prefix(&std::fs::canonicalize(&installer).unwrap())
        );
        assert_eq!(parsed.launch, launch);

        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Program Files\OpsBatch\opsbatch.exe")),
            PathBuf::from(r"C:\Program Files\OpsBatch\opsbatch.exe")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\opsbatch.exe")),
            PathBuf::from(r"\\server\share\opsbatch.exe")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"C:\OpsBatch\opsbatch.exe")),
            PathBuf::from(r"C:\OpsBatch\opsbatch.exe")
        );

        // 拒绝不在 updates 目录下的安装器
        let outside = root.join("OpsBatch-9.9.9-windows-x86_64-setup.exe");
        std::fs::write(&outside, b"bad").unwrap();
        let mut bad_inst = valid_args.clone();
        bad_inst[5] = outside.as_os_str().to_os_string();
        assert!(parse_and_validate_helper_args(&bad_inst).is_err());

        // 拒绝非标准安装器文件名
        let other_exe = updates_dir.join("evil.exe");
        std::fs::write(&other_exe, b"bad").unwrap();
        let mut bad_name = valid_args.clone();
        bad_name[5] = other_exe.as_os_str().to_os_string();
        assert!(parse_and_validate_helper_args(&bad_name).is_err());

        // 拒绝非 opsbatch.exe 启动目标
        let bad_launch_path = install_dir.join("cmd.exe");
        let mut bad_launch = valid_args.clone();
        bad_launch[7] = bad_launch_path.as_os_str().to_os_string();
        assert!(parse_and_validate_helper_args(&bad_launch).is_err());

        // 验证带空格、引号和尾部反斜杠的 Windows 参数转义
        let formatted = format_windows_cmd_args(&[
            "/SILENT".into(),
            r#"/DIR=C:\Program Files\OpsBatch\"#.into(),
            r#"a"b"#.into(),
        ]);
        assert_eq!(
            formatted,
            r#"/SILENT "/DIR=C:\Program Files\OpsBatch\\" "a\"b""#
        );

        // 验证 --expected-sha256 参数校验与锁定流 SHA-256 + minisign 二次验签
        let mut file = std::fs::File::open(&installer).unwrap();
        let sha = sha256_hex_from_reader(&mut file).unwrap();
        let mut sha_args = valid_args.clone();
        sha_args.push(OsString::from("--expected-sha256"));
        sha_args.push(OsString::from(&sha));
        assert_eq!(
            parse_and_validate_helper_args(&sha_args)
                .unwrap()
                .expected_sha256
                .as_deref(),
            Some(sha.as_str())
        );
        verify_locked_installer_stream(&mut file, &installer, Some(&sha), None).unwrap();
        assert!(
            verify_locked_installer_stream(&mut file, &installer, Some(&"0".repeat(64)), None)
                .is_err()
        );
        // 使用 minisign 生成临时密钥对验证同目录 .sig 二次验签
        let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let inst_name = installer.file_name().unwrap().to_str().unwrap();
        let sig_box = minisign::sign(
            None,
            &kp.sk,
            std::io::Cursor::new(b"setup"),
            Some(&format!("file:{inst_name}")),
            None,
        )
        .unwrap();
        let pk_b64 = base64_encode_for_test(kp.pk.to_box().unwrap().to_string().as_bytes());
        let sig_b64 = base64_encode_for_test(sig_box.to_string().as_bytes());
        let sig_path = PathBuf::from(format!("{}.sig", installer.display()));
        std::fs::write(&sig_path, &sig_b64).unwrap();
        verify_locked_installer_stream(&mut file, &installer, Some(&sha), Some(&pk_b64)).unwrap();
        // 签名文件被篡改或缺失时必须拒绝
        std::fs::write(&sig_path, "invalid").unwrap();
        assert!(
            verify_locked_installer_stream(&mut file, &installer, Some(&sha), Some(&pk_b64))
                .is_err()
        );
        let _ = std::fs::remove_file(&sig_path);
    }

    fn base64_encode_for_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn cleanup_removes_stale_artifacts_but_keeps_newer_installers() {
        let root = make_temp_root("cleanup");
        let _guard = TempDirGuard::new(root.clone());
        let updates = root.join("updates");
        std::fs::create_dir_all(updates.join("staging-abc")).unwrap();
        std::fs::create_dir_all(updates.join("mount-def")).unwrap();
        std::fs::create_dir_all(updates.join("keep-dir")).unwrap();

        let helper = updates.join("opsbatch-updater-123.exe");
        let part = updates.join("OpsBatch-1.2.0-macos-aarch64.dmg.uuid.part");
        let old_pkg = updates.join("OpsBatch-1.0.4-windows-x86_64-setup.exe");
        let same_pkg = updates.join("OpsBatch-1.1.0-macos-aarch64.app.tar.gz");
        let newer_pkg = updates.join("OpsBatch-1.2.0-macos-aarch64.app.tar.gz");
        for p in [&helper, &part, &old_pkg, &same_pkg, &newer_pkg] {
            std::fs::write(p, b"data").unwrap();
        }

        let app = root.join("OpsBatch.app");
        std::fs::create_dir_all(&app).unwrap();
        let leftover_backup = root.join(".OpsBatch.app.backup.123");
        let leftover_new = root.join(".OpsBatch.app.new.456");
        std::fs::create_dir_all(&leftover_backup).unwrap();
        std::fs::create_dir_all(&leftover_new).unwrap();

        cleanup_update_artifacts(&updates, "1.1.0");
        cleanup_macos_bundle_siblings(&app);

        assert!(!updates.join("staging-abc").exists());
        assert!(!updates.join("mount-def").exists());
        assert!(updates.join("keep-dir").exists());
        assert!(!helper.exists());
        assert!(!part.exists());
        assert!(!old_pkg.exists());
        assert!(!same_pkg.exists());
        assert!(newer_pkg.exists(), "高于当前版本的已下载安装包不应被清理");
        assert!(!leftover_backup.exists());
        assert!(!leftover_new.exists());
    }
}
