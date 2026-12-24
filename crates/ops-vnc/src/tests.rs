use crate::auth::{ard_server_decrypt, vnc_auth_response};
use crate::client::*;
use flate2::Compression;
use num_bigint::BigUint;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const W: u16 = 64;
const H: u16 = 32;

async fn read_exact_vec(s: &mut DuplexStream, n: usize) -> Vec<u8> {
    let mut b = vec![0; n];
    s.read_exact(&mut b).await.unwrap();
    b
}

/// Plays the server role. `sec` selects the security type; returns Err(()) if the client failed auth.
async fn mock_server(
    mut s: DuplexStream,
    version: &str,
    sec: u8,
    user: &str,
    pass: &str,
) -> Result<(), ()> {
    let apple = version == "RFB 003.889\n";
    s.write_all(version.as_bytes()).await.unwrap();
    let cver = read_exact_vec(&mut s, 12).await;
    if apple {
        assert_eq!(cver, b"RFB 003.889\n");
    }
    let v38 = cver == b"RFB 003.008\n" || apple;
    let v33 = cver == b"RFB 003.003\n";
    if v33 {
        s.write_u32(sec as u32).await.unwrap();
    } else {
        s.write_all(&[1, sec]).await.unwrap();
        assert_eq!(read_exact_vec(&mut s, 1).await[0], sec);
    }
    let ok = match sec {
        SEC_NONE => true,
        SEC_VNC => {
            let ch = [9u8; 16];
            s.write_all(&ch).await.unwrap();
            read_exact_vec(&mut s, 16).await == vnc_auth_response(pass, &ch)
        }
        SEC_ARD => {
            let prime = hex_prime();
            let g = 2u16;
            let sp = BigUint::from_bytes_be(&[0x37; 128]);
            let pb = BigUint::from_bytes_be(&prime);
            let spub = {
                let b = BigUint::from(g).modpow(&sp, &pb).to_bytes_be();
                let mut o = vec![0; 128 - b.len()];
                o.extend(b);
                o
            };
            s.write_u16(g).await.unwrap();
            s.write_u16(128).await.unwrap();
            s.write_all(&prime).await.unwrap();
            s.write_all(&spub).await.unwrap();
            let enc = read_exact_vec(&mut s, 128).await;
            let cpub = read_exact_vec(&mut s, 128).await;
            ard_server_decrypt(&prime, &sp, &cpub, &enc) == (user.to_string(), pass.to_string())
        }
        _ => unreachable!(),
    };
    if sec != SEC_NONE || v38 {
        s.write_u32(if ok { 0 } else { 1 }).await.unwrap();
        if !ok && v38 && !apple {
            s.write_u32(4).await.unwrap();
            s.write_all(b"nope").await.unwrap();
        }
    }
    if !ok {
        return Err(());
    }
    let init = read_exact_vec(&mut s, 1).await; // ClientInit
    assert_eq!(init.len(), 1);
    if apple {
        assert_eq!(init[0], 0xc1);
    }
    s.write_u16(W).await.unwrap();
    s.write_u16(H).await.unwrap();
    s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
        .await
        .unwrap();
    s.write_u32(4).await.unwrap();
    s.write_all(b"mock").await.unwrap();

    if apple {
        // Apple post-init messages: ViewerInfo(66) + SetMode(4) + SetDisplay(8) + AutoPasteboard(8)
        assert_eq!(read_exact_vec(&mut s, 66).await[0], 0x21);
        assert_eq!(read_exact_vec(&mut s, 4).await, [0x0a, 0, 0, 1]);
        assert_eq!(read_exact_vec(&mut s, 8).await, [0x0d, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(read_exact_vec(&mut s, 8).await, [0x15, 0, 0, 1, 0, 0, 0, 0]);
    }
    assert_eq!(read_exact_vec(&mut s, 20).await[0], 0); // SetPixelFormat
    let hdr = read_exact_vec(&mut s, 4).await; // SetEncodings
    assert_eq!(hdr[0], 2);
    let n = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    read_exact_vec(&mut s, n * 4).await;
    assert_eq!(read_exact_vec(&mut s, 10).await[0], 3); // FramebufferUpdateRequest

    // FramebufferUpdate: Raw 4x2 @ (0,0); CopyRect 4x2 @ (8,0) from (0,0); ZRLE solid 10x4 @ (0,8); ZRLE 70x2 with RLE.
    let mut u = vec![0u8, 0];
    u.extend_from_slice(&4u16.to_be_bytes());
    let rect = |x: u16, y: u16, w: u16, h: u16, enc: i32| {
        let mut r = Vec::new();
        for v in [x, y, w, h] {
            r.extend_from_slice(&v.to_be_bytes());
        }
        r.extend_from_slice(&enc.to_be_bytes());
        r
    };
    u.extend(rect(0, 0, 4, 2, 0));
    for i in 0..8u8 {
        u.extend_from_slice(&[i * 10, i * 10 + 1, i * 10 + 2, 0]); // B G R X
    }
    u.extend(rect(8, 0, 4, 2, 1));
    u.extend_from_slice(&0u16.to_be_bytes());
    u.extend_from_slice(&0u16.to_be_bytes());
    u.extend(rect(0, 8, 10, 4, 16));
    // Both ZRLE rects share ONE continuing zlib stream, each ending in a sync flush (as real servers do).
    // Tile bytes: solid = [1, B, G, R]; plain RLE = [0x80, B, G, R, run-1 bytes...].
    let mut stream = flate2::Compress::new(Compression::fast(), true);
    let mut chunk = |input: &[u8]| {
        let mut out = Vec::with_capacity(256);
        stream
            .compress_vec(input, &mut out, flate2::FlushCompress::Sync)
            .unwrap();
        out
    };
    let c1 = chunk(&[1, 10, 20, 30]);
    // 64x2 = 128 px: run = 1 + 127 = 128 of colour (B,G,R)=(1,2,3)
    let c2 = chunk(&[0x80, 1, 2, 3, 127]);
    u.extend_from_slice(&(c1.len() as u32).to_be_bytes());
    u.extend(c1);
    u.extend(rect(0, 16, 64, 2, 16));
    u.extend_from_slice(&(c2.len() as u32).to_be_bytes());
    u.extend(c2);
    s.write_all(&u).await.unwrap();
    // keep the stream open until the client is done
    let _ = s.read_u8().await;
    Ok(())
}

fn hex_prime() -> Vec<u8> {
    let s = "ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f14374fe1356d6d51c245e485b576625e7ec6f44c42e9a637ed6b0bff5cb6f406b7edee386bfb5a899fa5ae9f24117c4b1fe649286651ece65381ffffffffffffffff";
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn opts(user: &str, pass: &str) -> Options {
    Options {
        username: Some(user.into()),
        password: Some(pass.into()),
        shared: true,
    }
}

type Reader = RfbReader<tokio::io::ReadHalf<DuplexStream>>;

fn px(c: &Reader, x: usize, y: usize) -> [u8; 4] {
    let o = (y * c.fb.width as usize + x) * 4;
    c.fb.data[o..o + 4].try_into().unwrap()
}

async fn run(
    version: &'static str,
    sec: u8,
    cpass: &'static str,
) -> anyhow::Result<(RfbInfo, Reader)> {
    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let _ = mock_server(ss, version, sec, "alice", "pw12").await;
    });
    let client_opts = match sec {
        SEC_ARD => opts("alice", cpass),
        SEC_VNC => opts("", cpass),
        _ => opts("", ""),
    };
    let (info, mut r, mut w) = connect(cs, &client_opts).await?;
    w.request_update(false).await?;
    loop {
        if let ServerEvent::Update(rects) = r.next_event().await? {
            assert_eq!(rects.len(), 4);
            return Ok((info, r));
        }
    }
}

fn check_pixels((info, c): &(RfbInfo, Reader)) {
    assert_eq!(info.name, "mock");
    assert_eq!((c.fb.width, c.fb.height), (W, H));
    assert_eq!(px(c, 0, 0), [0, 1, 2, 255]); // raw
    assert_eq!(px(c, 3, 1), [70, 71, 72, 255]);
    assert_eq!(px(c, 8, 0), [0, 1, 2, 255]); // copyrect
    assert_eq!(px(c, 11, 1), [70, 71, 72, 255]);
    assert_eq!(px(c, 9, 11), [10, 20, 30, 255]); // zrle solid 10x4 @ (0,8)
    assert_eq!(px(c, 10, 11), [0, 0, 0, 0]); // outside rect untouched
    assert_eq!(px(c, 0, 16), [1, 2, 3, 255]); // zrle RLE tile 1
    assert_eq!(px(c, 63, 17), [1, 2, 3, 255]);
}

#[tokio::test]
async fn security_none_rfb38() {
    check_pixels(&run("RFB 003.008\n", SEC_NONE, "").await.unwrap());
}

#[tokio::test]
async fn security_vnc_auth_ok_and_wrong_password() {
    check_pixels(&run("RFB 003.008\n", SEC_VNC, "pw12").await.unwrap());
    let err = run("RFB 003.008\n", SEC_VNC, "bad")
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains("authentication failed") && err.contains("VNC 密码") && err.contains("[2]"),
        "{err}"
    );
}

#[tokio::test]
async fn security_ard_and_apple_version_string() {
    // Apple servers announce RFB 003.889 and are spoken to as 3.8.
    check_pixels(&run("RFB 003.889\n", SEC_ARD, "pw12").await.unwrap());
    let err = run("RFB 003.889\n", SEC_ARD, "bad")
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains("authentication failed")
            && err.contains("Apple ARD")
            && err.contains("账户名"),
        "{err}"
    );
}

