use crate::github_git::{
    build_auth_callbacks, redact_git_text, run_system_git_clone, run_system_git_update,
    should_retry_with_system_git, validate_branch_name, validate_repo_url_for_token,
};
use std::io::Read as _;

/// 仓库同步导入单个文件的大小上限（1 MiB）。
const MAX_IMPORT_FILE_BYTES: u64 = 1024 * 1024;

/// 以有界大小读取仓库文件（不超过 `max_bytes`），防止恶意大文件耗尽内存。
fn read_bounded_repo_file(path: &Path, max_bytes: u64) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.len() > max_bytes {
        return Err(format!("file exceeds {} bytes limit", max_bytes));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("file exceeds {} bytes limit", max_bytes));
    }
    String::from_utf8(buf).map_err(|e| e.to_string())
}
use ops_core::db::Database;
use ops_core::security::SECRET_PLACEHOLDER;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

type Pool = ops_core::db::DbPool;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoInfo {
    pub id: String,
    pub url: String,
    pub branch: String,
    pub token: Option<String>,
    pub has_token: bool,
    pub last_pulled_at: Option<String>,
    pub update_on_startup: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullResult {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryLanguage {
    ZhCn,
    EnUs,
}

impl LibraryLanguage {
    fn from_i18n_language(language: ops_i18n::Language) -> Self {
        match language {
            ops_i18n::Language::ZhCn => Self::ZhCn,
            ops_i18n::Language::EnUs => Self::EnUs,
        }
    }

    fn from_app_language(language: Option<&str>) -> Self {
        match language {
            Some("zh-CN") => Self::ZhCn,
            Some("en-US") => Self::EnUs,
            Some("system") | None => Self::from_system_locale(),
            Some(other) => Self::from_i18n_language(ops_i18n::language_from_locale(other)),
        }
    }

    fn from_language_mode(language_mode: Option<&str>) -> Self {
        let mode = language_mode
            .and_then(ops_i18n::LanguageMode::parse)
            .unwrap_or(ops_i18n::LanguageMode::System);
        Self::from_i18n_language(mode.resolve())
    }

    fn from_system_locale() -> Self {
        Self::from_i18n_language(ops_i18n::resolve_system_language())
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::ZhCn => "_cn",
            Self::EnUs => "_en",
        }
    }

    fn library_metadata_file(self) -> &'static str {
        match self {
            Self::ZhCn => "library_cn.json",
            Self::EnUs => "library_en.json",
        }
    }

    fn app_language(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }
}

fn path_has_language_suffix(path: &Path, language: LibraryLanguage) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            let script_stem = stem.strip_suffix(".meta").unwrap_or(stem);
            script_stem.ends_with(language.suffix())
        })
}

fn validate_library_metadata(repo_path: &Path, language: LibraryLanguage, result: &mut PullResult) {
    let metadata_name = language.library_metadata_file();
    let metadata_path = repo_path.join(metadata_name);
    let meta = match std::fs::symlink_metadata(&metadata_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            result
                .errors
                .push(format!("library metadata missing: {}", metadata_name));
            return;
        }
        Err(e) => {
            result
                .errors
                .push(format!("stat library metadata {}: {}", metadata_name, e));
            return;
        }
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        result.errors.push(format!(
            "library metadata symlink rejected: {}",
            metadata_name
        ));
        return;
    }
    if !ft.is_file() {
        result.errors.push(format!(
            "library metadata is not a regular file: {}",
            metadata_name
        ));
        return;
    }

    match read_bounded_repo_file(&metadata_path, MAX_IMPORT_FILE_BYTES) {
        Ok(raw) => {
            if let Err(e) = serde_json::from_str::<serde_json::Value>(&raw) {
                result
                    .errors
                    .push(format!("library metadata {}: {}", metadata_name, e));
            }
        }
        Err(e) => result
            .errors
            .push(format!("read library metadata {}: {}", metadata_name, e)),
    }
}

fn repo_sync_library_language(conn: &rusqlite::Connection) -> LibraryLanguage {
    let language_mode = conn
        .query_row(
            "SELECT value FROM general_settings WHERE key='languageMode'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok();
    LibraryLanguage::from_language_mode(language_mode.as_deref())
}

pub async fn list_repos(db: &Database) -> Result<Vec<RepoInfo>, String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, url, branch, token, last_pulled_at, update_on_startup, enabled FROM github_repos ORDER BY url",
            )
            .map_err(|e| e.to_string())?;
        let repos = stmt
            .query_map([], |row| {
                let token: Option<String> = row.get(3)?;
                let has_token = token.as_deref().is_some_and(|value| !value.is_empty());
                Ok(RepoInfo {
                    id: row.get(0)?,
                    url: row.get(1)?,
                    branch: row.get(2)?,
                    token: if has_token {
                        Some(SECRET_PLACEHOLDER.to_string())
                    } else {
                        None
                    },
                    has_token,
                    last_pulled_at: row.get(4)?,
                    update_on_startup: row.get::<_, i32>(5)? == 1,
                    enabled: row.get::<_, i32>(6)? == 1,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(repos)
    })
    .await?
}

pub async fn add_repo(
    db: &Database,
    url: String,
    branch: String,
    token: Option<String>,
    update_on_startup: bool,
) -> Result<String, String> {
    let has_token = token.as_deref().is_some_and(|t| !t.is_empty());
    validate_repo_url_for_token(&url, has_token)?;
    validate_branch_name(&branch)?;
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let id = uuid::Uuid::new_v4().to_string();
        let stored_token = match token.filter(|value| !value.is_empty()) {
            Some(value) => {
                ops_core::keychain::store_github_token(&id, &value)?;
                Some(SECRET_PLACEHOLDER.to_string())
            }
            None => None,
        };
        let conn = pool.get().map_err(|e| e.to_string())?;
        if let Err(e) = conn.execute(
            "INSERT INTO github_repos (id, url, branch, token, update_on_startup, enabled) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
            params![id, url, branch, stored_token, update_on_startup as i32],
        ) {
            if stored_token.is_some() {
                let _ = ops_core::keychain::delete_github_token(&id);
            }
            return Err(e.to_string());
        }
        Ok(id)
    })
    .await?
}

pub async fn delete_repo(db: &Database, id: String) -> Result<(), String> {
    delete_repo_inner(None, db, id).await
}

/// 删除仓库记录并同步清理本地按 URL+分支 哈希的缓存目录（及旧版按纯 URL 的遗留缓存目录）。
pub async fn delete_repo_with_cache(
    data_dir: PathBuf,
    db: &Database,
    id: String,
) -> Result<(), String> {
    delete_repo_inner(Some(data_dir), db, id).await
}

