//! Batch upload window against a private sshd (two registered hosts pointing at it).

mod common;
#[path = "../../crates/ops-ssh/tests/support/mod.rs"]
mod ssh_support;

use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, TestAppContext};
use ops_ssh::hosts::NewHost;
use opsbatch_app::transfer::window::BatchTransferWindow;

use common::{serial, wait_until};

#[gpui_kit::test]
fn uploads_a_file_to_every_target_with_templates_and_reports_per_host(cx: &mut TestAppContext) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut ids = Vec::new();
    let _fx = common::setup(cx, |core| {
        for (name, p) in [("web-1", port), ("web-2", port), ("down", 1)] {
            ids.push(
                ops_core::rt::block_on(ops_ssh::hosts::add_host(
                    &core.db,
                    NewHost {
                        name: name.into(),
                        ip: "127.0.0.1".into(),
                        port: Some(p),
                        auth_type: Some("key".into()),
                        username: Some(user.clone()),
                        password: None,
                        private_key: Some(key.clone()),
                        os: Some("linux".into()),
                        tags: None,
                        group_id: None,
                        remark: None,
                        jump_chain: None,
                        rdp_settings: None,
                        proxy_settings: None,
                    },
                ))
                .unwrap()
                .id,
            );
        }
    });
    let work = std::env::temp_dir().join(format!("opsbatch-bt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(work.join("dest-web-1")).unwrap();
    std::fs::create_dir_all(work.join("dest-web-2")).unwrap();
    std::fs::write(work.join("payload.txt"), "batch payload").unwrap();

    let targets = ids.clone();
    let (handle, win) = cx.update(|cx| {
        let (w, v) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| BatchTransferWindow::new(targets, window, cx))
        })
        .unwrap();
        (w.downcast::<gpui_kit::base::Root>().unwrap(), v)
    });
    wait_until(cx, "hosts loaded", |cx| {
        cx.update(|cx| win.read(cx).hosts_loaded() == 3)
    });

    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find("batch-upload").disabled(),
            Some(true),
            "needs both paths"
        );
    })
    .unwrap();
    let (local, remote) = cx.update(|cx| win.read(cx).inputs());
    cx.update_window(handle.into(), |_, w, cx| {
        local.update(cx, |s, cx| {
            s.set_value(
                work.join("payload.txt").to_string_lossy().to_string(),
                w,
                cx,
            )
        });
        remote.update(cx, |s, cx| {
            s.set_value(format!("{}/dest-{{host}}/", work.display()), w, cx)
        });
    })
    .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert_ne!(w.find("batch-upload").disabled(), Some(true));
        w.click("batch-upload", cx);
    })
    .unwrap();
    wait_until(cx, "all hosts reported", |cx| {
        cx.update(|cx| !win.read(cx).is_transferring() && win.read(cx).results().len() == 3)
    });
    cx.update(|cx| {
        let r = win.read(cx).results();
        let by = |n: &str| r.iter().find(|x| x.host_name == n).unwrap().clone();
        assert!(by("web-1").success && by("web-2").success);
        assert!(!by("down").success && by("down").error.is_some());
    });
    assert_eq!(
        std::fs::read_to_string(work.join("dest-web-1/payload.txt")).unwrap(),
        "batch payload"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("dest-web-2/payload.txt")).unwrap(),
        "batch payload"
    );
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("batch-result", 2usize)).is_some());
    })
    .unwrap();
    // The completion toast can briefly sit on top of the button and swallow a click, so click until it takes.
    wait_until(cx, "results cleared", |cx| {
        if cx.update(|cx| win.read(cx).results().is_empty()) {
            return true;
        }
        cx.update_window(handle.into(), |_, w, cx| {
            w.render_frame(cx);
            w.click("batch-clear", cx);
        })
        .unwrap();
        false
    });
    let _ = std::fs::remove_dir_all(&work);
}