/// A Mac without a VNC password only offers ARD: with no username the client must say so and send nothing, instead of
/// trying ARD with an empty account name (which fails and, repeated, gets the address temporarily refused).
#[tokio::test]
async fn ard_only_server_without_username_asks_for_it_and_sends_nothing() {
    for (version, offer) in [
        (&b"RFB 003.889\n"[..], &[2u8, SEC_ARD, 35][..]),
        (b"RFB 003.003\n", &[0, 0, 0, SEC_ARD]),
    ] {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let srv = tokio::spawn(async move {
            server.write_all(version).await.unwrap();
            read_exact_vec(&mut server, 12).await;
            server.write_all(offer).await.unwrap();
            let mut rest = Vec::new();
            server.read_to_end(&mut rest).await.unwrap();
            rest
        });
        let opts = Options {
            username: Some("  ".into()),
            password: Some("pw12".into()),
            shared: true,
        };
        let e = format!(
            "{:#}",
            connect(client, &opts)
                .await
                .err()
                .expect("must stop before authenticating")
        );
        assert!(e.contains("VNC 用户名") && e.contains("Apple ARD"), "{e}");
        assert!(
            srv.await.unwrap().is_empty(),
            "no security type or credentials may be sent"
        );
    }
}

#[tokio::test]
async fn rfb33_type_chosen_by_server() {
    check_pixels(&run("RFB 003.003\n", SEC_VNC, "pw12").await.unwrap());
}

/// Connects to a server that plays `script` and then hangs up; returns the error text the user would see.
async fn hang_up_after(
    script: impl FnOnce(DuplexStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + 'static,
) -> String {
    let (client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(script(server));
    let opts = Options {
        username: None,
        password: Some("pw12".into()),
        shared: true,
    };
    format!(
        "{:#}",
        connect(client, &opts)
            .await
            .err()
            .expect("the handshake must fail")
    )
}

#[tokio::test]
async fn a_server_that_hangs_up_says_at_which_handshake_step() {
    // closes right after accepting the connection
    let e = hang_up_after(|_s| Box::pin(async {})).await;
    assert!(e.contains("握手第 1 步") && e.contains("early eof"), "{e}");
    // sends its version, then nothing
    let e = hang_up_after(|mut s| {
        Box::pin(async move {
            s.write_all(b"RFB 003.008\n").await.unwrap();
            read_exact_vec(&mut s, 12).await;
        })
    })
    .await;
    assert!(
        e.contains("握手第 2 步") && e.contains("RFB 003.008"),
        "{e}"
    );
    // asks for a password, takes the answer and drops the line (what many servers do with a wrong password)
    let e = hang_up_after(|mut s| {
        Box::pin(async move {
            s.write_all(b"RFB 003.008\n").await.unwrap();
            read_exact_vec(&mut s, 12).await;
            s.write_all(&[1, SEC_VNC]).await.unwrap();
            read_exact_vec(&mut s, 1).await;
            s.write_all(&[9u8; 16]).await.unwrap();
            read_exact_vec(&mut s, 16).await;
        })
    })
    .await;
    assert!(e.contains("握手第 4 步") && e.contains("密码"), "{e}");
    // only offers types we cannot speak (VeNCrypt = 19)
    let e = hang_up_after(|mut s| {
        Box::pin(async move {
            s.write_all(b"RFB 003.008\n").await.unwrap();
            read_exact_vec(&mut s, 12).await;
            s.write_all(&[1, 19]).await.unwrap();
        })
    })
    .await;
    assert!(e.contains("[19]") && e.contains("不支持"), "{e}");
}

#[test]
fn security_choice_follows_the_filled_in_fields() {
    // username + password: 仅允许 ARD，禁止静默降级到 VNC 密码或 None
    assert_eq!(choose_security(&[1, 2, 30], true, true), Some(SEC_ARD));
    assert_eq!(choose_security(&[2], true, true), None);
    assert_eq!(choose_security(&[1], true, true), None);
    // password only: 仅允许 VNC 密码，禁止静默降级到 None，也不尝试 ARD
    assert_eq!(choose_security(&[1, 2, 30], false, true), Some(SEC_VNC));
    assert_eq!(choose_security(&[1], false, true), None);
    assert_eq!(choose_security(&[30, 35], false, true), None);
    // nothing filled in: 仅接受无认证
    assert_eq!(choose_security(&[1, 2], false, false), Some(SEC_NONE));
    assert_eq!(choose_security(&[2], false, false), None);
    assert_eq!(choose_security(&[5, 6], true, true), None);

    assert!(no_usable_security("RFB 003.889", &[30, 35], false, true).contains("VNC 用户名"));
    assert!(no_usable_security("RFB 003.008", &[2], false, false).contains("请填写 VNC 密码"));
    assert!(no_usable_security("RFB 003.008", &[1], false, true).contains("拒绝静默降级"));
    assert!(no_usable_security("RFB 003.008", &[2], true, true).contains("防止认证降级"));
    assert!(no_usable_security("RFB 003.008", &[19], false, false).contains("不支持"));
}

#[tokio::test]
async fn refuses_silent_downgrade_to_none_on_rfb38_and_rfb33() {
    for (version, offer) in [
        (&b"RFB 003.008\n"[..], &[1u8, SEC_NONE][..]),
        (b"RFB 003.003\n", &[0, 0, 0, SEC_NONE]),
    ] {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            server.write_all(version).await.unwrap();
            read_exact_vec(&mut server, 12).await;
            server.write_all(offer).await.unwrap();
        });
        let err = connect(
            client,
            &Options {
                username: None,
                password: Some("pw12".into()),
                shared: true,
            },
        )
        .await
        .err()
        .expect("配置了密码时必须拒绝降级到 SEC_NONE");
        assert!(
            err.to_string().contains("拒绝静默降级") || err.to_string().contains("无认证"),
            "{err}"
        );
    }
}

// ---------------------------------------------------------------------------
// Hextile, desktop resize, and a whole session over TCP
// ---------------------------------------------------------------------------

/// RFB 3.8, security None, 16x16 desktop; then plays `updates` after the first update request.
async fn simple_server(mut s: DuplexStream, updates: Vec<u8>) {
    s.write_all(b"RFB 003.008\n").await.unwrap();
    read_exact_vec(&mut s, 12).await;
    s.write_all(&[1, SEC_NONE]).await.unwrap();
    read_exact_vec(&mut s, 1).await;
    s.write_u32(0).await.unwrap();
    read_exact_vec(&mut s, 1).await;
    s.write_u16(32).await.unwrap();
    s.write_u16(32).await.unwrap();
    s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
        .await
        .unwrap();
    s.write_u32(1).await.unwrap();
    s.write_all(b"s").await.unwrap();
    read_exact_vec(&mut s, 20).await;
    let hdr = read_exact_vec(&mut s, 4).await;
    let n = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    let encodings = read_exact_vec(&mut s, n * 4).await;
    // ZRLE (16), Hextile (5), CopyRect (1), Raw (0), DesktopSize (-223), ExtendedClipboard (-1063131698) in that order.
    let expected: Vec<u8> = [16i32, 5, 1, 0, -223, EXTENDED_CLIPBOARD]
        .iter()
        .flat_map(|e| e.to_be_bytes())
        .collect();
    assert_eq!(encodings, expected);
    read_exact_vec(&mut s, 10).await;
    s.write_all(&updates).await.unwrap();
    let _ = s.read_u8().await;
}

fn rect_header(x: u16, y: u16, w: u16, h: u16, enc: i32) -> Vec<u8> {
    let mut r = Vec::new();
    for v in [x, y, w, h] {
        r.extend_from_slice(&v.to_be_bytes());
    }
    r.extend_from_slice(&enc.to_be_bytes());
    r
}

#[tokio::test]
async fn hextile_background_foreground_and_subrects() {
    // One 20x4 hextile rect at (2,2) => tiles 16x4 and 4x4.
    let mut u = vec![0u8, 0, 0, 1];
    u.extend(rect_header(2, 2, 20, 4, 5));
    // Tile 1: bg + fg specified, any-subrects (not coloured): bg=(1,2,3) fg=(9,8,7), one subrect at (1,1) size 2x2.
    u.push(2 | 4 | 8);
    u.extend_from_slice(&[1, 2, 3, 0]);
    u.extend_from_slice(&[9, 8, 7, 0]);
    u.push(1);
    u.push(0x11);
    u.push(0x11);
    // Tile 2: inherits the background, coloured subrect (0,0) 1x1 in (50,60,70).
    u.push(8 | 16);
    u.push(1);
    u.extend_from_slice(&[50, 60, 70, 0]);
    u.push(0x00);
    u.push(0x00);
    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(simple_server(ss, u));
    let (_info, mut r, mut w) = connect(cs, &opts("", "")).await.unwrap();
    w.request_update(false).await.unwrap();
    assert!(matches!(r.next_event().await.unwrap(), ServerEvent::Update(v) if v.len() == 1));
    assert_eq!(px(&r, 2, 2), [1, 2, 3, 255], "background");
    assert_eq!(
        px(&r, 3, 3),
        [9, 8, 7, 255],
        "subrect in the foreground colour"
    );
    assert_eq!(px(&r, 17, 2), [1, 2, 3, 255]);
    assert_eq!(px(&r, 18, 2), [50, 60, 70, 255], "coloured subrect");
    assert_eq!(px(&r, 19, 2), [1, 2, 3, 255], "inherited background");
    assert_eq!(px(&r, 0, 0), [0, 0, 0, 0], "outside the rect");
}

#[tokio::test]
async fn desktop_size_replaces_the_framebuffer() {
    let mut u = vec![0u8, 0, 0, 1];
    u.extend(rect_header(0, 0, 48, 40, -223));
    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(simple_server(ss, u));
    let (_info, mut r, mut w) = connect(cs, &opts("", "")).await.unwrap();
    w.request_update(false).await.unwrap();
    assert!(matches!(
        r.next_event().await.unwrap(),
        ServerEvent::Resized {
            width: 48,
            height: 40
        }
    ));
    assert_eq!((r.fb.width, r.fb.height), (48, 40));
}

