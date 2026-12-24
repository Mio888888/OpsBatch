use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[path = "update_install.rs"]
mod install;
pub use install::*;

const RELEASES_PAGE_URL: &str = "https://github.com/Mio888888/OpsBatch/releases/latest";
const RELEASES_ATOM_URL: &str = "https://github.com/Mio888888/OpsBatch/releases.atom";
const RELEASES_DOWNLOAD_BASE: &str = "https://github.com/Mio888888/OpsBatch/releases/download";

/// Where releases are looked up and downloaded from. GitHub by default; `OPSBATCH_UPDATE_BASE=http://host:port`
/// points all three URLs at a mirror/mock with the same layout (`/releases/latest`, `/releases.atom`,
/// `/releases/download/<tag>/<asset>`).
#[derive(Debug, Clone)]
pub struct UpdateSource {
    pub releases_page_url: String,
    pub releases_atom_url: String,
    pub download_base: String,
    /// minisign public key (base64 of the key file, as in the Tauri updater config); when set, every installer must
    /// carry a valid `<asset>.sig` next to it.
    pub pubkey: Option<String>,
}

/// The updater key: injected at build time like the original's `__TAURI_UPDATER_PUBKEY__` placeholder, or given at
/// run time through `OPSBATCH_UPDATER_PUBKEY` (tests, mirrors with their own key).
fn resolve_pubkey(
    compile_time: Option<&str>,
    runtime_env: Option<&str>,
    release_mode: bool,
) -> Option<String> {
    let compiled = compile_time
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if release_mode {
        // Release 构建强制仅信任编译期公钥，绝不回退读取运行时环境变量以免被外部注入替换公钥
        return compiled;
    }
    runtime_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(compiled)
}

fn configured_pubkey() -> Option<String> {
    let env_val = std::env::var("OPSBATCH_UPDATER_PUBKEY").ok();
    resolve_pubkey(
        option_env!("OPSBATCH_UPDATER_PUBKEY"),
        env_val.as_deref(),
        !cfg!(any(debug_assertions, test)),
    )
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
    {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("base64 无效".into()),
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// `minisign` public key / signature as the Tauri tooling writes them: base64 of the usual two-line text files.
fn decode_minisign_text(b64: &str) -> Result<String, String> {
    String::from_utf8(base64_decode(b64)?).map_err(|_| "minisign 文本无效".to_string())
}

fn is_disallowed_update_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.is_empty() {
        return true;
    }
    let lower = h.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".local") || lower.ends_with(".internal") {
        return true;
    }
    let Ok(ip) = h.parse::<std::net::IpAddr>() else {
        return false;
    };
    let is_disallowed_v4 = |v4: std::net::Ipv4Addr| {
        let octets = v4.octets();
        let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
        v4.is_loopback()
            || v4.is_private()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_multicast()
            || is_cgnat
    };
    match ip {
        std::net::IpAddr::V4(v4) => is_disallowed_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_v4(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn validate_update_url_for_mode(url: &reqwest::Url, release_mode: bool) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("更新 URL 不允许包含 userinfo 凭据".to_string());
    }
    let scheme = url.scheme();
    if release_mode {
        if scheme != "https" {
            return Err("Release 模式仅允许 HTTPS 更新源".to_string());
        }
        let host = url.host_str().unwrap_or_default();
        if is_disallowed_update_host(host) {
            return Err(format!("Release 模式禁止使用内网或本机更新源主机: {host}"));
        }
    } else if scheme != "https" && scheme != "http" {
        return Err(format!("不支持的更新 URL 协议: {scheme}"));
    }
    Ok(())
}

/// 校验 release tag 白名单：仅允许可选 `v`/`V` 前缀加数字开头的语义化版本段，严禁路径分隔符、控制字符及 `..`。
pub fn validate_release_tag(tag: &str) -> Result<&str, String> {
    let trimmed = tag.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '&' | '\0')
        })
    {
        return Err(format!("无效的版本号标签: {tag}"));
    }
    let body = trimmed.trim_start_matches(['v', 'V']);
    if body.is_empty() || !body.as_bytes()[0].is_ascii_digit() {
        return Err(format!("无效的版本号标签: {tag}"));
    }
    if !body
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(format!("版本号标签包含非法字符: {tag}"));
    }
    Ok(trimmed)
}

