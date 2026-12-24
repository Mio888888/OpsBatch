use crate::db::Database;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DangerRule {
    pub id: String,
    pub name: String,
    pub pattern: String,
    pub enabled: bool,
    pub is_builtin: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FontFamilyInfo {
    pub family: String,
    pub styles: Vec<String>,
}
fn builtin_danger_rules() -> &'static [(&'static str, String, &'static str)] {
    static BUILTIN: std::sync::OnceLock<Vec<(&'static str, String, &'static str)>> =
        std::sync::OnceLock::new();
    BUILTIN.get_or_init(|| {
        let rm_flags = r"(?:--?[a-zA-Z0-9_-]+\s+)*(?:-[a-zA-Z]*[rR][a-zA-Z]*f[a-zA-Z]*|-[a-zA-Z]*f[a-zA-Z]*[rR][a-zA-Z]*|(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*f[a-zA-Z]*|--force)|(?:-[a-zA-Z]*f[a-zA-Z]*|--force)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive))(?:\s+--?[a-zA-Z0-9_-]+)*";
        let rm_danger_prefix =
            format!(r"(?:^|[\s;|&(])(?:sudo\s+)?(?:/usr/bin/|/bin/)?rm\s+{rm_flags}\s+['\x22]?");
        vec![
            ("rm -rf /", format!(r"{rm_danger_prefix}/"), r"rm\s+-rf\s+/"),
            ("rm -rf ~", format!(r"{rm_danger_prefix}~"), r"rm\s+-rf\s+~"),
            ("rm -rf (危险路径)", format!(r"{rm_danger_prefix}[/.*~]"), r"rm\s+-rf\s+[/.*~]"),
            ("fork bomb", r":\(\)\{\s*:\|:\&\s*\}\s*;".to_string(), r":\(\)\{\s*:\|:\&\s*\}\s*;"),
            ("dd overwrite", r"\bdd\s+(?:[^\n;|&]*\s)?(?:if=|of=/dev/)".to_string(), r"dd\s+if="),
            ("mkfs", r"\bmkfs(?:\.|\s+-t\s+)".to_string(), r"mkfs\."),
            ("/dev/sda redirect", r"(?:>|tee\s+(?:-a\s+)?)\s*/dev/(?:sd[a-z]|nvme\d+n\d+|vd[a-z]|hd[a-z]|xvd[a-z])".to_string(), r">\s*/dev/sda"),
            ("chmod 777 /", r"\bchmod\s+(?:-R\s+0?777|0?777\s+-R|-R\s+a\+rwx)\s+/".to_string(), r"chmod\s+-R\s+777\s+/"),
            ("chown /", r"\bchown\s+-R\s+[\w.:-]+\s+/".to_string(), r"chown\s+-R\s+\w+\s+/"),
            ("shutdown", r"\bshutdown\s+".to_string(), r"shutdown\s+"),
            ("reboot", r"\breboot\b".to_string(), r"reboot\b"),
            ("init 0/6", r"\binit\s+[06]\b".to_string(), r"init\s+[06]\b"),
            ("drop database", r"(?i)\bdrop\s+(?:database|schema)\b".to_string(), r"(?:DROP|drop)\s+(?:DATABASE|database|SCHEMA|schema)"),
            ("truncate table", r"(?i)\btruncate\s+(?:table\s+)?\w".to_string(), r"(?:TRUNCATE|truncate)\s+(?:TABLE|table)?\s*\w"),
            ("systemctl stop critical", r"\bsystemctl\s+(?:stop|disable|mask)\s+(?:--now\s+)?(?:sshd|nginx|docker|firewalld|NetworkManager|systemd)\b".to_string(), r"systemctl\s+(?:stop|disable|mask)\s+(?:sshd|nginx|docker|firewalld|NetworkManager|systemd)\b"),
            ("iptables flush", r"\b(?:iptables\s+(?:-F|--flush)|nft\s+flush\s+ruleset)".to_string(), r"iptables\s+-F"),
            ("rm -rf var/log", format!(r"(?:^|[\s;|&(])(?:sudo\s+)?(?:/usr/bin/|/bin/)?rm\s+{rm_flags}\s+/var/log"), r"rm\s+-rf\s+/var/log"),
            ("wipefs", r"\bwipefs\s+-a".to_string(), r"wipefs\s+-a"),
            ("> /etc/passwd", r"(?:>|tee\s+(?:-a\s+)?)\s*/etc/passwd".to_string(), r">\s*/etc/passwd"),
            ("mv /* /dev/null", r"\bmv\s+/\S*\s+/dev/null".to_string(), r"mv\s+/\S*\s+/dev/null"),
        ]
    })
}