#[tokio::test]
async fn rects_outside_the_framebuffer_are_rejected() {
    let mut u = vec![0u8, 0, 0, 1];
    u.extend(rect_header(30, 30, 10, 10, 0));
    u.extend(vec![0u8; 400]);
    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(simple_server(ss, u));
    let (_info, mut r, mut w) = connect(cs, &opts("", "")).await.unwrap();
    w.request_update(false).await.unwrap();
    assert!(r.next_event().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_streams_frames_forwards_input_and_honours_view_only() {
    use crate::config::VncHostConfig;
    use crate::session::{start_session, VncCommand, VncEvent};
    use std::time::Duration;
    use tokio::net::TcpListener;

    for view_only in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"RFB 003.008\n").await.unwrap();
            let mut buf = [0u8; 12];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(&[1, SEC_NONE]).await.unwrap();
            let mut one = [0u8; 1];
            s.read_exact(&mut one).await.unwrap();
            s.write_u32(0).await.unwrap();
            s.read_exact(&mut one).await.unwrap();
            s.write_u16(4).await.unwrap();
            s.write_u16(2).await.unwrap();
            s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            s.write_u32(4).await.unwrap();
            s.write_all(b"mock").await.unwrap();
            // SetPixelFormat(20) + SetEncodings(4 + 6*4) + first FramebufferUpdateRequest(10)
            let mut setup = [0u8; 20 + 4 + 24 + 10];
            s.read_exact(&mut setup).await.unwrap();
            // Whole-screen raw update, then every later client message is reported.
            let mut u = vec![0u8, 0, 0, 1];
            u.extend(rect_header(0, 0, 4, 2, 0));
            for i in 0..8u8 {
                u.extend_from_slice(&[i, i, i, 0]);
            }
            s.write_all(&u).await.unwrap();
            let mut msg = [0u8; 64];
            loop {
                let n = s.read(&mut msg).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                let _ = seen_tx.send(msg[..n].to_vec());
            }
        });

        let session = start_session(VncHostConfig {
            host: "127.0.0.1".into(),
            port,
            username: None,
            password: None,
            shared: true,
            view_only,
            proxy: None,
        });
        let next =
            |rx: &flume::Receiver<VncEvent>| rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let events = session.events.clone();
        let ev = tokio::task::spawn_blocking({
            let events = events.clone();
            move || {
                (
                    events.recv_timeout(Duration::from_secs(5)).unwrap(),
                    events.recv_timeout(Duration::from_secs(5)).unwrap(),
                )
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(&ev.0, VncEvent::Connected { width: 4, height: 2, name, apple: false } if name == "mock"),
            "{:?}",
            ev.0
        );
        let VncEvent::Frame(regions) = &ev.1 else {
            panic!("{:?}", ev.1)
        };
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].1.len(), 4 * 2 * 4);
        assert_eq!(&regions[0].1[28..32], &[7, 7, 7, 255]);
        let _ = next;

        // The follow-up incremental update request comes first, then input.
        assert_eq!(seen_rx.recv().await.unwrap()[0], 3);
        session.send(VncCommand::Pointer {
            x: 3,
            y: 1,
            buttons: 1,
        });
        session.send(VncCommand::Key {
            keysym: 0x61,
            down: true,
        });
        session.send(VncCommand::Refresh);
        let mut got = Vec::new();
        while let Ok(Some(m)) =
            tokio::time::timeout(Duration::from_millis(500), seen_rx.recv()).await
        {
            got.extend(m);
        }
        let has = |needle: &[u8]| got.windows(needle.len()).any(|w| w == needle);
        assert!(
            has(&[3, 0, 0, 0, 0, 0, 0, 4, 0, 2]),
            "refresh is a non-incremental whole-screen request: {got:?}"
        );
        assert_eq!(
            has(&[5, 1, 0, 3, 0, 1]),
            !view_only,
            "pointer event iff not view-only: {got:?}"
        );
        assert_eq!(
            has(&[4, 1, 0, 0, 0, 0, 0, 0x61]),
            !view_only,
            "key event iff not view-only"
        );
        session.disconnect();
        let closed = tokio::task::spawn_blocking(move || loop {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                VncEvent::Closed { clean, .. } => break clean,
                _ => continue,
            }
        })
        .await
        .unwrap();
        assert!(closed, "a disconnect we asked for is clean");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_failures_are_reported_as_closed_events() {
    use crate::config::VncHostConfig;
    use crate::session::{start_session, VncEvent};
    use std::time::Duration;
    // Nothing listens on this port.
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port: free,
        username: None,
        password: None,
        shared: true,
        view_only: false,
        proxy: None,
    });
    let events = session.events.clone();
    let ev =
        tokio::task::spawn_blocking(move || events.recv_timeout(Duration::from_secs(10)).unwrap())
            .await
            .unwrap();
    assert!(
        matches!(&ev, VncEvent::Closed { clean: false, reason: Some(r) } if r.contains("VNC TCP 连接失败")),
        "{ev:?}"
    );
}

#[tokio::test]
async fn copyrect_moves_overlapping_rows_without_smearing_them() {
    // A 4x4 raw block (row y has colour y+1) at rows 4..8, copied to rows 6..10 (overlapping, downwards), then the
    // block now at rows 4..8 is copied to rows 2..6 (overlapping, upwards).
    let mut u = vec![0u8, 0, 0, 3];
    u.extend(rect_header(0, 4, 4, 4, 0));
    for y in 0..4u8 {
        for _ in 0..4 {
            u.extend_from_slice(&[y + 1, 0, 0, 0]);
        }
    }
    u.extend(rect_header(0, 6, 4, 4, 1));
    u.extend_from_slice(&[0, 0, 0, 4]);
    u.extend(rect_header(0, 2, 4, 4, 1));
    u.extend_from_slice(&[0, 0, 0, 6]);
    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(simple_server(ss, u));
    let (_info, mut r, mut w) = connect(cs, &opts("", "")).await.unwrap();
    w.request_update(false).await.unwrap();
    assert!(matches!(r.next_event().await.unwrap(), ServerEvent::Update(v) if v.len() == 3));
    let col = |y| px(&r, 0, y)[0];
    // after the first copy rows 4..10 are 1,2,1,2,3,4; the second copy takes rows 6..10 (1,2,3,4) up to rows 2..6
    assert_eq!(
        [col(6), col(7), col(8), col(9)],
        [1, 2, 3, 4],
        "copied down"
    );
    assert_eq!(
        [col(2), col(3), col(4), col(5)],
        [1, 2, 3, 4],
        "copied up from rows that overlap the target"
    );
}

#[tokio::test]
async fn the_next_update_is_requested_while_the_current_one_is_still_arriving() {
    let (cs, mut ss) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(async move {
        ss.write_all(b"RFB 003.008\n").await.unwrap();
        read_exact_vec(&mut ss, 12).await;
        ss.write_all(&[1, SEC_NONE]).await.unwrap();
        read_exact_vec(&mut ss, 1).await;
        ss.write_u32(0).await.unwrap();
        read_exact_vec(&mut ss, 1).await;
        ss.write_u16(32).await.unwrap();
        ss.write_u16(32).await.unwrap();
        ss.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        ss.write_u32(1).await.unwrap();
        ss.write_all(b"s").await.unwrap();
        read_exact_vec(&mut ss, 20 + 4 + 24).await;
        // the start of an update whose pixels never come until the test says so
        let mut u = vec![0u8, 0, 0, 1];
        u.extend(rect_header(0, 0, 4, 4, 0));
        ss.write_all(&u).await.unwrap();
        ss
    });
    let (_info, mut r, _w) = connect(cs, &opts("", "")).await.unwrap();
    let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    r.set_update_hook(move || {
        let _ = tx.send(());
    });
    let decode = tokio::spawn(async move { r.next_event().await.map(|_| ()) });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.recv())
        .await
        .expect("the hook fires when the update starts")
        .unwrap();
    assert!(!decode.is_finished(), "the pixels have not arrived yet");
    let mut ss = server.await.unwrap();
    ss.write_all(&[0u8; 64]).await.unwrap();
    decode.await.unwrap().unwrap();
}

#[test]
fn queued_pointer_moves_collapse_but_button_changes_and_keys_keep_their_order() {
    use crate::session::{encode_commands, VncCommand::*};
    let req = |inc: bool| [3, inc as u8, 0, 0, 0, 0, 0, 4, 0, 2];
    let ptr = |x: u16, y: u16, b: u8| [5, b, (x >> 8) as u8, x as u8, (y >> 8) as u8, y as u8];
    let (bytes, disconnect) = encode_commands(
        vec![
            Pointer {
                x: 1,
                y: 1,
                buttons: 0,
            },
            Pointer {
                x: 2,
                y: 2,
                buttons: 0,
            },
            Pointer {
                x: 3,
                y: 3,
                buttons: 0,
            },
            Pointer {
                x: 3,
                y: 3,
                buttons: 1,
            },
            Pointer {
                x: 4,
                y: 4,
                buttons: 1,
            },
            Key {
                keysym: 0x61,
                down: true,
            },
            Pointer {
                x: 5,
                y: 5,
                buttons: 1,
            },
            Refresh,
        ],
        req,
        false,
    );
    assert!(!disconnect);
    let mut want = Vec::new();
    want.extend(ptr(3, 3, 0));
    want.extend(ptr(4, 4, 1));
    want.extend([4, 1, 0, 0, 0, 0, 0, 0x61]);
    want.extend(ptr(5, 5, 1));
    want.extend(req(false));
    assert_eq!(bytes, want);

    // Wheel notches are press+release pairs with different buttons: none of them may be merged away.
    let (bytes, _) = encode_commands(
        vec![
            Pointer {
                x: 9,
                y: 9,
                buttons: 8,
            },
            Pointer {
                x: 9,
                y: 9,
                buttons: 0,
            },
            Pointer {
                x: 9,
                y: 9,
                buttons: 8,
            },
            Pointer {
                x: 9,
                y: 9,
                buttons: 0,
            },
        ],
        req,
        false,
    );
    assert_eq!(bytes.len(), 4 * 6);

    // View-only drops input but still refreshes; a disconnect ends the run and drops what follows it.
    let (bytes, _) = encode_commands(
        vec![
            Pointer {
                x: 1,
                y: 1,
                buttons: 0,
            },
            Key {
                keysym: 1,
                down: true,
            },
            Clipboard("x".into()),
            Refresh,
        ],
        req,
        true,
    );
    assert_eq!(bytes, req(false));
    let (bytes, disconnect) = encode_commands(
        vec![
            Key {
                keysym: 0x61,
                down: false,
            },
            Disconnect,
            Key {
                keysym: 0x62,
                down: true,
            },
        ],
        req,
        false,
    );
    assert!(disconnect);
    assert_eq!(bytes, [4, 0, 0, 0, 0, 0, 0, 0x61]);
}