impl UpdateSource {
    pub fn github() -> Self {
        Self {
            releases_page_url: RELEASES_PAGE_URL.into(),
            releases_atom_url: RELEASES_ATOM_URL.into(),
            download_base: RELEASES_DOWNLOAD_BASE.into(),
            pubkey: configured_pubkey(),
        }
    }

    pub fn with_base(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            releases_page_url: format!("{base}/releases/latest"),
            releases_atom_url: format!("{base}/releases.atom"),
            download_base: format!("{base}/releases/download"),
            pubkey: configured_pubkey(),
        }
    }

    pub fn from_env() -> Self {
        match std::env::var("OPSBATCH_UPDATE_BASE") {
            Ok(base) => {
                let trimmed = base.trim();
                if trimmed.is_empty() {
                    return Self::github();
                }
                let Ok(parsed) = reqwest::Url::parse(trimmed) else {
                    log::warn!("忽略格式无效的更新源覆盖: {trimmed}");
                    return Self::github();
                };
                if let Err(reason) =
                    validate_update_url_for_mode(&parsed, !cfg!(any(debug_assertions, test)))
                {
                    log::warn!("忽略不安全的更新源覆盖 ({reason}): {trimmed}");
                    return Self::github();
                }
                Self::with_base(trimmed)
            }
            _ => Self::github(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateInfo {
    pub has_update: bool,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_title: Option<String>,
    pub release_notes: Option<String>,
    pub published_at: Option<String>,
    pub release_url: String,
}

#[derive(Debug, Clone)]
struct ReleaseNotes {
    title: String,
    body: String,
    published_at: Option<String>,
}

const MAX_UPDATE_METADATA_BYTES: usize = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const METADATA_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 用户主动取消下载时返回的固定错误文案，供 UI 层区分取消与真实异常。
pub const UPDATE_CANCELLED_ERROR: &str = "更新下载已取消";

/// 判断错误字符串是否表示用户主动取消了更新下载。
pub fn is_update_cancelled_error(err: &str) -> bool {
    err == UPDATE_CANCELLED_ERROR
}

fn validate_update_source(source: &UpdateSource) -> Result<(), String> {
    let release_mode = !cfg!(any(debug_assertions, test));
    for (label, raw) in [
        ("releases_page_url", source.releases_page_url.as_str()),
        ("releases_atom_url", source.releases_atom_url.as_str()),
        ("download_base", source.download_base.as_str()),
    ] {
        let parsed =
            reqwest::Url::parse(raw).map_err(|e| format!("更新源 URL ({label}) 格式无效: {e}"))?;
        validate_update_url_for_mode(&parsed, release_mode)
            .map_err(|e| format!("更新源 URL ({label}) 不安全: {e}"))?;
    }
    Ok(())
}

fn update_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    let res = CLIENT.get_or_init(|| {
        crate::tls::install_default_crypto_provider();
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("更新请求重定向次数过多");
            }
            let release_mode = !cfg!(any(debug_assertions, test));
            if release_mode {
                if let Err(reason) = validate_update_url_for_mode(attempt.url(), true) {
                    return attempt.error(reason);
                }
                if attempt.previous().iter().any(|u| u.scheme() == "https")
                    && attempt.url().scheme() != "https"
                {
                    return attempt.error("禁止从 HTTPS 重定向降级到明文 HTTP");
                }
            } else if attempt.url().scheme() != "https" && attempt.url().scheme() != "http" {
                return attempt.error("不支持的更新重定向协议");
            }
            attempt.follow()
        });
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            // 仅限制单次读超时而非整包总时长，避免慢速网络下载大安装包被误掐断，同时断流 45s 即超时。
            .read_timeout(std::time::Duration::from_secs(45))
            .redirect(policy)
            .build()
            .map_err(|e| format!("初始化更新 HTTP 客户端失败: {e}"))
    });
    res.as_ref().map_err(Clone::clone)
}

async fn read_limited_text(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(format!("{label} 体积超出上限 ({len} > {max_bytes} bytes)"));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("读取{label}失败: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("{label} 体积超出上限 ({max_bytes} bytes)"));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| format!("解析{label} UTF-8 失败: {e}"))
}

fn extract_minisign_trusted_file(comment: &str) -> Option<&str> {
    comment.split_whitespace().find_map(|token| {
        let file = token.strip_prefix("file:")?;
        let trimmed = file.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    })
}

struct UpdatePartGuard {
    path: Option<PathBuf>,
}

impl UpdatePartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn commit(&mut self) {
        self.path = None;
    }
}