async fn delete_repo_inner(
    data_dir: Option<PathBuf>,
    db: &Database,
    id: String,
) -> Result<(), String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        // 先读取 URL 与分支用于事后释放缓存目录，再在事务内原子移除条目与仓库记录。
        let mut conn = pool.get().map_err(|e| e.to_string())?;
        let info: Option<(String, String)> = conn
            .query_row(
                "SELECT url, branch FROM github_repos WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM commands WHERE source_repo_id=?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM scripts WHERE source_repo_id=?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM quick_actions WHERE source_repo_id=?1",
            params![id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM github_repos WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        let _ = ops_core::keychain::delete_github_token(&id);
        drop(conn);

        if let (Some(base_dir), Some((url, branch))) = (data_dir, info) {
            let repos_dir = base_dir.join("repos");
            let current_cache = repo_cache_dir(&repos_dir, &url, &branch);
            let legacy_cache = repos_dir.join(sha256_prefix(url.as_bytes(), 16));
            let mut dirs = vec![current_cache];
            if legacy_cache != dirs[0] {
                // 检查是否仍有其他分支记录共用旧 URL 缓存目录，避免误删
                let conn2 = pool.get().ok();
                let still_shared = conn2
                    .and_then(|c| {
                        c.query_row(
                            "SELECT COUNT(*) FROM github_repos WHERE url=?1",
                            params![url],
                            |r| r.get::<_, i64>(0),
                        )
                        .ok()
                    })
                    .unwrap_or(0)
                    > 0;
                if !still_shared {
                    dirs.push(legacy_cache);
                }
            }
            dirs.sort();
            dirs.dedup();
            for dir in dirs {
                let mutex = repo_dir_mutex(&dir);
                let _guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
                if dir.exists() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        Ok(())
    })
    .await?
}

pub async fn toggle_repo(db: &Database, id: String, enabled: bool) -> Result<(), String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE github_repos SET enabled=?1 WHERE id=?2",
            params![enabled as i32, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await?
}

pub async fn set_repo_update_on_startup(
    db: &Database,
    id: String,
    update_on_startup: bool,
) -> Result<(), String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE github_repos SET update_on_startup=?1 WHERE id=?2",
            params![update_on_startup as i32, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await?
}

fn resolve_repo_token(repo_id: &str, stored: Option<String>) -> Result<Option<String>, String> {
    match stored.as_deref() {
        Some(SECRET_PLACEHOLDER) => ops_core::keychain::get_github_token(repo_id)
            .map(Some)
            .map_err(|e| match e {
                ops_core::keychain::SecretError::Missing => format!(
                    "GitHub 仓库 {} 的 token 未在本地加密存储中找到，请重新保存仓库 token。",
                    repo_id
                ),
                other => other.to_string(),
            }),
        Some(value) if !value.is_empty() => Ok(Some(value.to_string())),
        _ => Ok(None),
    }
}

/// Write the summary of a startup update to the global log.
pub fn log_startup_repo_update_summary(core: &ops_core::Core, results: &[StartupUpdateResult]) {
    if results.is_empty() {
        return;
    }
    let success_count = results.iter().filter(|item| item.pulled).count();
    let error_count = results.len().saturating_sub(success_count);
    let level = if error_count > 0 { "warn" } else { "info" };
    let message = format!(
        "Startup repository update finished: {} synced, {} failed",
        success_count, error_count
    );
    ops_core::log::emit_log(core, level, "repo-sync", &message, "backend");
}

/// 同步仓库的阻塞主体：执行 git clone/fetch 并扫描入库。
/// 在调用方线程（spawn_blocking）内同步运行，不跨 await，避免阻塞主线程。
fn pull_repo_blocking(
    pool: Pool,
    data_dir: PathBuf,
    repo_id: String,
    language: Option<String>,
) -> Result<PullResult, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (url, branch, token): (String, String, Option<String>) = conn
        .query_row(
            "SELECT url, branch, token FROM github_repos WHERE id=?1",
            params![repo_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    let token = resolve_repo_token(&repo_id, token)?;
    validate_repo_url_for_token(&url, token.as_deref().is_some_and(|t| !t.is_empty()))?;
    validate_branch_name(&branch)?;

    let repos_dir = data_dir.join("repos");
    std::fs::create_dir_all(&repos_dir).ok();

    let local_path = repo_cache_dir(&repos_dir, &url, &branch);
    // 严格遵守锁顺序：始终先持有仓库目录互斥锁（按路径保护 git 读写与语言扫描），再按需持有 db_sync_mutex()
    let dir_lock = repo_dir_mutex(&local_path);
    let _dir_guard = dir_lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut result = PullResult {
        added: Vec::new(),
        updated: Vec::new(),
        deleted: Vec::new(),
        errors: Vec::new(),
    };

    drop(conn);

    // Clone or pull
    if local_path.exists() {
        let redact = |err: &str| redact_git_text(err, token.as_deref());
        // Pull existing repo
        let repo = git2::Repository::open(&local_path)
            .map_err(|e| format!("open repo failed: {}", redact(&e.to_string())))?;
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| format!("find remote failed: {}", redact(&e.to_string())))?;

        let mut fetch_options = git2::FetchOptions::new();
        if let Some(ref t) = token {
            let callbacks = build_auth_callbacks(t)?;
            fetch_options.remote_callbacks(callbacks);
        }

        let used_system_git = match remote.fetch(&[&branch], Some(&mut fetch_options), None) {
            Ok(_) => false,
            Err(e) if should_retry_with_system_git(&e) => {
                run_system_git_update(&local_path, &branch, token.as_deref()).map_err(
                    |git_error| {
                        format!(
                            "fetch failed: {}; system git fallback failed: {}",
                            redact(&e.to_string()),
                            redact(&git_error)
                        )
                    },
                )?;
                true
            }
            Err(e) => return Err(format!("fetch failed: {}", redact(&e.to_string()))),
        };

        if !used_system_git {
            let fetch_head = repo
                .find_reference("FETCH_HEAD")
                .map_err(|e| format!("find FETCH_HEAD failed: {}", redact(&e.to_string())))?;
            let fetch_commit = repo
                .reference_to_annotated_commit(&fetch_head)
                .map_err(|e| redact(&e.to_string()))?;
            let analysis = repo
                .merge_analysis(&[&fetch_commit])
                .map_err(|e| redact(&e.to_string()))?;

            if analysis.0.is_up_to_date() {
                // Repo is up to date, still continue to sync library items
            } else {
                let refname = format!("refs/heads/{}", branch);
                if analysis.0.is_fast_forward() {
                    let mut reference = repo
                        .find_reference(&refname)
                        .map_err(|e| redact(&e.to_string()))?;
                    reference
                        .set_target(fetch_commit.id(), "Fast-forward")
                        .map_err(|e| redact(&e.to_string()))?;
                    repo.set_head(&refname)
                        .map_err(|e| redact(&e.to_string()))?;
                    repo.checkout_head(Some(git2::build::CheckoutBuilder::default().force()))
                        .map_err(|e| redact(&e.to_string()))?;
                } else {
                    // Upstream rewrote history / diverged: reset local branch & worktree cleanly to FETCH_HEAD.
                    let target_obj = repo
                        .find_object(fetch_commit.id(), None)
                        .map_err(|e| redact(&e.to_string()))?;
                    if let Ok(mut reference) = repo.find_reference(&refname) {
                        reference
                            .set_target(fetch_commit.id(), "Reset to FETCH_HEAD")
                            .map_err(|e| redact(&e.to_string()))?;
                    } else {
                        repo.reference(
                            &refname,
                            fetch_commit.id(),
                            true,
                            "Create branch at FETCH_HEAD",
                        )
                        .map_err(|e| redact(&e.to_string()))?;
                    }
                    repo.set_head(&refname)
                        .map_err(|e| redact(&e.to_string()))?;
                    repo.reset(&target_obj, git2::ResetType::Hard, None)
                        .map_err(|e| redact(&e.to_string()))?;
                }
            }
        }
    } else {
        // Clone new repo
        let redact = |err: &str| redact_git_text(err, token.as_deref());
        let mut fetch_options = git2::FetchOptions::new();
        if let Some(ref t) = token {
            let callbacks = build_auth_callbacks(t)?;
            fetch_options.remote_callbacks(callbacks);
        }

        let mut builder = git2::build::RepoBuilder::new();
        builder.fetch_options(fetch_options);
        builder.branch(&branch);

        match builder.clone(&url, &local_path) {
            Ok(_) => {}
            Err(e) if should_retry_with_system_git(&e) => {
                if local_path.exists() {
                    std::fs::remove_dir_all(&local_path).map_err(|remove_error| {
                        format!("cleanup failed clone: {}", remove_error)
                    })?;
                }
                run_system_git_clone(&url, &branch, &local_path, token.as_deref()).map_err(
                    |git_error| {
                        format!(
                            "clone failed: {}; system git fallback failed: {}",
                            redact(&e.to_string()),
                            redact(&git_error)
                        )
                    },
                )?;
            }
            Err(e) => return Err(format!("clone failed: {}", redact(&e.to_string()))),
        }
    }

    // Sync commands and scripts from the cloned repo + update last_pulled_at in a single transaction.
    {
        let _sync_guard = db_sync_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let mut conn2 = pool.get().map_err(|e| e.to_string())?;
        let preferred_language = match language.as_deref() {
            Some(lang) => LibraryLanguage::from_app_language(Some(lang)),
            None => repo_sync_library_language(&conn2),
        };
        let fallback_language = match preferred_language {
            LibraryLanguage::ZhCn => LibraryLanguage::EnUs,
            LibraryLanguage::EnUs => LibraryLanguage::ZhCn,
        };
        let effective = if cached_repo_has_language_metadata(&local_path, preferred_language) {
            Some((preferred_language, true))
        } else if cached_repo_has_language_metadata(&local_path, fallback_language) {
            Some((fallback_language, false))
        } else {
            None
        };

        if let Some((effective_language, update_synced_setting)) = effective {
            let tx = conn2.transaction().map_err(|e| e.to_string())?;
            sync_library_from_repo(&tx, &repo_id, &local_path, effective_language, &mut result);
            tx.execute(
                "UPDATE github_repos SET last_pulled_at=datetime('now','localtime') WHERE id=?1",
                params![repo_id],
            )
            .map_err(|e| e.to_string())?;
            if update_synced_setting {
                tx.execute(
                    "INSERT OR REPLACE INTO settings (key, value) VALUES ('librarySyncedLanguage', ?1)",
                    params![preferred_language.app_language()],
                )
                .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())?;
        } else {
            validate_library_metadata(&local_path, preferred_language, &mut result);
        }
    }

    Ok(result)
}

pub async fn pull_repo(
    data_dir: PathBuf,
    db: &Database,
    repo_id: String,
    language: Option<String>,
) -> Result<PullResult, String> {
    // 克隆连接池与 AppHandle 后，在阻塞线程内运行 git/文件/DB 操作，
    // 避免在主线程执行导致前端 webview 卡死。
    let pool = db.pool.clone();
    tokio::task::spawn_blocking(move || pull_repo_blocking(pool, data_dir, repo_id, language))
        .await
        .map_err(|e| e.to_string())?
}

fn cached_repo_has_language_metadata(local_path: &Path, language: LibraryLanguage) -> bool {
    let Ok(dir_meta) = std::fs::symlink_metadata(local_path) else {
        return false;
    };
    let dir_ft = dir_meta.file_type();
    if dir_ft.is_symlink() || !dir_ft.is_dir() {
        return false;
    }

    let metadata_path = local_path.join(language.library_metadata_file());
    let Ok(file_meta) = std::fs::symlink_metadata(&metadata_path) else {
        return false;
    };
    let file_ft = file_meta.file_type();
    !file_ft.is_symlink() && file_ft.is_file()
}

fn repo_cache_dir(repos_dir: &Path, url: &str, branch: &str) -> PathBuf {
    let mut key = Vec::with_capacity(url.len() + branch.len() + 1);
    key.extend_from_slice(url.as_bytes());
    key.push(0);
    key.extend_from_slice(branch.as_bytes());
    repos_dir.join(sha256_prefix(&key, 16))
}

fn repo_dir_mutex(local_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(local_path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn db_sync_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn sync_cached_repos_for_language_blocking(
    pool: &Pool,
    data_dir: &Path,
    sync_language: LibraryLanguage,
    only_if_changed: bool,
) -> Result<usize, String> {
    let (repos, current_synced): (Vec<(String, String, String)>, Option<String>) = {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let current = if only_if_changed {
            conn.query_row(
                "SELECT value FROM settings WHERE key='librarySyncedLanguage'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        } else {
            None
        };
        if only_if_changed && current.as_deref() == Some(sync_language.app_language()) {
            return Ok(0);
        }
        let mut stmt = conn
            .prepare("SELECT id, url, branch FROM github_repos WHERE enabled=1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        (rows, current)
    };
    let _ = current_synced;

    let repos_dir = data_dir.join("repos");
    let entries: Vec<(String, PathBuf)> = repos
        .into_iter()
        .map(|(repo_id, url, branch)| (repo_id, repo_cache_dir(&repos_dir, &url, &branch)))
        .collect();
    if entries.is_empty() {
        return Ok(0);
    }

    // 统一锁序：按字典序锁定全部涉及目录锁（防 AB-BA 死锁），再获取 db_sync_mutex
    let mut lock_paths: Vec<PathBuf> = entries.iter().map(|(_, p)| p.clone()).collect();
    lock_paths.sort();
    lock_paths.dedup();
    let dir_mutexes: Vec<Arc<Mutex<()>>> = lock_paths.iter().map(|p| repo_dir_mutex(p)).collect();
    let _dir_guards: Vec<_> = dir_mutexes
        .iter()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()))
        .collect();

    let _sync_guard = db_sync_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let mut conn = pool.get().map_err(|e| e.to_string())?;
    if only_if_changed {
        let current: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key='librarySyncedLanguage'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if current.as_deref() == Some(sync_language.app_language()) {
            return Ok(0);
        }
    }

    let eligible: Vec<(String, PathBuf)> = entries
        .into_iter()
        .filter(|(_, local_path)| cached_repo_has_language_metadata(local_path, sync_language))
        .collect();
    if eligible.is_empty() {
        return Ok(0);
    }

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut synced = 0usize;
    for (repo_id, local_path) in eligible {
        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };
        sync_library_from_repo(&tx, &repo_id, &local_path, sync_language, &mut result);
        synced += 1;
    }

    if synced > 0 {
        tx.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('librarySyncedLanguage', ?1)",
            params![sync_language.app_language()],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(synced)
}

pub async fn sync_cached_repos_for_language(
    data_dir: PathBuf,
    db: &Database,
    language: &str,
) -> Result<usize, String> {
    let sync_language = LibraryLanguage::from_app_language(Some(language));
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        sync_cached_repos_for_language_blocking(&pool, &data_dir, sync_language, false)
    })
    .await?
}

pub async fn sync_cached_repos_if_language_changed(
    data_dir: PathBuf,
    db: &Database,
    language: &str,
) -> Result<usize, String> {
    let sync_language = LibraryLanguage::from_app_language(Some(language));
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        sync_cached_repos_for_language_blocking(&pool, &data_dir, sync_language, true)
    })
    .await?
}