#[test]
fn many_small_rectangles_become_one_box_but_scattered_ones_stay_apart() {
    use crate::client::Rect;
    use crate::session::merge_rects;
    let r = |x, y, w, h| Rect { x, y, w, h };
    // a handful of rectangles is left alone
    assert_eq!(
        merge_rects(vec![r(0, 0, 10, 10), r(20, 0, 10, 10)]).len(),
        2
    );
    // a row of text-sized rectangles is one box
    let row: Vec<Rect> = (0..10).map(|i| r(i * 12, 0, 10, 16)).collect();
    assert_eq!(merge_rects(row), vec![r(0, 0, 118, 16)]);
    // four corners of a big screen would cost far more as one box
    let corners = vec![
        r(0, 0, 10, 10),
        r(1900, 0, 10, 10),
        r(0, 1060, 10, 10),
        r(1900, 1060, 10, 10),
    ];
    assert_eq!(merge_rects(corners.clone()), corners);
    // too many rectangles are merged whatever the cost
    let many: Vec<Rect> = (0..65)
        .map(|i| r((i % 60) * 30, (i / 60) * 900, 4, 4))
        .collect();
    assert_eq!(merge_rects(many).len(), 1);
}

/// Serves one update (`payload`: everything after the 4-byte update header, rect headers included) of a `w`×`h`
/// desktop over a real socket and reports how long the client takes to decode it.
async fn decode_bench(label: &str, w: u16, h: u16, rects: u16, payload: Vec<u8>) {
    use tokio::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let wire = payload.len();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut b = [0u8; 12];
        s.read_exact(&mut b).await.unwrap();
        s.write_all(&[1, SEC_NONE]).await.unwrap();
        let mut c = [0u8; 1];
        s.read_exact(&mut c).await.unwrap();
        s.write_u32(0).await.unwrap();
        s.read_exact(&mut c).await.unwrap();
        s.write_u16(w).await.unwrap();
        s.write_u16(h).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        s.write_u32(5).await.unwrap();
        s.write_all(b"bench").await.unwrap();
        let mut setup = [0u8; 20 + 4 + 24];
        s.read_exact(&mut setup).await.unwrap();
        let mut m = vec![0u8, 0];
        m.extend_from_slice(&rects.to_be_bytes());
        m.extend(payload);
        s.write_all(&m).await.unwrap();
        let mut sink = [0u8; 64];
        while s.read(&mut sink).await.unwrap_or(0) > 0 {}
    });
    let opts = Options {
        username: None,
        password: None,
        shared: true,
    };
    let (_, mut reader, _writer) = connect(TcpStream::connect(addr).await.unwrap(), &opts)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let ev = reader.next_event().await.unwrap();
    println!(
        "DECODE {label} {w}x{h}: {:?} ({wire} bytes on the wire, {})",
        started.elapsed(),
        if matches!(ev, ServerEvent::Update(_)) {
            "ok"
        } else {
            "unexpected event"
        }
    );
}

#[test]
fn classic_cut_text_handles_utf8_and_latin1_fallback() {
    let ascii = cut_text_message("hello");
    assert_eq!(&ascii[8..], b"hello");

    let utf8_msg = cut_text_message("你好，世界 😀");
    let len = u32::from_be_bytes([utf8_msg[4], utf8_msg[5], utf8_msg[6], utf8_msg[7]]) as usize;
    assert_eq!(len, "你好，世界 😀".len());
    assert_eq!(&utf8_msg[8..], "你好，世界 😀".as_bytes());
    assert_eq!(decode_legacy_cut_text(&utf8_msg[8..]), "你好，世界 😀");

    // 兼容 Windows \r\n 换行与纯 Latin-1 字节回退
    assert_eq!(
        decode_legacy_cut_text("line1\r\nline2".as_bytes()),
        "line1\nline2"
    );
    assert_eq!(decode_legacy_cut_text(&[0xe9]), "é");
}

