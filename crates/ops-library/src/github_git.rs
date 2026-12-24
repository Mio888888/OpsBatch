use std::env;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Validate a git branch name against option injection (`-`), traversal (`..`), and git ref rules.
pub fn validate_branch_name(branch: &str) -> Result<(), String> {
    if branch.is_empty() {
        return Err("分支名不能为空".to_string());
    }
    if branch.starts_with('-') || branch.starts_with('.') || branch.starts_with('/') {
        return Err(format!("非法分支名: {}", branch));
    }
    if branch.ends_with('.') || branch.ends_with('/') || branch.ends_with(".lock") {
        return Err(format!("非法分支名: {}", branch));
    }
    if branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return Err(format!("非法分支名: {}", branch));
    }
    if branch.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return Err(format!("分支名包含非法字符: {}", branch));
    }
    Ok(())
}

/// Validate a git repository URL / local path against leading `-` option injection,
/// whitespace, Windows `cmd.exe` metacharacters, and control chars.
pub fn validate_repo_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("仓库地址不能为空".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!("非法仓库地址: {}", trimmed));
    }
    if trimmed.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || ch == '\0'
            || matches!(ch, '"' | '&' | '|' | '<' | '>' | '^' | '%' | '!')
    }) {
        return Err("仓库地址包含非法字符、空白或控制字符".to_string());
    }
    Ok(())
}

/// 校验仓库地址：当携带 Token 时强制要求 `https://` 协议，无 Token 时允许本地目录路径以兼容测试。
pub fn validate_repo_url_for_token(url: &str, has_token: bool) -> Result<(), String> {
    validate_repo_url(url)?;
    if has_token && !url.trim().to_ascii_lowercase().starts_with("https://") {
        return Err("携带访问令牌的仓库地址必须使用 https:// 协议".to_string());
    }
    Ok(())
}

pub fn build_auth_callbacks(token: &str) -> Result<git2::RemoteCallbacks<'static>, String> {
    let mut callbacks = git2::RemoteCallbacks::new();
    let token = token.to_string();
    callbacks.credentials(move |_url, _username_from_url, _allowed_types| {
        git2::Cred::userpass_plaintext("x-access-token", &token)
    });
    Ok(callbacks)
}

pub fn should_retry_with_system_git(error: &git2::Error) -> bool {
    error.class() == git2::ErrorClass::Ssl
        || error
            .message()
            .to_ascii_lowercase()
            .contains("ssl handshake")
}

fn build_git_clone_args(url: &str, branch: &str, local_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("clone"),
        OsString::from("--branch"),
        OsString::from(branch),
        OsString::from("--"),
        OsString::from(url),
        local_path.as_os_str().to_os_string(),
    ]
}

fn build_git_update_steps(branch: &str) -> Vec<Vec<OsString>> {
    vec![
        vec![
            OsString::from("fetch"),
            OsString::from("--prune"),
            OsString::from("origin"),
            OsString::from(branch),
        ],
        vec![
            OsString::from("checkout"),
            OsString::from("-B"),
            OsString::from(branch),
            OsString::from("FETCH_HEAD"),
        ],
        vec![
            OsString::from("reset"),
            OsString::from("--hard"),
            OsString::from("FETCH_HEAD"),
        ],
    ]
}

fn create_git_askpass_script(temp_dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(temp_dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }

    // Windows 分支不使用 `|` 管道以免将 `%~1` 交给子 `cmd.exe` 二次解析；改用纯变量子串替换判定提示文本。
    #[cfg(windows)]
    let (script_path, script) = (
        temp_dir.join("opsbatch-git-askpass.bat"),
        "@echo off\r\nsetlocal EnableExtensions EnableDelayedExpansion\r\nset \"PROMPT=%~1\"\r\nif /I not \"!PROMPT:username=!\"==\"!PROMPT!\" (\r\n  echo(!OPSBATCH_GIT_USERNAME!\r\n) else (\r\n  echo(!OPSBATCH_GIT_PASSWORD!\r\n)\r\n",
    );

    #[cfg(not(windows))]
    let (script_path, script) = (
        temp_dir.join("opsbatch-git-askpass.sh"),
        "#!/bin/sh\ncase \"$1\" in\n  *Username*|*username*) printf '%s\\n' \"$OPSBATCH_GIT_USERNAME\" ;;\n  *) printf '%s\\n' \"$OPSBATCH_GIT_PASSWORD\" ;;\nesac\n",
    );

    std::fs::write(&script_path, script).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    Ok(script_path)
}

struct GitCliAuth {
    temp_dir: Option<PathBuf>,
    askpass_path: Option<PathBuf>,
    token: Option<String>,
}

