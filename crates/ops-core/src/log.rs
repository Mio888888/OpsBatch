//! Global log (`app_logs` table + live `global-log` events) and the plain-text diagnostics file.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::Core;

pub const GLOBAL_LOG_TOPIC: &str = "global-log";
const MAX_FRONTEND_LOG_MESSAGE_CHARS: usize = 12_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppLogEntry {
    pub timestamp: String,
    pub level: String,
    pub source: String,
    pub message: String,
    pub origin: String,
}

/// Ensure the `app_logs` table exists and prune older rows to keep startup bounded.
pub fn init_app_logs_table(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp TEXT NOT NULL,
            level TEXT NOT NULL,
            source TEXT NOT NULL,
            message TEXT NOT NULL,
            origin TEXT NOT NULL DEFAULT 'backend'
        );
        CREATE INDEX IF NOT EXISTS idx_app_logs_time ON app_logs(timestamp);",
    )
    .map_err(|e| e.to_string())?;

    prune_app_logs(conn)
}

/// Keep only the newest 10,000 rows in `app_logs`.
pub fn prune_app_logs(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "DELETE FROM app_logs WHERE id < (
            SELECT id FROM app_logs ORDER BY id DESC LIMIT 1 OFFSET 9999
        );",
    )
    .map_err(|e| e.to_string())
}

/// Persist a log entry and broadcast it to every window.
pub fn emit_log(core: &Core, level: &str, source: &str, message: &str, origin: &str) {
    let sanitized = sanitize_log_message(message);
    emit_sanitized_log(core, level, source, sanitized, origin);
}

fn emit_sanitized_log(core: &Core, level: &str, source: &str, sanitized: String, origin: &str) {
    let timestamp = chrono::Local::now().format("%H:%M:%S%.3f").to_string();
    if let Ok(conn) = core.db.pool.get() {
        if let Ok(mut stmt) = conn.prepare_cached(
            "INSERT INTO app_logs (timestamp, level, source, message, origin) VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            let _ = stmt.execute(rusqlite::params![timestamp, level, source, &sanitized, origin]);
        }
    }
    let entry = AppLogEntry {
        timestamp,
        level: level.to_string(),
        source: source.to_string(),
        message: sanitized,
        origin: origin.to_string(),
    };
    core.emit(GLOBAL_LOG_TOPIC, &entry);
}