#[tokio::test]
async fn apple_rfb_omits_extended_clipboard_encoding() {
    let (cs, mut ss) = tokio::io::duplex(1 << 16);
    let srv = tokio::spawn(async move {
        ss.write_all(b"RFB 003.889\n").await.unwrap();
        assert_eq!(read_exact_vec(&mut ss, 12).await, b"RFB 003.889\n");
        ss.write_all(&[1, SEC_NONE]).await.unwrap();
        read_exact_vec(&mut ss, 1).await;
        ss.write_u32(0).await.unwrap();
        assert_eq!(read_exact_vec(&mut ss, 1).await, [0xc1]);
        ss.write_u16(32).await.unwrap();
        ss.write_u16(32).await.unwrap();
        ss.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        ss.write_u32(3).await.unwrap();
        ss.write_all(b"mac").await.unwrap();
        // Apple ARD post-init: ViewerInfo(66) + SetMode(4) + SetDisplay(8) + AutoPasteboard(8)
        assert_eq!(read_exact_vec(&mut ss, 66).await[0], 0x21);
        assert_eq!(read_exact_vec(&mut ss, 4).await, [0x0a, 0, 0, 1]);
        assert_eq!(
            read_exact_vec(&mut ss, 8).await,
            [0x0d, 1, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            read_exact_vec(&mut ss, 8).await,
            [0x15, 0, 0, 1, 0, 0, 0, 0]
        );
        read_exact_vec(&mut ss, 20).await;
        let hdr = read_exact_vec(&mut ss, 4).await;
        let n = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
        let encs = read_exact_vec(&mut ss, n * 4).await;
        (n, encs)
    });
    let (info, _r, _w) = connect(cs, &opts("", "")).await.unwrap();
    assert!(info.apple);
    assert!(info.apple_pasteboard);
    let (n, encs) = srv.await.unwrap();
    let expected: Vec<u8> = [16i32, 5, 1, 0, -223]
        .iter()
        .flat_map(|e| e.to_be_bytes())
        .collect();
    assert_eq!(n, 5);
    assert_eq!(encs, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn extended_clipboard_negotiates_and_syncs_utf8_both_ways() {
    use crate::config::VncHostConfig;
    use crate::session::{start_session, VncCommand, VncEvent};
    use std::time::Duration;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (srv_got_tx, mut srv_got_rx) =
        tokio::sync::mpsc::unbounded_channel::<(i32, u32, Vec<u8>)>();
    let (srv_key_tx, mut srv_key_rx) = tokio::sync::mpsc::unbounded_channel::<(u32, bool)>();
    let (srv_cmd_tx, mut srv_cmd_rx) = tokio::sync::mpsc::unbounded_channel::<u8>();

    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(&[1, SEC_NONE]).await.unwrap();
        let mut one = [0u8; 1];
        s.read_exact(&mut one).await.unwrap();
        s.write_u32(0).await.unwrap();
        s.read_exact(&mut one).await.unwrap();
        s.write_u16(4).await.unwrap();
        s.write_u16(2).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        s.write_u32(4).await.unwrap();
        s.write_all(b"mock").await.unwrap();
        let mut setup = [0u8; 20 + 4 + 24 + 10];
        s.read_exact(&mut setup).await.unwrap();

        // 1) 发送 Extended Clipboard CAPS（支持直接 PROVIDE 最大 65536 字节）
        let mut caps_srv = vec![3u8, 0, 0, 0];
        caps_srv.extend_from_slice(&(-8i32).to_be_bytes());
        let caps_flags = CLIP_FORMAT_UTF8
            | CLIP_ACTION_CAPS
            | CLIP_ACTION_REQUEST
            | CLIP_ACTION_PEEK
            | CLIP_ACTION_NOTIFY
            | CLIP_ACTION_PROVIDE;
        caps_srv.extend_from_slice(&caps_flags.to_be_bytes());
        caps_srv.extend_from_slice(&65536u32.to_be_bytes());
        s.write_all(&caps_srv).await.unwrap();

        // 2) 发出 NOTIFY 通知客户端服务端有 UTF-8 剪贴板文本
        let mut notify_srv = vec![3u8, 0, 0, 0];
        notify_srv.extend_from_slice(&(-4i32).to_be_bytes());
        notify_srv.extend_from_slice(&(CLIP_ACTION_NOTIFY | CLIP_FORMAT_UTF8).to_be_bytes());
        s.write_all(&notify_srv).await.unwrap();

        // 循环读取客户端帧并根据测试用例控制下发不同服务端消息
        loop {
            tokio::select! {
                step = srv_cmd_rx.recv() => {
                    let Some(cmd) = step else { break };
                    match cmd {
                        // 发送 max_size=0 的 CAPS，强制客户端走 NOTIFY -> REQUEST -> PROVIDE 流程
                        1 => {
                            let mut zero_caps = vec![3u8, 0, 0, 0];
                            zero_caps.extend_from_slice(&(-8i32).to_be_bytes());
                            zero_caps.extend_from_slice(&caps_flags.to_be_bytes());
                            zero_caps.extend_from_slice(&0u32.to_be_bytes());
                            s.write_all(&zero_caps).await.unwrap();
                        }
                        _ => break,
                    }
                }
                tag = s.read_u8() => {
                    let Ok(tag) = tag else { break };
                    match tag {
                        3 => {
                            let mut rest = [0u8; 9];
                            s.read_exact(&mut rest).await.unwrap();
                        }
                        4 => {
                            let mut rest = [0u8; 7];
                            s.read_exact(&mut rest).await.unwrap();
                            let down = rest[0] != 0;
                            let sym = u32::from_be_bytes([rest[3], rest[4], rest[5], rest[6]]);
                            let _ = srv_key_tx.send((sym, down));
                        }
                        5 => {
                            let mut rest = [0u8; 5];
                            s.read_exact(&mut rest).await.unwrap();
                        }
                        6 => {
                            let mut pad = [0u8; 3];
                            s.read_exact(&mut pad).await.unwrap();
                            let slen = s.read_i32().await.unwrap();
                            let alen = slen.unsigned_abs() as usize;
                            let mut body = vec![0u8; alen];
                            s.read_exact(&mut body).await.unwrap();
                            let flags = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                            let payload = body[4..].to_vec();
                            let is_caps_from_cli = slen < 0 && (flags & CLIP_ACTION_CAPS) != 0;
                            let is_req_from_cli =
                                !is_caps_from_cli && slen < 0 && (flags & CLIP_ACTION_REQUEST) != 0;
                            let is_notify_from_cli =
                                !is_caps_from_cli && slen < 0 && (flags & CLIP_ACTION_NOTIFY) != 0;
                            let _ = srv_got_tx.send((slen, flags, payload));
                            if is_req_from_cli {
                                // 收到客户端 REQUEST，回复 zlib 压缩后的 PROVIDE
                                let frame = extended_clipboard_provide_utf8_message("远端中文\r\n第二行").unwrap();
                                // 将客户端头 type=6 改为服务端 type=3 回传
                                let mut srv_provide = frame;
                                srv_provide[0] = 3;
                                s.write_all(&srv_provide).await.unwrap();
                            } else if is_notify_from_cli && (flags & CLIP_FORMAT_UTF8) != 0 {
                                // 收到客户端 NOTIFY 后，立即向客户端发出 REQUEST 拉取内容
                                let mut req_cli = vec![3u8, 0, 0, 0];
                                req_cli.extend_from_slice(&(-4i32).to_be_bytes());
                                req_cli.extend_from_slice(&(CLIP_ACTION_REQUEST | CLIP_FORMAT_UTF8).to_be_bytes());
                                s.write_all(&req_cli).await.unwrap();
                            }
                        }
                        other => panic!("unexpected RFB client msg {other}"),
                    }
                }
            }
        }
    });

    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        shared: true,
        view_only: false,
        proxy: None,
    });

    // 等待 CAPS + REQUEST + PROVIDE 链路产出远程中文剪贴板事件
    let events = session.events.clone();
    let got_clip = tokio::task::spawn_blocking(move || loop {
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            VncEvent::Clipboard(t) => break t,
            VncEvent::Closed { reason, .. } => panic!("closed early: {reason:?}"),
            _ => continue,
        }
    })
    .await
    .unwrap();
    assert_eq!(got_clip, "远端中文\n第二行");

    // 确认服务端收到了客户端的 CAPS 回复与 REQUEST
    let mut caps_seen = false;
    while let Ok(Some((slen, flags, _))) =
        tokio::time::timeout(Duration::from_millis(200), srv_got_rx.recv()).await
    {
        if slen < 0 && (flags & CLIP_ACTION_CAPS) != 0 {
            caps_seen = true;
        }
    }
    assert!(caps_seen, "client replies with CAPS");

    // 验证本地剪贴板先于后续按键以 Extended Clipboard PROVIDE (UTF-8 zlib) 发送
    session.send(VncCommand::Clipboard("本地粘贴内容".into()));
    session.send(VncCommand::Key {
        keysym: 0x76,
        down: true,
    });
    let (slen, flags, payload) = tokio::time::timeout(Duration::from_secs(3), srv_got_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(slen < 0 && (flags & CLIP_ACTION_PROVIDE) != 0 && (flags & CLIP_FORMAT_UTF8) != 0);
    assert_eq!(
        decode_extended_clipboard_utf8(&payload).unwrap(),
        "本地粘贴内容"
    );
    let key = tokio::time::timeout(Duration::from_secs(3), srv_key_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key, (0x76, true));

    // 验证 max_size=0 时改走 NOTIFY -> REQUEST -> PROVIDE 流程，且在发键前完成推送
    srv_cmd_tx.send(1).unwrap();
    // CAPS 重协商会立即触发一次对现有 local_text ("本地粘贴内容") 的 NOTIFY -> REQUEST -> PROVIDE
    let mut saw_provide_repush = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some((slen, flags, payload))) =
            tokio::time::timeout(Duration::from_millis(200), srv_got_rx.recv()).await
        {
            if slen < 0 && (flags & CLIP_ACTION_CAPS) == 0 && (flags & CLIP_ACTION_PROVIDE) != 0 {
                assert_eq!(
                    decode_extended_clipboard_utf8(&payload).unwrap(),
                    "本地粘贴内容"
                );
                saw_provide_repush = true;
                break;
            }
        }
    }
    assert!(saw_provide_repush);

    session.send(VncCommand::Clipboard("延迟拉取".into()));
    session.send(VncCommand::Key {
        keysym: 0x61,
        down: true,
    });
    let mut order = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            Some((slen, flags, payload)) = srv_got_rx.recv() => {
                if slen < 0 && (flags & CLIP_ACTION_CAPS) == 0 && (flags & CLIP_ACTION_PROVIDE) != 0 {
                    assert_eq!(decode_extended_clipboard_utf8(&payload).unwrap(), "延迟拉取");
                    order.push("provide");
                }
            }
            Some((sym, true)) = srv_key_rx.recv() => {
                if sym == 0x61 {
                    order.push("key");
                    break;
                }
            }
        }
    }
    assert_eq!(order, vec!["provide", "key"]);
    session.disconnect();
}

#[tokio::test(flavor = "multi_thread")]
async fn type_text_command_sends_key_press_and_release_sequence() {
    use crate::client::key_message;
    use crate::config::VncHostConfig;
    use crate::keys::XK_RETURN;
    use crate::session::{start_session, VncCommand, VncEvent};
    use std::time::Duration;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(&[1, SEC_NONE]).await.unwrap();
        let mut one = [0u8; 1];
        s.read_exact(&mut one).await.unwrap();
        s.write_u32(0).await.unwrap();
        s.read_exact(&mut one).await.unwrap();
        s.write_u16(4).await.unwrap();
        s.write_u16(2).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        s.write_u32(4).await.unwrap();
        s.write_all(b"mock").await.unwrap();
        let mut setup = [0u8; 20 + 4 + 24 + 10];
        s.read_exact(&mut setup).await.unwrap();
        let mut u = vec![0u8, 0, 0, 1];
        u.extend(rect_header(0, 0, 4, 2, 0));
        u.extend(vec![0u8; 4 * 2 * 4]);
        s.write_all(&u).await.unwrap();
        let mut msg = [0u8; 64];
        loop {
            let n = s.read(&mut msg).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            let _ = seen_tx.send(msg[..n].to_vec());
        }
    });

    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        shared: true,
        view_only: false,
        proxy: None,
    });
    let events = session.events.clone();
    tokio::task::spawn_blocking(move || loop {
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            VncEvent::Frame(_) => break,
            VncEvent::Closed { reason, .. } => panic!("closed early: {reason:?}"),
            _ => continue,
        }
    })
    .await
    .unwrap();
    let _ = seen_rx.recv().await;

    session.send(VncCommand::TypeText("a\n中".into()));
    let mut got = Vec::new();
    let mut expected = Vec::new();
    for sym in [b'a' as u32, XK_RETURN, 0x0100_4e2d] {
        expected.extend_from_slice(&key_message(sym, true));
        expected.extend_from_slice(&key_message(sym, false));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(200), seen_rx.recv()).await
        {
            got.extend(chunk);
            if got
                .windows(expected.len())
                .any(|w| w == expected.as_slice())
            {
                break;
            }
        }
    }
    assert!(
        got.windows(expected.len())
            .any(|w| w == expected.as_slice()),
        "expected sequential TypeText key frames, got {got:?}"
    );
    session.disconnect();
}