impl Drop for UpdatePartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub async fn check_app_update_from(
    source: &UpdateSource,
    current_version: &str,
) -> Result<AppUpdateInfo, String> {
    validate_update_source(source)?;
    let client = update_http_client()?;
    let current_version = current_version.to_string();
    let response = client
        .get(&source.releases_page_url)
        .header(reqwest::header::USER_AGENT, "OpsBatch update checker")
        .timeout(METADATA_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("检查更新失败: {}", e))?
        .error_for_status()
        .map_err(|e| format!("检查更新失败: {}", e))?;
    let release_url = response.url().to_string();
    let latest_version = parse_release_tag_from_url(&release_url)
        .ok_or_else(|| format!("解析更新信息失败: {}", release_url))?;
    let atom_notes = fetch_release_notes(source, &latest_version).await.ok();
    let release_notes = match atom_notes {
        Some(notes) if !notes.body.trim().is_empty() => Some(notes),
        fallback => match fetch_release_notes_from_manifest(source, &latest_version)
            .await
            .ok()
        {
            Some(manifest_notes) if !manifest_notes.body.trim().is_empty() => Some(manifest_notes),
            Some(manifest_notes) => fallback.or(Some(manifest_notes)),
            None => fallback,
        },
    };

    let has_update = is_remote_version_newer(&latest_version, &current_version);
    Ok(AppUpdateInfo {
        has_update,
        current_version,
        latest_version: Some(latest_version),
        release_title: release_notes.as_ref().map(|notes| notes.title.clone()),
        release_notes: release_notes.as_ref().map(|notes| notes.body.clone()),
        published_at: release_notes.and_then(|notes| notes.published_at),
        release_url,
    })
}

async fn fetch_release_notes(source: &UpdateSource, tag: &str) -> Result<ReleaseNotes, String> {
    let resp = update_http_client()?
        .get(&source.releases_atom_url)
        .header(reqwest::header::USER_AGENT, "OpsBatch update checker")
        .timeout(METADATA_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("获取更新内容失败: {}", e))?
        .error_for_status()
        .map_err(|e| format!("获取更新内容失败: {}", e))?;
    let feed = read_limited_text(resp, MAX_UPDATE_METADATA_BYTES, "更新日志").await?;

    parse_release_notes_from_feed(&feed, tag)
        .ok_or_else(|| format!("未找到版本 {} 的更新内容", tag))
}

async fn fetch_release_notes_from_manifest(
    source: &UpdateSource,
    tag: &str,
) -> Result<ReleaseNotes, String> {
    let valid_tag = validate_release_tag(tag)?;
    let base = source.download_base.trim_end_matches('/');
    let resp = update_http_client()?
        .get(format!("{base}/{valid_tag}/latest.json"))
        .header(reqwest::header::USER_AGENT, "OpsBatch update checker")
        .timeout(METADATA_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("获取更新清单失败: {e}"))?
        .error_for_status()
        .map_err(|e| format!("获取更新清单失败: {e}"))?;
    let text = read_limited_text(resp, MAX_UPDATE_METADATA_BYTES, "更新清单").await?;
    let manifest: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析更新清单 JSON 失败: {e}"))?;
    let body = manifest
        .get("notes")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let published_at = manifest
        .get("pub_date")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let title = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|v| format!("OpsBatch v{v}"))
        .unwrap_or_else(|| valid_tag.to_string());
    Ok(ReleaseNotes {
        title,
        body,
        published_at,
    })
}

fn normalize_update_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "aarch64" | "arm64" => Some("aarch64"),
        "x86_64" | "amd64" => Some("x86_64"),
        _ => None,
    }
}

fn validate_single_component_name(name: String) -> Option<String> {
    let mut comps = Path::new(&name).components();
    (matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none())
        .then_some(name)
}

