//! 多云 API 签名基础密码学原语与编码辅助模块。

pub mod aliyun;
pub mod aws;
pub mod azure;
pub mod gcp;
pub mod huawei;
pub mod tencent;
pub mod volcengine;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// 按 RFC 3986 对 UTF-8 字节逐字节进行百分号编码（阿里云 RPC / AWS SigV4 通用）。
pub fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
                (b as char).to_string()
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect()
}

/// 计算 HMAC-SHA1 消息认证码（用于阿里云签名算法）。
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    let key_padded = {
        let mut k = [0u8; 64];
        if key.len() > 64 {
            let digest = sha1_hash(key);
            k[..20].copy_from_slice(&digest);
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        k
    };
    for i in 0..64 {
        ipad[i] ^= key_padded[i];
        opad[i] ^= key_padded[i];
    }
    let mut inner = ipad.to_vec();
    inner.extend_from_slice(data);
    let inner_hash = sha1_hash(&inner);
    let mut outer = opad.to_vec();
    outer.extend_from_slice(&inner_hash);
    sha1_hash(&outer).to_vec()
}

/// 计算 SHA-1 摘要（用于阿里云 HMAC-SHA1 签名；按轮次索引 w[] 为算法固有写法）。
#[allow(clippy::needless_range_loop)]
pub fn sha1_hash(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let ml = data.len() as u64 * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&ml.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut result = [0u8; 20];
    for (i, v) in [h0, h1, h2, h3, h4].iter().enumerate() {
        result[i * 4..(i + 1) * 4].copy_from_slice(&v.to_be_bytes());
    }
    result
}

/// 计算 HMAC-SHA256 消息认证码（用于 AWS SigV4 与腾讯云 TC3 签名）。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 支持任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// 计算原始 SHA-256 摘要字节。
pub fn sha256_raw(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// 将字节序列格式化为小写十六进制字符串。
pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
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
}