#[tokio::test(flavor = "multi_thread")]
async fn paste_and_copy_commands_send_clipboard_then_paced_chords() {
    use crate::client::{ard_fetch_pasteboard_message, encode_apple_packed_text, key_message};
    use crate::config::VncHostConfig;
    use crate::keys::{XK_CONTROL_L, XK_SUPER_L};
    use crate::session::{start_session, VncCommand, VncEvent};
    use std::time::Duration;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.889\n").await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"RFB 003.889\n");
        s.write_all(&[1, SEC_NONE]).await.unwrap();
        let mut one = [0u8; 1];
        s.read_exact(&mut one).await.unwrap();
        s.write_u32(0).await.unwrap();
        s.read_exact(&mut one).await.unwrap();
        assert_eq!(one[0], 0xc1);
        s.write_u16(4).await.unwrap();
        s.write_u16(2).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        s.write_u32(4).await.unwrap();
        s.write_all(b"mock").await.unwrap();
        // Apple ARD post-init(86) + SetPixelFormat(20) + SetEncodings(4 + 5*4) + FramebufferUpdateRequest(10)
        let mut setup = [0u8; 86 + 20 + 4 + 20 + 10];
        s.read_exact(&mut setup).await.unwrap();
        let mut u = vec![0u8, 0, 0, 1];
        u.extend(rect_header(0, 0, 4, 2, 0));
        u.extend(vec![0u8; 4 * 2 * 4]);
        s.write_all(&u).await.unwrap();
        let mut msg = [0u8; 256];
        loop {
            let n = s.read(&mut msg).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            let _ = seen_tx.send(msg[..n].to_vec());
        }
    });

    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        shared: true,
        view_only: false,
        proxy: None,
    });
    let events = session.events.clone();
    tokio::task::spawn_blocking(move || loop {
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            VncEvent::Frame(_) => break,
            VncEvent::Closed { reason, .. } => panic!("closed early: {reason:?}"),
            _ => continue,
        }
    })
    .await
    .unwrap();
    let _ = seen_rx.recv().await;

    // Paste: Apple RFB 003.889 下应发送 0x1f PackedScrap（换行已统一为 \n），再按节奏发出 Super+V 四步。
    session.send(VncCommand::Paste {
        text: "line1\r\n第二行".into(),
        remote_is_mac: true,
    });
    let expected_apple_clip = encode_apple_packed_text("line1\n第二行").unwrap();
    let sup_down = key_message(XK_SUPER_L, true);
    let v_down = key_message(b'v' as u32, true);
    let v_up = key_message(b'v' as u32, false);
    let sup_up = key_message(XK_SUPER_L, false);

    let mut got = Vec::new();
    let find_after = |buf: &[u8], start: usize, needle: &[u8]| {
        buf.get(start..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|rel| start + rel)
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut verified_paste = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(200), seen_rx.recv()).await
        {
            got.extend(chunk);
            if let Some(p0) = find_after(&got, 0, &expected_apple_clip) {
                if let Some(p1) = find_after(&got, p0 + expected_apple_clip.len(), &sup_down) {
                    if let Some(p2) = find_after(&got, p1 + sup_down.len(), &v_down) {
                        if let Some(p3) = find_after(&got, p2 + v_down.len(), &v_up) {
                            if find_after(&got, p3 + v_up.len(), &sup_up).is_some() {
                                verified_paste = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        verified_paste,
        "expected Apple 0x1f PackedScrap followed by paced Super+V, got {got:?}"
    );

    // Copy: 发送 Ctrl+C 四步后，Apple 会话还应主动发出 0x0b 拉取剪贴板。
    session.send(VncCommand::Copy {
        remote_is_mac: false,
    });
    let ctrl_down = key_message(XK_CONTROL_L, true);
    let c_down = key_message(b'c' as u32, true);
    let c_up = key_message(b'c' as u32, false);
    let ctrl_up = key_message(XK_CONTROL_L, false);
    let fetch_req = ard_fetch_pasteboard_message();
    let mut copy_got = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut verified_copy = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(200), seen_rx.recv()).await
        {
            copy_got.extend(chunk);
            if let Some(p1) = find_after(&copy_got, 0, &ctrl_down) {
                if let Some(p2) = find_after(&copy_got, p1 + ctrl_down.len(), &c_down) {
                    if let Some(p3) = find_after(&copy_got, p2 + c_down.len(), &c_up) {
                        if let Some(p4) = find_after(&copy_got, p3 + c_up.len(), &ctrl_up) {
                            if find_after(&copy_got, p4 + ctrl_up.len(), &fetch_req).is_some() {
                                verified_copy = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        verified_copy,
        "expected paced Ctrl+C followed by 0x0b fetch, got {copy_got:?}"
    );
    session.disconnect();
}

#[test]
fn apple_packed_text_roundtrip_utf8_utf16_and_multiflavor() {
    use flate2::write::ZlibEncoder;
    use std::io::Write as _;

    // 1. UTF-8 中文/Emoji + 换行符规范化 + 校验保留 Sync-Flush 边界
    let packed = encode_apple_packed_text("你好\r\n世界 🚀\r第三行").unwrap();
    assert_eq!(packed[0], 0x1f);
    assert_eq!(&packed[packed.len() - 4..], &[0x00, 0x00, 0xff, 0xff]);
    let uncompressed = u32::from_be_bytes([packed[8], packed[9], packed[10], packed[11]]) as usize;
    let compressed_len =
        u32::from_be_bytes([packed[12], packed[13], packed[14], packed[15]]) as usize;
    assert_eq!(compressed_len, packed.len() - 16);
    assert_eq!(
        decode_apple_packed_text(&packed[16..], uncompressed).unwrap(),
        Some("你好\n世界 🚀\n第三行".to_string())
    );

    // 2. 空字符串清空剪贴板
    let empty = encode_apple_packed_text("").unwrap();
    let empty_uncomp = u32::from_be_bytes([empty[8], empty[9], empty[10], empty[11]]) as usize;
    assert_eq!(empty_uncomp, 4);
    assert_eq!(
        decode_apple_packed_text(&empty[16..], empty_uncomp).unwrap(),
        None
    );

    // 3. 大于 64KB 文本的往返编解码
    let huge = "远程剪贴板-0123456789\n".repeat(4000);
    let huge_packed = encode_apple_packed_text(&huge).unwrap();
    let huge_uncomp = u32::from_be_bytes([
        huge_packed[8],
        huge_packed[9],
        huge_packed[10],
        huge_packed[11],
    ]) as usize;
    assert_eq!(
        decode_apple_packed_text(&huge_packed[16..], huge_uncomp).unwrap(),
        Some(huge)
    );

    // 4. 多 flavor + UTI tag + 含非文本 flavor 与 UTF-16 BOM / 无 BOM 回退 + 完整结束 zlib 流
    type ScrapItem<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [u8]);
    let build_archive_with_flavors = |items: &[ScrapItem<'_>]| {
        let mut scrap = Vec::new();
        scrap.extend_from_slice(&(items.len() as u32).to_be_bytes());
        for (typ, tags, data) in items {
            scrap.extend_from_slice(&(typ.len() as u32).to_be_bytes());
            scrap.extend_from_slice(typ.as_bytes());
            scrap.extend_from_slice(&0u32.to_be_bytes()); // translation flag
            scrap.extend_from_slice(&(tags.len() as u32).to_be_bytes());
            for (k, v) in *tags {
                scrap.extend_from_slice(&(k.len() as u32).to_be_bytes());
                scrap.extend_from_slice(k.as_bytes());
                scrap.extend_from_slice(&(v.len() as u32).to_be_bytes());
                scrap.extend_from_slice(v.as_bytes());
            }
            scrap.extend_from_slice(&(data.len() as u32).to_be_bytes());
            scrap.extend_from_slice(data);
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&scrap).unwrap();
        (scrap.len(), enc.finish().unwrap())
    };

    // 第 1 个是图片 flavor（跳过），第 2 个是 UTF-16 LE BOM 携带 tag 匹配
    let mut utf16_le_bom = vec![0xffu8, 0xfe];
    for unit in "你好Mac".encode_utf16() {
        utf16_le_bom.extend_from_slice(&unit.to_le_bytes());
    }
    let (sz1, z1) = build_archive_with_flavors(&[
        ("public.png", &[("public.uti", "image/png")], b"PNGDATA"),
        (
            "custom.flavor",
            &[("public.uti", "public.utf16-plain-text")],
            &utf16_le_bom,
        ),
    ]);
    assert_eq!(
        decode_apple_packed_text(&z1, sz1).unwrap(),
        Some("你好Mac".to_string())
    );

    // UTF-16 无 BOM 大端文本
    let mut utf16_be_raw = Vec::new();
    for unit in "Apple".encode_utf16() {
        utf16_be_raw.extend_from_slice(&unit.to_be_bytes());
    }
    let (sz2, z2) = build_archive_with_flavors(&[("public.utf16-plain-text", &[], &utf16_be_raw)]);
    assert_eq!(
        decode_apple_packed_text(&z2, sz2).unwrap(),
        Some("Apple".to_string())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_rfb_syncs_pasteboard_both_ways_and_handles_ard_messages() {
    use crate::config::VncHostConfig;
    use crate::session::{start_session, VncCommand, VncEvent};
    use aes::cipher::{BlockCipherDecrypt, KeyInit};
    use md5::{Digest, Md5};
    use std::time::Duration;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (srv_clip_tx, mut srv_clip_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (srv_key_tx, mut srv_key_rx) = tokio::sync::mpsc::unbounded_channel::<(u32, bool, u32)>();
    let (srv_ptr_tx, mut srv_ptr_rx) = tokio::sync::mpsc::unbounded_channel::<u8>();
    let (srv_fetch_tx, mut srv_fetch_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.889\n").await.unwrap();
        let mut cver = [0u8; 12];
        s.read_exact(&mut cver).await.unwrap();
        assert_eq!(&cver, b"RFB 003.889\n");

        // 提供 SEC_ARD (30) 并完成 DH + AES-128-ECB 认证
        s.write_all(&[1, SEC_ARD]).await.unwrap();
        let mut chosen = [0u8; 1];
        s.read_exact(&mut chosen).await.unwrap();
        assert_eq!(chosen[0], SEC_ARD);

        let prime = hex_prime();
        let g = 2u16;
        let sp = BigUint::from_bytes_be(&[0x37; 128]);
        let pb = BigUint::from_bytes_be(&prime);
        let spub = {
            let b = BigUint::from(g).modpow(&sp, &pb).to_bytes_be();
            let mut o = vec![0; 128 - b.len()];
            o.extend(b);
            o
        };
        s.write_u16(g).await.unwrap();
        s.write_u16(128).await.unwrap();
        s.write_all(&prime).await.unwrap();
        s.write_all(&spub).await.unwrap();
        let mut enc = [0u8; 128];
        let mut cpub = [0u8; 128];
        s.read_exact(&mut enc).await.unwrap();
        s.read_exact(&mut cpub).await.unwrap();
        assert_eq!(
            ard_server_decrypt(&prime, &sp, &cpub, &enc),
            ("alice".to_string(), "pw12".to_string())
        );
        let shared_secret = {
            let b = BigUint::from_bytes_be(&cpub).modpow(&sp, &pb).to_bytes_be();
            let mut o = vec![0; 128 - b.len()];
            o.extend(b);
            o
        };
        let ard_key: [u8; 16] = Md5::digest(&shared_secret).into();
        s.write_u32(0).await.unwrap();

        // ClientInit (0xc1) -> ServerInit（附带 22 字节 ARD 命令位图与 ard_flags=0x04）
        let mut init = [0u8; 1];
        s.read_exact(&mut init).await.unwrap();
        assert_eq!(init[0], 0xc1);
        s.write_u16(4).await.unwrap();
        s.write_u16(2).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut sname = vec![0u8; 22];
        sname[5] = 0x04; // ard_flags = 0x04 触发 ARD session select
        sname[6 + (0x1f >> 3)] |= 0x80 >> (0x1f & 7); // 声明支持 0x1f PackedScrap
        sname.extend_from_slice(b"Mac mini");
        s.write_u32(sname.len() as u32).await.unwrap();
        s.write_all(&sname).await.unwrap();

        // ARD Session Select: 发 session info，读 74 字节回执并回复 status=0
        let mut sinfo = Vec::new();
        sinfo.extend_from_slice(&(10 + 5u16).to_be_bytes());
        sinfo.extend_from_slice(&[0u8; 10]);
        sinfo.extend_from_slice(b"alice");
        s.write_all(&sinfo).await.unwrap();
        let mut sel_reply = [0u8; 74];
        s.read_exact(&mut sel_reply).await.unwrap();
        assert_eq!(&sel_reply[10..15], b"alice");
        let mut sel_res = [0u8; 8];
        sel_res[..2].copy_from_slice(&6u16.to_be_bytes());
        s.write_all(&sel_res).await.unwrap();

        // Post-init(86) + SetPixelFormat(20) + SetEncodings(4 + 5*4) + FramebufferUpdateRequest(10)
        let mut post = [0u8; 86 + 20 + 24 + 10];
        s.read_exact(&mut post).await.unwrap();
        assert_eq!(post[0], 0x21);
        assert_eq!(post[66], 0x0a);
        assert_eq!(post[70], 0x0d);
        assert_eq!(&post[78..86], &[0x15, 0, 0, 1, 0, 0, 0, 0]);

        // 首帧画面
        let mut u = vec![0u8, 0, 0, 1];
        u.extend(rect_header(0, 0, 4, 2, 0));
        u.extend(vec![0u8; 4 * 2 * 4]);
        s.write_all(&u).await.unwrap();

        // 插入 Apple 无关控制帧（0x04, 0x07, 0x51）+ MiscStatus 剪贴板变更通知 (0x14 cmd=2)
        s.write_all(&[0x04, 0x07, 0x51, 0, 2, 0xaa, 0xbb])
            .await
            .unwrap();
        s.write_all(&[0x14, 0, 0, 4, 0, 1, 0, 2]).await.unwrap();

        // 解析客户端后续发来的帧
        let mut pending_ard_clip = true;
        while let Ok(kind) = s.read_u8().await {
            match kind {
                3 => {
                    let mut rest = [0u8; 9];
                    if s.read_exact(&mut rest).await.is_err() {
                        break;
                    }
                }
                5 => {
                    let mut rest = [0u8; 5];
                    s.read_exact(&mut rest).await.unwrap();
                    let _ = srv_ptr_tx.send(rest[0]);
                }
                0x10 => {
                    let _pad = s.read_u8().await.unwrap();
                    let mut blk = [0u8; 16];
                    s.read_exact(&mut blk).await.unwrap();
                    let cipher = aes::Aes128::new(&ard_key.into());
                    cipher.decrypt_block((&mut blk).into());
                    assert_eq!(blk[0], 0xff);
                    let down = blk[1] != 0;
                    let sym = u32::from_be_bytes([blk[2], blk[3], blk[4], blk[5]]);
                    let stamp = u32::from_be_bytes([blk[6], blk[7], blk[8], blk[9]]);
                    let _ = srv_key_tx.send((sym, down, stamp));
                }
                0x0b => {
                    let mut rest = [0u8; 7];
                    s.read_exact(&mut rest).await.unwrap();
                    let _ = srv_fetch_tx.send(());
                    if pending_ard_clip {
                        pending_ard_clip = false;
                        // 下发 0x1f PackedScrap（注意服务端帧格式为 7 字节跳跳过字段 + 2 个 u32 + zlib）
                        let packed = encode_apple_packed_text("来自 Mac 剪贴板").unwrap();
                        let mut reply = vec![0x1f, 0, 0, 0, 0, 0, 0, 0];
                        reply.extend_from_slice(&packed[8..]);
                        s.write_all(&reply).await.unwrap();
                    }
                }
                0x1f => {
                    let mut hdr = [0u8; 15];
                    s.read_exact(&mut hdr).await.unwrap();
                    let uncomp = u32::from_be_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]) as usize;
                    let comp_len =
                        u32::from_be_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]) as usize;
                    let mut comp = vec![0; comp_len];
                    s.read_exact(&mut comp).await.unwrap();
                    if let Some(txt) = decode_apple_packed_text(&comp, uncomp).unwrap() {
                        let _ = srv_clip_tx.send(txt);
                    }
                }
                other => panic!("unexpected client msg {other:#x}"),
            }
        }
    });

    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port,
        username: Some("alice".into()),
        password: Some("pw12".into()),
        shared: true,
        view_only: false,
        proxy: None,
    });
    let events = session.events.clone();
    let (info_name, got_clip) = tokio::task::spawn_blocking(move || {
        let mut name = String::new();
        loop {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                VncEvent::Connected {
                    name: n,
                    apple: true,
                    ..
                } => name = n,
                VncEvent::Clipboard(t) => break (name, t),
                VncEvent::Closed { reason, .. } => panic!("closed early: {reason:?}"),
                _ => continue,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(info_name, "Mac mini");
    assert_eq!(got_clip, "来自 Mac 剪贴板");
    assert!(
        tokio::time::timeout(Duration::from_secs(3), srv_fetch_rx.recv())
            .await
            .is_ok()
    );

    session.send(VncCommand::Clipboard("来自外部的中文".into()));
    session.send(VncCommand::Key {
        keysym: 0x61,
        down: true,
    });
    session.send(VncCommand::Pointer {
        x: 1,
        y: 1,
        buttons: 4, // 右键在 Apple 下应转为 0x02
    });

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), srv_clip_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        "来自外部的中文"
    );
    let (sym, down, stamp) = tokio::time::timeout(Duration::from_secs(3), srv_key_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((sym, down), (0x61, true));
    assert_ne!(stamp, 0, "macOS drops ARD keys with zero timestamp");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), srv_ptr_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        2
    );

    session.disconnect();
}

#[tokio::test(flavor = "current_thread")]
async fn closed_event_send_does_not_block_tokio_when_channel_is_full() {
    use crate::session::{send_closed_event, VncEvent};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    // 1) Full channel: a concurrent task on the SAME single-threaded Tokio runtime must still
    //    make progress and drain one slot so Closed is delivered asynchronously.
    let (tx, rx) = flume::bounded::<VncEvent>(2);
    tx.try_send(VncEvent::Bell).unwrap();
    tx.try_send(VncEvent::Bell).unwrap();

    let progressed = Arc::new(AtomicBool::new(false));
    let progressed_bg = progressed.clone();
    let rx_bg = rx.clone();
    let drainer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        progressed_bg.store(true, Ordering::SeqCst);
        let _ = rx_bg.recv_async().await.unwrap();
    });

    let delivered = send_closed_event(
        &tx,
        VncEvent::Closed {
            clean: true,
            reason: None,
        },
        Duration::from_secs(2),
    )
    .await;
    drainer.await.unwrap();
    assert!(
        progressed.load(Ordering::SeqCst),
        "single-threaded runtime must not be blocked"
    );
    assert!(
        delivered,
        "Closed event should be delivered once space frees up"
    );

    let remaining: Vec<VncEvent> = rx.try_iter().collect();
    assert!(matches!(
        remaining.last(),
        Some(VncEvent::Closed { clean: true, .. })
    ));

    // 2) Full channel with no consumer: must time out cleanly without blocking sibling tasks.
    let (tx2, _rx2) = flume::bounded::<VncEvent>(1);
    tx2.try_send(VncEvent::Bell).unwrap();
    let tick_ran = Arc::new(AtomicBool::new(false));
    let tick_bg = tick_ran.clone();
    let ticker = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        tick_bg.store(true, Ordering::SeqCst);
    });
    let delivered_timeout = send_closed_event(
        &tx2,
        VncEvent::Closed {
            clean: false,
            reason: Some("full".into()),
        },
        Duration::from_millis(60),
    )
    .await;
    ticker.await.unwrap();
    assert!(tick_ran.load(Ordering::SeqCst));
    assert!(!delivered_timeout);

    // 3) Disconnected receiver: returns immediately without waiting for timeout.
    let (tx3, rx3) = flume::bounded::<VncEvent>(1);
    drop(rx3);
    let started = tokio::time::Instant::now();
    let delivered_disc = send_closed_event(
        &tx3,
        VncEvent::Closed {
            clean: true,
            reason: None,
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(!delivered_disc);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_exit_with_full_event_channel_delivers_closed_when_drained() {
    use crate::config::VncHostConfig;
    use crate::session::{start_session, VncEvent};
    use std::time::Duration;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.008\n").await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(&[1, SEC_NONE]).await.unwrap();
        let mut one = [0u8; 1];
        s.read_exact(&mut one).await.unwrap();
        s.write_u32(0).await.unwrap();
        s.read_exact(&mut one).await.unwrap();
        s.write_u16(4).await.unwrap();
        s.write_u16(2).await.unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        s.write_u32(4).await.unwrap();
        s.write_all(b"mock").await.unwrap();
        let mut setup = [0u8; 20 + 4 + 24 + 10];
        s.read_exact(&mut setup).await.unwrap();
        // Flood more than VNC_EVENT_CHANNEL_CAPACITY (64) Bell (0x02) frames, then close.
        s.write_all(&[2u8; 80]).await.unwrap();
        let _ = s.shutdown().await;
    });

    let session = start_session(VncHostConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        shared: true,
        view_only: false,
        proxy: None,
    });

    // Let the session fill the bounded event channel while we don't consume yet.
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Now drain asynchronously and verify the Closed event arrives cleanly.
    let mut saw_closed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(1), session.events.recv_async()).await {
            Ok(Ok(VncEvent::Closed { .. })) => {
                saw_closed = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        saw_closed,
        "expected Closed event after draining full channel"
    );
}