pub async fn list_danger_rules(db: &Database) -> Result<Vec<DangerRule>, String> {
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<Vec<DangerRule>, String> {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, name, pattern, enabled, is_builtin FROM danger_rules ORDER BY is_builtin DESC, name",
            )
            .map_err(|e| e.to_string())?;
        let mut rules = stmt
            .query_map([], |row| {
                Ok(DangerRule {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    pattern: row.get(2)?,
                    enabled: row.get::<_, i32>(3)? == 1,
                    is_builtin: row.get::<_, i32>(4)? == 1,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);

        let builtin = builtin_danger_rules();
        let mut updates: Vec<(usize, &str)> = Vec::new();
        for (idx, rule) in rules.iter_mut().enumerate() {
            if !rule.is_builtin {
                continue;
            }
            if let Some((_, hardened, legacy)) = builtin.iter().find(|(name, _, _)| *name == rule.name)
            {
                if rule.pattern == *legacy && rule.pattern != *hardened {
                    rule.pattern = hardened.clone();
                    updates.push((idx, hardened.as_str()));
                }
            }
        }

        let missing: Vec<(&str, &str)> = builtin
            .iter()
            .filter(|(name, _, _)| !rules.iter().any(|r| r.is_builtin && r.name == *name))
            .map(|(name, pattern, _)| (*name, pattern.as_str()))
            .collect();

        if !missing.is_empty() || !updates.is_empty() {
            // 使用单次事务与复用语句合并所有内置规则同步更新与补插，减少 SQLite fsync 次数。
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            if !updates.is_empty() {
                let mut upd = tx
                    .prepare("UPDATE danger_rules SET pattern = ?1 WHERE id = ?2")
                    .map_err(|e| e.to_string())?;
                for &(idx, hardened) in &updates {
                    let _ = upd.execute(params![hardened, &rules[idx].id]);
                }
            }
            if !missing.is_empty() {
                let mut ins = tx
                    .prepare("INSERT INTO danger_rules (id, name, pattern, enabled, is_builtin) VALUES (?1, ?2, ?3, 1, 1)")
                    .map_err(|e| e.to_string())?;
                for (name, pattern) in &missing {
                    let id = uuid::Uuid::new_v4().to_string();
                    let _ = ins.execute(params![id, name, pattern]);
                }
            }
            tx.commit().map_err(|e| e.to_string())?;

            let mut stmt2 = conn
                .prepare_cached(
                    "SELECT id, name, pattern, enabled, is_builtin FROM danger_rules ORDER BY is_builtin DESC, name",
                )
                .map_err(|e| e.to_string())?;
            return stmt2
                .query_map([], |row| {
                    Ok(DangerRule {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        pattern: row.get(2)?,
                        enabled: row.get::<_, i32>(3)? == 1,
                        is_builtin: row.get::<_, i32>(4)? == 1,
                    })
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string());
        }

        Ok(rules)
    })
    .await?
}
pub async fn add_danger_rule(
    db: &Database,
    name: String,
    pattern: String,
) -> Result<String, String> {
    // Validate regex
    regex::Regex::new(&pattern).map_err(|e| format!("无效的正则表达式: {}", e))?;
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO danger_rules (id, name, pattern, enabled, is_builtin) VALUES (?1, ?2, ?3, 1, 0)",
            params![id, name, pattern],
        )
        .map_err(|e| e.to_string())?;
        Ok(id)
    })
    .await?
}
pub async fn delete_danger_rule(db: &Database, id: String) -> Result<(), String> {
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "DELETE FROM danger_rules WHERE id=?1 AND is_builtin=0",
            params![id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await?
}
pub async fn toggle_danger_rule(db: &Database, id: String, enabled: bool) -> Result<(), String> {
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE danger_rules SET enabled=?1 WHERE id=?2",
            params![enabled as i32, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await?
}

// ===== General Settings =====
pub async fn get_general_settings(db: &Database) -> Result<HashMap<String, String>, String> {
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<HashMap<String, String>, String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare_cached("SELECT key, value FROM general_settings")
            .map_err(|e| e.to_string())?;
        let settings = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(settings)
    })
    .await?
}
pub async fn save_general_settings(
    db: &Database,
    settings: HashMap<String, String>,
) -> Result<(), String> {
    let pool = db.pool.clone();
    crate::rt::run_blocking(move || -> Result<(), String> {
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO general_settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2")
                .map_err(|e| e.to_string())?;
            for (key, value) in &settings {
                stmt.execute(params![key, value]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    })
    .await?
}
pub async fn list_system_font_families() -> Result<Vec<FontFamilyInfo>, String> {
    crate::rt::run_blocking(|| {
        let mut families: HashMap<String, BTreeSet<String>> = HashMap::new();
        collect_platform_font_families(&mut families);
        for dir in font_search_dirs() {
            collect_font_files(&dir, &mut families);
        }
        font_family_infos(families)
    })
    .await
}

#[cfg(target_os = "macos")]
fn collect_platform_font_families(families: &mut HashMap<String, BTreeSet<String>>) {
    collect_macos_font_families(families);
}

#[cfg(not(target_os = "macos"))]
fn collect_platform_font_families(_families: &mut HashMap<String, BTreeSet<String>>) {}

#[cfg(target_os = "macos")]
fn collect_macos_font_families(families: &mut HashMap<String, BTreeSet<String>>) {
    let Ok(output) = Command::new("/usr/bin/atsutil")
        .args(["fonts", "-list"])
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines().skip(1) {
        if let Some((family, style)) = parse_macos_font_name(line.trim()) {
            add_font_style(families, family, style);
        }
    }
}

#[cfg(target_os = "macos")]
fn parse_macos_font_name(name: &str) -> Option<(String, String)> {
    let normalized = name.replace('-', " ");
    let mut parts: Vec<&str> = normalized.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }

    let mut style_parts = Vec::new();
    while parts.last().is_some_and(|part| is_font_style_token(part)) {
        if let Some(part) = parts.pop() {
            style_parts.push(part);
        }
    }
    style_parts.reverse();

    let family = parts.join(" ");
    if family.is_empty() {
        None
    } else {
        let style = if style_parts.is_empty() {
            "Regular".to_string()
        } else {
            style_parts.join(" ")
        };
        Some((family, style))
    }
}

#[cfg(target_os = "macos")]
fn is_font_style_token(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "regular"
            | "roman"
            | "bold"
            | "bolditalic"
            | "boldoblique"
            | "italic"
            | "oblique"
            | "medium"
            | "semibold"
            | "semibolditalic"
            | "semilight"
            | "semilightitalic"
            | "demibold"
            | "demibolditalic"
            | "extrabold"
            | "extrabolditalic"
            | "light"
            | "lightitalic"
            | "extralight"
            | "extralightitalic"
            | "ultralight"
            | "ultralightitalic"
            | "thin"
            | "black"
            | "heavy"
            | "book"
            | "condensed"
            | "expanded"
            | "narrow"
    )
}