/// 按当前平台返回更新资产候选文件名列表（按优先级从高到低排列）。
/// macOS 优先下载可直接原子替换 `.app` 的 `.app.tar.gz`，若缺失则回退 `.dmg`。
pub fn update_asset_candidates(version: &str, os: &str, arch: &str) -> Vec<String> {
    let Ok(valid_tag) = validate_release_tag(version) else {
        return Vec::new();
    };
    let version = valid_tag.trim_start_matches(['v', 'V']);
    let Some(arch) = normalize_update_arch(arch) else {
        return Vec::new();
    };
    let raw = match os {
        "macos" => vec![
            format!("OpsBatch-{version}-macos-{arch}.app.tar.gz"),
            format!("OpsBatch-{version}-macos-{arch}.dmg"),
        ],
        "windows" => vec![format!("OpsBatch-{version}-windows-{arch}-setup.exe")],
        "linux" => vec![format!("OpsBatch-{version}-linux-{arch}.AppImage")],
        _ => Vec::new(),
    };
    raw.into_iter()
        .filter_map(validate_single_component_name)
        .collect()
}

/// Name of the installer a release publishes for this platform (`version` may carry a leading `v`).
/// The release workflow in `.github/workflows/release.yml` uses the same names.
pub fn installer_asset_name(version: &str, os: &str, arch: &str) -> Option<String> {
    let valid_tag = validate_release_tag(version).ok()?;
    let version = valid_tag.trim_start_matches(['v', 'V']);
    let arch = normalize_update_arch(arch)?;
    let name = match os {
        "macos" => format!("OpsBatch-{version}-macos-{arch}.dmg"),
        "windows" => format!("OpsBatch-{version}-windows-{arch}-setup.exe"),
        "linux" => format!("OpsBatch-{version}-linux-{arch}.AppImage"),
        _ => return None,
    };
    validate_single_component_name(name)
}

fn ensure_not_cancelled(cancel: Option<&Arc<AtomicBool>>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err(UPDATE_CANCELLED_ERROR.to_string())
    } else {
        Ok(())
    }
}

