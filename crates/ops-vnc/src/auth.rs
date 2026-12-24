//! RFB authentication primitives: classic VNC (DES challenge) and Apple Remote Desktop (type 30, DH + AES-128-ECB).

#[cfg(test)]
use aes::cipher::BlockCipherDecrypt;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use anyhow::{bail, Result};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use rand::Rng;
use zeroize::{Zeroize, Zeroizing};

/// ARD / MS-Logon DH 参数最小模数长度（128 字节 = 1024 bit），拒绝弱素数与截断参数。
pub const MIN_DH_KEY_BYTES: usize = 128;
/// ARD / MS-Logon DH 参数最大模数长度（1024 字节 = 8192 bit），防超大模数 DoS。
pub const MAX_DH_KEY_BYTES: usize = 1024;

/// RFB VNC authentication: DES-ECB over the 16-byte challenge, key = password (8 bytes, zero padded)
/// with the bits of every key byte reversed.
pub fn vnc_auth_response(password: &str, challenge: &[u8; 16]) -> [u8; 16] {
    let mut key = [0u8; 8];
    for (i, b) in password.bytes().take(8).enumerate() {
        key[i] = b.reverse_bits();
    }
    let cipher = des::Des::new(&key.into());
    key.zeroize();
    let mut out = *challenge;
    for chunk in out.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(chunk.into());
    }
    out
}

/// Data the server sends for security type 30 (ARD).
pub struct ArdServerHello {
    pub generator: u16,
    pub prime: Vec<u8>,
    pub server_public: Vec<u8>,
}

fn pad_be(value: &BigUint, len: usize) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0u8; len.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

fn fill_field(dst: &mut [u8], text: &str) {
    // Fixed 64-byte field: NUL-terminated text, remainder random (as noVNC / Apple clients do).
    rand::rng().fill_bytes(dst);
    let bytes = text.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&bytes[..n]);
    dst[n] = 0;
}

/// 严格校验 DH 参数 `(p, g, B)`，防止弱素数、退化生成元、小子群或非法公钥导致密钥可预测。
fn validate_dh_params(hello: &ArdServerHello) -> Result<(BigUint, BigUint, BigUint)> {
    let key_len = hello.prime.len();
    if !(MIN_DH_KEY_BYTES..=MAX_DH_KEY_BYTES).contains(&key_len) {
        bail!(
            "invalid ARD DH prime length {key_len} (expected {MIN_DH_KEY_BYTES}..={MAX_DH_KEY_BYTES})"
        );
    }
    if hello.server_public.len() != key_len {
        bail!(
            "invalid ARD DH server public key length {} (expected {key_len})",
            hello.server_public.len()
        );
    }

    let p = BigUint::from_bytes_be(&hello.prime);
    if p.bits() < (MIN_DH_KEY_BYTES as u64) * 8 {
        bail!("weak ARD DH prime bit length {}", p.bits());
    }
    if !p.bit(0) {
        bail!("invalid ARD DH prime: modulus must be odd");
    }

    let one = BigUint::from(1u32);
    let p_minus_one = &p - &one;
    let g = BigUint::from(hello.generator);
    if g <= one || g >= p_minus_one {
        bail!("invalid ARD DH generator {}", hello.generator);
    }

    let server_pub = BigUint::from_bytes_be(&hello.server_public);
    if server_pub <= one || server_pub >= p_minus_one {
        bail!("invalid ARD DH server public key: must satisfy 1 < B < p - 1");
    }

    Ok((p, g, server_pub))
}