fn sha256_prefix(data: &[u8], byte_len: usize) -> String {
    let digest = Sha256::digest(data);
    let take = byte_len.min(digest.len());
    digest[..take]
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// Safely resolve a repository-relative path without allowing absolute paths, `..` traversal,
/// or symlinks escaping `repo_path`.
fn safe_repo_join(repo_path: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty() || relative.contains('\0') {
        return Err("invalid empty or NUL path".to_string());
    }
    let rel = Path::new(relative);
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejected: {}", relative));
            }
        }
    }
    let canonical_repo = std::fs::canonicalize(repo_path)
        .map_err(|e| format!("canonicalize repo root failed: {}", e))?;
    let mut cursor = repo_path.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cursor.push(seg);
            let meta = std::fs::symlink_metadata(&cursor)
                .map_err(|e| format!("stat {}: {}", relative, e))?;
            if meta.file_type().is_symlink() {
                return Err(format!("symlink rejected: {}", relative));
            }
        }
    }
    let canonical_target =
        std::fs::canonicalize(&cursor).map_err(|e| format!("canonicalize {}: {}", relative, e))?;
    if !canonical_target.starts_with(&canonical_repo) {
        return Err(format!("path escapes repository root: {}", relative));
    }
    Ok(canonical_target)
}

#[cfg(test)]
mod git_cli_tests {
    use super::*;

    #[test]
    fn library_language_matches_ops_i18n_resolution() {
        assert_eq!(
            LibraryLanguage::from_app_language(Some("zh-CN")),
            LibraryLanguage::ZhCn
        );
        assert_eq!(
            LibraryLanguage::from_app_language(Some("en-US")),
            LibraryLanguage::EnUs
        );
        assert_eq!(
            LibraryLanguage::from_app_language(Some("zh-Hans-CN")),
            LibraryLanguage::ZhCn
        );
        assert_eq!(
            LibraryLanguage::from_app_language(Some("zh_TW")),
            LibraryLanguage::ZhCn
        );
        assert_eq!(
            LibraryLanguage::from_app_language(Some("de-DE")),
            LibraryLanguage::EnUs
        );
        let sys = LibraryLanguage::from_system_locale();
        assert_eq!(LibraryLanguage::from_app_language(Some("system")), sys);
        assert_eq!(LibraryLanguage::from_app_language(None), sys);
        assert_eq!(
            LibraryLanguage::from_language_mode(Some("zh-CN")),
            LibraryLanguage::ZhCn
        );
        assert_eq!(
            LibraryLanguage::from_language_mode(Some("en-US")),
            LibraryLanguage::EnUs
        );
        assert_eq!(LibraryLanguage::from_language_mode(Some("system")), sys);
        assert_eq!(LibraryLanguage::from_language_mode(None), sys);
        assert_eq!(LibraryLanguage::from_language_mode(Some("unknown")), sys);
    }