/// Hash of `name` in a `sha256sum`-style listing (`<hex>  <file>` or `<hex> *<file>`).
pub fn parse_sha256sums(listing: &str, name: &str) -> Option<String> {
    listing.lines().find_map(|line| {
        let mut parts = line.trim().splitn(2, char::is_whitespace);
        let (hash, file) = (parts.next()?, parts.next()?.trim().trim_start_matches('*'));
        (file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_lowercase())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Download the installer of `tag` for `os`/`arch` into `dest_dir`, reporting `(downloaded, total)` while it
/// streams, and verify it against the release's `SHA256SUMS`. A missing listing, a missing entry or a mismatch
/// is an error and the partial file is removed — an unverified installer is never handed to the caller.
pub async fn download_update(
    source: &UpdateSource,
    tag: &str,
    current_version: &str,
    os: &str,
    arch: &str,
    dest_dir: &Path,
    on_progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, String> {
    download_update_cancellable(
        source,
        tag,
        current_version,
        os,
        arch,
        dest_dir,
        None,
        on_progress,
    )
    .await
}

/// 支持取消信号的可中止更新下载流程，保留全量 SHA-256 与 minisign 校验及临时文件清理保护。
#[allow(clippy::too_many_arguments)]
pub async fn download_update_cancellable(
    source: &UpdateSource,
    tag: &str,
    current_version: &str,
    os: &str,
    arch: &str,
    dest_dir: &Path,
    cancel: Option<Arc<AtomicBool>>,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, String> {
    #[cfg(not(any(debug_assertions, test)))]
    if source.pubkey.is_none() {
        return Err("未配置更新校验公钥，已拒绝未签名更新包".to_string());
    }
    validate_update_source(source)?;
    ensure_not_cancelled(cancel.as_ref())?;
    let tag = validate_release_tag(tag)?;
    if !is_remote_version_newer(tag, current_version) {
        return Err(format!(
            "目标版本 ({tag}) 不高于当前版本 ({current_version})，已拒绝降级或重复安装"
        ));
    }
    let candidates = update_asset_candidates(tag, os, arch);
    if candidates.is_empty() {
        return Err(format!("当前平台暂无可安装的更新包 ({os}/{arch})"));
    }
    let client = update_http_client()?;
    let base = source.download_base.trim_end_matches('/');
    ensure_not_cancelled(cancel.as_ref())?;
    let sums_resp = client
        .get(format!("{base}/{tag}/SHA256SUMS"))
        .header(reqwest::header::USER_AGENT, "OpsBatch updater")
        .timeout(METADATA_REQUEST_TIMEOUT)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("获取校验文件失败: {e}"))?;
    let sums = read_limited_text(sums_resp, MAX_UPDATE_METADATA_BYTES, "校验文件").await?;
    let (name, expected) = candidates
        .iter()
        .find_map(|candidate| {
            parse_sha256sums(&sums, candidate).map(|hash| (candidate.clone(), hash))
        })
        .ok_or_else(|| format!("校验文件中没有 {}", candidates.join(" 或 ")))?;
    ensure_not_cancelled(cancel.as_ref())?;
    // with an updater key configured the installer's minisign signature is mandatory (the Tauri updater's rule)
    let signature = match &source.pubkey {
        Some(key) => {
            let public = minisign_verify::PublicKey::decode(&decode_minisign_text(key)?)
                .map_err(|e| format!("更新公钥无效: {e}"))?;
            let sig_resp = client
                .get(format!("{base}/{tag}/{name}.sig"))
                .header(reqwest::header::USER_AGENT, "OpsBatch updater")
                .timeout(METADATA_REQUEST_TIMEOUT)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("获取签名文件失败: {e}"))?;
            let sig_b64 =
                read_limited_text(sig_resp, MAX_UPDATE_METADATA_BYTES, "签名文件").await?;
            let sig = minisign_verify::Signature::decode(&decode_minisign_text(&sig_b64)?)
                .map_err(|e| format!("签名文件无效: {e}"))?;
            let signed_file = extract_minisign_trusted_file(sig.trusted_comment())
                .ok_or_else(|| "签名文件缺少受信任文件名注释 (file:...)，已拒绝验证".to_string())?;
            if signed_file != name {
                return Err(format!(
                    "签名绑定文件名与当前安装包不匹配（签名: {signed_file}，预期: {name}）"
                ));
            }
            Some((public, sig, sig_b64))
        }
        None => None,
    };

    ensure_not_cancelled(cancel.as_ref())?;
    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|e| format!("创建下载目录失败: {e}"))?;
    let part = dest_dir.join(format!("{}.{}.part", name, uuid::Uuid::new_v4()));
    let target = dest_dir.join(&name);
    let sig_target = dest_dir.join(format!("{name}.sig"));
    let mut part_guard = UpdatePartGuard::new(part.clone());
    let result = async {
        use tokio::io::AsyncWriteExt;
        ensure_not_cancelled(cancel.as_ref())?;
        let mut response = client
            .get(format!("{base}/{tag}/{name}"))
            .header(reqwest::header::USER_AGENT, "OpsBatch updater")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("下载失败: {e}"))?;
        let total = response.content_length();
        if total.is_some_and(|t| t > MAX_INSTALLER_BYTES) {
            return Err(format!(
                "安装包体积超出允许上限 ({MAX_INSTALLER_BYTES} bytes)"
            ));
        }
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .await
            .map_err(|e| format!("写入下载文件失败: {e}"))?;
        let mut hasher = Sha256::new();
        let mut verifier = match &signature {
            Some((public, sig, _)) => Some(
                public
                    .verify_stream(sig)
                    .map_err(|e| format!("签名校验失败: {e}"))?,
            ),
            None => None,
        };
        let mut downloaded = 0u64;
        on_progress(0, total);
        while {
            ensure_not_cancelled(cancel.as_ref())?;
            true
        } {
            let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("下载失败: {e}"))?
            else {
                break;
            };
            ensure_not_cancelled(cancel.as_ref())?;
            downloaded = downloaded
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| "安装包大小溢出".to_string())?;
            if downloaded > MAX_INSTALLER_BYTES {
                return Err(format!(
                    "安装包体积超出允许上限 ({MAX_INSTALLER_BYTES} bytes)"
                ));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写入下载文件失败: {e}"))?;
            hasher.update(&chunk);
            if let Some(v) = verifier.as_mut() {
                v.update(&chunk);
            }
            on_progress(downloaded, total);
        }
        ensure_not_cancelled(cancel.as_ref())?;
        file.flush()
            .await
            .map_err(|e| format!("写入下载文件失败: {e}"))?;
        file.sync_all()
            .await
            .map_err(|e| format!("同步下载文件失败: {e}"))?;
        drop(file);
        if total.is_some_and(|t| t != downloaded) {
            return Err(format!("下载不完整: {downloaded}/{}", total.unwrap_or(0)));
        }
        if let Some(v) = verifier.as_mut() {
            v.finalize()
                .map_err(|e| format!("安装包签名校验失败: {e}"))?;
        }
        let actual = hex(&hasher.finalize());
        if actual != expected {
            return Err(format!("安装包校验失败 (SHA-256 不匹配): {name}"));
        }
        ensure_not_cancelled(cancel.as_ref())?;
        // 若启用公钥校验，同步落盘同目录 `<installer>.sig` 供重启提权助手二次验签。
        if let Some((_, _, sig_b64)) = &signature {
            let sig_part = dest_dir.join(format!("{name}.sig.{}.part", uuid::Uuid::new_v4()));
            let mut sig_guard = UpdatePartGuard::new(sig_part.clone());
            let mut sig_file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&sig_part)
                .await
                .map_err(|e| format!("写入签名文件失败: {e}"))?;
            sig_file
                .write_all(sig_b64.as_bytes())
                .await
                .map_err(|e| format!("写入签名文件失败: {e}"))?;
            sig_file
                .sync_all()
                .await
                .map_err(|e| format!("同步签名文件失败: {e}"))?;
            drop(sig_file);
            tokio::fs::rename(&sig_part, &sig_target)
                .await
                .map_err(|e| format!("保存签名文件失败: {e}"))?;
            sig_guard.commit();
        }
        tokio::fs::rename(&part, &target)
            .await
            .map_err(|e| format!("保存安装包失败: {e}"))?;
        part_guard.commit();
        Ok(target.clone())
    }
    .await;
    result
}