fn font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(windir) = std::env::var_os("WINDIR") {
            dirs.push(PathBuf::from(windir).join("Fonts"));
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local_app_data).join("Microsoft/Windows/Fonts"));
        }
    }

    #[cfg(target_os = "linux")]
    {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            dirs.push(home.join(".fonts"));
            dirs.push(home.join(".local/share/fonts"));
        }
    }

    dirs
}

const MAX_FONT_SCAN_DEPTH: usize = 8;

fn collect_font_files(dir: &Path, families: &mut HashMap<String, BTreeSet<String>>) {
    let mut visited = HashSet::new();
    collect_font_files_inner(dir, families, 0, &mut visited);
}

fn collect_font_files_inner(
    dir: &Path,
    families: &mut HashMap<String, BTreeSet<String>>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) {
    if depth > MAX_FONT_SCAN_DEPTH {
        return;
    }
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_font_files_inner(&path, families, depth + 1, visited);
            continue;
        }
        if is_font_file(&path) {
            if let Some((family, style)) = font_from_path(&path) {
                add_font_style(families, family, style);
            }
        }
    }
}

fn is_font_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()).map(|ext| ext.to_ascii_lowercase()),
        Some(ext) if matches!(ext.as_str(), "ttf" | "ttc" | "otf" | "otc")
    )
}

fn font_from_path(path: &Path) -> Option<(String, String)> {
    let stem = path.file_stem()?.to_string_lossy();
    let mut name = stem
        .replace(['_', '-'], " ")
        .replace("Nerd Font Complete", "Nerd Font");

    let mut style = "Regular".to_string();
    for suffix in FONT_STYLE_SUFFIXES {
        if let Some(stripped) = name.strip_suffix(*suffix) {
            name = stripped.to_string();
            style = suffix.trim().to_string();
            break;
        }
    }

    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some((trimmed.to_string(), style))
    }
}