    #[test]
    fn sync_imports_url_only_script_json_as_remote_script() {
        let repo_id = "remote-json-repo";
        let temp_dir = std::env::temp_dir().join(format!(
            "opsbatch-remote-script-test-{}",
            uuid::Uuid::new_v4()
        ));
        let scripts_dir = temp_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(temp_dir.join("library_cn.json"), "{}").unwrap();
        std::fs::write(
            scripts_dir.join("ecs_cn.json"),
            r#"{
              "name": "ECS/融合怪综合测评",
              "url": "https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh",
              "language": "shell",
              "category": "巡检",
              "tags": ["巡检", "基准测试"],
              "risk": "medium",
              "description": "远程 ECS 综合测评脚本",
              "parameters": [
                {"name": "-m", "description": "上游脚本运行模式", "required": false, "default": ""}
              ],
              "platform": ["linux"]
            }"#,
        )
        .unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE commands (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                platform TEXT DEFAULT 'linux',
                parameters TEXT DEFAULT '[]',
                url TEXT DEFAULT '',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0,
                source_repo_id TEXT
            );
            CREATE TABLE scripts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                language TEXT DEFAULT 'shell',
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                content TEXT DEFAULT '',
                parameters TEXT DEFAULT '[]',
                url TEXT DEFAULT '',
                platform TEXT DEFAULT 'linux',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0,
                source_repo_id TEXT
            );
            CREATE TABLE quick_actions (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                parameters TEXT DEFAULT '[]',
                sort_order INTEGER DEFAULT 0,
                starred INTEGER DEFAULT 0,
                description TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                language TEXT DEFAULT 'shell',
                source_repo_id TEXT
            );
            ",
        )
        .unwrap();

        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };

        sync_library_from_repo(
            &conn,
            repo_id,
            &temp_dir,
            LibraryLanguage::ZhCn,
            &mut result,
        );

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(vec!["script: ecs_cn.json"], result.added);

        let (name, content, url, parameters): (String, String, String, String) = conn
            .query_row(
                "SELECT name, content, url, parameters FROM scripts WHERE source_repo_id=?1",
                params![repo_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert_eq!("ECS/融合怪综合测评", name);
        assert_eq!("", content);
        assert_eq!(
            "https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh",
            url
        );
        assert!(parameters.contains("\"defaultValue\":\"\""));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn sync_imports_url_only_script_meta_json_as_remote_script() {
        let repo_id = "remote-meta-json-repo";
        let temp_dir = std::env::temp_dir().join(format!(
            "opsbatch-remote-meta-script-test-{}",
            uuid::Uuid::new_v4()
        ));
        let scripts_dir = temp_dir.join("scripts").join("shell");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(temp_dir.join("library_cn.json"), "{}").unwrap();
        std::fs::write(
            scripts_dir.join("ecs-benchmark_cn.meta.json"),
            r#"{
              "name": "ECS/融合怪综合测评",
              "url": "https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh",
              "language": "shell",
              "category": "巡检",
              "tags": ["巡检", "基准测试"],
              "risk": "medium",
              "description": "远程 ECS 综合测评脚本",
              "platform": ["linux"]
            }"#,
        )
        .unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        create_repo_sync_test_tables(&conn);

        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };

        sync_library_from_repo(
            &conn,
            repo_id,
            &temp_dir,
            LibraryLanguage::ZhCn,
            &mut result,
        );

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        // item ids hash the path as the platform spells it, so the label keeps the platform's separator too
        assert_eq!(
            vec![format!(
                "script: shell{}ecs-benchmark_cn.meta.json",
                std::path::MAIN_SEPARATOR
            )],
            result.added
        );

        let url: String = conn
            .query_row(
                "SELECT url FROM scripts WHERE source_repo_id=?1",
                params![repo_id],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(
            "https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh",
            url
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    // --- parse_yaml_to_json unit tests -------------------------------------

    #[test]
    fn parse_yaml_supports_strip_chomping_indicator_for_command_block() {
        let yaml = "\
name: \"校验 Compose 配置\"
command: |-
  docker compose -f ${COMPOSE_FILE} config
";
        let parsed = parse_yaml_to_json(yaml);
        assert_eq!(
            parsed.get("command").and_then(|v| v.as_str()).unwrap(),
            "docker compose -f ${COMPOSE_FILE} config",
            "command body should be parsed for |- block scalar"
        );
    }

    #[test]
    fn parse_yaml_strips_surrounding_quotes_from_simple_scalars() {
        let yaml = "\
name: \"校验 Compose 配置\"
description: '解析并输出最终生效的配置'
";
        let parsed = parse_yaml_to_json(yaml);
        assert_eq!(
            parsed.get("name").and_then(|v| v.as_str()).unwrap(),
            "校验 Compose 配置",
            "double-quoted scalar should have its quotes stripped"
        );
        assert_eq!(
            parsed.get("description").and_then(|v| v.as_str()).unwrap(),
            "解析并输出最终生效的配置",
            "single-quoted scalar should have its quotes stripped"
        );
    }

    #[test]
    fn parse_yaml_supports_folded_and_keep_block_scalar_headers() {
        // All block-scalar headers (`>`, `>-`, `>+`, `|`, `|-`, `|+`) must be
        // recognized rather than imported as literal garbage. Trailing blank
        // lines are stripped uniformly — command bodies never rely on them.
        let yaml = "\
note: >
  folded body
command: |+
  keep trailing
";
        let parsed = parse_yaml_to_json(yaml);
        assert_eq!(
            parsed.get("note").and_then(|v| v.as_str()).unwrap(),
            "folded body",
            "> folded block scalar header should be parsed"
        );
        assert_eq!(
            parsed.get("command").and_then(|v| v.as_str()).unwrap(),
            "keep trailing",
            "|+ keep block scalar header should be parsed without trailing blanks"
        );
    }

    #[test]
    fn parse_yaml_supports_booleans_and_inline_arrays() {
        let yaml = "\
name: demo
tags: [docker, \"ops, prod\"]
parameters:
  - name: PORT
    required: true
    default: 8080
  - name: OPT
    required: false
";
        let parsed = parse_yaml_to_json(yaml);
        let tags: Vec<&str> = parsed["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(tags, vec!["docker", "ops, prod"]);
        let params = parsed["parameters"].as_array().unwrap();
        assert_eq!(params[0]["required"].as_bool(), Some(true));
        assert_eq!(params[1]["required"].as_bool(), Some(false));
    }

    #[test]
    fn quick_action_step_rejects_path_traversal_and_absolute_paths() {
        let temp_dir =
            std::env::temp_dir().join(format!("opsbatch-qa-traversal-{}", uuid::Uuid::new_v4()));
        let outside =
            std::env::temp_dir().join(format!("opsbatch-secret-{}_cn.sh", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(temp_dir.join("quick-actions")).unwrap();
        std::fs::write(&outside, "SECRET_CONTENT").unwrap();
        std::fs::write(temp_dir.join("library_cn.json"), "{}").unwrap();
        std::fs::write(
            temp_dir.join("quick-actions/evil_cn.json"),
            serde_json::json!({
                "name": "evil",
                "steps": [
                    {"type": "script", "ref": outside.to_string_lossy()},
                    {"type": "script", "ref": format!("../{}", outside.file_name().unwrap().to_string_lossy())}
                ]
            })
            .to_string(),
        )
        .unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        create_repo_sync_test_tables(&conn);
        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };
        sync_library_from_repo(&conn, "r1", &temp_dir, LibraryLanguage::ZhCn, &mut result);
        assert!(result.added.is_empty());
        assert!(
            result.errors.iter().any(|e| e.contains("rejected")),
            "{:?}",
            result.errors
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn commands_and_docker_commands_with_same_filename_do_not_collide() {
        let temp_dir =
            std::env::temp_dir().join(format!("opsbatch-collision-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(temp_dir.join("commands")).unwrap();
        std::fs::create_dir_all(temp_dir.join("docker-commands")).unwrap();
        std::fs::write(temp_dir.join("library_cn.json"), "{}").unwrap();
        std::fs::write(
            temp_dir.join("commands/ps_cn.yml"),
            "name: ps\ncommand: ps aux\n",
        )
        .unwrap();
        std::fs::write(
            temp_dir.join("docker-commands/ps_cn.yml"),
            "name: docker ps\ncommand: docker ps\n",
        )
        .unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        create_repo_sync_test_tables(&conn);
        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };
        sync_library_from_repo(&conn, "r1", &temp_dir, LibraryLanguage::ZhCn, &mut result);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.added.len(), 2);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn sync_rejects_symlinked_library_metadata_and_script_meta_and_top_level_dirs() {
        use std::os::unix::fs::symlink;

        let base =
            std::env::temp_dir().join(format!("opsbatch-symlink-test-{}", uuid::Uuid::new_v4()));
        let outside = base.join("outside");
        let repo_dir = base.join("repo");
        std::fs::create_dir_all(outside.join("commands")).unwrap();
        std::fs::create_dir_all(outside.join("docker-commands")).unwrap();
        std::fs::create_dir_all(outside.join("scripts")).unwrap();
        std::fs::create_dir_all(outside.join("quick-actions")).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();

        let outside_lib = outside.join("library_cn.json");
        std::fs::write(&outside_lib, "{}").unwrap();
        let outside_meta = outside.join("secret.meta.json");
        std::fs::write(&outside_meta, r#"{"name":"LEAKED_META"}"#).unwrap();
        std::fs::write(
            outside.join("commands/evil_cn.yml"),
            "name: evil\ncommand: id\n",
        )
        .unwrap();
        std::fs::write(
            outside.join("docker-commands/evil_cn.yml"),
            "name: evil-docker\ncommand: docker ps\n",
        )
        .unwrap();
        std::fs::write(outside.join("scripts/evil_cn.sh"), "echo evil").unwrap();
        std::fs::write(
            outside.join("quick-actions/evil_cn.json"),
            r#"{"name":"evil-qa","steps":[]}"#,
        )
        .unwrap();

        // Case 1: symlinked library_cn.json and all four top-level directories.
        symlink(&outside_lib, repo_dir.join("library_cn.json")).unwrap();
        symlink(outside.join("commands"), repo_dir.join("commands")).unwrap();
        symlink(
            outside.join("docker-commands"),
            repo_dir.join("docker-commands"),
        )
        .unwrap();
        symlink(outside.join("scripts"), repo_dir.join("scripts")).unwrap();
        symlink(
            outside.join("quick-actions"),
            repo_dir.join("quick-actions"),
        )
        .unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        create_repo_sync_test_tables(&conn);
        let mut result = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };
        sync_library_from_repo(
            &conn,
            "r-sym",
            &repo_dir,
            LibraryLanguage::ZhCn,
            &mut result,
        );

        assert!(
            result.added.is_empty(),
            "no symlinked items may be imported: {:?}",
            result.added
        );
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.contains("library_cn.json") && e.contains("symlink")),
            "{:?}",
            result.errors
        );
        for dir_name in ["commands", "docker-commands", "scripts", "quick-actions"] {
            assert!(
                result
                    .errors
                    .iter()
                    .any(|e| e.contains(dir_name) && e.contains("symlink")),
                "expected symlink error for {dir_name}: {:?}",
                result.errors
            );
        }

        // Case 2: real scripts/ directory containing a regular script whose .meta.json is a symlink.
        let repo_meta = base.join("repo-meta");
        std::fs::create_dir_all(repo_meta.join("scripts")).unwrap();
        std::fs::write(repo_meta.join("library_cn.json"), "{}").unwrap();
        std::fs::write(repo_meta.join("scripts/demo_cn.sh"), "#!/bin/sh\necho ok\n").unwrap();
        symlink(&outside_meta, repo_meta.join("scripts/demo_cn.meta.json")).unwrap();

        let mut result2 = PullResult {
            added: Vec::new(),
            updated: Vec::new(),
            deleted: Vec::new(),
            errors: Vec::new(),
        };
        sync_library_from_repo(
            &conn,
            "r-sym-meta",
            &repo_meta,
            LibraryLanguage::ZhCn,
            &mut result2,
        );
        assert!(
            result2
                .errors
                .iter()
                .any(|e| e.contains("demo_cn.meta.json") && e.contains("symlink")),
            "{:?}",
            result2.errors
        );
        let script_name: String = conn
            .query_row(
                "SELECT name FROM scripts WHERE source_repo_id=?1",
                params!["r-sym-meta"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            script_name, "demo_cn",
            "symlinked .meta.json must not be read"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn create_repo_sync_test_tables(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "
            CREATE TABLE commands (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                platform TEXT DEFAULT 'linux',
                parameters TEXT DEFAULT '[]',
                url TEXT DEFAULT '',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0,
                source_repo_id TEXT
            );
            CREATE TABLE scripts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                language TEXT DEFAULT 'shell',
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                content TEXT DEFAULT '',
                parameters TEXT DEFAULT '[]',
                url TEXT DEFAULT '',
                platform TEXT DEFAULT 'linux',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0,
                source_repo_id TEXT
            );
            CREATE TABLE quick_actions (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                parameters TEXT DEFAULT '[]',
                sort_order INTEGER DEFAULT 0,
                starred INTEGER DEFAULT 0,
                description TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                language TEXT DEFAULT 'shell',
                source_repo_id TEXT
            );
            ",
        )
        .unwrap();
    }
}

// ---------------------------------------------------------------------------
// YAML / JSON helpers for repo library parsing
// ---------------------------------------------------------------------------

/// Recognize a YAML block-scalar header (`|` or `>`), optionally followed by a
/// chomping indicator (`-` / `+`) and/or an explicit indentation digit (e.g.
/// `|-`, `|+`, `|2`, `>-2`). Returns `Some(())` when `rest` is such a header,
/// `None` otherwise. The digit only disambiguates indentation (inferred from
/// the first content line's leading whitespace) and is otherwise ignored, as is
/// the distinction between strip/keep/clip — command bodies never rely on
/// trailing blank lines.
fn block_scalar_style(rest: &str) -> Option<char> {
    let mut chars = rest.chars();
    let style = chars.next()?;
    if style != '|' && style != '>' {
        return None;
    }
    // Remaining characters must only be chomping indicators and digits.
    for ch in chars {
        match ch {
            '-' | '+' => {}
            c if c.is_ascii_digit() => {}
            _ => return None,
        }
    }
    Some(style)
}

/// Strip a single layer of surrounding double or single quotes from a scalar
/// value. Mirrors the inline unquoting already applied to list-item values so
/// `name: "foo"` parses to `foo`, not `"foo"`.
fn unquote_scalar(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
}

/// Parse a YAML inline array (`[a, "b, c", true]`) respecting single/double quotes.
fn parse_inline_array(raw: &str) -> Option<Vec<serde_json::Value>> {
    let inner = raw.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
                current.push(ch);
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            current.push(ch);
        } else if ch == ',' {
            items.push(parse_yaml_scalar(current.trim()));
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if !current.trim().is_empty() {
        items.push(parse_yaml_scalar(current.trim()));
    }
    Some(items)
}

fn parse_yaml_scalar(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        return serde_json::Value::String(unquote_scalar(trimmed).to_string());
    }
    match trimmed {
        "true" | "True" | "TRUE" => return serde_json::Value::Bool(true),
        "false" | "False" | "FALSE" => return serde_json::Value::Bool(false),
        _ => {}
    }
    if let Some(arr) = parse_inline_array(trimmed) {
        return serde_json::Value::Array(arr);
    }
    serde_json::Value::String(trimmed.to_string())
}

/// Simple YAML parser for command files with predictable structure.
/// Handles: `key: value` (strings, booleans, inline `[a, b]` arrays), `key: |`/`>` (block scalars),
/// `key:` followed by `  - item`, and `key:` followed by `  - name: val\n    required: true`.
fn parse_yaml_to_json(content: &str) -> serde_json::Value {
    use serde_json::{Map, Value};
    let mut map = Map::new();
    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            i += 1;
            continue;
        }

        // Only process top-level keys (no leading whitespace)
        if line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }

        if let Some(colon_pos) = line.find(':') {
            let key = line[..colon_pos].to_string();
            let rest = line[colon_pos + 1..].trim();

            if let Some(style) = block_scalar_style(rest) {
                i += 1;
                let mut block = Vec::new();
                while i < lines.len() {
                    let next = lines[i];
                    if next.trim().is_empty() {
                        if i + 1 < lines.len()
                            && (lines[i + 1].starts_with("  ") || lines[i + 1].starts_with('\t'))
                        {
                            block.push(String::new());
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    if !next.starts_with("  ") && !next.starts_with('\t') {
                        break;
                    }
                    let stripped = next
                        .strip_prefix("  ")
                        .or_else(|| next.strip_prefix('\t'))
                        .unwrap_or(next);
                    block.push(stripped.to_string());
                    i += 1;
                }
                while block.last().is_some_and(|s| s.is_empty()) {
                    block.pop();
                }
                let text = if style == '>' {
                    let mut folded = String::new();
                    for (idx, part) in block.iter().enumerate() {
                        if idx > 0 {
                            if part.is_empty() || block[idx - 1].is_empty() {
                                folded.push('\n');
                            } else {
                                folded.push(' ');
                            }
                        }
                        folded.push_str(part);
                    }
                    folded
                } else {
                    block.join("\n")
                };
                map.insert(key, Value::String(text));
                continue;
            } else if rest.is_empty() {
                // Sequence or empty value — try to parse as sequence of objects
                i += 1;

                let mut items = Vec::new();
                while i < lines.len() {
                    let next = lines[i];
                    let trimmed = next.trim_start();
                    if trimmed.starts_with("- ") {
                        let after_dash = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim();

                        // Check if this "- " starts an object (contains ": ")
                        if let Some(obj_colon) = after_dash.find(": ") {
                            let mut obj = Map::new();
                            let obj_key = &after_dash[..obj_colon];
                            let obj_val = after_dash[obj_colon + 2..].trim();
                            obj.insert(obj_key.to_string(), parse_yaml_scalar(obj_val));
                            i += 1;

                            // Collect continuation lines (same indentation or deeper)
                            while i < lines.len() {
                                let cont = lines[i];
                                let cont_trimmed = cont.trim_start();
                                if cont_trimmed.starts_with("- ")
                                    || (!cont.starts_with(' ')
                                        && !cont.starts_with('\t')
                                        && !cont.trim().is_empty())
                                {
                                    break;
                                }
                                if cont.trim().is_empty() {
                                    break;
                                }
                                if let Some(cpos) = cont_trimmed.find(": ") {
                                    let ck = cont_trimmed[..cpos].to_string();
                                    let cv = cont_trimmed[cpos + 2..].trim();
                                    obj.insert(ck, parse_yaml_scalar(cv));
                                } else if let Some(ck) = cont_trimmed.strip_suffix(':') {
                                    obj.insert(ck.to_string(), Value::String(String::new()));
                                }
                                i += 1;
                            }

                            items.push(Value::Object(obj));
                        } else {
                            items.push(parse_yaml_scalar(after_dash));
                            i += 1;
                        }
                    } else if trimmed == "-" {
                        items.push(Value::String(String::new()));
                        i += 1;
                    } else {
                        break;
                    }
                }
                map.insert(key, Value::Array(items));
                continue;
            } else {
                map.insert(key, parse_yaml_scalar(rest));
                i += 1;
                continue;
            }
        }

        i += 1;
    }

    Value::Object(map)
}

/// Convert platform array from repo format (e.g. `["linux", "macos"]`) to DB
/// single-value format (`"linux"` | `"windows"` | `"both"`).
fn platform_array_to_string(platforms: &[serde_json::Value]) -> String {
    let has_linux = platforms
        .iter()
        .any(|p| p.as_str().is_some_and(|s| s == "linux" || s == "macos"));
    let has_windows = platforms.iter().any(|p| p.as_str() == Some("windows"));
    if has_linux && has_windows {
        "both".to_string()
    } else if has_windows {
        "windows".to_string()
    } else {
        "linux".to_string()
    }
}

/// Generate a deterministic collision-resistant ID for a repo-synced library item using SHA-256.
fn repo_item_id(repo_id: &str, namespace: &str, relative_path: &str) -> String {
    let scoped = format!("{}:{}", namespace, relative_path);
    format!(
        "repo-{}-{}",
        sha256_prefix(repo_id.as_bytes(), 8),
        sha256_prefix(scoped.as_bytes(), 8)
    )
}

/// Count existing library items from a specific repo.
fn count_repo_items(conn: &rusqlite::Connection, table: &str, repo_id: &str) -> usize {
    let sql = format!("SELECT COUNT(*) FROM {} WHERE source_repo_id = ?", table);
    conn.query_row(&sql, params![repo_id], |row| row.get::<_, i32>(0))
        .unwrap_or(0) as usize
}

// ---------------------------------------------------------------------------
// Import commands
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn import_commands_recursive(
    conn: &rusqlite::Connection,
    repo_id: &str,
    dir: &Path,
    base_dir: &Path,
    language: LibraryLanguage,
    item_label: &str,
    tag_hint: Option<&str>,
    result: &mut PullResult,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            result
                .errors
                .push(format!("read dir {}: {}", dir.display(), err));
            return;
        }
    };

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            result
                .errors
                .push(format!("symlink skipped: {}", entry.path().display()));
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            import_commands_recursive(
                conn, repo_id, &path, base_dir, language, item_label, tag_hint, result,
            );
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "yml" && ext != "yaml" {
            continue;
        }
        if !path_has_language_suffix(&path, language) {
            continue;
        }

        let relative = path
            .strip_prefix(base_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let id = repo_item_id(repo_id, item_label, &relative);

        let content = match read_bounded_repo_file(&path, MAX_IMPORT_FILE_BYTES) {
            Ok(c) => c,
            Err(e) => {
                result
                    .errors
                    .push(format!("read command {}: {}", relative, e));
                continue;
            }
        };

        let yaml = parse_yaml_to_json(&content);
        let name = yaml
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let command = yaml
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let url = yaml
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let category = yaml
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut tag_items: Vec<String> = yaml
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(tag) = tag_hint {
            if !tag_items.iter().any(|existing| existing == tag) {
                tag_items.push(tag.to_string());
            }
        }
        let tags = serde_json::to_string(&tag_items).unwrap_or_else(|_| "[]".to_string());
        let risk = yaml
            .get("risk")
            .and_then(|v| v.as_str())
            .unwrap_or("low")
            .to_string();
        let description = yaml
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let platform_arr: Vec<serde_json::Value> = yaml
            .get("platform")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let platform = if platform_arr.is_empty() {
            "linux".to_string()
        } else {
            platform_array_to_string(&platform_arr)
        };

        // Parse parameters from YAML (repo format: {name, description, required, default})
        let parameters = yaml
            .get("parameters")
            .and_then(|v| v.as_array())
            .map(|arr| normalize_yaml_parameters(arr))
            .unwrap_or_else(|| "[]".to_string());

        let insert_res = conn
            .prepare_cached(
                "INSERT INTO commands (id, name, command, category, tags, risk, description, platform, parameters, url, starred, is_builtin, source_repo_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0, ?11)",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    id, name, command, category, tags, risk, description, platform, parameters,
                    url, repo_id
                ])
            });
        match insert_res {
            Ok(_) => result.added.push(format!("{}: {}", item_label, relative)),
            Err(e) => result
                .errors
                .push(format!("{} {}: {}", item_label, relative, e)),
        }
    }
}