/// Hand a verified installer to the OS: macOS opens the disk image, Windows starts the installer asynchronously,
/// Linux reveals the AppImage (marked executable) because replacing a running AppImage is the user's call.
pub fn open_installer(path: &Path) -> Result<(), String> {
    use std::process::Command;
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打开安装包失败: {e}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let status = Command::new("/usr/bin/open").arg(path).status();
        #[cfg(all(unix, not(target_os = "macos")))]
        let status = {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            Command::new("xdg-open")
                .arg(path.parent().unwrap_or(path))
                .status()
        };
        match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(format!("打开安装包失败: {s}")),
            Err(e) => Err(format!("打开安装包失败: {e}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemVer {
    core: Vec<u64>,
    prerelease: Vec<String>,
}

/// 严格解析 SemVer 版本号：拒绝任何非纯数字主版本段（如 `v1.a.9`）。
fn parse_semver(value: &str) -> Option<ParsedSemVer> {
    let trimmed = value.trim();
    let without_prefix = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = without_prefix.split('+').next()?;
    let (core_raw, pre_raw) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    if core_raw.is_empty() {
        return None;
    }
    let mut core = Vec::new();
    for seg in core_raw.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        core.push(seg.parse::<u64>().ok()?);
    }
    while core.len() < 3 {
        core.push(0);
    }
    let prerelease = match pre_raw {
        Some(raw) => {
            if raw.is_empty() {
                return None;
            }
            let mut ids = Vec::new();
            for id in raw.split('.') {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                ids.push(id.to_string());
            }
            ids
        }
        None => Vec::new(),
    };
    Some(ParsedSemVer { core, prerelease })
}

fn compare_prerelease(a: &[String], b: &[String]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // SemVer 2.0.0：无预发布标识的正式版高于同主版本的预发布版。
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (left, right) in a.iter().zip(b.iter()) {
        let left_num = left
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| left.parse::<u64>().ok())
            .flatten();
        let right_num = right
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| right.parse::<u64>().ok())
            .flatten();
        let ord = match (left_num, right_num) {
            (Some(l), Some(r)) => l.cmp(&r),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => left.cmp(right),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn is_remote_version_newer(remote: &str, current: &str) -> bool {
    let (Some(remote_ver), Some(current_ver)) = (parse_semver(remote), parse_semver(current))
    else {
        return false;
    };
    let max_len = remote_ver.core.len().max(current_ver.core.len());
    for index in 0..max_len {
        let remote_part = *remote_ver.core.get(index).unwrap_or(&0);
        let current_part = *current_ver.core.get(index).unwrap_or(&0);
        if remote_part > current_part {
            return true;
        }
        if remote_part < current_part {
            return false;
        }
    }
    compare_prerelease(&remote_ver.prerelease, &current_ver.prerelease)
        == std::cmp::Ordering::Greater
}

fn parse_release_tag_from_url(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    let mut segments = url.path_segments()?;
    while let Some(segment) = segments.next() {
        if segment == "tag" {
            let tag = segments.next()?;
            return validate_release_tag(tag).ok().map(ToString::to_string);
        }
    }
    None
}

fn parse_release_notes_from_feed(feed: &str, tag: &str) -> Option<ReleaseNotes> {
    use regex::Regex;
    use std::sync::OnceLock;
    static ENTRY_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static UPDATED_RE: OnceLock<Regex> = OnceLock::new();
    static CONTENT_RE: OnceLock<Regex> = OnceLock::new();

    let entry_re = ENTRY_RE.get_or_init(|| Regex::new(r"(?s)<entry\b[^>]*>(.*?)</entry>").unwrap());
    let link_re = LINK_RE.get_or_init(|| Regex::new(r#"<link\b[^>]*href="([^"]+)""#).unwrap());
    let title_re = TITLE_RE.get_or_init(|| Regex::new(r"(?s)<title[^>]*>(.*?)</title>").unwrap());
    let updated_re =
        UPDATED_RE.get_or_init(|| Regex::new(r"(?s)<updated[^>]*>(.*?)</updated>").unwrap());
    let content_re =
        CONTENT_RE.get_or_init(|| Regex::new(r"(?s)<content[^>]*>(.*?)</content>").unwrap());

    let suffix = format!("/releases/tag/{}", tag);
    for caps in entry_re.captures_iter(feed) {
        let entry = &caps[1];
        let link_href = link_re
            .captures(entry)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or_default();
        if !link_href.ends_with(&suffix) {
            continue;
        }

        let title = title_re
            .captures(entry)
            .and_then(|c| c.get(1))
            .map(|m| decode_xml_entities(m.as_str().trim()))
            .unwrap_or_else(|| tag.to_string());
        let published_at = updated_re
            .captures(entry)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string());
        let body = content_re
            .captures(entry)
            .and_then(|c| c.get(1))
            .map(|m| html_fragment_to_text(&decode_xml_entities(m.as_str().trim())))
            .unwrap_or_default();

        return Some(ReleaseNotes {
            title,
            body,
            published_at,
        });
    }

    None
}

fn html_fragment_to_text(value: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static BR_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let br_re = BR_RE.get_or_init(|| Regex::new(r"(?i)<\s*(br|/p|/li)\b[^>]*>").unwrap());
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let with_line_breaks = br_re.replace_all(value, "\n");
    let without_tags = tag_re.replace_all(&with_line_breaks, "");

    without_tags
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_remote_version_newer_than_current() {
        assert!(is_remote_version_newer("v0.1.3", "0.1.2"));
        assert!(is_remote_version_newer("0.2.0", "0.1.9"));
        assert!(is_remote_version_newer("v1.0.0", "0.9.9"));
    }

    #[test]
    fn ignores_equal_or_older_remote_versions() {
        assert!(!is_remote_version_newer("v0.1.2", "0.1.2"));
        assert!(!is_remote_version_newer("0.1.1", "0.1.2"));
    }

    #[test]
    fn compares_semver_prerelease_and_rejects_malformed_versions() {
        assert!(is_remote_version_newer("v0.1.3-beta.1", "0.1.2"));
        assert!(!is_remote_version_newer("v0.1.2-beta.1", "0.1.2"));
        assert!(is_remote_version_newer("1.2.0", "1.2.0-beta.1"));
        assert!(is_remote_version_newer("1.2.0-beta.10", "1.2.0-beta.2"));
        assert!(is_remote_version_newer("1.2.0-rc.1", "1.2.0-beta.9"));
        assert!(!is_remote_version_newer("v1.a.9", "1.0.0"));
        assert!(!is_remote_version_newer("1.0.0", "v1.a.9"));
        assert!(!is_remote_version_newer("1.2.0-", "1.1.0"));
    }

    #[test]
    fn check_app_update_from_rejects_invalid_source_url() {
        let bad = UpdateSource {
            releases_page_url: "ftp://example.com/releases/latest".into(),
            releases_atom_url: "https://example.com/releases.atom".into(),
            download_base: "https://example.com/releases/download".into(),
            pubkey: None,
        };
        let err = crate::rt::block_on(check_app_update_from(&bad, "1.0.0")).unwrap_err();
        assert!(err.contains("不支持的更新 URL 协议"), "{err}");
    }

    #[test]
    fn parses_latest_release_redirect_url_tag() {
        let tag =
            parse_release_tag_from_url("https://github.com/Mio888888/OpsBatch/releases/tag/v0.1.3");
        assert_eq!(Some("v0.1.3".to_string()), tag);
    }

    #[test]
    fn parses_release_notes_from_atom_feed() {
        let feed = r#"
            <feed>
              <entry>
                <title>v0.1.3</title>
                <link href="https://github.com/Mio888888/OpsBatch/releases/tag/v0.1.3" />
                <updated>2026-06-12T10:00:00Z</updated>
                <content type="html">&lt;ul&gt;&lt;li&gt;新增更新弹窗&lt;/li&gt;&lt;li&gt;修复检查更新频率限制&lt;/li&gt;&lt;/ul&gt;</content>
              </entry>
            </feed>
        "#;

        let notes = parse_release_notes_from_feed(feed, "v0.1.3").expect("release notes");

        assert_eq!("v0.1.3", notes.title);
        assert_eq!(Some("2026-06-12T10:00:00Z".to_string()), notes.published_at);
        assert!(notes.body.contains("新增更新弹窗"));
        assert!(notes.body.contains("修复检查更新频率限制"));
    }

    #[test]
    fn installer_names_follow_the_release_convention() {
        assert_eq!(
            installer_asset_name("v0.2.0", "macos", "aarch64").as_deref(),
            Some("OpsBatch-0.2.0-macos-aarch64.dmg")
        );
        assert_eq!(
            installer_asset_name("0.2.0", "windows", "amd64").as_deref(),
            Some("OpsBatch-0.2.0-windows-x86_64-setup.exe")
        );
        assert_eq!(
            installer_asset_name("0.2.0", "linux", "x86_64").as_deref(),
            Some("OpsBatch-0.2.0-linux-x86_64.AppImage")
        );
        assert!(installer_asset_name("0.2.0", "freebsd", "x86_64").is_none());
        assert!(installer_asset_name("0.2.0", "macos", "riscv64").is_none());
    }

    #[test]
    fn checksum_listing_is_parsed_strictly() {
        let h = "a".repeat(64);
        let listing = format!(
            "{h}  OpsBatch-1.0.0-macos-aarch64.dmg\n{}  *other.exe\nbad  short.bin\n",
            "B".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&listing, "OpsBatch-1.0.0-macos-aarch64.dmg"),
            Some(h)
        );
        assert_eq!(
            parse_sha256sums(&listing, "other.exe"),
            Some("b".repeat(64))
        );
        assert_eq!(parse_sha256sums(&listing, "short.bin"), None);
        assert_eq!(parse_sha256sums(&listing, "missing"), None);
    }

    #[test]
    fn source_can_be_redirected_to_a_mirror() {
        let s = UpdateSource::with_base("http://127.0.0.1:9/");
        assert_eq!(s.releases_page_url, "http://127.0.0.1:9/releases/latest");
        assert_eq!(s.download_base, "http://127.0.0.1:9/releases/download");
    }

    #[test]
    fn empty_runtime_env_never_clears_compile_time_pubkey() {
        assert_eq!(
            resolve_pubkey(Some("builtin-key"), Some(""), false).as_deref(),
            Some("builtin-key")
        );
        assert_eq!(
            resolve_pubkey(Some("builtin-key"), Some("  "), true).as_deref(),
            Some("builtin-key")
        );
        assert_eq!(
            resolve_pubkey(Some("builtin-key"), Some("override"), true).as_deref(),
            Some("builtin-key")
        );
        assert_eq!(resolve_pubkey(None, Some("attacker-key"), true), None);
        assert_eq!(
            resolve_pubkey(Some("builtin-key"), Some("mirror-key"), false).as_deref(),
            Some("mirror-key")
        );
        assert!(installer_asset_name("v1.0.0/../evil", "macos", "aarch64").is_none());
        assert_eq!(
            parse_release_tag_from_url("https://github.com/org/repo/releases/tag/.."),
            None
        );
    }
}