#[tokio::test]
async fn rfb33_rejects_security_types_above_u8_max() {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"RFB 003.003\n").await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        // 0x0000_0102 低 8 位为 2（SEC_VNC），必须因 > 255 直接拒绝
        s.write_u32(0x0000_0102).await.unwrap();
    });

    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let err = connect(
        tcp,
        &Options {
            username: None,
            password: Some("secret".into()),
            shared: true,
        },
    )
    .await
    .err()
    .expect("RFB 3.3 高位截断安全类型必须被拒");
    assert!(err.to_string().contains("security type"), "{err}");
}

#[tokio::test]
async fn zrle_bomb_exceeding_rect_output_limit_is_rejected() {
    let raw_bomb = vec![0u8; 256 * 1024];
    let mut z = flate2::Compress::new(flate2::Compression::best(), true);
    let mut comp = Vec::with_capacity(1024);
    z.compress_vec(&raw_bomb, &mut comp, flate2::FlushCompress::Sync)
        .unwrap();
    let mut msg = rect_header(0, 0, 1, 1, 16);
    msg.extend_from_slice(&(comp.len() as u32).to_be_bytes());
    msg.extend(comp);

    let (client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let writer = tokio::spawn(async move {
        server_stream.write_all(b"RFB 003.008\n").await.unwrap();
        let _ = read_exact_vec(&mut server_stream, 12).await;
        server_stream.write_all(&[1, SEC_NONE]).await.unwrap();
        assert_eq!(read_exact_vec(&mut server_stream, 1).await[0], SEC_NONE);
        server_stream.write_u32(0).await.unwrap();
        let _ = read_exact_vec(&mut server_stream, 1).await;
        server_stream.write_u16(8).await.unwrap();
        server_stream.write_u16(8).await.unwrap();
        server_stream
            .write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        server_stream.write_u32(4).await.unwrap();
        server_stream.write_all(b"zrle").await.unwrap();
        assert_eq!(read_exact_vec(&mut server_stream, 20).await[0], 0);
        let hdr = read_exact_vec(&mut server_stream, 4).await;
        assert_eq!(hdr[0], 2);
        let n = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
        let _ = read_exact_vec(&mut server_stream, n * 4).await;

        // 1 个 FramebufferUpdate(type 0, pad 0, 1 rect)
        let mut payload = vec![0u8, 0, 0, 1];
        payload.extend(msg);
        server_stream.write_all(&payload).await.unwrap();
        let mut sink = [0u8; 64];
        while server_stream.read(&mut sink).await.unwrap_or(0) > 0 {}
    });
    let (_, mut reader, _w) = connect(client_stream, &opts("", "")).await.unwrap();
    let err = reader
        .next_event()
        .await
        .expect_err("ZRLE 压缩炸弹必须报错");
    assert!(err.to_string().contains("exceeds limit"), "{err}");
    drop(reader);
    drop(_w);
    writer.await.unwrap();
}

/// `cargo test -p ops-vnc --release decode_speed -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn decode_speed_over_a_real_socket() {
    let (w, h) = (1920u16, 1080u16);
    // Hextile: raw 16x16 tiles.
    let mut m = rect_header(0, 0, w, h, 5);
    for _ in 0..(w as usize / 16) * (h as usize).div_ceil(16) {
        m.push(1);
        m.extend((0..256 * 4).map(|i| i as u8));
    }
    decode_bench("hextile raw tiles", w, h, 1, m).await;

    // Hextile: background + a few coloured subrects per tile (what a text desktop looks like).
    let mut m = rect_header(0, 0, w, h, 5);
    for _ in 0..(w as usize / 16) * (h as usize).div_ceil(16) {
        m.push(2 | 8 | 16);
        m.extend_from_slice(&[240, 240, 240, 0]);
        m.push(6);
        for k in 0..6u8 {
            m.extend_from_slice(&[k * 20, 10, 10, 0, (k << 4) | 2, 0x33]);
        }
    }
    decode_bench("hextile subrects", w, h, 1, m).await;

    // Raw.
    let mut m = rect_header(0, 0, w, h, 0);
    m.extend((0..w as usize * h as usize * 4).map(|i| i as u8));
    decode_bench("raw", w, h, 1, m).await;

    // ZRLE: a mix of raw, solid, packed-palette and plain-RLE tiles, one zlib stream.
    let mut tiles = Vec::new();
    let mut n = 0usize;
    for ty in 0..(h as usize).div_ceil(64) {
        for tx in 0..(w as usize).div_ceil(64) {
            let (tw, th) = (
                (w as usize - tx * 64).min(64),
                (h as usize - ty * 64).min(64),
            );
            match n % 4 {
                0 => {
                    tiles.push(0);
                    tiles.extend((0..tw * th * 3).map(|i| (i / 3 + i % 3 * 7) as u8));
                }
                1 => tiles.extend_from_slice(&[1, 20, 30, 40]),
                2 => {
                    tiles.push(4);
                    tiles.extend_from_slice(&[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]);
                    tiles.extend((0..(tw * 2).div_ceil(8) * th).map(|i| (i * 37) as u8));
                }
                _ => {
                    tiles.push(128);
                    for k in 0..(tw * th).div_ceil(256) {
                        tiles.extend_from_slice(&[k as u8, 1, 2, 255, 0]);
                    }
                }
            }
            n += 1;
        }
    }
    let mut z = flate2::Compress::new(flate2::Compression::fast(), true);
    let mut comp = Vec::with_capacity(tiles.len());
    z.compress_vec(&tiles, &mut comp, flate2::FlushCompress::Sync)
        .unwrap();
    let mut m = rect_header(0, 0, w, h, 16);
    m.extend_from_slice(&(comp.len() as u32).to_be_bytes());
    m.extend(comp);
    decode_bench("zrle mixed", w, h, 1, m).await;
}