// ---------------------------------------------------------------------------
// Import scripts
// ---------------------------------------------------------------------------

/// 将 YAML 标量字段归一化为字符串 `Value::String`，防止 `default: true/false` 或数值破坏下游 `Param` 反序列化。
fn yaml_scalar_to_string_value(val: Option<&serde_json::Value>) -> serde_json::Value {
    let s = match val {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    };
    serde_json::Value::String(s)
}

fn normalize_yaml_parameters(arr: &[serde_json::Value]) -> String {
    let transformed: Vec<serde_json::Value> = arr
        .iter()
        .map(|p| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "name".to_string(),
                yaml_scalar_to_string_value(p.get("name")),
            );
            obj.insert(
                "description".to_string(),
                yaml_scalar_to_string_value(p.get("description")),
            );
            obj.insert(
                "required".to_string(),
                p.get("required")
                    .and_then(|v| v.as_bool())
                    .map(serde_json::Value::Bool)
                    .unwrap_or(serde_json::Value::Bool(false)),
            );
            obj.insert(
                "defaultValue".to_string(),
                yaml_scalar_to_string_value(p.get("default")),
            );
            serde_json::Value::Object(obj)
        })
        .collect();
    serde_json::to_string(&transformed).unwrap_or_else(|_| "[]".to_string())
}

