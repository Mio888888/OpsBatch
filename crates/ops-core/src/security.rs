pub const SECRET_PLACEHOLDER: &str = "***keychain***";
pub const MAX_EXECUTION_CONCURRENCY: u32 = 32;
pub const MAX_EXECUTION_OUTPUT_BYTES: usize = 512 * 1024;
pub const MAX_RAG_SEARCH_LIMIT: i64 = 50;
pub const DEFAULT_RAG_SEARCH_LIMIT: i64 = 10;
pub const MAX_SFTP_TREE_NODES: usize = 2_000;

pub fn clamp_execution_concurrency(value: u32) -> u32 {
    value.clamp(1, MAX_EXECUTION_CONCURRENCY)
}

pub fn clamp_rag_limit(value: Option<i64>) -> i64 {
    value
        .unwrap_or(DEFAULT_RAG_SEARCH_LIMIT)
        .clamp(1, MAX_RAG_SEARCH_LIMIT)
}

pub fn truncate_output_lossy(output: String) -> String {
    if output.len() <= MAX_EXECUTION_OUTPUT_BYTES {
        return output;
    }
    let keep = MAX_EXECUTION_OUTPUT_BYTES.saturating_sub(96);
    let start = output.len().saturating_sub(keep);
    let trimmed = match output.get(start..) {
        Some(value) => value.to_string(),
        None => output
            .char_indices()
            .find(|(idx, _)| *idx >= start)
            .map(|(idx, _)| output[idx..].to_string())
            .unwrap_or_default(),
    };
    format!(
        "[OpsBatch: output truncated to last {} bytes]\n{}",
        keep, trimmed
    )
}

/// 对参数进行 POSIX 单引号转义（不做控制字符校验，供调用方已验证或任意文本包装场景使用）。
pub fn shell_quote_unchecked(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn shell_quote(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok("''".to_string());
    }
    if value.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err("路径包含非法控制字符".to_string());
    }
    Ok(shell_quote_unchecked(value))
}

pub fn reject_suspicious_local_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("path is empty".to_string());
    }
    if path.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err("path contains control characters".to_string());
    }
    Ok(())
}

/// 在 Unix 平台下显式将敏感文件权限收紧为 `0o600`（仅所有者可读写）。
#[cfg(unix)]
pub(crate) fn set_private_file_permissions(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub(crate) fn set_private_file_permissions(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// 尽最大努力清零内存中的敏感字符串（开启 `real-vault` 时委托 `zeroize`，否则使用 volatile 覆写）。
pub(crate) fn zeroize_string(secret: &mut String) {
    #[cfg(feature = "real-vault")]
    {
        zeroize::Zeroize::zeroize(secret);
    }
    #[cfg(not(feature = "real-vault"))]
    {
        // SAFETY: 对 `String` 底层字节缓冲执行易失性写零，写入范围严格限定在 `0..bytes.len()` 且不破坏 UTF-8（随后立即 `clear()`）。
        unsafe {
            let bytes = secret.as_bytes_mut();
            for byte in bytes.iter_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        secret.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes() {
        let quoted = shell_quote("/tmp/a'b; touch /tmp/pwned").unwrap();
        assert_eq!("'/tmp/a'\\''b; touch /tmp/pwned'", quoted);
    }

    #[test]
    fn shell_quote_rejects_control_characters() {
        assert!(shell_quote("/tmp/a\nwhoami").is_err());
    }

    #[test]
    fn concurrency_is_never_zero_or_unbounded() {
        assert_eq!(1, clamp_execution_concurrency(0));
        assert_eq!(MAX_EXECUTION_CONCURRENCY, clamp_execution_concurrency(500));
    }

    #[test]
    fn rag_limit_is_clamped() {
        assert_eq!(DEFAULT_RAG_SEARCH_LIMIT, clamp_rag_limit(None));
        assert_eq!(1, clamp_rag_limit(Some(-5)));
        assert_eq!(MAX_RAG_SEARCH_LIMIT, clamp_rag_limit(Some(999)));
    }
}