impl GitCliAuth {
    fn new(token: Option<&str>) -> Result<Self, String> {
        let token = token.filter(|value| !value.is_empty()).map(str::to_string);
        let Some(_) = token else {
            return Ok(Self {
                temp_dir: None,
                askpass_path: None,
                token: None,
            });
        };

        let temp_dir = env::temp_dir().join(format!("opsbatch-git-{}", uuid::Uuid::new_v4()));
        let askpass_path = create_git_askpass_script(&temp_dir)?;
        Ok(Self {
            temp_dir: Some(temp_dir),
            askpass_path: Some(askpass_path),
            token,
        })
    }

    fn apply_to(&self, command: &mut Command) {
        command.env("GIT_TERMINAL_PROMPT", "0");
        if let (Some(askpass_path), Some(token)) = (&self.askpass_path, &self.token) {
            command.env("GIT_ASKPASS", askpass_path);
            command.env("OPSBATCH_GIT_USERNAME", "x-access-token");
            command.env("OPSBATCH_GIT_PASSWORD", token);
        }
    }
}

impl Drop for GitCliAuth {
    fn drop(&mut self) {
        if let Some(temp_dir) = &self.temp_dir {
            let _ = std::fs::remove_dir_all(temp_dir);
        }
    }
}

fn run_git_command(
    args: &[OsString],
    current_dir: Option<&Path>,
    auth: &GitCliAuth,
) -> Result<(), String> {
    run_git_command_with_timeout(args, current_dir, auth, GIT_COMMAND_TIMEOUT)
}

fn run_git_command_with_timeout(
    args: &[OsString],
    current_dir: Option<&Path>,
    auth: &GitCliAuth,
    timeout: Duration,
) -> Result<(), String> {
    let mut command = Command::new("git");
    if let Some(dir) = current_dir {
        command.current_dir(dir);
    }
    command
        // 禁用符号链接检出与仓库钩子执行，防止恶意同步仓库触发本地任意代码执行。
        .args([
            "-c",
            "core.symlinks=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 放入独立进程组，便于超时后一次性杀死 git 及其派生子进程（git-remote-https/ssh）
        command.process_group(0);
    }
    auth.apply_to(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| format!("run git failed: {}", e))?;

    let done = Arc::new((Mutex::new(0u8), Condvar::new()));
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let done_out = Arc::clone(&done);
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let (lock, cv) = &*done_out;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        *finished += 1;
        cv.notify_all();
        buf
    });

    let done_err = Arc::clone(&done);
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let (lock, cv) = &*done_err;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        *finished += 1;
        cv.notify_all();
        buf
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    {
        let (lock, cv) = &*done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *finished < 2 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                timed_out = true;
                break;
            };
            let (guard, wait_res) = cv
                .wait_timeout(finished, remaining)
                .unwrap_or_else(|e| e.into_inner());
            finished = guard;
            if wait_res.timed_out() && *finished < 2 {
                timed_out = true;
                break;
            }
        }
    }

    if timed_out {
        let pid = child.id();
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-9", &format!("-{}", pid)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();

        // 有界等待管道读取线程退出，防止极少数未释放管道描述符的子进程卡死调用线程
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        let (lock, cv) = &*done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *finished < 2 {
            let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, wait_res) = cv
                .wait_timeout(finished, rem)
                .unwrap_or_else(|e| e.into_inner());
            finished = guard;
            if wait_res.timed_out() {
                break;
            }
        }
        let threads_exited = *finished >= 2;
        drop(finished);
        if threads_exited {
            let _ = out_thread.join();
            let _ = err_thread.join();
        }

        let rendered_args = redact_git_text(
            &args
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            auth.token.as_deref(),
        );
        return Err(format!(
            "git {} timed out after {}s",
            rendered_args,
            timeout.as_secs()
        ));
    }

    let status = child
        .wait()
        .map_err(|e| format!("wait git failed: {}", e))?;
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    let output = Output {
        status,
        stdout,
        stderr,
    };

    if output.status.success() {
        return Ok(());
    }

    Err(format_git_failure(args, &output, auth.token.as_deref()))
}

fn format_git_failure(args: &[OsString], output: &Output, token: Option<&str>) -> String {
    let rendered_args = redact_git_text(
        &args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        token,
    );
    let stderr = redact_git_text(String::from_utf8_lossy(&output.stderr).trim(), token);
    let stdout = redact_git_text(String::from_utf8_lossy(&output.stdout).trim(), token);
    let detail = if stderr.is_empty() { stdout } else { stderr };
    format!(
        "git {} failed ({}): {}",
        rendered_args, output.status, detail
    )
}

fn url_credentials_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(https?|http|ssh|git)://([^/\s@]+)@")
            .expect("valid static git url credential regex")
    })
}

