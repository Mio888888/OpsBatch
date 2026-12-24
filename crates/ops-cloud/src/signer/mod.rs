//! 多云 API 签名基础密码学原语与编码辅助模块。

pub mod aliyun;
pub mod aws;
pub mod azure;
pub mod gcp;
pub mod huawei;
pub mod tencent;
pub mod volcengine;

use ring::{digest, hmac};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// 按 RFC 3986 对 UTF-8 字节逐字节进行百分号编码（阿里云 RPC / AWS SigV4 通用）。
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// 计算 HMAC-SHA1 消息认证码（用于阿里云签名算法）。
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    hmac::sign(&k, data).as_ref().to_vec()
}

/// 计算 SHA-1 摘要（用于测试及兼容摘要验证）。
pub fn sha1_hash(data: &[u8]) -> [u8; 20] {
    let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    let mut result = [0u8; 20];
    result.copy_from_slice(d.as_ref());
    result
}

/// 计算 HMAC-SHA256 消息认证码（用于 AWS SigV4 与腾讯云 TC3 签名）。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, data).as_ref().to_vec()
}

/// 计算原始 SHA-256 摘要字节。
pub fn sha256_raw(data: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, data).as_ref().to_vec()
}

/// 将字节序列格式化为小写十六进制字符串。
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

/// 构造 HTTP 请求头名称，防止包含控制字符/非法字节时静默跳过请求头。
pub(crate) fn header_name(
    name: &str,
) -> Result<reqwest::header::HeaderName, crate::model::CloudError> {
    reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
        crate::model::CloudError::Auth(format!("请求头名称包含非法字符: {}", name.trim()))
    })
}

/// 构造 HTTP 请求头值，防止密钥或凭据包含换行/不可见字符时静默丢弃 `Authorization` 等关键头。
pub(crate) fn header_value(
    label: &str,
    value: &str,
) -> Result<reqwest::header::HeaderValue, crate::model::CloudError> {
    reqwest::header::HeaderValue::from_str(value).map_err(|_| {
        crate::model::CloudError::Auth(format!(
            "凭据或请求参数（{}）包含换行或非法控制字符，无法构造请求头",
            label
        ))
    })
}

/// 计算 SHA-256 的小写十六进制摘要字符串。
pub fn hex_sha256(data: &[u8]) -> String {
    hex_encode(&sha256_raw(data))
}

/// Access Token 提前刷新缓冲窗口（秒）。
const OAUTH_TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

#[derive(Clone)]
struct CachedOAuthToken {
    access_token: String,
    expires_at_unix: i64,
}

impl Drop for CachedOAuthToken {
    fn drop(&mut self) {
        crate::model::wipe_string(&mut self.access_token);
    }
}

/// 先按 RFC 3986 编码键值，再按编码后 `(key, value)` 字节序排序并拼接规范查询串。
pub(crate) fn canonical_query_string(
    params: &std::collections::BTreeMap<String, String>,
) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (percent_encode(k), percent_encode(v)))
        .collect();
    encoded.sort_by(|a, b| {
        a.0.as_bytes()
            .cmp(b.0.as_bytes())
            .then_with(|| a.1.as_bytes().cmp(b.1.as_bytes()))
    });
    encoded
        .into_iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("&")
}

/// 统一清理所有云厂商的进程内 OAuth2 Token 缓存（用于锁库或凭据批量失效场景）。
pub fn clear_all_token_caches() {
    gcp::clear_token_cache();
    azure::clear_token_cache();
}

/// 细粒度按键互斥锁表：持锁守卫释放时自动回收不再被其他线程持有的空闲键，防止内存长期增长。
pub(crate) struct KeyedMutexMap {
    locks: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
    >,
}

impl KeyedMutexMap {
    pub(crate) const fn new() -> Self {
        Self {
            locks: std::sync::OnceLock::new(),
        }
    }

    fn map(
        &self,
    ) -> &std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>
    {
        self.locks
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    /// 阻塞获取指定键的互斥锁守卫，释放时自动回收空闲键。
    pub(crate) fn lock<'a>(&'a self, key: &str) -> KeyedMutexGuard<'a> {
        let arc = {
            let mut guard = self.map().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entry(key.to_string())
                .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
                .clone()
        };
        let lock_guard = arc.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `arc` 存活于守卫结构体中且排在 `_guard` 之后析构，保证锁引用生命周期有效。
        let static_guard: std::sync::MutexGuard<'static, ()> =
            unsafe { std::mem::transmute(lock_guard) };
        KeyedMutexGuard {
            map: self,
            key: key.to_string(),
            _guard: Some(static_guard),
            arc,
        }
    }

    pub(crate) fn prune_idle(&self) {
        if let Some(locks) = self.locks.get() {
            let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
        }
    }
}