fn script_parameters_from_meta(meta: &serde_json::Value) -> String {
    meta.get("parameters")
        .and_then(|v| v.as_array())
        .map(|arr| normalize_yaml_parameters(arr))
        .unwrap_or_else(|| "[]".to_string())
}

fn script_platform_from_meta(meta: &serde_json::Value, default_platform: &str) -> String {
    let platform_arr: Vec<serde_json::Value> = meta
        .get("platform")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if platform_arr.is_empty() {
        default_platform.to_string()
    } else {
        platform_array_to_string(&platform_arr)
    }
}

fn import_scripts_recursive(
    conn: &rusqlite::Connection,
    repo_id: &str,
    dir: &Path,
    base_dir: &Path,
    language_filter: LibraryLanguage,
    result: &mut PullResult,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            result
                .errors
                .push(format!("read dir {}: {}", dir.display(), err));
            return;
        }
    };

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            result
                .errors
                .push(format!("symlink skipped: {}", entry.path().display()));
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            import_scripts_recursive(conn, repo_id, &path, base_dir, language_filter, result);
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext == "json" {
            if !path_has_language_suffix(&path, language_filter) {
                continue;
            }

            let relative = path
                .strip_prefix(base_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let raw = match read_bounded_repo_file(&path, MAX_IMPORT_FILE_BYTES) {
                Ok(c) => c,
                Err(e) => {
                    result
                        .errors
                        .push(format!("read script {}: {}", relative, e));
                    continue;
                }
            };
            let meta: serde_json::Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    result
                        .errors
                        .push(format!("parse script {}: {}", relative, e));
                    continue;
                }
            };
            let url = match meta.get("url").and_then(|v| v.as_str()) {
                Some(v) if !v.trim().is_empty() => v.to_string(),
                _ => continue,
            };

            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let id = repo_item_id(repo_id, "script", &relative);
            let name = meta
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&stem)
                .to_string();
            let language = meta
                .get("language")
                .and_then(|v| v.as_str())
                .unwrap_or("shell")
                .to_string();
            let category = meta
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tags = meta
                .get("tags")
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "[]".to_string());
            let risk = meta
                .get("risk")
                .and_then(|v| v.as_str())
                .unwrap_or("low")
                .to_string();
            let description = meta
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = script_parameters_from_meta(&meta);
            let platform = script_platform_from_meta(&meta, "linux");

            let insert_res = conn
                .prepare_cached(
                    "INSERT INTO scripts (id, name, language, category, tags, risk, description, content, parameters, url, platform, starred, is_builtin, source_repo_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', ?8, ?9, ?10, 0, 0, ?11)",
                )
                .and_then(|mut stmt| {
                    stmt.execute(params![
                        id, name, language, category, tags, risk, description, parameters, url,
                        platform, repo_id
                    ])
                });
            match insert_res {
                Ok(_) => result.added.push(format!("script: {}", relative)),
                Err(e) => result.errors.push(format!("script {}: {}", relative, e)),
            }
            continue;
        }
        if !["sh", "py", "ps1"].contains(&ext) {
            continue;
        }
        if !path_has_language_suffix(&path, language_filter) {
            continue;
        }

        let relative = path
            .strip_prefix(base_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let id = repo_item_id(repo_id, "script", &relative);

        // Read script content
        let content = match read_bounded_repo_file(&path, MAX_IMPORT_FILE_BYTES) {
            Ok(c) => c,
            Err(e) => {
                result
                    .errors
                    .push(format!("read script {}: {}", relative, e));
                continue;
            }
        };

        // Try to read .meta.json
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let meta_file_name = format!("{}.meta.json", stem);
        let meta_path = path.parent().unwrap_or(dir).join(&meta_file_name);

        let default_lang = match ext {
            "sh" => "shell",
            "py" => "python",
            "ps1" => "powershell",
            _ => "shell",
        };

        let mut name = stem.clone();
        let mut language = default_lang.to_string();
        let mut category = String::new();
        let mut tags = "[]".to_string();
        let mut risk = "low".to_string();
        let mut description = String::new();
        let mut parameters = "[]".to_string();
        let mut url = String::new();
        let mut platform = "linux".to_string();

        match std::fs::symlink_metadata(&meta_path) {
            Ok(meta_stat) => {
                let meta_ft = meta_stat.file_type();
                if meta_ft.is_symlink() {
                    result
                        .errors
                        .push(format!("symlink skipped: {}", meta_path.display()));
                } else if !meta_ft.is_file() {
                    result.errors.push(format!(
                        "non-regular script metadata skipped: {}",
                        meta_path.display()
                    ));
                } else if let Ok(meta_content) =
                    read_bounded_repo_file(&meta_path, MAX_IMPORT_FILE_BYTES)
                {
                    if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_content) {
                        if let Some(v) = meta.get("name").and_then(|v| v.as_str()) {
                            name = v.to_string();
                        }
                        if let Some(v) = meta.get("language").and_then(|v| v.as_str()) {
                            language = v.to_string();
                        }
                        if let Some(v) = meta.get("category").and_then(|v| v.as_str()) {
                            category = v.to_string();
                        }
                        if let Some(arr) = meta.get("tags").and_then(|v| v.as_array()) {
                            if let Ok(s) = serde_json::to_string(arr) {
                                tags = s;
                            }
                        }
                        if let Some(v) = meta.get("risk").and_then(|v| v.as_str()) {
                            risk = v.to_string();
                        }
                        if let Some(v) = meta.get("description").and_then(|v| v.as_str()) {
                            description = v.to_string();
                        }
                        if let Some(v) = meta.get("url").and_then(|v| v.as_str()) {
                            url = v.to_string();
                        }
                        // Transform parameters from repo format to frontend format:
                        // repo: {name, description, required, default}
                        // frontend: {name, description, required, defaultValue}
                        parameters = script_parameters_from_meta(&meta);
                        platform = script_platform_from_meta(&meta, &platform);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                result.errors.push(format!(
                    "stat script metadata {}: {}",
                    meta_path.display(),
                    e
                ));
            }
        }

        let insert_res = conn
            .prepare_cached(
                "INSERT INTO scripts (id, name, language, category, tags, risk, description, content, parameters, url, platform, starred, is_builtin, source_repo_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, 0, ?12)",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    id, name, language, category, tags, risk, description, content, parameters,
                    url, platform, repo_id
                ])
            });
        match insert_res {
            Ok(_) => result.added.push(format!("script: {}", relative)),
            Err(e) => result.errors.push(format!("script {}: {}", relative, e)),
        }
    }
}