#[test]
fn framebuffer_dimension_validation_blocks_oom_sizes() {
    use crate::client::{
        validate_framebuffer_dimensions, MAX_FRAMEBUFFER_DIMENSION, MAX_FRAMEBUFFER_RGBA_BYTES,
    };

    assert_eq!(
        validate_framebuffer_dimensions(1280, 720).unwrap(),
        1280 * 720 * 4
    );
    assert!(validate_framebuffer_dimensions(0, 720).is_err());
    assert!(validate_framebuffer_dimensions(1280, 0).is_err());
    assert!(validate_framebuffer_dimensions(MAX_FRAMEBUFFER_DIMENSION + 1, 100).is_err());
    assert!(validate_framebuffer_dimensions(100, MAX_FRAMEBUFFER_DIMENSION + 1).is_err());
    // 8192x8192*4 = 256 MiB > 128 MiB
    assert!(validate_framebuffer_dimensions(8192, 8192).is_err());
    // 8192x4096*4 = 128 MiB == 上限
    assert_eq!(
        validate_framebuffer_dimensions(8192, 4096).unwrap(),
        MAX_FRAMEBUFFER_RGBA_BYTES
    );
}

#[tokio::test]
async fn desktop_size_oversized_update_is_rejected_without_allocating() {
    // FramebufferUpdate(0), pad(0), n_rects=1, x=0,y=0,w=8192,h=8192, enc=-223 (DesktopSize)
    let mut payload = vec![0u8, 0u8, 0u8, 1u8];
    payload.extend(rect_header(0, 0, 8192, 8192, -223));

    let (cs, ss) = tokio::io::duplex(1 << 16);
    tokio::spawn(simple_server(ss, payload));
    let (_info, mut reader, mut writer) = connect(cs, &opts("", "")).await.unwrap();
    writer.request_update(false).await.unwrap();

    let err = reader.next_event().await.unwrap_err().to_string();
    assert!(
        err.contains("exceeds limit") || err.contains("framebuffer"),
        "{err}"
    );
    assert_eq!((reader.fb.width, reader.fb.height), (32, 32));
}

#[test]
fn type_text_limit_and_clipboard_send_limits_are_enforced() {
    use crate::client::{decode_apple_packed_text, extended_clipboard_provide_utf8_message};
    use crate::session::{limit_type_text, MAX_TYPE_TEXT_CHARS};

    let long_input = "中".repeat(MAX_TYPE_TEXT_CHARS + 500);
    let limited = limit_type_text(&long_input);
    assert_eq!(limited.chars().count(), MAX_TYPE_TEXT_CHARS);

    let oversized_clip = "a".repeat(17 * 1024 * 1024);
    assert!(extended_clipboard_provide_utf8_message(&oversized_clip).is_err());
    assert!(decode_apple_packed_text(&[0x78, 0x9c], 17 * 1024 * 1024).is_err());
}