/// Apple ARD 认证客户端实现：返回 `(encrypted_credentials[128], client_public[keylen], aes_key[16])`。
pub fn ard_client_response_with_key(
    hello: &ArdServerHello,
    username: &str,
    password: &str,
) -> Result<(Vec<u8>, Vec<u8>, [u8; 16])> {
    let key_len = hello.prime.len();
    let (p, g, server_pub) = validate_dh_params(hello)?;

    let one = BigUint::from(1u32);
    let two = BigUint::from(2u32);
    let p_minus_one = &p - &one;
    let p_minus_three = &p - BigUint::from(3u32);

    let mut priv_bytes = Zeroizing::new(vec![0u8; key_len]);
    rand::rng().fill_bytes(&mut priv_bytes);
    let private = (BigUint::from_bytes_be(&priv_bytes) % &p_minus_three) + &two;

    let client_pub_val = g.modpow(&private, &p);
    if client_pub_val <= one || client_pub_val >= p_minus_one {
        bail!("degenerate ARD DH client public key");
    }
    let shared_val = server_pub.modpow(&private, &p);
    if shared_val <= one || shared_val >= p_minus_one {
        bail!("degenerate ARD DH shared secret");
    }

    let client_public = pad_be(&client_pub_val, key_len);
    let shared = Zeroizing::new(pad_be(&shared_val, key_len));
    let mut aes_key: [u8; 16] = Md5::digest(shared.as_slice()).into();

    let mut creds = [0u8; 128];
    fill_field(&mut creds[..64], username);
    fill_field(&mut creds[64..], password);
    let cipher = aes::Aes128::new(&aes_key.into());
    for block in creds.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(block.into());
    }
    let encrypted = creds.to_vec();
    creds.zeroize();
    let key_out = aes_key;
    aes_key.zeroize();
    Ok((encrypted, client_public, key_out))
}

/// Client side of ARD authentication. Returns `(encrypted_credentials[128], client_public[keylen])`.
pub fn ard_client_response(
    hello: &ArdServerHello,
    username: &str,
    password: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let (creds, client_public, mut ard_key) =
        ard_client_response_with_key(hello, username, password)?;
    ard_key.zeroize();
    Ok((creds, client_public))
}

/// 使用 ARD 会话 AES-128 密钥加密 16 字节键盘事件块（未开启整条流加密时 macOS `RFB 003.889` 通过消息 `0x10` 接收输入）。
pub fn ard_key_event_block(key: &[u8; 16], keysym: u32, down: bool, stamp: u32) -> [u8; 16] {
    let mut plain = [0u8; 16];
    plain[0] = 0xff;
    plain[1] = u8::from(down);
    plain[2..6].copy_from_slice(&keysym.to_be_bytes());
    plain[6..10].copy_from_slice(&stamp.to_be_bytes());
    let cipher = aes::Aes128::new(key.into());
    cipher.encrypt_block((&mut plain).into());
    plain
}