const FONT_STYLE_SUFFIXES: &[&str] = &[
    " Bold Italic",
    " BoldItalic",
    " Bold Oblique",
    " BoldOblique",
    " Extra Light Italic",
    " ExtraLightItalic",
    " Extra Light",
    " ExtraLight",
    " Ultra Light Italic",
    " UltraLightItalic",
    " Ultra Light",
    " UltraLight",
    " Semi Bold Italic",
    " SemiBoldItalic",
    " Semi Bold",
    " SemiBold",
    " Semibold",
    " Semi Light Italic",
    " SemiLightItalic",
    " Semi Light",
    " SemiLight",
    " Light Italic",
    " LightItalic",
    " Demi Bold Italic",
    " DemiBoldItalic",
    " Demi Bold",
    " DemiBold",
    " Extra Bold Italic",
    " ExtraBoldItalic",
    " Extra Bold",
    " ExtraBold",
    " Mono Regular",
    " Regular",
    " Bold",
    " Italic",
    " Medium",
    " Light",
    " Thin",
    " Black",
    " Heavy",
    " Condensed",
    " Expanded",
];

fn add_font_style(families: &mut HashMap<String, BTreeSet<String>>, family: String, style: String) {
    let normalized_family = strip_font_style_suffix(&family);
    let family = normalized_family.trim();
    if family.is_empty() {
        return;
    }
    let style = normalize_font_style(&style);
    families
        .entry(family.to_string())
        .or_default()
        .insert(style);
}

fn strip_font_style_suffix(family: &str) -> String {
    static LOWER_SUFFIXES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let suffixes = LOWER_SUFFIXES.get_or_init(|| {
        FONT_STYLE_SUFFIXES
            .iter()
            .map(|suffix| format!(" {}", suffix.trim().to_ascii_lowercase()))
            .collect()
    });
    let original = family.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut normalized = original.replace(['-', '_'], " ");

    loop {
        let lower = normalized.to_ascii_lowercase();
        let Some(marker) = suffixes
            .iter()
            .find(|suffix| lower.ends_with(suffix.as_str()))
        else {
            break;
        };
        if normalized.len() <= marker.len() {
            break;
        }
        normalized.truncate(normalized.len() - marker.len());
        while normalized.ends_with(char::is_whitespace) {
            normalized.pop();
        }
    }

    if normalized.trim().is_empty() {
        original
    } else {
        normalized.trim().to_string()
    }
}

fn normalize_font_style(style: &str) -> String {
    let style = style.trim();
    if style.is_empty() {
        "Regular".to_string()
    } else {
        style.to_string()
    }
}

fn font_family_infos(families: HashMap<String, BTreeSet<String>>) -> Vec<FontFamilyInfo> {
    let mut infos: Vec<FontFamilyInfo> = families
        .into_iter()
        .map(|(family, styles)| {
            let mut styles: Vec<String> = styles.into_iter().collect();
            if styles.is_empty() {
                styles.push("Regular".to_string());
            }
            styles.sort_by(|a, b| {
                font_style_rank(a)
                    .cmp(&font_style_rank(b))
                    .then_with(|| a.cmp(b))
            });
            FontFamilyInfo { family, styles }
        })
        .collect();
    infos.sort_by_cached_key(|a| a.family.to_lowercase());
    infos
}