/// Recent entries in chronological order.
pub fn get_log_history(core: &Core, limit: Option<u32>) -> Result<Vec<AppLogEntry>, String> {
    let limit = limit.unwrap_or(500);
    let conn = core.db.pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT timestamp, level, source, message, origin FROM app_logs ORDER BY id DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map(rusqlite::params![limit], |row| {
            Ok(AppLogEntry {
                timestamp: row.get(0)?,
                level: row.get(1)?,
                source: row.get(2)?,
                message: row.get(3)?,
                origin: row.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut entries: Vec<AppLogEntry> = rows.filter_map(|r| r.ok()).collect();
    entries.reverse();
    Ok(entries)
}

pub fn clear_app_logs(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute("DELETE FROM app_logs", [])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn clear_log_history(core: &Core) -> Result<(), String> {
    let conn = core.db.pool.get().map_err(|e| e.to_string())?;
    clear_app_logs(&conn)
}

/// Log coming from the UI layer (was `emit_frontend_log`).
pub fn emit_frontend_log(core: &Core, level: &str, source: &str, message: &str) {
    let level = normalize_level(level);
    let source = normalize_source(source);
    let sanitized = sanitize_log_message(message);
    let message = truncate_frontend_log_message(&sanitized);
    // 已完成脱敏与长度截断，直接写入日志与诊断文件，避免重复多轮正则扫描。
    if matches!(level, "error" | "warn") {
        let diag_source = format!("frontend.{source}");
        emit_sanitized_log(core, level, &source, message.clone(), "frontend");
        append_sanitized_diagnostic_log(core.data_dir(), &diag_source, &message);
    } else {
        emit_sanitized_log(core, level, &source, message, "frontend");
    }
}

fn truncate_chars(message: &str, max_chars: usize) -> String {
    if message.len() <= max_chars {
        return message.to_string();
    }
    match message.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => message[..byte_idx].to_string(),
        None => message.to_string(),
    }
}

fn truncate_frontend_log_message(message: &str) -> String {
    truncate_chars(message, MAX_FRONTEND_LOG_MESSAGE_CHARS)
}

fn normalize_level(level: &str) -> &'static str {
    match level {
        "error" => "error",
        "warn" => "warn",
        "success" => "success",
        _ => "info",
    }
}

fn normalize_source(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        "system".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

// ---- diagnostics file ----

fn format_single_line_diagnostic(message: &str) -> String {
    if !message.contains(['\r', '\n']) && message.len() <= 2000 {
        return message.to_string();
    }
    let replaced = message.replace(['\r', '\n'], " ");
    truncate_chars(&replaced, 2000)
}

fn redact_diagnostic_message(message: &str) -> String {
    let sanitized = sanitize_log_message(message);
    format_single_line_diagnostic(&sanitized)
}

const MAX_LOG_MESSAGE_CHARS: usize = 12000;

fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

/// Mask bearer tokens, API keys, tokens, passwords, secrets, passphrases, access keys and private keys
/// before a message is stored or shown (port of `sanitizeLogMessage` in `utils/globalLogger.ts`), then cap it
/// at 12 000 characters.
pub fn sanitize_log_message(message: &str) -> String {
    use regex::Regex;
    use std::borrow::Cow;
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[(Regex, &str); 9]> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            (Regex::new(r#"(?i)(Bearer\s+)[^\s"']+"#).unwrap(), "${1}***"),
            (
                Regex::new(
                    r#"(?i)("(?:[^"]*)(?:api[_-]?key|apikey|access[_-]?key|accesskey|private[_-]?key|privatekey|token|password|passphrase|secret)[^"]*"\s*:\s*")[^"]*(")"#,
                )
                .unwrap(),
                "${1}***${2}",
            ),
            // 双引号包裹键值：`password="my secret"`
            (
                Regex::new(
                    r#"(?i)((?:api[_-]?key|apikey|access[_-]?key|private[_-]?key|token|password|passphrase|secret)\s*[:=]\s*")[^"]*(")"#,
                )
                .unwrap(),
                "${1}***${2}",
            ),
            // 单引号包裹键值：`token='my secret'`
            (
                Regex::new(
                    r#"(?i)((?:api[_-]?key|apikey|access[_-]?key|private[_-]?key|token|password|passphrase|secret)\s*[:=]\s*')[^']*(')"#,
                )
                .unwrap(),
                "${1}***${2}",
            ),
            // 无引号键值：`password=hunter2`
            (
                Regex::new(
                    r#"(?i)((?:api[_-]?key|apikey|access[_-]?key|private[_-]?key|token|password|passphrase|secret)\s*[:=]\s*)[^\s,"']+"#,
                )
                .unwrap(),
                "${1}***",
            ),
            (
                Regex::new(
                    r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                )
                .unwrap(),
                "[REDACTED PRIVATE KEY]",
            ),
            // 兜底脱敏缺少结束分隔符的截断 PEM 私钥
            (
                Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*").unwrap(),
                "[REDACTED PRIVATE KEY]",
            ),
            (
                Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://[^:/\s@]+):[^@/\s]+@").unwrap(),
                "${1}:***@",
            ),
            // 补充脱敏不含冒号的单 Token URL（例如 https://ghp_xxx@github.com/org/repo.git）
            (
                Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://)[^:/\s@]+@").unwrap(),
                "${1}***@",
            ),
        ]
    });
    fn apply<'a>(out: &mut Cow<'a, str>, (re, replacement): &(Regex, &str)) {
        if let Cow::Owned(replaced) = re.replace_all(out, *replacement) {
            *out = Cow::Owned(replaced);
        }
    }
    let mut out = Cow::Borrowed(message);
    // 快速短路预检：常规纯文本日志无需顺序扫描全部正则。
    if contains_ascii_ci(&out, b"bearer") {
        apply(&mut out, &patterns[0]);
    }
    if out.contains([':', '='])
        && (contains_ascii_ci(&out, b"api")
            || contains_ascii_ci(&out, b"token")
            || contains_ascii_ci(&out, b"password")
            || contains_ascii_ci(&out, b"passphrase")
            || contains_ascii_ci(&out, b"secret")
            || contains_ascii_ci(&out, b"access")
            || contains_ascii_ci(&out, b"private"))
    {
        apply(&mut out, &patterns[1]);
        apply(&mut out, &patterns[2]);
        apply(&mut out, &patterns[3]);
        apply(&mut out, &patterns[4]);
    }
    if out.contains("-----BEGIN ") {
        apply(&mut out, &patterns[5]);
        apply(&mut out, &patterns[6]);
    }
    if out.contains("://") && out.contains('@') {
        apply(&mut out, &patterns[7]);
        apply(&mut out, &patterns[8]);
    }
    truncate_chars(&out, MAX_LOG_MESSAGE_CHARS)
}

const MAX_DIAGNOSTICS_LOG_BYTES: u64 = 5 * 1024 * 1024;
static DIAGNOSTIC_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Append one line to `<data_dir>/opsbatch-diagnostics.log`, rotating at 5 MiB.
pub fn append_diagnostic_log(data_dir: &Path, source: &str, message: &str) {
    let redacted = redact_diagnostic_message(message);
    append_sanitized_diagnostic_log(data_dir, source, &redacted);
}

fn append_sanitized_diagnostic_log(data_dir: &Path, source: &str, message: &str) {
    let message = format_single_line_diagnostic(message);
    let _guard = DIAGNOSTIC_LOG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if std::fs::create_dir_all(data_dir).is_err() {
        return;
    }
    let path = data_dir.join("opsbatch-diagnostics.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_DIAGNOSTICS_LOG_BYTES) {
        let rotated = data_dir.join("opsbatch-diagnostics.log.1");
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(&path, &rotated);
    }
    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(&path) {
        let _ = crate::security::set_private_file_permissions(&path);
        let _ = writeln!(file, "{timestamp} [{source}] {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_values_are_masked_in_log_messages() {
        assert_eq!(
            sanitize_log_message("Bearer abc123 token=secret password: hunter2 api_key = live-key"),
            "Bearer *** token=*** password: *** api_key = ***"
        );
        assert_eq!(
            sanitize_log_message(
                r#"{"vncPassword":"secret","proxyPassword":"proxy-secret","apiKey":"live-key"}"#
            ),
            r#"{"vncPassword":"***","proxyPassword":"***","apiKey":"***"}"#
        );
        assert_eq!(
            sanitize_log_message("https://ghp_secret@github.com/org/repo.git and -----BEGIN RSA PRIVATE KEY-----\nMIIE"),
            "https://***@github.com/org/repo.git and [REDACTED PRIVATE KEY]"
        );
        assert_eq!(
            sanitize_log_message(
                r#"password="my secret" token='abc def' secret=s1 passphrase="pp 2" access_key='ak3' private-key=pk4"#
            ),
            r#"password="***" token='***' secret=*** passphrase="***" access_key='***' private-key=***"#
        );
        assert_eq!(
            sanitize_log_message(
                r#"{"clientSecret":"s1","accessKey":"ak1","privateKey":"pk1","passphrase":"pp1"}"#
            ),
            r#"{"clientSecret":"***","accessKey":"***","privateKey":"***","passphrase":"***"}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn diagnostics_log_uses_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("opsbatch-diag-perm-{}", uuid::Uuid::new_v4()));
        append_diagnostic_log(&dir, "t", "hello");
        let mode = std::fs::metadata(dir.join("opsbatch-diagnostics.log"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_diagnostics_keep_their_tail_but_are_capped() {
        let long = format!("rdp.ai.parse\n{}\nend-marker", "x".repeat(6000));
        assert!(sanitize_log_message(&long).ends_with("end-marker"));
        assert_eq!(
            sanitize_log_message(&"y".repeat(20000)).chars().count(),
            12000
        );
    }

    #[test]
    fn frontend_logs_are_masked_persisted_and_written_to_the_diagnostics_file() {
        let core = Core::open_temp("frontend-log").unwrap();
        emit_frontend_log(&core, "error", "ui.test", "login failed password=hunter2");
        emit_frontend_log(&core, "info", "ui.test", "just info");
        let history = get_log_history(&core, Some(10)).unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|e| e.origin == "frontend"));
        assert_eq!(history[0].message, "login failed password=***");
        let diag =
            std::fs::read_to_string(core.data_dir().join("opsbatch-diagnostics.log")).unwrap();
        assert!(
            diag.contains("[frontend.ui.test] login failed password=***")
                && !diag.contains("hunter2")
                && !diag.contains("just info")
        );
    }

    #[test]
    fn clear_app_logs_deletes_persisted_rows() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory db");
        init_app_logs_table(&conn).expect("init app log table");
        conn.execute(
            "INSERT INTO app_logs (timestamp, level, source, message, origin) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params!["10:00:00.000", "info", "system", "hello", "backend"],
        )
        .expect("insert app log");

        clear_app_logs(&conn).expect("clear app logs");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM app_logs", [], |row| row.get(0))
            .expect("count");
        assert_eq!(0, count);
    }

    #[test]
    fn frontend_log_truncation_keeps_long_parser_diagnostics() {
        let message = format!("rdp.ai.parse\n{}\nend-marker", "x".repeat(6000));
        assert!(truncate_frontend_log_message(&message).ends_with("end-marker"));
    }

    #[test]
    fn emit_log_persists_and_broadcasts() {
        let core = Core::open_temp("log").unwrap();
        let rx = core.events.subscribe(GLOBAL_LOG_TOPIC);
        emit_log(&core, "info", "system", "hello", "backend");
        let ev = rx.try_recv().expect("event");
        let entry: AppLogEntry = ev.parse().unwrap();
        assert_eq!(entry.message, "hello");
        let history = get_log_history(&core, None).unwrap();
        assert!(history.iter().any(|e| e.message == "hello"));
        emit_frontend_log(&core, "bogus", "  ", "from ui");
        let last = get_log_history(&core, Some(1)).unwrap().pop().unwrap();
        assert_eq!(
            (
                last.level.as_str(),
                last.source.as_str(),
                last.origin.as_str()
            ),
            ("info", "system", "frontend")
        );
    }

    #[test]
    fn diagnostics_are_single_line() {
        let dir = std::env::temp_dir().join(format!("opsbatch-diag-{}", uuid::Uuid::new_v4()));
        append_diagnostic_log(&dir, "t", "a\nb\r\nc");
        let text = std::fs::read_to_string(dir.join("opsbatch-diagnostics.log")).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("[t] a b  c"));
    }
}