pub(crate) fn redact_git_text(text: &str, secret: Option<&str>) -> String {
    let masked_urls = url_credentials_re()
        .replace_all(text, "${1}://[redacted]@")
        .into_owned();
    match secret.filter(|value| !value.is_empty()) {
        Some(secret) => masked_urls.replace(secret, "[redacted]"),
        None => masked_urls,
    }
}

pub fn run_system_git_clone(
    url: &str,
    branch: &str,
    local_path: &Path,
    token: Option<&str>,
) -> Result<(), String> {
    validate_repo_url_for_token(url, token.is_some_and(|t| !t.is_empty()))?;
    validate_branch_name(branch)?;
    let auth = GitCliAuth::new(token)?;
    let args = build_git_clone_args(url, branch, local_path);
    run_git_command(&args, None, &auth)
}

pub fn run_system_git_update(
    local_path: &Path,
    branch: &str,
    token: Option<&str>,
) -> Result<(), String> {
    validate_branch_name(branch)?;
    let auth = GitCliAuth::new(token)?;
    for args in build_git_update_steps(branch) {
        run_git_command(&args, Some(local_path), &auth)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_args_keep_url_branch_and_path_as_separate_arguments() {
        let local_path = PathBuf::from("/tmp/ops batch/repos/abcd");
        let args = build_git_clone_args(
            "https://github.com/mio/ops-library.git",
            "release/2026.06",
            &local_path,
        );

        assert_eq!("clone", args[0].to_string_lossy());
        assert_eq!("--branch", args[1].to_string_lossy());
        assert_eq!("release/2026.06", args[2].to_string_lossy());
        assert_eq!("--", args[3].to_string_lossy());
        assert_eq!(
            "https://github.com/mio/ops-library.git",
            args[4].to_string_lossy()
        );
        assert_eq!(local_path.as_os_str(), args[5].as_os_str());
    }

    #[test]
    fn update_steps_fetch_branch_then_force_worktree_to_fetch_head() {
        let steps = build_git_update_steps("main");

        let fetch = steps[0]
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        let checkout = steps[1]
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        let reset = steps[2]
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        assert_eq!(vec!["fetch", "--prune", "origin", "main"], fetch);
        assert_eq!(vec!["checkout", "-B", "main", "FETCH_HEAD"], checkout);
        assert_eq!(vec!["reset", "--hard", "FETCH_HEAD"], reset);
    }

    #[test]
    fn askpass_script_uses_environment_without_embedding_token() {
        let temp_dir =
            std::env::temp_dir().join(format!("opsbatch-git-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let script_path = create_git_askpass_script(&temp_dir).unwrap();
        let script = std::fs::read_to_string(&script_path).unwrap();

        assert!(script.contains("OPSBATCH_GIT_PASSWORD"));
        assert!(!script.contains("ghp_secret_token"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn branch_and_url_validation_rejects_option_injection_and_traversal() {
        assert!(validate_branch_name("main").is_ok());
        assert!(validate_branch_name("release/2026.06").is_ok());
        for bad in [
            "",
            "--upload-pack=evil",
            "-b",
            "main..dev",
            "a@{0}",
            "bad branch",
            "bad\nbranch",
            "foo.lock",
        ] {
            assert!(validate_branch_name(bad).is_err(), "should reject {bad:?}");
        }
        assert!(validate_repo_url("https://github.com/mio/ops.git").is_ok());
        assert!(validate_repo_url("--upload-pack=sh").is_err());
        assert!(validate_repo_url("https://example.com/a\"b.git").is_err());
        assert!(validate_repo_url("https://example.com/a?x=1&calc.exe").is_err());
        assert!(validate_repo_url("https://example.com/a|evil").is_err());
        assert!(validate_repo_url("https://example.com/a b.git").is_err());
        assert!(validate_repo_url_for_token("http://example.com/repo.git", true).is_err());
        assert!(validate_repo_url_for_token("file:///tmp/repo", true).is_err());
        assert!(validate_repo_url_for_token("https://example.com/repo.git", true).is_ok());
        assert!(validate_repo_url_for_token("/tmp/local-repo", false).is_ok());
    }

    #[test]
    fn redact_git_text_strips_userinfo_urls_and_tokens() {
        let msg = "clone -- https://user:secret_pw@github.com/org/repo.git failed; token=tok_123 https://ghp_inline@github.com/a/b";
        let clean = redact_git_text(msg, Some("tok_123"));
        assert!(!clean.contains("secret_pw"));
        assert!(!clean.contains("tok_123"));
        assert!(!clean.contains("ghp_inline"));
        assert!(clean.contains("https://[redacted]@github.com/org/repo.git"));
        assert!(clean.contains("https://[redacted]@github.com/a/b"));
    }
}