// ---------------------------------------------------------------------------
// Import quick actions
// ---------------------------------------------------------------------------

fn import_quick_actions(
    conn: &rusqlite::Connection,
    repo_id: &str,
    qa_dir: &Path,
    repo_path: &Path,
    language: LibraryLanguage,
    result: &mut PullResult,
) {
    let entries = match std::fs::read_dir(qa_dir) {
        Ok(e) => e,
        Err(err) => {
            result
                .errors
                .push(format!("read dir {}: {}", qa_dir.display(), err));
            return;
        }
    };

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            result
                .errors
                .push(format!("symlink skipped: {}", entry.path().display()));
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "json" {
            continue;
        }
        if !path_has_language_suffix(&path, language) {
            continue;
        }

        let relative = path
            .strip_prefix(repo_path)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let id = repo_item_id(repo_id, "quick-action", &relative);

        let raw = match read_bounded_repo_file(&path, MAX_IMPORT_FILE_BYTES) {
            Ok(c) => c,
            Err(e) => {
                result
                    .errors
                    .push(format!("read quick-action {}: {}", relative, e));
                continue;
            }
        };

        let qa: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                result
                    .errors
                    .push(format!("parse quick-action {}: {}", relative, e));
                continue;
            }
        };

        let name = qa
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let category = qa
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tags = qa
            .get("tags")
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| "[]".to_string());
        let description = qa
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        // Resolve steps into a single command string
        let command = resolve_quick_action_steps(&qa, repo_path, language, result);

        if command.is_empty() {
            result
                .errors
                .push(format!("quick-action {}: no commands resolved", relative));
            continue;
        }

        let insert_res = conn
            .prepare_cached(
                "INSERT INTO quick_actions (id, name, command, category, parameters, sort_order, starred, description, tags, language, source_repo_id) VALUES (?1, ?2, ?3, ?4, '[]', 0, 0, ?5, ?6, 'shell', ?7)",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    id, name, command, category, description, tags, repo_id
                ])
            });
        match insert_res {
            Ok(_) => result.added.push(format!("quick-action: {}", relative)),
            Err(e) => result
                .errors
                .push(format!("quick-action {}: {}", relative, e)),
        }
    }
}