#[gpui_kit::test]
fn transfer_request_respects_concurrency_and_rejects_traversal(cx: &mut TestAppContext) {
    use ops_ssh::transfer::{file_transfer, file_transfer_with_concurrency, TransferRequest};
    use std::collections::HashMap;

    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut ids = Vec::new();
    let fx = common::setup(cx, |core| {
        for name in ["bt-1", "../escape"] {
            ids.push(
                ops_core::rt::block_on(ops_ssh::hosts::add_host(
                    &core.db,
                    NewHost {
                        name: name.into(),
                        ip: "127.0.0.1".into(),
                        port: Some(port),
                        auth_type: Some("key".into()),
                        username: Some(user.clone()),
                        password: None,
                        private_key: Some(key.clone()),
                        os: Some("linux".into()),
                        tags: None,
                        group_id: None,
                        remark: None,
                        jump_chain: None,
                        rdp_settings: None,
                        proxy_settings: None,
                    },
                ))
                .unwrap()
                .id,
            );
        }
    });

    let work = std::env::temp_dir().join(format!("opsbatch-bt-req-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(work.join("dest-1")).unwrap();
    std::fs::create_dir_all(work.join("dest-2")).unwrap();
    std::fs::create_dir_all(work.join("dl")).unwrap();
    let src = work.join("src.txt");
    std::fs::write(&src, "transfer-payload-v1").unwrap();

    for bad_path in ["   ".to_string(), format!("{}/bad\npath", work.display())] {
        let bad = file_transfer(
            fx.ctx.clone(),
            &fx.ctx.db,
            TransferRequest {
                task_id: Some("bad-local-path".into()),
                direction: "upload".into(),
                host_ids: vec![ids[0].clone()],
                local_path: bad_path,
                remote_path: work.join("dest-1/x.txt").to_string_lossy().into(),
                remote_paths: None,
                timeout: Some(15),
                concurrency: None,
            },
        );
        assert!(bad.is_err(), "suspicious local_path must fail");
    }

    let progress_up = fx.ctx.core.events.subscribe("transfer:up-1:progress");
    let done_up = fx.ctx.core.events.subscribe("transfer:up-1:done");
    let remote_1 = work.join("dest-1/custom.txt").to_string_lossy().to_string();
    let remote_2 = work.join("dest-2/custom.txt").to_string_lossy().to_string();
    let tid = file_transfer(
        fx.ctx.clone(),
        &fx.ctx.db,
        TransferRequest {
            task_id: Some("up-1".into()),
            direction: "upload".into(),
            host_ids: ids.clone(),
            local_path: src.to_string_lossy().into(),
            remote_path: work.join("dest-1/fallback.txt").to_string_lossy().into(),
            remote_paths: Some(HashMap::from([
                (ids[0].clone(), remote_1.clone()),
                (ids[1].clone(), remote_2.clone()),
            ])),
            timeout: Some(15),
            concurrency: Some(2),
        },
    )
    .unwrap();
    assert_eq!(tid, "up-1");

    let mut up_done = None;
    wait_until(cx, "upload done event", |_| {
        if let Ok(ev) = done_up.try_recv() {
            up_done = Some(ev);
            true
        } else {
            false
        }
    });
    let mut prog_count = 0usize;
    while progress_up.try_recv().is_ok() {
        prog_count += 1;
    }
    assert_eq!(prog_count, 2);
    let up_results = up_done.unwrap().payload["results"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(up_results.len(), 2);
    assert!(up_results
        .iter()
        .all(|r| r["success"].as_bool() == Some(true)));
    assert_eq!(
        std::fs::read_to_string(&remote_1).unwrap(),
        "transfer-payload-v1"
    );
    assert_eq!(
        std::fs::read_to_string(&remote_2).unwrap(),
        "transfer-payload-v1"
    );
    assert!(!work.join("dest-1/fallback.txt").exists());

    // Passing concurrency Some(0) must clamp to 1 instead of deadlocking a 0-permit semaphore.
    let done_dl = fx.ctx.core.events.subscribe("transfer:dl-1:done");
    let tid_dl = file_transfer_with_concurrency(
        fx.ctx.clone(),
        &fx.ctx.db,
        TransferRequest {
            task_id: Some("dl-1".into()),
            direction: "download".into(),
            host_ids: ids.clone(),
            local_path: work.join("dl").to_string_lossy().into(),
            remote_path: remote_1.clone(),
            remote_paths: Some(HashMap::from([
                (ids[0].clone(), remote_1.clone()),
                (ids[1].clone(), remote_2.clone()),
            ])),
            timeout: Some(15),
            concurrency: Some(4),
        },
        Some(0),
    )
    .unwrap();
    assert_eq!(tid_dl, "dl-1");

    let mut dl_done = None;
    wait_until(cx, "download done event", |_| {
        if let Ok(ev) = done_dl.try_recv() {
            dl_done = Some(ev);
            true
        } else {
            false
        }
    });
    let dl_results = dl_done.unwrap().payload["results"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(dl_results.len(), 2);
    assert!(dl_results
        .iter()
        .all(|r| r["success"].as_bool() == Some(true)));
    assert!(
        !work.join("escape").exists(),
        "host name must not traverse parent dir"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("dl/bt-1/custom.txt")).unwrap(),
        "transfer-payload-v1"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("dl/_escape/custom.txt")).unwrap(),
        "transfer-payload-v1"
    );

    let _ = std::fs::remove_dir_all(&work);
}
