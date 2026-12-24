//! Remote file editor window (M5-09): file mode (one file) and directory mode (file tree + switching files).

pub mod window;

/// Editor grammar for a file name (same table as `guessLanguage` in EditorWindow.tsx; unknown -> shell).
pub fn guess_language(file_name: Option<&str>) -> &'static str {
    let Some(name) = file_name else { return "bash" };
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "sh" | "bash" | "zsh" | "fish" => "bash",
        "py" => "python",
        "ps1" | "psm1" | "psd1" => "powershell",
        "js" | "jsx" => "javascript",
        "ts" | "tsx" => "typescript",
        "json" => "json",
        "html" => "html",
        "css" | "scss" => "css",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "md" => "markdown",
        "sql" => "sql",
        "xml" => "xml",
        "csv" => "text",
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "c" => "c",
        "cpp" => "cpp",
        _ => "bash",
    }
}

/// Last path component, ignoring a trailing slash.
pub fn base_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// 规范化远端路径（保留根目录 `/`），使单文件窗口与目录窗口对同一目标生成一致的标签。
fn normalize_window_path(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

/// 同一主机的同一路径统一窗口标签（不区分单文件/目录模式），避免双开冲突覆盖。
pub fn window_label(host_id: &str, _dir: bool, path: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (host_id, normalize_window_path(path)).hash(&mut h);
    format!("editor-{:x}", h.finish())
}

/// 严格校验远端字节流是否为无 NUL 字节的有效 UTF-8 文本，避免二进制或非 UTF-8 文件被有损替换后静默写回损毁。
pub fn decode_text(bytes: &[u8]) -> Result<String, &'static str> {
    if bytes.contains(&0) {
        return Err("检测到二进制文件（包含 NUL 字节），已切换为只读预览，禁止保存");
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| "文件不是有效的 UTF-8 文本，已切换为只读预览，禁止保存")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_table() {
        assert_eq!(guess_language(Some("deploy.SH")), "bash");
        assert_eq!(guess_language(Some("a.tsx")), "typescript");
        assert_eq!(guess_language(Some("a.yml")), "yaml");
        assert_eq!(guess_language(Some("main.rs")), "rust");
        assert_eq!(guess_language(Some("data.csv")), "text");
        assert_eq!(guess_language(Some("Makefile")), "bash");
        assert_eq!(guess_language(None), "bash");
    }

    #[test]
    fn names_and_labels() {
        assert_eq!(base_name("/etc/nginx/"), "nginx");
        assert_eq!(base_name("/etc/hosts"), "hosts");
        assert_eq!(base_name("/"), "/");
        assert_eq!(
            window_label("h1", false, "/a"),
            window_label("h1", false, "/a")
        );
        assert_eq!(
            window_label("h1", false, "/a"),
            window_label("h1", true, "/a/"),
            "同一路径在单文件与目录模式下应复用同一窗口标签"
        );
        assert_ne!(
            window_label("h1", false, "/a"),
            window_label("h2", false, "/a")
        );
    }

    #[test]
    fn decode_rejects_binary_and_invalid_utf8() {
        assert_eq!(decode_text("你好\n".as_bytes()).unwrap(), "你好\n");
        assert!(decode_text(b"abc\0def").is_err());
        assert!(decode_text(&[0xff, 0xfe, 0x61]).is_err());
    }
}