/// Resolve a quick-action's `steps` into a single command string by reading
/// referenced command YAML and script files from the repo (rejecting traversal/symlinks).
fn resolve_quick_action_steps(
    qa: &serde_json::Value,
    repo_path: &Path,
    language: LibraryLanguage,
    result: &mut PullResult,
) -> String {
    let steps = match qa.get("steps").and_then(|v| v.as_array()) {
        Some(s) => s,
        None => return String::new(),
    };

    let mut commands = Vec::new();
    for step in steps {
        let step_type = step
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("command");
        let ref_path = match step.get("ref").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => continue,
        };

        let full_path = match safe_repo_join(repo_path, ref_path) {
            Ok(p) => p,
            Err(err) => {
                result.errors.push(format!(
                    "quick-action step rejected ({}): {}",
                    ref_path, err
                ));
                continue;
            }
        };
        if !path_has_language_suffix(&full_path, language) {
            continue;
        }
        match step_type {
            "command" => {
                if let Ok(content) = read_bounded_repo_file(&full_path, MAX_IMPORT_FILE_BYTES) {
                    let yaml = parse_yaml_to_json(&content);
                    // URL-based command: generate curl download-and-execute
                    if let Some(url) = yaml.get("url").and_then(|v| v.as_str()) {
                        if !url.is_empty() {
                            match crate::params::validate_remote_script_url(url) {
                                Ok(valid_url) => {
                                    if let Ok(quoted_url) =
                                        ops_core::security::shell_quote(valid_url)
                                    {
                                        commands
                                            .push(format!("curl -sSL -- {} | bash", quoted_url));
                                    }
                                }
                                Err(err) => {
                                    result.errors.push(format!(
                                        "quick-action URL rejected ({}): {}",
                                        ref_path, err
                                    ));
                                }
                            }
                        }
                    } else if let Some(cmd) = yaml.get("command").and_then(|v| v.as_str()) {
                        // Local command template
                        commands.push(cmd.to_string());
                    }
                }
            }
            "script" => {
                if let Ok(content) = read_bounded_repo_file(&full_path, MAX_IMPORT_FILE_BYTES) {
                    commands.push(content);
                }
            }
            _ => {}
        }
    }

    commands.join("\n")
}

// ---------------------------------------------------------------------------
// Main sync function
// ---------------------------------------------------------------------------

fn sync_library_from_repo(
    conn: &rusqlite::Connection,
    repo_id: &str,
    repo_path: &Path,
    language: LibraryLanguage,
    result: &mut PullResult,
) {
    validate_library_metadata(repo_path, language, result);

    // Count existing items from this repo for accurate diff reporting
    let old_cmds = count_repo_items(conn, "commands", repo_id);
    let old_scripts = count_repo_items(conn, "scripts", repo_id);
    let old_qa = count_repo_items(conn, "quick_actions", repo_id);
    let old_total = old_cmds + old_scripts + old_qa;

    // Delete all previously synced items from this repo
    conn.execute(
        "DELETE FROM commands WHERE source_repo_id = ?1",
        params![repo_id],
    )
    .unwrap_or(0);
    conn.execute(
        "DELETE FROM scripts WHERE source_repo_id = ?1",
        params![repo_id],
    )
    .unwrap_or(0);
    conn.execute(
        "DELETE FROM quick_actions WHERE source_repo_id = ?1",
        params![repo_id],
    )
    .unwrap_or(0);

    let check_repo_subdir = |dir: &Path, label: &str, result: &mut PullResult| -> bool {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    result
                        .errors
                        .push(format!("symlink directory rejected: {}", label));
                    false
                } else if !ft.is_dir() {
                    result
                        .errors
                        .push(format!("non-directory entry rejected: {}", label));
                    false
                } else {
                    true
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                result.errors.push(format!("stat dir {}: {}", label, e));
                false
            }
        }
    };

    // Import commands from YAML files
    let commands_dir = repo_path.join("commands");
    if check_repo_subdir(&commands_dir, "commands", result) {
        import_commands_recursive(
            conn,
            repo_id,
            &commands_dir,
            &commands_dir,
            language,
            "command",
            None,
            result,
        );
    }

    // OpsBatch-Library 仓库的 Docker 命令位于 docker-commands/ 目录
    let docker_dir = repo_path.join("docker-commands");
    if check_repo_subdir(&docker_dir, "docker-commands", result) {
        import_commands_recursive(
            conn,
            repo_id,
            &docker_dir,
            &docker_dir,
            language,
            "docker",
            Some("docker"),
            result,
        );
    }

    // Import scripts (with .meta.json metadata)
    let scripts_dir = repo_path.join("scripts");
    if check_repo_subdir(&scripts_dir, "scripts", result) {
        import_scripts_recursive(conn, repo_id, &scripts_dir, &scripts_dir, language, result);
    }

    // Import quick actions
    let qa_dir = repo_path.join("quick-actions");
    if check_repo_subdir(&qa_dir, "quick-actions", result) {
        import_quick_actions(conn, repo_id, &qa_dir, repo_path, language, result);
    }

    // Adjust result classification: on re-sync, report items as "updated" instead of "added"
    if old_total > 0 {
        let new_items = std::mem::take(&mut result.added);
        let new_total = new_items.len();

        // Classify by type
        for item in &new_items {
            result.updated.push(item.clone());
        }

        // Report removed items
        let removed = old_total as isize - new_total as isize;
        if removed > 0 {
            result
                .deleted
                .push(format!("{} items removed from repo", removed));
        }
    }
}

// ---------------------------------------------------------------------------
// Startup updates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartupUpdateResult {
    pub repo_id: String,
    pub url: String,
    pub pulled: bool,
    pub message: String,
}

/// Pull all enabled repos that are configured to update when OpsBatch starts.
pub async fn update_startup_repos(
    data_dir: PathBuf,
    pool: Pool,
) -> Result<Vec<StartupUpdateResult>, String> {
    let repos: Vec<(String, String)> = {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT id, url FROM github_repos WHERE enabled=1 AND update_on_startup=1")
            .map_err(|e| e.to_string())?;

        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };

    let mut results = Vec::new();

    for (repo_id, url) in &repos {
        // 逐仓库在阻塞线程内同步，避免阻塞主线程；各仓库间串行执行。
        let data_dir_clone = data_dir.clone();
        let repo_id_clone = repo_id.clone();
        let pool_clone = pool.clone();
        let pull_result = tokio::task::spawn_blocking(move || {
            pull_repo_blocking(pool_clone, data_dir_clone, repo_id_clone, None)
        })
        .await
        .map_err(|e| e.to_string());

        match pull_result {
            Ok(Ok(pull_result)) => {
                let failed = pull_result.added.is_empty()
                    && pull_result.updated.is_empty()
                    && !pull_result.errors.is_empty();
                results.push(StartupUpdateResult {
                    repo_id: repo_id.clone(),
                    url: url.clone(),
                    pulled: !failed,
                    message: if failed {
                        format!("同步失败: {}", pull_result.errors.join("; "))
                    } else {
                        "同步成功".to_string()
                    },
                });
            }
            Ok(Err(e)) => results.push(StartupUpdateResult {
                repo_id: repo_id.clone(),
                url: url.clone(),
                pulled: false,
                message: format!("同步失败: {}", e),
            }),
            Err(e) => results.push(StartupUpdateResult {
                repo_id: repo_id.clone(),
                url: url.clone(),
                pulled: false,
                message: format!("同步任务异常: {}", e),
            }),
        }
    }

    Ok(results)
}

pub async fn run_startup_repo_updates(
    core: &ops_core::Core,
) -> Result<Vec<StartupUpdateResult>, String> {
    let pool = core.db.pool.clone();
    let results = update_startup_repos(core.data_dir().to_path_buf(), pool).await?;
    log_startup_repo_update_summary(core, &results);
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_yaml_parameters_coerces_bool_and_number_defaults_to_strings() {
        let arr = vec![serde_json::json!({
            "name": "verbose",
            "description": 42,
            "required": true,
            "default": false
        })];
        let json_str = normalize_yaml_parameters(&arr);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed[0]["name"], serde_json::json!("verbose"));
        assert_eq!(parsed[0]["description"], serde_json::json!("42"));
        assert_eq!(parsed[0]["required"], serde_json::json!(true));
        assert_eq!(parsed[0]["defaultValue"], serde_json::json!("false"));
    }

    #[test]
    fn repo_cache_dir_distinguishes_branches_for_same_url() {
        let base = Path::new("/tmp/repos");
        let d_main = repo_cache_dir(base, "https://github.com/mio/ops.git", "main");
        let d_dev = repo_cache_dir(base, "https://github.com/mio/ops.git", "dev");
        assert_ne!(d_main, d_dev);
    }
}