fn font_style_rank(style: &str) -> u8 {
    match style.to_ascii_lowercase().as_str() {
        "regular" | "roman" => 0,
        "medium" => 1,
        "semibold" | "semi bold" | "semilight" | "semi light" | "demibold" | "demi bold" => 2,
        "bold" => 3,
        "italic" | "oblique" | "lightitalic" | "light italic" => 4,
        "bold italic" | "bolditalic" | "semibolditalic" | "semi bold italic"
        | "semilightitalic" | "semi light italic" => 5,
        "light" => 6,
        "thin" => 7,
        _ => 8,
    }
}
fn resolve_comparable_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent_ref = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent_ref) {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

fn is_active_database_target(data_dir: &Path, dest_path: &Path) -> bool {
    let target = resolve_comparable_path(dest_path);
    ["opsbatch.db", "opsbatch.db-wal", "opsbatch.db-shm"]
        .iter()
        .any(|name| resolve_comparable_path(&data_dir.join(name)) == target)
}

pub async fn export_database_backup(core: &crate::Core, destination: String) -> Result<(), String> {
    let pool = core.db.pool.clone();
    let data_dir = core.data_dir().to_path_buf();
    crate::rt::run_blocking(move || -> Result<(), String> {
        let dest_path = PathBuf::from(&destination);
        if is_active_database_target(&data_dir, &dest_path) {
            return Err(
                "禁止覆盖当前正在使用的数据库文件（opsbatch.db / -wal / -shm）".to_string(),
            );
        }
        if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // 创建父目录后再次校验真实路径，防止通过新建软链间接覆盖活跃数据库。
        if is_active_database_target(&data_dir, &dest_path) {
            return Err(
                "禁止覆盖当前正在使用的数据库文件（opsbatch.db / -wal / -shm）".to_string(),
            );
        }
        let tmp_name = format!(
            ".{}.backup.{}.{}",
            dest_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("opsbatch.db"),
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let tmp_path = dest_path.with_file_name(tmp_name);
        let conn = pool.get().map_err(|e| e.to_string())?;
        let vacuum_res = conn.execute(
            "VACUUM INTO ?1",
            params![tmp_path.to_string_lossy().as_ref()],
        );
        if let Err(e) = vacuum_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        let _ = crate::security::set_private_file_permissions(&tmp_path);
        if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        let _ = crate::security::set_private_file_permissions(&dest_path);
        Ok(())
    })
    .await?
}

pub fn minimize_to_tray_from_map(map: &HashMap<String, String>) -> bool {
    map.get("minimizeToTray").is_none_or(|v| v != "false")
}

/// `minimizeToTray` (default true): closing the main window keeps the app alive in the tray. Sync on purpose — it is
/// read from window-close handlers, like the Tauri build did.
pub fn minimize_to_tray(db: &Database) -> bool {
    let Ok(conn) = db.pool.get() else { return true };
    conn.query_row(
        "SELECT value FROM general_settings WHERE key='minimizeToTray'",
        [],
        |row| row.get::<_, String>(0),
    )
    .map(|v| v != "false")
    .unwrap_or(true)
}

#[cfg(test)]
mod tray_setting_tests {
    use super::*;

    #[tokio::test]
    async fn minimize_to_tray_defaults_to_true_and_follows_the_setting() {
        let core = crate::Core::open_temp("tray").unwrap();
        assert!(minimize_to_tray(&core.db));
        let mut m = HashMap::new();
        m.insert("minimizeToTray".to_string(), "false".to_string());
        save_general_settings(&core.db, m).await.unwrap();
        assert!(!minimize_to_tray(&core.db));
        let mut m = HashMap::new();
        m.insert("minimizeToTray".to_string(), "true".to_string());
        save_general_settings(&core.db, m).await.unwrap();
        assert!(minimize_to_tray(&core.db));
    }

    #[cfg(unix)]
    #[test]
    fn collect_font_files_avoids_symlink_cycles_and_respects_depth_limit() {
        let root =
            std::env::temp_dir().join(format!("opsbatch-font-cycle-{}", uuid::Uuid::new_v4()));
        let nested = root.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&root, nested.join("loop")).unwrap();
        std::fs::write(nested.join("DemoFont-Regular.ttf"), b"").unwrap();

        let mut deep = root.clone();
        for i in 0..12 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("TooDeep-Regular.ttf"), b"").unwrap();

        let mut families = HashMap::new();
        collect_font_files(&root, &mut families);
        assert!(families.contains_key("DemoFont"));
        assert!(!families.contains_key("TooDeep"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn export_database_backup_refuses_active_db_and_sets_private_mode() {
        let core = crate::Core::open_temp("backup-guard").unwrap();
        for target in ["opsbatch.db", "opsbatch.db-wal", "opsbatch.db-shm"] {
            let path = core.data_dir().join(target);
            let err = export_database_backup(&core, path.to_string_lossy().into_owned())
                .await
                .unwrap_err();
            assert!(err.contains("禁止覆盖"), "{err}");
        }
        let backup = core.data_dir().join("safe-backup.db");
        export_database_backup(&core, backup.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert!(backup.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(core.data_dir());
    }

    #[test]
    fn builtin_sql_danger_rules_use_case_insensitive_word_boundaries() {
        let rules = builtin_danger_rules();
        let drop_re = regex::Regex::new(
            &rules
                .iter()
                .find(|(name, _, _)| *name == "drop database")
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(drop_re.is_match("Drop Database prod"));
        assert!(!drop_re.is_match("airdrop database"));

        let trunc_re = regex::Regex::new(
            &rules
                .iter()
                .find(|(name, _, _)| *name == "truncate table")
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(trunc_re.is_match("Truncate Table logs"));
        assert!(!trunc_re.is_match("mytruncate table logs"));
    }
}