/// [`KeyedMutexMap`] 返回的 RAII 锁守卫；析构时先释放内层锁，再尝试回收空闲键。
pub(crate) struct KeyedMutexGuard<'a> {
    map: &'a KeyedMutexMap,
    key: String,
    _guard: Option<std::sync::MutexGuard<'static, ()>>,
    arc: std::sync::Arc<std::sync::Mutex<()>>,
}

impl Drop for KeyedMutexGuard<'_> {
    fn drop(&mut self) {
        // 先释放内层 MutexGuard，再检查引用计数并在无人等待时回收键
        self._guard.take();
        if let Some(locks) = self.map.locks.get() {
            let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&self.key) {
                if std::sync::Arc::ptr_eq(existing, &self.arc)
                    && std::sync::Arc::strong_count(existing) == 2
                {
                    guard.remove(&self.key);
                }
            }
        }
    }
}

/// 线程安全的 OAuth2 Token 进程内共享缓存（带按 key 串行化刷新锁与空闲键回收，防止并发同步击穿）。
pub(crate) struct OAuthTokenCache {
    cache:
        std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, CachedOAuthToken>>>,
    refresh_locks: KeyedMutexMap,
}

impl Default for OAuthTokenCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OAuthTokenCache {
    pub(crate) const fn new() -> Self {
        Self {
            cache: std::sync::OnceLock::new(),
            refresh_locks: KeyedMutexMap::new(),
        }
    }

    fn cache_map(&self) -> &std::sync::Mutex<std::collections::HashMap<String, CachedOAuthToken>> {
        self.cache
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    pub(crate) fn get_or_refresh<F>(
        &self,
        key: String,
        now_unix: i64,
        fetch: F,
    ) -> Result<String, crate::model::CloudError>
    where
        F: FnOnce() -> Result<(String, i64), crate::model::CloudError>,
    {
        let cache = self.cache_map();
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(&key) {
                if now_unix.saturating_add(OAUTH_TOKEN_REFRESH_MARGIN_SECS) < entry.expires_at_unix
                {
                    return Ok(entry.access_token.clone());
                }
            }
        }

        // 同键串行刷新，避免多区域并发同步同时击穿触发多次 OAuth2 请求；退出自动回收空闲锁键。
        let _refresh_guard = self.refresh_locks.lock(&key);

        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(&key) {
                if now_unix.saturating_add(OAUTH_TOKEN_REFRESH_MARGIN_SECS) < entry.expires_at_unix
                {
                    return Ok(entry.access_token.clone());
                }
            }
        }

        let (access_token, expires_in) = fetch()?;
        let cached = CachedOAuthToken {
            access_token: access_token.clone(),
            expires_at_unix: now_unix.saturating_add(expires_in),
        };
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now_unix < entry.expires_at_unix);
        guard.insert(key, cached);
        Ok(access_token)
    }

    pub(crate) fn clear(&self) {
        if let Some(cache) = self.cache.get() {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.clear();
        }
        self.refresh_locks.prune_idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_fips_180_vectors() {
        assert_eq!(
            hex_encode(&sha1_hash(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex_encode(&sha1_hash(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex_encode(&sha1_hash(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn hmac_sha1_matches_rfc2202_vectors() {
        assert_eq!(
            hex_encode(&hmac_sha1(&[0x0b; 20], b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            hex_encode(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // 密钥超过分组大小（64 字节）时先对密钥做一次 SHA-1 摘要
        assert_eq!(
            hex_encode(&hmac_sha1(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_vectors() {
        // RFC 4231 Test Case 1 & Test Case 2
        assert_eq!(
            hex_encode(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn percent_encode_follows_rfc3986_for_aliyun_signatures() {
        assert_eq!(
            percent_encode("a b&c=d/e~f-g_h.i*j"),
            "a%20b%26c%3Dd%2Fe~f-g_h.i%2Aj"
        );
        assert_eq!(percent_encode("中"), "%E4%B8%AD");
    }

    #[test]
    fn canonical_query_sorts_by_encoded_bytes_and_keyed_lock_prunes_idle() {
        let mut params = std::collections::BTreeMap::new();
        // '!' 编码为 "%21" (0x25)，排序应先于 '-' (0x2D)
        params.insert("a-key".to_string(), "1".to_string());
        params.insert("a!key".to_string(), "2".to_string());
        assert_eq!(canonical_query_string(&params), "a%21key=2&a-key=1");

        let locks = KeyedMutexMap::new();
        {
            let _g = locks.lock("tmp-key");
            assert_eq!(locks.map().lock().unwrap().len(), 1);
        }
        assert_eq!(locks.map().lock().unwrap().len(), 0);
    }
}