/// Server side of ARD (used by the mock server in tests): decrypt and split the credentials.
#[cfg(test)]
pub fn ard_server_decrypt(
    prime: &[u8],
    private: &BigUint,
    client_public: &[u8],
    encrypted: &[u8],
) -> (String, String) {
    let p = BigUint::from_bytes_be(prime);
    let shared = pad_be(
        &BigUint::from_bytes_be(client_public).modpow(private, &p),
        prime.len(),
    );
    let aes_key: [u8; 16] = Md5::digest(&shared).into();
    let cipher = aes::Aes128::new(&aes_key.into());
    let mut buf = encrypted.to_vec();
    for block in buf.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(block.into());
    }
    let cstr = |b: &[u8]| {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).into_owned()
    };
    (cstr(&buf[..64]), cstr(&buf[64..128]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_prime() -> Vec<u8> {
        hex(
            "ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f14374fe1356d6d51c245e485b576625e7ec6f44c42e9a637ed6b0bff5cb6f406b7edee386bfb5a899fa5ae9f24117c4b1fe649286651ece65381ffffffffffffffff",
        )
    }

    #[test]
    fn vnc_key_bits_are_reversed() {
        assert_eq!(0b0000_0001u8.reverse_bits(), 0b1000_0000);
        // Server-side check mirrors the client; also guards against accidental no-op.
        let challenge = [7u8; 16];
        let a = vnc_auth_response("secret", &challenge);
        let b = vnc_auth_response("secret", &challenge);
        let c = vnc_auth_response("Secret", &challenge);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, challenge);
    }

    #[test]
    fn vnc_response_matches_reference_des_vector() {
        // Reference computed with `openssl enc -des-ecb -nopad` over the bit-reversed key "secret".
        let expected = [
            0x02, 0xb0, 0x48, 0xd0, 0x34, 0x8e, 0x64, 0x76, 0x02, 0xb0, 0x48, 0xd0, 0x34, 0x8e,
            0x64, 0x76,
        ];
        assert_eq!(vnc_auth_response("secret", &[7u8; 16]), expected);
    }

    #[test]
    fn vnc_password_longer_than_8_is_truncated() {
        let ch = [3u8; 16];
        assert_eq!(
            vnc_auth_response("12345678", &ch),
            vnc_auth_response("12345678XYZ", &ch)
        );
    }

    #[test]
    fn ard_roundtrip() {
        // 128-byte (1024-bit) odd prime for the test; real servers send a 128-byte DH prime.
        let prime = sample_prime();
        let g = 2u16;
        let server_priv = BigUint::from_bytes_be(&[0x42; 128]);
        let server_pub = pad_be(
            &BigUint::from(g).modpow(&server_priv, &BigUint::from_bytes_be(&prime)),
            128,
        );
        let hello = ArdServerHello {
            generator: g,
            prime: prime.clone(),
            server_public: server_pub,
        };
        let (enc, client_pub) = ard_client_response(&hello, "alice", "p@ssw0rd").unwrap();
        assert_eq!(enc.len(), 128);
        assert_eq!(client_pub.len(), 128);
        let (u, p) = ard_server_decrypt(&prime, &server_priv, &client_pub, &enc);
        assert_eq!((u.as_str(), p.as_str()), ("alice", "p@ssw0rd"));
    }

    #[test]
    fn ard_rejects_weak_or_degenerate_dh_parameters() {
        let prime = sample_prime();
        let p_int = BigUint::from_bytes_be(&prime);
        let valid_pub = pad_be(
            &BigUint::from(2u32).modpow(&BigUint::from(5u32), &p_int),
            128,
        );

        // 过短的素数
        let short = ArdServerHello {
            generator: 2,
            prime: vec![0xff; 64],
            server_public: vec![0x02; 64],
        };
        assert!(ard_client_response(&short, "a", "b").is_err());

        // 偶数模数
        let mut even_prime = prime.clone();
        *even_prime.last_mut().unwrap() &= !1;
        assert!(ard_client_response(
            &ArdServerHello {
                generator: 2,
                prime: even_prime,
                server_public: valid_pub.clone(),
            },
            "a",
            "b"
        )
        .is_err());

        // 前导 0 伪装长度（实际位宽不足 1024 bit）
        let mut padded_small = vec![0u8; 128];
        padded_small[127] = 0x17;
        assert!(ard_client_response(
            &ArdServerHello {
                generator: 2,
                prime: padded_small,
                server_public: valid_pub.clone(),
            },
            "a",
            "b"
        )
        .is_err());

        // 非法生成元 g=0, g=1
        for bad_g in [0u16, 1u16] {
            assert!(ard_client_response(
                &ArdServerHello {
                    generator: bad_g,
                    prime: prime.clone(),
                    server_public: valid_pub.clone(),
                },
                "a",
                "b"
            )
            .is_err());
        }

        // 非法服务端公钥 B=0, B=1, B=p-1, B=p
        for bad_b in [
            BigUint::from(0u32),
            BigUint::from(1u32),
            &p_int - BigUint::from(1u32),
            p_int.clone(),
        ] {
            assert!(ard_client_response(
                &ArdServerHello {
                    generator: 2,
                    prime: prime.clone(),
                    server_public: pad_be(&bad_b, 128),
                },
                "a",
                "b"
            )
            .is_err());
        }

        // 公钥长度不匹配
        assert!(ard_client_response(
            &ArdServerHello {
                generator: 2,
                prime,
                server_public: vec![2u8; 64],
            },
            "a",
            "b"
        )
        .is_err());
    }

    #[test]
    fn ard_key_event_block_encrypts_expected_layout() {
        let key = [0x5au8; 16];
        let enc = ard_key_event_block(&key, 0xffeb, true, 0x0102_0304);
        let cipher = aes::Aes128::new(&key.into());
        let mut plain = enc;
        cipher.decrypt_block((&mut plain).into());
        assert_eq!(plain[0], 0xff);
        assert_eq!(plain[1], 1);
        assert_eq!(&plain[2..6], &0xffebu32.to_be_bytes());
        assert_eq!(&plain[6..10], &0x0102_0304u32.to_be_bytes());
        assert_eq!(&plain[10..], &[0u8; 6]);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
