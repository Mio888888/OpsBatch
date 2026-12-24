//! The external MCP bridge end to end: a real HTTP client talks to the bridge, which drives a real local shell tab,
//! records everything in the activity window and asks for approval according to the permission mode.

mod common;
#[path = "../../crates/ops-ssh/tests/support/mod.rs"]
mod ssh_support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use ops_ai::prefs::PermissionMode;
use opsbatch_app::ai::prefs_store;
use opsbatch_app::mcp_bridge::activity::{Decision, McpActivity, Status};
use opsbatch_app::mcp_bridge::{activity, bridge, BridgeStatus};
use opsbatch_app::terminal::workspace::{workspace, ConnState};
use serde_json::{json, Value};

use common::{serial, wait_until, Fixture};

type Reply = Arc<Mutex<Option<(u16, Value)>>>;

fn win<R>(
    cx: &mut TestAppContext,
    fx: &Fixture,
    f: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> R,
) -> R {
    cx.update_window(fx.handle.into(), |_, window, cx| f(window, cx))
        .unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The UI thread has to keep running while the request is open, so it goes out from another thread.
fn send(port: u16, token: Option<&str>, body: Value) -> Reply {
    let reply: Reply = Arc::new(Mutex::new(None));
    let out = reply.clone();
    let token = token.map(str::to_string);
    std::thread::spawn(move || {
        let body = body.to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut req = format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n", body.len());
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(&body);
        stream.write_all(req.as_bytes()).unwrap();
        let mut text = String::new();
        let _ = stream.read_to_string(&mut text);
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let json = text
            .split_once("\r\n\r\n")
            .and_then(|(_, b)| serde_json::from_str(b).ok())
            .unwrap_or(Value::Null);
        *out.lock().unwrap() = Some((status, json));
    });
    reply
}

fn call(tool: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}})
}

fn wait_reply(cx: &mut TestAppContext, reply: &Reply) -> (u16, Value) {
    wait_until(cx, "bridge answered", |cx| {
        cx.executor().advance_clock(Duration::from_millis(10));
        reply.lock().unwrap().is_some()
    });
    reply.lock().unwrap().clone().unwrap()
}

fn text_of(v: &Value) -> String {
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

/// A connected local shell, the bridge switched on over HTTP with the given permission mode; returns (fixture, port).
fn running_bridge(cx: &mut TestAppContext, mode: PermissionMode) -> (Fixture, u16) {
    running_bridge_seeded(cx, mode, |_| {})
}

/// Same, with `seed` run against the services before the UI exists (hosts the test needs).
fn running_bridge_seeded(
    cx: &mut TestAppContext,
    mode: PermissionMode,
    seed: impl FnOnce(&ops_core::Core),
) -> (Fixture, u16) {
    let fx = common::setup(cx, seed);
    win(cx, &fx, |w, cx| w.click("terminal-reopen-local", cx));
    let wsp = cx.update(|cx| workspace(cx));
    wait_until(cx, "local tab connected", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .active_tab()
                .is_some_and(|t| t.state == ConnState::Connected)
        })
    });
    let pane = cx.update(|cx| wsp.read(cx).active_tab().unwrap().pane.clone().unwrap());
    common::wait_shell_ready(cx, &pane);
    cx.run_until_parked();
    let store = cx.update(prefs_store::shared);
    wait_until(cx, "preferences loaded", |cx| {
        store.read_with(cx, |s, _| s.loaded())
    });
    let port = free_port();
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| {
                p.global_permission_mode = mode;
                p.external_mcp.enabled = true;
                p.external_mcp.http.enabled = true;
                p.external_mcp.http.port = port;
                p.external_mcp.http.token = "test-token".into();
            })
        })
    });
    let b = cx.update(|cx| bridge(cx));
    wait_until(cx, "bridge listening", |cx| {
        b.read_with(cx, |b, _| matches!(b.status(), BridgeStatus::Running(_)))
    });
    (fx, port)
}

fn act(cx: &mut TestAppContext) -> Entity<McpActivity> {
    cx.update(|cx| activity(cx))
}

/// The activity window, if it is open: runs `f` against it.
fn in_activity_window<R>(
    cx: &mut TestAppContext,
    f: impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> R,
) -> Option<R> {
    let windows = cx.update(|cx| cx.windows());
    windows.into_iter().find_map(|h| {
        cx.update_window(h, |_, w, cx| {
            w.render_frame(cx);
            w.try_find("mcp-window").is_some().then(|| f(w, cx))
        })
        .ok()
        .flatten()
    })
}

#[gpui_kit::test]
fn the_bridge_authenticates_lists_tools_and_describes_the_environment(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Confirm);
    let denied = send(
        port,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    );
    assert_eq!(wait_reply(cx, &denied).0, 401);

    let init = send(
        port,
        Some("test-token"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
    );
    assert_eq!(
        wait_reply(cx, &init).1["result"]["serverInfo"]["name"],
        "opsbatch-external"
    );
    let list = send(
        port,
        Some("test-token"),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    assert_eq!(
        wait_reply(cx, &list).1["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        ops_ai::mcp_bridge::tool_definitions().len()
    );

    // no window until a tool is called
    assert!(in_activity_window(cx, |_, _| ()).is_none());
    let env = send(port, Some("test-token"), call("get_environment", json!({})));
    let env = wait_reply(cx, &env).1;
    let env_json: Value = serde_json::from_str(&text_of(&env)).unwrap();
    assert_eq!(env_json["permission_mode"], "confirm");
    assert_eq!(env_json["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(env_json["sessions"][0]["type"], "local");
    let sessions = send(port, Some("test-token"), call("list_sessions", json!({})));
    let listed: Value = serde_json::from_str(&text_of(&wait_reply(cx, &sessions).1)).unwrap();
    assert_eq!(listed[0]["connected"], true);

    // the activity window opened by itself and shows the records
    cx.run_until_parked();
    let shown = in_activity_window(cx, |w, _| {
        (
            w.try_find("mcp-record-0").is_some(),
            w.try_find("mcp-record-1").is_some(),
            w.try_find("mcp-bridge-status").is_some(),
        )
    });
    assert_eq!(shown, Some((true, true, true)));
    let records = cx.update(|cx| activity(cx).read(cx).records().len());
    assert_eq!(records, 2);
}

#[gpui_kit::test]
#[cfg_attr(windows, ignore = "types POSIX shell syntax into the local shell")]
fn auto_mode_runs_commands_in_the_terminal_and_the_window_shows_the_server(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Auto);
    let reply = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo mcp-mark-7"})),
    );
    let (status, v) = wait_reply(cx, &reply);
    assert_eq!(status, 200);
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert!(text_of(&v).contains("mcp-mark-7"), "{}", text_of(&v));
    assert!(
        !text_of(&v).contains('\x1b'),
        "answers carry no terminal escape codes"
    );

    let activity = act(cx);
    cx.update(|cx| {
        let a = activity.read(cx);
        let r = &a.records()[0];
        assert_eq!(
            (r.tool.as_str(), r.summary.as_str(), r.status),
            ("terminal_execute", "echo mcp-mark-7", Status::Done)
        );
        assert_eq!(
            r.detail, "mcp-mark-7",
            "the record shows the first output line, not the echoed command or escape codes"
        );
        assert_eq!(a.target().map(|t| t.local), Some(true));
    });
    // the header shows the server and a preview of its terminal
    let shown = in_activity_window(cx, |w, _| {
        (
            w.try_find("mcp-target").is_some(),
            w.try_find("mcp-preview").is_some(),
            w.try_find("mcp-record-0").is_some(),
            w.try_find("mcp-focus-target").is_some(),
            w.try_find("mcp-open-settings").is_some(),
        )
    });
    assert_eq!(shown, Some((true, true, true, true, true)));

    // reading the terminal back
    let read = send(
        port,
        Some("test-token"),
        call("terminal_read", json!({"lines": 20})),
    );
    assert!(text_of(&wait_reply(cx, &read).1).contains("mcp-mark-7"));
    // a failing command is reported as an error with its exit code
    let fail = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "false"})),
    );
    let fail = wait_reply(cx, &fail).1;
    assert_eq!(fail["result"]["isError"], true);
    assert!(text_of(&fail).contains("退出码 1"), "{}", text_of(&fail));
    cx.update(|cx| {
        assert_eq!(
            activity.read(cx).records().last().unwrap().status,
            Status::Failed
        )
    });
}

#[gpui_kit::test]
#[cfg_attr(windows, ignore = "types POSIX shell syntax into the local shell")]
fn confirm_mode_waits_for_the_window_and_honours_the_decision(cx: &mut TestAppContext) {
    let _s = serial();
    let (fx, port) = running_bridge(cx, PermissionMode::Confirm);
    let activity = act(cx);

    // approve
    let reply = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo approved-mark"})),
    );
    wait_until(cx, "approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    assert!(
        reply.lock().unwrap().is_none(),
        "the agent is still waiting"
    );
    let card = in_activity_window(cx, |w, _| {
        (
            w.try_find("mcp-approval-0").is_some(),
            w.try_find("mcp-approve-0").is_some(),
            w.try_find("mcp-reject-0").is_some(),
        )
    });
    assert_eq!(
        card,
        Some((true, true, true)),
        "the approval card is in the window"
    );
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    assert_eq!(
        cx.update(|cx| activity.read(cx).pending()[0].summary.clone()),
        "echo approved-mark"
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Approve, cx)));
    let (_, v) = wait_reply(cx, &reply);
    assert!(
        text_of(&v).contains("approved-mark") && v["result"]["isError"] == false,
        "{v}"
    );
    cx.update(|cx| assert_eq!(activity.read(cx).record(&id).unwrap().status, Status::Done));

    // reject
    let reply = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo rejected-mark"})),
    );
    wait_until(cx, "second approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Reject, cx)));
    let (_, v) = wait_reply(cx, &reply);
    assert_eq!(v["result"]["isError"], true);
    assert!(text_of(&v).starts_with("Rejected"), "{}", text_of(&v));
    cx.update(|cx| {
        assert_eq!(
            activity.read(cx).record(&id).unwrap().status,
            Status::Denied
        )
    });
    let buffer = cx.update(|cx| {
        workspace(cx)
            .read(cx)
            .active_tab()
            .and_then(|t| t.pane.clone())
            .unwrap()
            .read(cx)
            .buffer_text()
    });
    assert!(
        !buffer.contains("rejected-mark\n"),
        "a rejected command never reaches the shell"
    );

    // "always allow" runs it and remembers a grant, so the next one needs no approval
    let reply = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo grant-mark"})),
    );
    wait_until(cx, "third approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::AlwaysAllow, cx)));
    assert!(text_of(&wait_reply(cx, &reply).1).contains("grant-mark"));
    let store = cx.update(prefs_store::shared);
    let grants = store.read_with(cx, |s, _| s.prefs().permission_grants.clone());
    assert_eq!(
        (
            grants.len(),
            grants[0].capability_id.as_str(),
            grants[0].command_pattern.as_deref()
        ),
        (1, "terminal.execute", Some("echo *"))
    );
    let again = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo grant-again"})),
    );
    assert!(
        text_of(&wait_reply(cx, &again).1).contains("grant-again"),
        "the grant lets it through without asking"
    );
    let _ = fx;
}

#[gpui_kit::test]
#[cfg_attr(
    windows,
    ignore = "waits on the local shell, which answers unreliably on the Windows runner"
)]
fn observer_mode_and_the_blocklist_refuse_without_asking(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Observer);
    let activity = act(cx);
    let reply = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "echo nope"})),
    );
    let v = wait_reply(cx, &reply).1;
    assert_eq!(v["result"]["isError"], true);
    assert!(
        text_of(&v).starts_with("Refused by OpsBatch") && text_of(&v).contains("观察者"),
        "{}",
        text_of(&v)
    );
    cx.update(|cx| {
        assert!(activity.read(cx).pending().is_empty());
        assert_eq!(activity.read(cx).records()[0].status, Status::Denied);
    });
    // reading stays allowed in observer mode
    let read = send(port, Some("test-token"), call("terminal_read", json!({})));
    assert_eq!(wait_reply(cx, &read).1["result"]["isError"], false);

    // auto mode still refuses what the blocklist names
    let store = cx.update(prefs_store::shared);
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.global_permission_mode = PermissionMode::Auto)
        })
    });
    let blocked = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({"command": "rm -rf /"})),
    );
    let v = wait_reply(cx, &blocked).1;
    assert!(text_of(&v).starts_with("Refused"), "{}", text_of(&v));
    let unknown = send(
        port,
        Some("test-token"),
        call(
            "terminal_execute",
            json!({"command": "ls", "session_id": "nope"}),
        ),
    );
    assert!(text_of(&wait_reply(cx, &unknown).1).contains("Unknown session_id"));
    let empty = send(
        port,
        Some("test-token"),
        call("terminal_execute", json!({})),
    );
    assert!(text_of(&wait_reply(cx, &empty).1).contains("`command` is required"));
}

#[gpui_kit::test]
fn the_server_follows_the_settings_and_keeps_a_discovery_file(cx: &mut TestAppContext) {
    let _s = serial();
    let (fx, port) = running_bridge(cx, PermissionMode::Auto);
    let store = cx.update(prefs_store::shared);
    let b = cx.update(|cx| bridge(cx));
    let discovery = ops_ai::mcp_bridge::default_discovery_path(&fx.ctx.core.data_dir);
    assert_eq!(
        ops_ai::mcp_bridge::read_discovery(&discovery).unwrap().url,
        format!("http://127.0.0.1:{port}/mcp")
    );

    // HTTP off while external MCP stays on: the server moves to a free loopback port for the stdio launcher
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.external_mcp.http.enabled = false)
        })
    });
    wait_until(cx, "moved to a loopback port", |cx| {
        b.read_with(cx, |b, _| matches!(b.status(), BridgeStatus::Running(u) if !u.contains(&format!(":{port}/"))))
    });
    wait_until(cx, "the configured port is released", |_| {
        TcpStream::connect(("127.0.0.1", port)).is_err()
    });
    let found = ops_ai::mcp_bridge::read_discovery(&discovery).unwrap();
    assert!(
        found.url.starts_with("http://127.0.0.1:") && !found.url.contains(&format!(":{port}/")),
        "{}",
        found.url
    );
    let launcher = b
        .read_with(cx, |b, _| b.launcher_path())
        .expect("a launcher script is written");
    assert!(std::path::Path::new(&launcher).exists());

    // and back on
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.external_mcp.http.enabled = true)
        })
    });
    wait_until(cx, "listening on the configured port again", |cx| {
        b.read_with(cx, |b, _| matches!(b.status(), BridgeStatus::Running(u) if u.contains(&format!(":{port}/"))))
    });
    cx.update(|cx| store.update(cx, |s, cx| s.update(cx, |p| p.external_mcp.enabled = false)));
    cx.run_until_parked();
    assert_eq!(
        b.read_with(cx, |b, _| b.status().clone()),
        BridgeStatus::Disabled
    );
    assert!(
        !discovery.exists(),
        "the discovery file goes with the server"
    );
    assert!(b.read_with(cx, |b, _| b.discovery_path()).is_none());
    assert!(b.read_with(cx, |b, _| b.launcher_path()).is_none());
}

#[gpui_kit::test]
fn wildcard_client_host_updates_display_url_without_restart(cx: &mut TestAppContext) {
    let _s = serial();
    let _fx = common::setup(cx, |_| {});
    let store = cx.update(prefs_store::shared);
    wait_until(cx, "preferences loaded", |cx| {
        store.read_with(cx, |s, _| s.loaded())
    });
    let port = free_port();
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| {
                p.external_mcp.enabled = true;
                p.external_mcp.http.enabled = true;
                p.external_mcp.http.port = port;
                p.external_mcp.http.allow_custom_bind = true;
                p.external_mcp.http.listen_address = "0.0.0.0".into();
                p.external_mcp.http.client_host.clear();
                p.external_mcp.http.token = "test-token".into();
            })
        })
    });
    let b = cx.update(|cx| bridge(cx));
    wait_until(cx, "bridge listening on wildcard", |cx| {
        b.read_with(cx, |b, _| {
            matches!(b.status(), BridgeStatus::Running(u) if u == &format!("http://0.0.0.0:{port}/mcp"))
        })
    });
    // 仅修改 client_host 时应热更新展示 URL，而不中断已有监听（不会切回 Starting）。
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.external_mcp.http.client_host = "10.0.0.5".into())
        })
    });
    cx.run_until_parked();
    assert_eq!(
        b.read_with(cx, |b, _| b.status().clone()),
        BridgeStatus::Running(format!("http://10.0.0.5:{port}/mcp"))
    );
}

#[gpui_kit::test]
#[cfg_attr(windows, ignore = "types POSIX shell syntax into the local shell")]
fn the_real_stdio_launcher_talks_to_the_running_app(cx: &mut TestAppContext) {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let _s = serial();
    let (fx, _port) = running_bridge(cx, PermissionMode::Auto);
    let discovery = ops_ai::mcp_bridge::default_discovery_path(&fx.ctx.core.data_dir);
    // the launcher is this very executable in --mcp-stdio mode, started the way an MCP client starts it
    let mut child = Command::new(env!("CARGO_BIN_EXE_opsbatch"))
        .arg("--mcp-stdio")
        .env(ops_ai::mcp_bridge::DISCOVERY_ENV, &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            sink.lock().unwrap().push(serde_json::from_str(&l).unwrap());
        }
    });
    let mut say = |v: Value| writeln!(stdin, "{v}").unwrap();
    say(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
    );
    say(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    say(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    say(call(
        "terminal_execute",
        json!({"command": "echo stdio-mark-3"}),
    ));
    wait_until(cx, "three answers through stdio", |_| {
        lines.lock().unwrap().len() >= 3
    });
    let got = lines.lock().unwrap().clone();
    assert_eq!(got[0]["result"]["serverInfo"]["name"], "opsbatch-external");
    assert_eq!(
        got[1]["result"]["tools"].as_array().unwrap().len(),
        ops_ai::mcp_bridge::tool_definitions().len()
    );
    assert!(
        text_of(&got[2]).contains("stdio-mark-3"),
        "{}",
        text_of(&got[2])
    );
    // the call shows up in the activity records like any other
    assert!(cx.update(|cx| activity(cx)
        .read(cx)
        .records()
        .iter()
        .any(|r| r.summary == "echo stdio-mark-3")));

    // with External MCP switched off the launcher explains instead of hanging
    let store = cx.update(prefs_store::shared);
    cx.update(|cx| store.update(cx, |s, cx| s.update(cx, |p| p.external_mcp.enabled = false)));
    cx.run_until_parked();
    say(json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}));
    wait_until(cx, "an explanation", |_| lines.lock().unwrap().len() >= 4);
    assert!(lines.lock().unwrap()[3]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not running"));
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "the launcher exits cleanly when its input closes"
    );
}

// ---------------------------------------------------------------------------
// SFTP, port forward and host-list tools against a private sshd
// ---------------------------------------------------------------------------

/// Calls a changing tool and approves it in the activity window.
fn call_approved(cx: &mut TestAppContext, port: u16, tool: &str, args: Value) -> Value {
    let activity = act(cx);
    let reply = send(port, Some("test-token"), call(tool, args));
    wait_until(cx, "approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Approve, cx)));
    wait_reply(cx, &reply).1
}

fn call_plain(cx: &mut TestAppContext, port: u16, tool: &str, args: Value) -> Value {
    let reply = send(port, Some("test-token"), call(tool, args));
    wait_reply(cx, &reply).1
}

/// Permission bits of a file. The test that uses it needs a private sshd, which only exists on Unix machines (it is
/// skipped elsewhere), but the file must still compile on Windows.
#[cfg(unix)]
fn mode_of(path: impl AsRef<std::path::Path>) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(_: impl AsRef<std::path::Path>) -> u32 {
    unreachable!("the sshd this test talks to only exists on Unix")
}

#[gpui_kit::test]
fn sftp_forward_and_host_tools_work_against_a_real_server(cx: &mut TestAppContext) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (ssh_port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let (_fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            ops_ssh::hosts::NewHost {
                name: "mcp-srv".into(),
                ip: "127.0.0.1".into(),
                port: Some(ssh_port),
                auth_type: Some("key".into()),
                username: Some(user.clone()),
                password: None,
                private_key: Some(key.clone()),
                os: Some("linux".into()),
                tags: Some(r#"["prod","web"]"#.into()),
                group_id: None,
                remark: None,
                jump_chain: None,
                rdp_settings: None,
                proxy_settings: None,
            },
        ))
        .unwrap()
        .id;
    });
    let wsp = cx.update(|cx| workspace(cx));
    let hid = host_id.clone();
    cx.update(|cx| wsp.update(cx, |w, cx| w.open_host(&hid, "mcp-srv", "127.0.0.1", cx)));
    wait_until(cx, "ssh tab connected", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .tabs()
                .iter()
                .any(|t| t.host_id.is_some() && t.state == ConnState::Connected)
        })
    });
    cx.run_until_parked();

    let sessions: Value =
        serde_json::from_str(&text_of(&call_plain(cx, port, "list_sessions", json!({})))).unwrap();
    let ssh_session = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["type"] == "ssh")
        .expect("an ssh session")["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let activity = act(cx);

    let work = std::env::temp_dir().join(format!("opsbatch-mcp-tools-{}", uuid::Uuid::new_v4()));
    let dir = work.display().to_string();
    let file = format!("{dir}/notes.txt");
    let moved = format!("{dir}/moved.txt");

    // changing tools ask first: a rejected write leaves nothing behind
    let reply = send(
        port,
        Some("test-token"),
        call("sftp_mkdir", json!({"path": dir})),
    );
    wait_until(cx, "mkdir approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Reject, cx)));
    let v = wait_reply(cx, &reply).1;
    assert!(
        v["result"]["isError"] == true && text_of(&v).starts_with("Rejected"),
        "{}",
        text_of(&v)
    );
    assert!(!work.exists());

    // approved: directory, file, listing, stat, read
    assert_eq!(
        call_approved(cx, port, "sftp_mkdir", json!({"path": dir}))["result"]["isError"],
        false,
        "mkdir"
    );
    assert!(work.is_dir());
    let v = call_approved(
        cx,
        port,
        "sftp_write",
        json!({"path": file, "content": "hello\nwörld\n", "session_id": ssh_session}),
    );
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\nwörld\n");
    let list: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "sftp_list",
        json!({"path": dir}),
    )))
    .unwrap();
    assert_eq!(
        (
            list[0]["name"].as_str(),
            list[0]["type"].as_str(),
            list[0]["size"].as_u64()
        ),
        (Some("notes.txt"), Some("file"), Some(13))
    );
    let stat: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "sftp_stat",
        json!({"path": file}),
    )))
    .unwrap();
    assert_eq!(stat["size"], 13);
    assert_eq!(
        text_of(&call_plain(cx, port, "sftp_read", json!({"path": file}))),
        "hello\nwörld\n"
    );
    // reads are refused for binary files and for files over the limit
    std::fs::write(work.join("blob.bin"), [0xffu8, 0xfe, 0x00]).unwrap();
    let v = call_plain(
        cx,
        port,
        "sftp_read",
        json!({"path": format!("{dir}/blob.bin")}),
    );
    assert!(
        v["result"]["isError"] == true && text_of(&v).contains("UTF-8"),
        "{}",
        text_of(&v)
    );
    let v = call_plain(cx, port, "sftp_read", json!({"path": file, "max_bytes": 5}));
    assert_eq!(v["result"]["isError"], true);

    // rename and delete (a file, then the now empty directory after clearing it)
    assert_eq!(
        call_approved(cx, port, "sftp_rename", json!({"from": file, "to": moved}))["result"]
            ["isError"],
        false
    );
    assert!(!std::path::Path::new(&file).exists() && std::path::Path::new(&moved).exists());
    assert_eq!(
        call_approved(cx, port, "sftp_delete", json!({"path": moved}))["result"]["isError"],
        false
    );
    let v = call_approved(cx, port, "sftp_delete", json!({"path": dir}));
    assert!(
        v["result"]["isError"] == true && text_of(&v).contains("empty"),
        "a directory with content is not deleted: {}",
        text_of(&v)
    );
    std::fs::remove_file(work.join("blob.bin")).unwrap();
    assert_eq!(
        call_approved(cx, port, "sftp_delete", json!({"path": dir}))["result"]["isError"],
        false
    );
    assert!(!work.exists());

    // "always allow" remembers a capability grant: the next write needs no approval
    std::fs::create_dir_all(&work).unwrap();
    let reply = send(
        port,
        Some("test-token"),
        call("sftp_write", json!({"path": file, "content": "one"})),
    );
    wait_until(cx, "write approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::AlwaysAllow, cx)));
    assert_eq!(wait_reply(cx, &reply).1["result"]["isError"], false);
    let store = cx.update(prefs_store::shared);
    assert_eq!(
        store.read_with(cx, |s, _| s
            .prefs()
            .permission_grants
            .iter()
            .map(|g| g.capability_id.clone())
            .collect::<Vec<_>>()),
        vec!["sftp.write"]
    );
    assert_eq!(
        call_plain(
            cx,
            port,
            "sftp_write",
            json!({"path": file, "content": "two"})
        )["result"]["isError"],
        false,
        "granted"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");

    // observer mode keeps the reads and refuses the changes
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.global_permission_mode = PermissionMode::Observer)
        })
    });
    let v = call_plain(
        cx,
        port,
        "sftp_write",
        json!({"path": file, "content": "three"}),
    );
    assert!(
        text_of(&v).starts_with("Refused by OpsBatch"),
        "{}",
        text_of(&v)
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
    assert_eq!(
        call_plain(cx, port, "sftp_read", json!({"path": file}))["result"]["isError"],
        false
    );
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.update(cx, |p| p.global_permission_mode = PermissionMode::Auto)
        })
    });

    // a local forward really carries traffic, shows in the list and is removed again
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in echo.incoming().flatten() {
            let mut conn = conn;
            let mut buf = [0u8; 64];
            if let Ok(n) = conn.read(&mut buf) {
                let _ = conn.write_all(&buf[..n]);
            }
        }
    });
    let local_port = free_port();
    let v = call_plain(
        cx,
        port,
        "portforward_start",
        json!({"type": "local", "local_address": format!("127.0.0.1:{local_port}"), "remote_address": format!("127.0.0.1:{echo_port}"), "label": "mcp-test"}),
    );
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    let started: Value = serde_json::from_str(&text_of(&v)).unwrap();
    let forward_id = started["forward_id"].as_str().unwrap().to_string();
    let reached = Arc::new(Mutex::new(None::<String>));
    let r2 = reached.clone();
    std::thread::spawn(move || {
        for _ in 0..50 {
            if let Ok(mut c) = TcpStream::connect(("127.0.0.1", local_port)) {
                let _ = c.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = c.write_all(b"ping");
                let mut buf = [0u8; 8];
                if let Ok(n) = c.read(&mut buf) {
                    *r2.lock().unwrap() = Some(String::from_utf8_lossy(&buf[..n]).into_owned());
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    wait_until(cx, "traffic through the forward", |_| {
        reached.lock().unwrap().is_some()
    });
    assert_eq!(reached.lock().unwrap().as_deref(), Some("ping"));
    let forwards: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "portforward_list",
        json!({}),
    )))
    .unwrap();
    assert_eq!(
        (
            forwards[0]["forward_id"].as_str(),
            forwards[0]["type"].as_str(),
            forwards[0]["label"].as_str()
        ),
        (Some(forward_id.as_str()), Some("local"), Some("mcp-test"))
    );
    let v = call_plain(
        cx,
        port,
        "portforward_start",
        json!({"type": "local", "local_address": "nonsense"}),
    );
    assert!(text_of(&v).contains("host:port"), "{}", text_of(&v));
    let stopped = call_plain(
        cx,
        port,
        "portforward_stop",
        json!({"forward_id": forward_id}),
    );
    assert_eq!(stopped["result"]["isError"], false, "{}", text_of(&stopped));
    let after: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "portforward_list",
        json!({}),
    )))
    .unwrap();
    assert_eq!(
        (after.as_array().unwrap().len(), after[0]["status"].as_str()),
        (1, Some("suspended")),
        "a stopped forward stays listed"
    );
    assert_eq!(
        call_plain(
            cx,
            port,
            "portforward_delete",
            json!({"forward_id": forward_id})
        )["result"]["isError"],
        false
    );
    assert_eq!(
        text_of(&call_plain(cx, port, "portforward_list", json!({}))).trim(),
        "[]"
    );
    let v = call_plain(cx, port, "portforward_stop", json!({"forward_id": "nope"}));
    assert!(text_of(&v).contains("Unknown forward_id"));

    // the host list names the host and never carries credentials
    let text = text_of(&call_plain(cx, port, "vault_list_hosts", json!({})));
    let hosts: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (
            hosts[0]["name"].as_str(),
            hosts[0]["address"].as_str(),
            hosts[0]["username"].as_str(),
            hosts[0]["tags"].to_string()
        ),
        (
            Some("mcp-srv"),
            Some("127.0.0.1"),
            Some(user.as_str()),
            r#"["prod","web"]"#.to_string()
        )
    );
    assert!(
        !text.contains("PRIVATE KEY")
            && !text.contains("password")
            && !text.contains("private_key"),
        "{text}"
    );
    assert_eq!(
        text_of(&call_plain(
            cx,
            port,
            "vault_list_hosts",
            json!({"query": "PROD"})
        ))
        .matches("host_id")
        .count(),
        1
    );
    assert_eq!(
        text_of(&call_plain(
            cx,
            port,
            "vault_list_hosts",
            json!({"query": "nothing-like-this"})
        ))
        .trim(),
        "[]"
    );
    let scripts = call_plain(cx, port, "vault_list_scripts", json!({}));
    assert_eq!(scripts["result"]["isError"], false);
    assert!(serde_json::from_str::<Value>(&text_of(&scripts))
        .unwrap()
        .is_array());

    // every call is in the records; nothing is left pending
    cx.update(|cx| {
        let a = activity.read(cx);
        assert!(a.pending().is_empty());
        assert!(a.records().iter().any(|r| r.tool == "sftp_write"
            && r.status == Status::Done
            && r.summary.contains("(3 bytes)")));
        assert!(a
            .records()
            .iter()
            .any(|r| r.tool == "sftp_mkdir" && r.status == Status::Denied));
        assert!(
            a.records()
                .iter()
                .any(|r| r.tool == "sftp_write" && r.summary.contains("wörld")),
            "sftp_write approval summary should include content preview"
        );
    });
    let _ = std::fs::remove_dir_all(&work);
}

#[gpui_kit::test]
fn sftp_and_forward_tools_need_an_ssh_session(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Auto);
    for (tool, args) in [
        ("sftp_list", json!({"path": "/"})),
        ("sftp_write", json!({"path": "/tmp/x", "content": "x"})),
        (
            "portforward_start",
            json!({"type": "dynamic", "local_address": "127.0.0.1:1080"}),
        ),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert_eq!(v["result"]["isError"], true, "{tool}");
        assert!(
            text_of(&v).contains("SSH session"),
            "{tool}: {}",
            text_of(&v)
        );
    }
    let v = call_plain(
        cx,
        port,
        "sftp_list",
        json!({"path": "/", "session_id": "nope"}),
    );
    assert!(text_of(&v).contains("Unknown session_id"));
    // reading the saved hosts needs no session
    assert_eq!(
        text_of(&call_plain(cx, port, "vault_list_hosts", json!({}))).trim(),
        "[]"
    );
}

#[gpui_kit::test]
fn transfers_permissions_forward_changes_and_vault_writes_work_against_a_real_server(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (ssh_port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let (fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            ops_ssh::hosts::NewHost {
                name: "mcp-srv".into(),
                ip: "127.0.0.1".into(),
                port: Some(ssh_port),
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
        .id;
    });
    let wsp = cx.update(|cx| workspace(cx));
    let hid = host_id.clone();
    cx.update(|cx| wsp.update(cx, |w, cx| w.open_host(&hid, "mcp-srv", "127.0.0.1", cx)));
    wait_until(cx, "ssh tab connected", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .tabs()
                .iter()
                .any(|t| t.host_id.is_some() && t.state == ConnState::Connected)
        })
    });
    cx.run_until_parked();
    let activity = act(cx);
    let store = cx.update(prefs_store::shared);
    let set_mode = |cx: &mut TestAppContext, mode: PermissionMode| {
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                s.update(cx, |p| p.global_permission_mode = mode)
            })
        })
    };

    let work = std::env::temp_dir().join(format!("opsbatch-mcp-xfer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&work).unwrap();
    let dir = work.display().to_string();

    // ---- upload: the approval names both paths; bad local paths are refused before anything is asked
    let local_src = format!("{dir}/local-src.txt");
    std::fs::write(&local_src, "uploaded bytes").unwrap();
    let remote = format!("{dir}/remote-dst.txt");
    // (Confirm mode: a call that can never run is answered at once, nobody is asked to approve it)
    for (tool, args, needle) in [
        (
            "sftp_upload",
            json!({"local_path": "relative.txt", "remote_path": remote}),
            "absolute",
        ),
        (
            "sftp_upload",
            json!({"local_path": format!("{dir}/missing"), "remote_path": remote}),
            "Cannot read",
        ),
        (
            "sftp_download",
            json!({"remote_path": remote, "local_path": format!("{dir}/no-folder/x")}),
            "existing folder",
        ),
        (
            "sftp_chmod",
            json!({"path": remote, "mode": "rwx"}),
            "octal",
        ),
        (
            "sftp_write",
            json!({"path": remote}),
            "`content` is required",
        ),
        ("sftp_rename", json!({"from": remote}), "`to` is required"),
        (
            "portforward_start",
            json!({"type": "sideways", "local_address": "127.0.0.1:1"}),
            "`type` must be",
        ),
        (
            "portforward_start",
            json!({"type": "local", "local_address": "127.0.0.1:1"}),
            "remote_address",
        ),
        (
            "portforward_stop",
            json!({"forward_id": "nope"}),
            "Unknown forward_id",
        ),
        (
            "portforward_update",
            json!({"forward_id": "nope"}),
            "Unknown forward_id",
        ),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert!(
            v["result"]["isError"] == true && text_of(&v).contains(needle),
            "{tool}: {}",
            text_of(&v)
        );
        assert!(
            cx.update(|cx| activity.read(cx).pending().is_empty()),
            "{tool} must not ask first"
        );
    }
    assert!(
        !std::path::Path::new(&remote).exists(),
        "nothing was written by the refused calls"
    );
    let reply = send(
        port,
        Some("test-token"),
        call(
            "sftp_upload",
            json!({"local_path": local_src, "remote_path": remote}),
        ),
    );
    wait_until(cx, "upload approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert_eq!(pending.summary, format!("{local_src} → {remote}"));
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::Approve, cx)));
    let v = wait_reply(cx, &reply).1;
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    assert_eq!(std::fs::read_to_string(&remote).unwrap(), "uploaded bytes");
    set_mode(cx, PermissionMode::Auto);
    for (args, needle) in [
        (
            json!({"local_path": "relative.txt", "remote_path": remote}),
            "absolute",
        ),
        (
            json!({"local_path": dir, "remote_path": remote}),
            "regular file",
        ),
        (
            json!({"local_path": format!("{dir}/missing"), "remote_path": remote}),
            "Cannot read",
        ),
    ] {
        let v = call_plain(cx, port, "sftp_upload", args);
        assert!(
            v["result"]["isError"] == true && text_of(&v).contains(needle),
            "{needle}: {}",
            text_of(&v)
        );
    }

    // ---- download: never replaces a local file unless told to
    let target = format!("{dir}/downloaded.txt");
    assert_eq!(
        call_plain(
            cx,
            port,
            "sftp_download",
            json!({"remote_path": remote, "local_path": target})
        )["result"]["isError"],
        false
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "uploaded bytes");
    std::fs::write(&target, "keep me").unwrap();
    let v = call_plain(
        cx,
        port,
        "sftp_download",
        json!({"remote_path": remote, "local_path": target}),
    );
    assert!(text_of(&v).contains("overwrite=true"), "{}", text_of(&v));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    assert_eq!(
        call_plain(
            cx,
            port,
            "sftp_download",
            json!({"remote_path": remote, "local_path": target, "overwrite": true})
        )["result"]["isError"],
        false
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "uploaded bytes");
    let v = call_plain(
        cx,
        port,
        "sftp_download",
        json!({"remote_path": remote, "local_path": format!("{dir}/no-such-folder/x")}),
    );
    assert!(text_of(&v).contains("existing folder"), "{}", text_of(&v));
    let v = call_plain(
        cx,
        port,
        "sftp_download",
        json!({"remote_path": format!("{dir}/absent"), "local_path": format!("{dir}/absent.txt")}),
    );
    assert_eq!(v["result"]["isError"], true);

    // ---- permissions
    assert_eq!(
        call_plain(
            cx,
            port,
            "sftp_chmod",
            json!({"path": remote, "mode": "0600"})
        )["result"]["isError"],
        false
    );
    assert_eq!(mode_of(&remote), 0o600);
    let v = call_plain(
        cx,
        port,
        "sftp_chmod",
        json!({"path": remote, "mode": "rwx"}),
    );
    assert!(text_of(&v).contains("octal"), "{}", text_of(&v));
    // observer mode refuses all three
    set_mode(cx, PermissionMode::Observer);
    for (tool, args) in [
        (
            "sftp_upload",
            json!({"local_path": local_src, "remote_path": remote}),
        ),
        (
            "sftp_download",
            json!({"remote_path": remote, "local_path": format!("{dir}/o.txt")}),
        ),
        ("sftp_chmod", json!({"path": remote, "mode": "777"})),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert!(
            text_of(&v).starts_with("Refused by OpsBatch"),
            "{tool}: {}",
            text_of(&v)
        );
    }
    assert_eq!(mode_of(&remote), 0o600);
    set_mode(cx, PermissionMode::Auto);

    // ---- forward changes: update replaces, duplicate adds, delete removes; bad input leaves things alone
    let (p1, p2, p3) = (free_port(), free_port(), free_port());
    let started = call_plain(
        cx,
        port,
        "portforward_start",
        json!({"type": "local", "local_address": format!("127.0.0.1:{p1}"), "remote_address": "127.0.0.1:9", "label": "first"}),
    );
    let first: Value = serde_json::from_str(&text_of(&started)).unwrap();
    let id1 = first["forward_id"].as_str().unwrap().to_string();
    let updated = call_plain(
        cx,
        port,
        "portforward_update",
        json!({"forward_id": id1, "local_address": format!("127.0.0.1:{p2}"), "label": "renamed"}),
    );
    assert_eq!(updated["result"]["isError"], false, "{}", text_of(&updated));
    let moved: Value = serde_json::from_str(&text_of(&updated)).unwrap();
    let id2 = moved["forward_id"].as_str().unwrap().to_string();
    assert_ne!(id1, id2, "an update starts a new forward");
    assert_eq!(
        (moved["label"].as_str(), moved["remote_address"].as_str()),
        (Some("renamed"), Some("127.0.0.1:9")),
        "unchanged fields are kept"
    );
    let v = call_plain(
        cx,
        port,
        "portforward_update",
        json!({"forward_id": id2, "local_address": "nonsense"}),
    );
    assert!(text_of(&v).contains("host:port"));
    let v = call_plain(cx, port, "portforward_update", json!({"forward_id": id1}));
    assert!(
        text_of(&v).contains("Unknown forward_id"),
        "the replaced forward is gone: {}",
        text_of(&v)
    );
    let copy = call_plain(
        cx,
        port,
        "portforward_duplicate",
        json!({"forward_id": id2, "local_address": format!("127.0.0.1:{p3}"), "label": "copy"}),
    );
    assert_eq!(copy["result"]["isError"], false, "{}", text_of(&copy));
    let copy: Value = serde_json::from_str(&text_of(&copy)).unwrap();
    let list: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "portforward_list",
        json!({}),
    )))
    .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);
    for id in [id2.as_str(), copy["forward_id"].as_str().unwrap()] {
        assert_eq!(
            call_plain(cx, port, "portforward_delete", json!({"forward_id": id}))["result"]
                ["isError"],
            false
        );
    }
    assert_eq!(
        text_of(&call_plain(cx, port, "portforward_list", json!({}))).trim(),
        "[]"
    );

    // ---- vault: groups, hosts, scripts. The approval names the object, not its id
    set_mode(cx, PermissionMode::Confirm);
    let group: Value = serde_json::from_str(&text_of(&call_approved(
        cx,
        port,
        "vault_create_group",
        json!({"name": "Production"}),
    )))
    .unwrap();
    let group_id = group["group_id"].as_str().unwrap().to_string();
    let sub: Value = serde_json::from_str(&text_of(&call_approved(
        cx,
        port,
        "vault_create_group",
        json!({"name": "Web", "parent_id": group_id}),
    )))
    .unwrap();
    let sub_id = sub["group_id"].as_str().unwrap().to_string();
    assert_eq!(sub["parent_id"], group_id.as_str());
    let v = call_plain(
        cx,
        port,
        "vault_update_group",
        json!({"group_id": group_id, "parent_id": sub_id}),
    ); // refused before anyone is asked
    assert!(text_of(&v).contains("below itself"), "{}", text_of(&v));
    assert_eq!(
        call_approved(
            cx,
            port,
            "vault_update_group",
            json!({"group_id": sub_id, "name": "Frontend"})
        )["result"]["isError"],
        false
    );
    let groups: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_list_groups",
        json!({}),
    )))
    .unwrap();
    assert!(groups
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["name"] == "Frontend" && g["parent_id"] == group_id.as_str()));

    let created: Value = serde_json::from_str(&text_of(&call_approved(cx, port, "vault_create_host", json!({"name": "db-1", "address": "10.0.0.5", "port": 2222, "username": "deploy", "tags": ["db", "prod"], "group_id": group_id, "remark": "primary"})))).unwrap();
    let new_host = created["host_id"].as_str().unwrap().to_string();
    assert_eq!(
        (
            created["port"].as_i64(),
            created["username"].as_str(),
            created["auth_type"].as_str()
        ),
        (Some(2222), Some("deploy"), Some("password"))
    );
    // the sidebar knows about it without a manual refresh
    wait_until(cx, "the sidebar shows the new host", |cx| {
        cx.update(|cx| {
            opsbatch_app::stores::assets::shared(cx)
                .is_some_and(|a| a.read(cx).host(&new_host).is_some())
        })
    });
    set_mode(cx, PermissionMode::Auto);
    for bad in [
        json!({"name": "x", "address": "y", "port": 0}),
        json!({"name": "x", "address": "y", "auth_type": "magic"}),
        json!({"name": "x", "address": "y", "group_id": "nope"}),
        json!({"name": "x", "address": "y", "tags": "a"}),
        json!({"name": " ", "address": "y"}),
    ] {
        let v = call_plain(cx, port, "vault_create_host", bad.clone());
        assert_eq!(v["result"]["isError"], true, "{bad}");
    }
    let hosts: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_list_hosts",
        json!({"query": "production"}),
    )))
    .unwrap();
    assert_eq!(
        (
            hosts.as_array().unwrap().len(),
            hosts[0]["name"].as_str(),
            hosts[0]["group"].as_str()
        ),
        (1, Some("db-1"), Some("Production"))
    );

    // an update changes only what it names and never touches the credentials
    let before = ops_core::rt::block_on(ops_ssh::hosts::list_hosts(&fx.ctx.db))
        .unwrap()
        .into_iter()
        .find(|h| h.id == host_id)
        .unwrap();
    let v = call_plain(
        cx,
        port,
        "vault_update_host",
        json!({"host_id": host_id, "remark": "managed by MCP", "tags": ["x"], "group_id": group_id}),
    );
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    let notes = call_plain(
        cx,
        port,
        "vault_set_host_notes",
        json!({"host_id": host_id, "notes": "second note"}),
    );
    assert_eq!(notes["result"]["isError"], false, "{}", text_of(&notes));
    let after = ops_core::rt::block_on(ops_ssh::hosts::list_hosts(&fx.ctx.db))
        .unwrap()
        .into_iter()
        .find(|h| h.id == host_id)
        .unwrap();
    assert_eq!(
        (
            after.remark.as_str(),
            after.group_id.as_deref(),
            after.tags.as_str()
        ),
        ("second note", Some(group_id.as_str()), r#"["x"]"#)
    );
    assert_eq!(
        (
            after.port,
            after.username.as_str(),
            after.auth_type.as_str(),
            after.ip.as_str()
        ),
        (
            before.port,
            before.username.as_str(),
            before.auth_type.as_str(),
            before.ip.as_str()
        )
    );
    assert!(
        after.private_key.is_some() && after.private_key == before.private_key,
        "the stored key is kept"
    );
    assert!(!text_of(&v).contains("PRIVATE KEY"));
    let v = call_plain(
        cx,
        port,
        "vault_update_host",
        json!({"host_id": host_id, "group_id": ""}),
    );
    assert_eq!(v["result"]["isError"], false);
    assert!(
        call_plain(
            cx,
            port,
            "vault_update_host",
            json!({"host_id": "nope", "name": "x"})
        )["result"]["isError"]
            == true
    );

    // deleting asks first, and the approval shows the host's name
    set_mode(cx, PermissionMode::Confirm);
    let reply = send(
        port,
        Some("test-token"),
        call("vault_delete_host", json!({"host_id": new_host})),
    );
    wait_until(cx, "delete approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        pending.summary.contains("db-1") && pending.summary.contains("deploy@10.0.0.5"),
        "{}",
        pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::Reject, cx)));
    assert!(text_of(&wait_reply(cx, &reply).1).starts_with("Rejected"));
    assert!(
        ops_core::rt::block_on(ops_ssh::hosts::list_hosts(&fx.ctx.db))
            .unwrap()
            .iter()
            .any(|h| h.id == new_host),
        "a rejected delete keeps the host"
    );
    assert_eq!(
        call_approved(cx, port, "vault_delete_host", json!({"host_id": new_host}))["result"]
            ["isError"],
        false
    );
    assert!(
        !ops_core::rt::block_on(ops_ssh::hosts::list_hosts(&fx.ctx.db))
            .unwrap()
            .iter()
            .any(|h| h.id == new_host)
    );
    wait_until(cx, "the sidebar drops the host", |cx| {
        cx.update(|cx| {
            opsbatch_app::stores::assets::shared(cx)
                .is_some_and(|a| a.read(cx).host(&new_host).is_none())
        })
    });
    // deleting a group keeps its hosts, now ungrouped
    assert_eq!(
        call_approved(
            cx,
            port,
            "vault_delete_group",
            json!({"group_id": group_id})
        )["result"]["isError"],
        false
    );
    let still = ops_core::rt::block_on(ops_ssh::hosts::list_hosts(&fx.ctx.db))
        .unwrap()
        .into_iter()
        .find(|h| h.id == host_id)
        .unwrap();
    assert_eq!(still.group_id, None);

    // scripts: the library keeps the text, records and approvals never show it
    set_mode(cx, PermissionMode::Auto);
    let made: Value = serde_json::from_str(&text_of(&call_plain(cx, port, "vault_create_script", json!({"name": "Restart web", "content": "systemctl restart nginx\n", "language": "shell", "risk": "medium", "tags": ["ops"], "description": "restarts nginx"})))).unwrap();
    let sid = made["script_id"].as_str().unwrap().to_string();
    assert_eq!(
        (
            made["risk"].as_str(),
            made["language"].as_str(),
            made["builtin"].as_bool()
        ),
        (Some("medium"), Some("shell"), Some(false))
    );
    let got: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_get_script",
        json!({"script_id": sid}),
    )))
    .unwrap();
    assert_eq!(got["content"], "systemctl restart nginx\n");
    assert!(
        !text_of(&call_plain(
            cx,
            port,
            "vault_list_scripts",
            json!({"query": "restart"})
        ))
        .contains("systemctl"),
        "the list has no script text"
    );
    let v = call_plain(
        cx,
        port,
        "vault_update_script",
        json!({"script_id": sid, "content": "systemctl reload nginx\n", "risk": "low"}),
    );
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    let got: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_get_script",
        json!({"script_id": sid}),
    )))
    .unwrap();
    assert_eq!(
        (
            got["content"].as_str(),
            got["risk"].as_str(),
            got["name"].as_str()
        ),
        (
            Some("systemctl reload nginx\n"),
            Some("low"),
            Some("Restart web")
        )
    );
    assert!(
        call_plain(
            cx,
            port,
            "vault_update_script",
            json!({"script_id": sid, "risk": "extreme"})
        )["result"]["isError"]
            == true
    );
    assert_eq!(
        call_plain(cx, port, "vault_delete_script", json!({"script_id": sid}))["result"]["isError"],
        false
    );
    assert!(
        call_plain(cx, port, "vault_get_script", json!({"script_id": sid}))["result"]["isError"]
            == true
    );
    let all: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_list_scripts",
        json!({}),
    )))
    .unwrap();
    if let Some(builtin) = all
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["builtin"] == true)
    {
        let bid = builtin["script_id"].as_str().unwrap();
        assert!(text_of(&call_plain(
            cx,
            port,
            "vault_update_script",
            json!({"script_id": bid, "name": "x"})
        ))
        .contains("Built-in"));
        assert!(text_of(&call_plain(
            cx,
            port,
            "vault_delete_script",
            json!({"script_id": bid})
        ))
        .contains("Built-in"));
    }
    cx.update(|cx| {
        let a = activity.read(cx);
        assert!(a.pending().is_empty());
        assert!(
            a.records()
                .iter()
                .any(|r| r.tool == "vault_create_script" && r.summary.contains("systemctl")),
            "script creation approval summary should preview script content"
        );
        assert!(
            a.records()
                .iter()
                .all(|r| !r.summary.contains("second note")),
            "notes remain hidden in summary"
        );
    });
    let _ = std::fs::remove_dir_all(&work);
}

#[gpui_kit::test]
#[cfg_attr(windows, ignore = "types POSIX shell syntax into the local shell")]
fn answering_an_approval_does_not_move_the_records(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Confirm);
    let activity = act(cx);
    let reply = send(
        port,
        Some("test-token"),
        call(
            "terminal_execute",
            json!({"command": "echo layout-probe; sleep 1; echo layout-done"}),
        ),
    );
    wait_until(cx, "approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let layout = |cx: &mut TestAppContext| {
        in_activity_window(cx, |w, _| {
            let b = |id: &str| w.try_find(id.to_string()).map(|e| e.bounds());
            (
                b("mcp-target"),
                b("mcp-records"),
                b("mcp-record-0"),
                b("mcp-approvals"),
            )
        })
        .unwrap()
    };
    let before = layout(cx);
    assert!(before.3.is_some(), "the card is showing");
    // the card floats over the records: it is not part of the layout that moves them
    let (header, records, row, card) = (
        before.0.unwrap(),
        before.1.unwrap(),
        before.2.unwrap(),
        before.3.unwrap(),
    );
    assert!(
        card.origin.y >= records.origin.y
            && card.origin.y + card.size.height
                <= records.origin.y + records.size.height + gpui_kit::px(60.),
        "the card sits over the lower part of the records: card {card:?} records {records:?}"
    );

    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Approve, cx)));
    let mut frames = vec![layout(cx)];
    wait_until(cx, "approved command replied", |cx| {
        cx.executor().advance_clock(Duration::from_millis(10));
        frames.push(layout(cx));
        reply.lock().unwrap().is_some()
    });
    let v = reply.lock().unwrap().clone().unwrap().1;
    assert_eq!(v["result"]["isError"], false);
    wait_until(cx, "approval card cleared", |cx| {
        cx.executor().advance_clock(Duration::from_millis(10));
        let f = layout(cx);
        let cleared = f.3.is_none();
        frames.push(f);
        cleared
    });
    // the card is gone, and through approve -> running -> done nothing else moved or changed size
    let last = frames.last().unwrap();
    assert!(last.3.is_none(), "the card disappeared once answered");
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.0, Some(header), "frame {i}: the header stays put");
        assert_eq!(f.1, Some(records), "frame {i}: the records area stays put");
        assert_eq!(
            f.2,
            Some(row),
            "frame {i}: the record row keeps its position and height"
        );
    }
}

#[gpui_kit::test]
fn bad_vault_calls_are_refused_before_anyone_is_asked(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Confirm);
    let activity = act(cx);
    for (tool, args, needle) in [
        (
            "vault_create_host",
            json!({"name": "x", "address": "y", "port": 0}),
            "`port`",
        ),
        (
            "vault_create_host",
            json!({"name": "x", "address": "y", "auth_type": "magic"}),
            "`auth_type`",
        ),
        (
            "vault_create_host",
            json!({"name": "x", "address": "y", "group_id": "nope"}),
            "Unknown group_id",
        ),
        (
            "vault_create_host",
            json!({"name": "x", "address": "y", "tags": "a"}),
            "`tags`",
        ),
        (
            "vault_create_host",
            json!({"name": " ", "address": "y"}),
            "required",
        ),
        (
            "vault_update_host",
            json!({"host_id": "nope", "name": "x"}),
            "Unknown host_id",
        ),
        (
            "vault_set_host_notes",
            json!({"host_id": "nope", "notes": "x"}),
            "Unknown host_id",
        ),
        (
            "vault_delete_host",
            json!({"host_id": "nope"}),
            "Unknown host_id",
        ),
        ("vault_create_group", json!({"name": ""}), "required"),
        (
            "vault_update_group",
            json!({"group_id": "nope", "name": "x"}),
            "Unknown group_id",
        ),
        (
            "vault_delete_group",
            json!({"group_id": "nope"}),
            "Unknown group_id",
        ),
        (
            "vault_create_script",
            json!({"name": "s"}),
            "`content` is required",
        ),
        (
            "vault_create_script",
            json!({"name": "s", "content": "x", "risk": "extreme"}),
            "`risk`",
        ),
        (
            "vault_update_script",
            json!({"script_id": "nope", "name": "x"}),
            "Unknown script_id",
        ),
        (
            "vault_delete_script",
            json!({"script_id": "nope"}),
            "Unknown script_id",
        ),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert!(
            v["result"]["isError"] == true && text_of(&v).contains(needle),
            "{tool}: {}",
            text_of(&v)
        );
        assert!(
            cx.update(|cx| activity.read(cx).pending().is_empty()),
            "{tool} must not ask first"
        );
    }
    // a valid call still asks, and a refused one changed nothing
    let reply = send(
        port,
        Some("test-token"),
        call("vault_create_group", json!({"name": "Valid"})),
    );
    wait_until(cx, "approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let id = cx.update(|cx| activity.read(cx).pending()[0].id.clone());
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&id, Decision::Reject, cx)));
    assert!(text_of(&wait_reply(cx, &reply).1).starts_with("Rejected"));
    let groups: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "vault_list_groups",
        json!({}),
    )))
    .unwrap();
    assert!(
        groups.as_array().unwrap().is_empty(),
        "nothing was created: {groups}"
    );
}

#[gpui_kit::test]
fn library_scripts_run_on_hosts_and_the_run_can_be_followed_and_stopped(cx: &mut TestAppContext) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (ssh_port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let (_fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            ops_ssh::hosts::NewHost {
                name: "run-srv".into(),
                ip: "127.0.0.1".into(),
                port: Some(ssh_port),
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
        .id;
    });
    let activity = act(cx);
    let store = cx.update(prefs_store::shared);
    let set_mode = |cx: &mut TestAppContext, mode: PermissionMode| {
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                s.update(cx, |p| p.global_permission_mode = mode)
            })
        })
    };
    let json_of = |v: &Value| -> Value {
        serde_json::from_str(&text_of(v)).unwrap_or_else(|_| panic!("not json: {}", text_of(v)))
    };

    set_mode(cx, PermissionMode::Auto);
    let mk = |cx: &mut TestAppContext, args: Value| {
        json_of(&call_plain(cx, port, "vault_create_script", args))["script_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let ok_script = mk(
        cx,
        json!({"name": "Say hello", "content": "echo run-ok-42\nuname -s", "risk": "low"}),
    );
    let slow_script = mk(
        cx,
        json!({"name": "Sleepy", "content": "sleep 4; echo woke-up"}),
    );
    let py_script = mk(
        cx,
        json!({"name": "Python one", "content": "print(1)", "language": "python"}),
    );
    let bad_script = mk(cx, json!({"name": "Dangerous", "content": "rm -rf /"}));

    // calls that cannot run are answered before anyone is asked (Confirm mode, no pending approval ever shows up)
    set_mode(cx, PermissionMode::Confirm);
    let many: Vec<String> = (0..21).map(|i| format!("h{i}")).collect();
    for (args, needle) in [
        (
            json!({"script_id": ok_script, "host_ids": []}),
            "at least one",
        ),
        (
            json!({"script_id": ok_script, "host_ids": ["nope"]}),
            "Unknown host_id",
        ),
        (
            json!({"script_id": ok_script, "host_ids": many}),
            "At most 20",
        ),
        (
            json!({"script_id": py_script, "host_ids": [host_id]}),
            "Only shell scripts",
        ),
        (
            json!({"script_id": "nope", "host_ids": [host_id]}),
            "Unknown script_id",
        ),
        (
            json!({"script_id": ok_script, "host_ids": [host_id], "timeout_seconds": 0}),
            "`timeout_seconds`",
        ),
        (
            json!({"script_id": ok_script, "host_ids": [host_id], "timeout_seconds": 601}),
            "`timeout_seconds`",
        ),
        (
            json!({"script_id": bad_script, "host_ids": [host_id]}),
            "Refused by OpsBatch",
        ),
    ] {
        let v = call_plain(cx, port, "vault_run_script", args.clone());
        assert!(
            v["result"]["isError"] == true && text_of(&v).contains(needle),
            "{args}: {}",
            text_of(&v)
        );
        assert!(
            cx.update(|cx| activity.read(cx).pending().is_empty()),
            "{args} must not ask first"
        );
    }

    // a valid run asks first; the card names the script, its risk and the host
    let reply = send(
        port,
        Some("test-token"),
        call(
            "vault_run_script",
            json!({"script_id": ok_script, "host_ids": [host_id]}),
        ),
    );
    wait_until(cx, "run approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        pending
            .summary
            .starts_with("Say hello [low] → run-srv (127.0.0.1)"),
        "{}",
        pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::Reject, cx)));
    assert!(text_of(&wait_reply(cx, &reply).1).starts_with("Rejected"));

    let v = call_approved(
        cx,
        port,
        "vault_run_script",
        json!({"script_id": ok_script, "host_ids": [host_id], "timeout_seconds": 20}),
    );
    assert_eq!(v["result"]["isError"], false, "{}", text_of(&v));
    let run = json_of(&v);
    assert_eq!(
        (
            run["status"].as_str(),
            run["success"].as_i64(),
            run["failed"].as_i64(),
            run["hosts_total"].as_i64()
        ),
        (Some("completed"), Some(1), Some(0), Some(1)),
        "{run}"
    );
    let host = &run["hosts"][0];
    assert_eq!(
        (host["name"].as_str(), host["status"].as_str()),
        (Some("run-srv"), Some("success"))
    );
    let out = host["output"].as_str().unwrap();
    assert!(
        out.contains("run-ok-42") && out.contains("Darwin") || out.contains("Linux"),
        "{out}"
    );
    // the same run can be read again
    let run_id = run["run_id"].as_str().unwrap().to_string();
    let again = json_of(&call_plain(
        cx,
        port,
        "vault_get_script_run",
        json!({"run_id": run_id}),
    ));
    assert_eq!(again["hosts"][0]["output"], run["hosts"][0]["output"]);
    assert!(
        call_plain(cx, port, "vault_get_script_run", json!({"run_id": "nope"}))["result"]
            ["isError"]
            == true
    );
    assert!(text_of(&call_plain(
        cx,
        port,
        "vault_stop_script_run",
        json!({"run_id": run_id})
    ))
    .contains("already finished"));

    // a long run keeps going after the call stopped waiting; it can be followed, and stopping it is accepted
    set_mode(cx, PermissionMode::Auto);
    let started = json_of(&call_plain(
        cx,
        port,
        "vault_run_script",
        json!({"script_id": slow_script, "host_ids": [host_id], "wait_seconds": 1}),
    ));
    assert_eq!(started["status"], "running", "{started}");
    let slow_id = started["run_id"].as_str().unwrap().to_string();
    let stopped = call_plain(
        cx,
        port,
        "vault_stop_script_run",
        json!({"run_id": slow_id}),
    );
    assert!(
        text_of(&stopped).contains("Stop requested"),
        "{}",
        text_of(&stopped)
    );
    // 取消信号会立即中断运行中的执行通道并跳过未启动主机，最终标记为已取消
    let mut last = Value::Null;
    wait_until(cx, "the slow run cancelled", |cx| {
        let v = call_plain(cx, port, "vault_get_script_run", json!({"run_id": slow_id}));
        last = serde_json::from_str(&text_of(&v)).unwrap_or(Value::Null);
        let _ = cx;
        last["status"] == "completed"
    });
    assert_eq!(last["hosts"][0]["status"], "failed", "{last}");
    assert_eq!(last["hosts"][0]["exit_code"], -1, "{last}");
    assert_eq!(last["hosts"][0]["output"], "[已取消]", "{last}");

    // observer mode refuses to run anything
    set_mode(cx, PermissionMode::Observer);
    let v = call_plain(
        cx,
        port,
        "vault_run_script",
        json!({"script_id": ok_script, "host_ids": [host_id]}),
    );
    assert!(
        text_of(&v).starts_with("Refused by OpsBatch"),
        "{}",
        text_of(&v)
    );
    cx.update(|cx| assert!(activity.read(cx).pending().is_empty()));
}

#[gpui_kit::test]
#[cfg_attr(windows, ignore = "types POSIX shell syntax into the local shell")]
fn output_without_a_final_newline_is_kept(cx: &mut TestAppContext) {
    let _s = serial();
    let (_fx, port) = running_bridge(cx, PermissionMode::Auto);
    let v = call_plain(
        cx,
        port,
        "terminal_execute",
        json!({"command": "printf 'first\\n'; printf noeol-tail"}),
    );
    assert_eq!(v["result"]["isError"], false);
    let answer = text_of(&v);
    assert!(
        answer.contains("first\nnoeol-tail"),
        "the answer keeps the last line: {answer:?}"
    );
    // the screen keeps it too, and the next prompt starts on its own line
    let screen = text_of(&call_plain(cx, port, "terminal_read", json!({"lines": 12})));
    assert!(screen.contains("noeol-tail"), "{screen:?}");
    assert!(
        !screen
            .lines()
            .any(|l| l.contains("noeol-tail") && l.contains("% ") && !l.contains("printf")),
        "the prompt does not share the line with the output: {screen:?}"
    );
    // a command that ends its output normally shows no extra blank line
    let v = call_plain(
        cx,
        port,
        "terminal_execute",
        json!({"command": "echo plain-line"}),
    );
    assert!(text_of(&v).contains("plain-line"));
    let screen = text_of(&call_plain(cx, port, "terminal_read", json!({"lines": 12})));
    let idx = screen
        .lines()
        .position(|l| l == "plain-line")
        .expect("the output line");
    assert!(
        screen
            .lines()
            .nth(idx + 1)
            .is_some_and(|l| !l.trim().is_empty()),
        "no blank line after the output: {screen:?}"
    );
}

// ---------------------------------------------------------------------------
// 多云管理 MCP 工具端到端集成测试
// ---------------------------------------------------------------------------

/// 构造测试用缓存云实例数据。
fn sample_cloud_instance(
    account: &ops_cloud::CloudAccount,
    region: &str,
    instance_id: &str,
    name: &str,
    public_ip: &str,
    private_ip: &str,
    status: &str,
) -> ops_cloud::CloudInstance {
    ops_cloud::CloudInstance {
        account_id: account.id.clone(),
        provider: account.provider,
        account_name: account.name.clone(),
        env: account.env.clone(),
        region: region.to_string(),
        instance_id: instance_id.to_string(),
        kind: ops_cloud::InstanceKind::Vm,
        name: name.to_string(),
        public_ip: public_ip.to_string(),
        private_ip: private_ip.to_string(),
        os: "Ubuntu 22.04".to_string(),
        status: status.to_string(),
        instance_type: "ecs.c6.large".to_string(),
        zone: format!("{region}-a"),
        charge_type: "PostPaid".to_string(),
        expire_at: String::new(),
        tags: std::collections::BTreeMap::from([("env".to_string(), account.env.clone())]),
        gone: false,
        synced_at: "2026-12-05 00:00:00".to_string(),
        linked_host_id: None,
    }
}

#[gpui_kit::test]
fn cloud_tools_list_accounts_and_instances_without_approval(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ali_id = String::new();
    let mut aws_id = String::new();
    let (_fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        let ali = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Aliyun,
                name: "ali-ro".into(),
                access_key_id: "AK_ALI_RO".into(),
                access_key_secret: Some("SUPER_SECRET_ALI_KEY".into()),
                regions: vec!["cn-hangzhou".into(), "cn-shanghai".into()],
                env: "prod".into(),
                read_only: true,
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let aws = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Aws,
                name: "aws-rw".into(),
                access_key_id: "AK_AWS_RW".into(),
                access_key_secret: Some("SUPER_SECRET_AWS_KEY".into()),
                regions: vec!["us-east-1".into()],
                env: "test".into(),
                read_only: false,
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        ali_id = ali.id.clone();
        aws_id = aws.id.clone();

        let i1 = sample_cloud_instance(
            &ali,
            "cn-hangzhou",
            "i-ali-1",
            "web-prod-1",
            "1.1.1.1",
            "10.0.0.1",
            "Running",
        );
        let i2 = sample_cloud_instance(
            &ali,
            "cn-shanghai",
            "i-ali-2",
            "db-prod-2",
            "",
            "10.0.0.2",
            "Stopped",
        );
        let i_gone = sample_cloud_instance(
            &ali,
            "cn-hangzhou",
            "i-ali-gone",
            "old-gone",
            "1.1.1.9",
            "10.0.0.9",
            "Stopped",
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &ali.id,
            &["cn-hangzhou".into(), "cn-shanghai".into()],
            &[i1.clone(), i2.clone(), i_gone],
        )
        .unwrap();
        // 二次同步仅保留 i1，使 cn-hangzhou 中的 i-ali-gone 标记为 gone=true
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &ali.id,
            &["cn-hangzhou".into()],
            &[i1],
        )
        .unwrap();

        let i_aws = sample_cloud_instance(
            &aws,
            "us-east-1",
            "i-aws-1",
            "api-test-1",
            "2.2.2.2",
            "10.1.0.1",
            "Running",
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &aws.id,
            &["us-east-1".into()],
            &[i_aws],
        )
        .unwrap();
    });

    // tools/list 应暴露 4 个云管理工具
    let list_reply = send(
        port,
        Some("test-token"),
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}),
    );
    let tools = wait_reply(cx, &list_reply).1["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    for expected in [
        "cloud_list_accounts",
        "cloud_list_instances",
        "cloud_instance_action",
        "cloud_create_snapshot",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "tools/list 缺少 {expected}"
        );
    }

    let activity = act(cx);

    // 1. 只读查询 cloud_list_accounts 在 Confirm 模式下无需审批，且绝不泄露密钥
    let acc_resp = call_plain(cx, port, "cloud_list_accounts", json!({}));
    assert_eq!(
        acc_resp["result"]["isError"],
        false,
        "{}",
        text_of(&acc_resp)
    );
    assert!(cx.update(|cx| activity.read(cx).pending().is_empty()));
    let acc_text = text_of(&acc_resp);
    assert!(
        !acc_text.contains("SUPER_SECRET_ALI_KEY") && !acc_text.contains("SUPER_SECRET_AWS_KEY"),
        "cloud_list_accounts 不应包含任何明文密钥: {acc_text}"
    );
    let accounts: Value = serde_json::from_str(&acc_text).unwrap();
    assert_eq!(accounts.as_array().unwrap().len(), 2);
    assert!(accounts
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == ali_id.as_str() && a["read_only"] == true && a["has_secret"] == true));
    assert!(accounts
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == aws_id.as_str() && a["read_only"] == false && a["has_secret"] == true));

    // 2. 只读查询 cloud_list_instances 支持默认及多维过滤，并跳过 gone 实例
    let all_resp = call_plain(cx, port, "cloud_list_instances", json!({}));
    assert_eq!(
        all_resp["result"]["isError"],
        false,
        "{}",
        text_of(&all_resp)
    );
    let all_inst: Value = serde_json::from_str(&text_of(&all_resp)).unwrap();
    assert_eq!(all_inst.as_array().unwrap().len(), 3);
    assert!(!text_of(&all_resp).contains("i-ali-gone"));

    let by_acc: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "cloud_list_instances",
        json!({"account_id": ali_id}),
    )))
    .unwrap();
    assert_eq!(by_acc.as_array().unwrap().len(), 2);

    let by_region: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "cloud_list_instances",
        json!({"region": "cn-shanghai"}),
    )))
    .unwrap();
    assert_eq!(by_region.as_array().unwrap().len(), 1);
    assert_eq!(by_region[0]["instance_id"], "i-ali-2");

    let by_status: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "cloud_list_instances",
        json!({"status": "stopped"}),
    )))
    .unwrap();
    assert_eq!(by_status.as_array().unwrap().len(), 1);
    assert_eq!(by_status[0]["instance_id"], "i-ali-2");

    let by_query: Value = serde_json::from_str(&text_of(&call_plain(
        cx,
        port,
        "cloud_list_instances",
        json!({"query": "2.2.2.2"}),
    )))
    .unwrap();
    assert_eq!(by_query.as_array().unwrap().len(), 1);
    assert_eq!(by_query[0]["instance_id"], "i-aws-1");

    // 参数类型错误时明确报错
    let bad_query = call_plain(cx, port, "cloud_list_instances", json!({"query": 123}));
    assert_eq!(bad_query["result"]["isError"], true);
    assert!(text_of(&bad_query).contains("must be a string"));

    cx.update(|cx| {
        let a = activity.read(cx);
        assert!(a.pending().is_empty());
        assert!(a
            .records()
            .iter()
            .any(|r| r.tool == "cloud_list_accounts" && r.status == Status::Done));
        assert!(a
            .records()
            .iter()
            .any(|r| r.tool == "cloud_list_instances" && r.status == Status::Done));
    });
}

#[gpui_kit::test]
fn cloud_write_tools_enforce_approval_read_only_block_and_audit(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ro_ali_id = String::new();
    let mut rw_aws_id = String::new();
    let mut rw_linode_id = String::new();
    let (fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        ro_ali_id = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Aliyun,
                name: "ali-ro".into(),
                access_key_id: "AK_RO_ALI".into(),
                access_key_secret: Some("RO_ALI_SECRET_999".into()),
                regions: vec!["cn-hangzhou".into()],
                env: "prod".into(),
                read_only: true,
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap()
        .id;
        rw_aws_id = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Aws,
                name: "aws-rw".into(),
                access_key_id: "AK_RW_AWS".into(),
                access_key_secret: Some("RW_AWS_SECRET_999".into()),
                regions: vec!["us-east-1".into()],
                env: "dev".into(),
                read_only: false,
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap()
        .id;
        rw_linode_id = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Linode,
                name: "linode-rw".into(),
                access_key_id: String::new(),
                access_key_secret: Some("RW_LINODE_SECRET_999".into()),
                regions: vec!["us-east".into()],
                env: "dev".into(),
                read_only: false,
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap()
        .id;
    });

    let activity = act(cx);
    let store = cx.update(prefs_store::shared);
    let set_mode = |cx: &mut TestAppContext, mode: PermissionMode| {
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                s.update(cx, |p| p.global_permission_mode = mode)
            })
        })
    };

    // 1. 非法参数在 Confirm 模式下先于审批直接拒绝（绝不弹窗打扰用户）
    for (tool, args, needle) in [
        (
            "cloud_instance_action",
            json!({"account_id": "nope", "region": "cn-hangzhou", "instance_ids": ["i-1"], "action": "start"}),
            "Unknown account_id",
        ),
        (
            "cloud_instance_action",
            json!({"account_id": ro_ali_id, "region": "bad/region", "instance_ids": ["i-1"], "action": "start"}),
            "无效的区域",
        ),
        (
            "cloud_instance_action",
            json!({"account_id": ro_ali_id, "region": "cn-hangzhou", "instance_ids": [], "action": "start"}),
            "at least one",
        ),
        (
            "cloud_instance_action",
            json!({"account_id": ro_ali_id, "region": "cn-hangzhou", "instance_ids": ["i-1"], "action": "terminate"}),
            "`action` must be",
        ),
        (
            "cloud_instance_action",
            json!({"account_id": ro_ali_id, "region": "cn-hangzhou", "instance_ids": ["i-1"], "action": "start", "kind": "unknown"}),
            "`kind` must be",
        ),
        (
            "cloud_create_snapshot",
            json!({"account_id": ro_ali_id, "region": "cn-hangzhou", "disk_id": ""}),
            "`disk_id` is required",
        ),
        (
            "cloud_create_snapshot",
            json!({"account_id": ro_ali_id, "region": "cn-hangzhou", "disk_id": "d-1", "name": 42}),
            "`name` must be a string",
        ),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert!(
            v["result"]["isError"] == true && text_of(&v).contains(needle),
            "{tool}: {}",
            text_of(&v)
        );
        assert!(cx.update(|cx| activity.read(cx).pending().is_empty()));
    }

    // 2. Confirm 模式下拒绝审批：直接返回 Rejected，且不写任何 cloud_operations 审计
    let reply = send(
        port,
        Some("test-token"),
        call(
            "cloud_instance_action",
            json!({
                "account_id": ro_ali_id,
                "region": "cn-hangzhou",
                "instance_ids": ["i-ro-1"],
                "action": "stop"
            }),
        ),
    );
    wait_until(cx, "cloud action approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        pending.summary.contains("ali-ro")
            && pending.summary.contains("cn-hangzhou")
            && pending.summary.contains("i-ro-1")
            && pending.summary.contains("stop")
            && !pending.summary.contains("RO_ALI_SECRET_999"),
        "{}",
        pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::Reject, cx)));
    let rejected = wait_reply(cx, &reply).1;
    assert_eq!(rejected["result"]["isError"], true);
    assert!(text_of(&rejected).starts_with("Rejected"));
    assert!(
        ops_cloud::service::list_operations(&fx.ctx.db, None, 20)
            .unwrap()
            .is_empty(),
        "审批拒绝后不应写入 cloud_operations 审计"
    );

    // 3. 只读账号在审批通过后进入 ops_cloud::service，触发 read_only 强制拦截并写 source="ai", status="blocked" 审计
    let blocked_action = call_approved(
        cx,
        port,
        "cloud_instance_action",
        json!({
            "account_id": ro_ali_id,
            "region": "cn-hangzhou",
            "instance_ids": ["i-ro-1"],
            "action": "stop"
        }),
    );
    assert_eq!(blocked_action["result"]["isError"], true);
    let blocked_text = text_of(&blocked_action);
    assert!(
        blocked_text.starts_with("Refused")
            && blocked_text.contains("只读")
            && !blocked_text.contains("RO_ALI_SECRET_999"),
        "{blocked_text}"
    );
    let ro_ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&ro_ali_id), 10).unwrap();
    assert_eq!(ro_ops.len(), 1);
    assert_eq!(
        (
            ro_ops[0].source.as_str(),
            ro_ops[0].status.as_str(),
            ro_ops[0].action.as_str(),
            ro_ops[0].resource_id.as_str(),
            ro_ops[0].region.as_str(),
        ),
        ("ai", "blocked", "stop", "i-ro-1", "cn-hangzhou")
    );

    let blocked_snap = call_approved(
        cx,
        port,
        "cloud_create_snapshot",
        json!({
            "account_id": ro_ali_id,
            "region": "cn-hangzhou",
            "disk_id": "d-ro-1",
            "name": "ro-snap"
        }),
    );
    assert_eq!(blocked_snap["result"]["isError"], true);
    assert!(text_of(&blocked_snap).starts_with("Refused"));
    let ro_ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&ro_ali_id), 10).unwrap();
    assert_eq!(ro_ops.len(), 2);
    assert_eq!(
        (
            ro_ops[0].source.as_str(),
            ro_ops[0].status.as_str(),
            ro_ops[0].action.as_str(),
            ro_ops[0].resource_id.as_str(),
        ),
        ("ai", "blocked", "create_snapshot", "d-ro-1")
    );

    // 4. 非只读账号通过审批通道正常调度进入服务层与驱动，并记录 source="ai" 审计；AlwaysAllow 记住授权规则
    let reply = send(
        port,
        Some("test-token"),
        call(
            "cloud_instance_action",
            json!({
                "account_id": rw_aws_id,
                "region": "us-east-1",
                "instance_ids": ["i-aws-1"],
                "action": "reboot",
                "kind": "swas"
            }),
        ),
    );
    wait_until(cx, "aws cloud action approval requested", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        pending.summary.contains("aws-rw") && pending.summary.contains("i-aws-1"),
        "{}",
        pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::AlwaysAllow, cx)));
    let dispatched = wait_reply(cx, &reply).1;
    // 驱动层本地校验立即拒绝 AWS + swas（不发起公网请求），且已越过 read_only 检查并写 source="ai" 审计
    assert_eq!(dispatched["result"]["isError"], true);
    assert!(
        text_of(&dispatched).contains("AWS") && !text_of(&dispatched).contains("RW_AWS_SECRET_999"),
        "{}",
        text_of(&dispatched)
    );
    let grants = store.read_with(cx, |s, _| s.prefs().permission_grants.clone());
    assert!(grants.iter().any(|g| {
        g.capability_id == "cloud.instance.action"
            && g.args_pattern.get("account_id").map(String::as_str) == Some(rw_aws_id.as_str())
            && g.args_pattern.get("action").map(String::as_str) == Some("reboot")
    }));
    let aws_ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&rw_aws_id), 10).unwrap();
    assert_eq!(aws_ops.len(), 1);
    assert_eq!(
        (
            aws_ops[0].source.as_str(),
            aws_ops[0].status.as_str(),
            aws_ops[0].action.as_str(),
            aws_ops[0].resource_id.as_str(),
        ),
        ("ai", "failed", "reboot", "i-aws-1")
    );

    // 已有同账号同动作 cloud.instance.action 授权后，再次调用相同 action 不再触发审批弹窗
    let second_aws = call_plain(
        cx,
        port,
        "cloud_instance_action",
        json!({
            "account_id": rw_aws_id,
            "region": "us-east-1",
            "instance_ids": ["i-aws-2"],
            "action": "reboot",
            "kind": "swas"
        }),
    );
    assert_eq!(second_aws["result"]["isError"], true);
    assert!(cx.update(|cx| activity.read(cx).pending().is_empty()));
    let aws_ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&rw_aws_id), 10).unwrap();
    assert_eq!(aws_ops.len(), 2);
    assert_eq!(aws_ops[0].action, "reboot");
    assert_eq!(aws_ops[0].source, "ai");

    // 同账号但不同 action（如 start/stop）不应沿用 reboot 的 AlwaysAllow，仍须重新审批
    let start_aws = call_approved(
        cx,
        port,
        "cloud_instance_action",
        json!({
            "account_id": rw_aws_id,
            "region": "us-east-1",
            "instance_ids": ["i-aws-2"],
            "action": "start",
            "kind": "swas"
        }),
    );
    assert_eq!(start_aws["result"]["isError"], true);
    let aws_ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&rw_aws_id), 10).unwrap();
    assert_eq!(aws_ops.len(), 3);
    assert_eq!(aws_ops[0].action, "start");

    // cloud_create_snapshot 通过审批通道调度进入 Linode 驱动（不支持快照，本地立即返回 Unsupported 且记录 source="ai" 审计）
    let snap_dispatched = call_approved(
        cx,
        port,
        "cloud_create_snapshot",
        json!({
            "account_id": rw_linode_id,
            "region": "us-east",
            "disk_id": "vol-linode-1",
            "name": "mcp-snap-1"
        }),
    );
    assert_eq!(snap_dispatched["result"]["isError"], true);
    assert!(
        !text_of(&snap_dispatched).contains("只读")
            && !text_of(&snap_dispatched).contains("RW_LINODE_SECRET_999"),
        "{}",
        text_of(&snap_dispatched)
    );
    let linode_ops =
        ops_cloud::service::list_operations(&fx.ctx.db, Some(&rw_linode_id), 10).unwrap();
    assert_eq!(linode_ops.len(), 1);
    assert_eq!(
        (
            linode_ops[0].source.as_str(),
            linode_ops[0].status.as_str(),
            linode_ops[0].action.as_str(),
            linode_ops[0].resource_id.as_str(),
            linode_ops[0].params["name"].as_str(),
        ),
        (
            "ai",
            "failed",
            "create_snapshot",
            "vol-linode-1",
            Some("mcp-snap-1"),
        )
    );

    // 5. 观察者模式拒绝云写操作（不进入服务层），但允许只读查询
    set_mode(cx, PermissionMode::Observer);
    let before_count = ops_cloud::service::list_operations(&fx.ctx.db, None, 50)
        .unwrap()
        .len();
    for (tool, args) in [
        (
            "cloud_instance_action",
            json!({
                "account_id": rw_aws_id,
                "region": "us-east-1",
                "instance_ids": ["i-aws-3"],
                "action": "start"
            }),
        ),
        (
            "cloud_create_snapshot",
            json!({
                "account_id": rw_linode_id,
                "region": "us-east",
                "disk_id": "vol-linode-2",
                "name": "obs-snap"
            }),
        ),
    ] {
        let v = call_plain(cx, port, tool, args);
        assert!(
            v["result"]["isError"] == true && text_of(&v).starts_with("Refused by OpsBatch"),
            "{tool}: {}",
            text_of(&v)
        );
    }
    assert_eq!(
        ops_cloud::service::list_operations(&fx.ctx.db, None, 50)
            .unwrap()
            .len(),
        before_count
    );
    assert_eq!(
        call_plain(cx, port, "cloud_list_accounts", json!({}))["result"]["isError"],
        false
    );
}

#[gpui_kit::test]
fn sftp_read_guards_sensitive_paths_and_portforward_update_shows_new_address(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (ssh_port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let (_fx, port) = running_bridge_seeded(cx, PermissionMode::Confirm, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            ops_ssh::hosts::NewHost {
                name: "sec-srv".into(),
                ip: "127.0.0.1".into(),
                port: Some(ssh_port),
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
        .id;
    });
    let wsp = cx.update(|cx| workspace(cx));
    let hid = host_id.clone();
    cx.update(|cx| wsp.update(cx, |w, cx| w.open_host(&hid, "sec-srv", "127.0.0.1", cx)));
    wait_until(cx, "ssh tab connected", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .tabs()
                .iter()
                .any(|t| t.host_id.is_some() && t.state == ConnState::Connected)
        })
    });
    cx.run_until_parked();
    let activity = act(cx);
    let store = cx.update(prefs_store::shared);
    let set_mode = |cx: &mut TestAppContext, mode: PermissionMode| {
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                s.update(cx, |p| p.global_permission_mode = mode)
            })
        })
    };

    let work = std::env::temp_dir().join(format!(
        "opsbatch-mcp-sec-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let ssh_dir = work.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let priv_key = ssh_dir.join("id_rsa");
    std::fs::write(&priv_key, "PRIVATE-KEY-MATERIAL").unwrap();
    let plain_file = work.join("hello.txt");
    std::fs::write(&plain_file, "hello").unwrap();

    // 普通非敏感文本保持免审批只读
    let ok = call_plain(
        cx,
        port,
        "sftp_read",
        json!({"path": plain_file.display().to_string()}),
    );
    assert_eq!(ok["result"]["isError"], false, "{}", text_of(&ok));
    assert_eq!(text_of(&ok), "hello");

    // 敏感凭据路径在 Confirm 模式下必须触发审批，拒绝后不得泄露内容
    let reply = send(
        port,
        Some("test-token"),
        call("sftp_read", json!({"path": priv_key.display().to_string()})),
    );
    wait_until(cx, "sensitive sftp_read approval", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        pending.summary.contains("[sensitive]") && pending.summary.contains("id_rsa"),
        "{}",
        pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&pending.id, Decision::Reject, cx)));
    assert!(text_of(&wait_reply(cx, &reply).1).starts_with("Rejected"));

    // Observer 模式下硬拒绝敏感文件读取
    set_mode(cx, PermissionMode::Observer);
    let refused = call_plain(
        cx,
        port,
        "sftp_read",
        json!({"path": priv_key.display().to_string()}),
    );
    assert!(
        text_of(&refused).starts_with("Refused by OpsBatch"),
        "{}",
        text_of(&refused)
    );

    // portforward_update 审批摘要必须展示 `旧配置 → 新配置`（含新地址）
    set_mode(cx, PermissionMode::Auto);
    let (p1, p2) = (free_port(), free_port());
    let started = call_plain(
        cx,
        port,
        "portforward_start",
        json!({"type": "local", "local_address": format!("127.0.0.1:{p1}"), "remote_address": "127.0.0.1:9"}),
    );
    let fid = serde_json::from_str::<Value>(&text_of(&started)).unwrap()["forward_id"]
        .as_str()
        .unwrap()
        .to_string();
    set_mode(cx, PermissionMode::Confirm);
    let upd_reply = send(
        port,
        Some("test-token"),
        call(
            "portforward_update",
            json!({"forward_id": fid, "local_address": format!("127.0.0.1:{p2}"), "remote_address": "127.0.0.1:22"}),
        ),
    );
    wait_until(cx, "portforward_update approval", |cx| {
        cx.update(|cx| activity.read(cx).pending().len() == 1)
    });
    let upd_pending = cx.update(|cx| activity.read(cx).pending()[0].clone());
    assert!(
        upd_pending.summary.contains(&format!("127.0.0.1:{p1}"))
            && upd_pending.summary.contains("→")
            && upd_pending.summary.contains(&format!("127.0.0.1:{p2}"))
            && upd_pending.summary.contains("127.0.0.1:22"),
        "{}",
        upd_pending.summary
    );
    cx.update(|cx| activity.update(cx, |a, cx| a.decide(&upd_pending.id, Decision::Reject, cx)));
    assert!(text_of(&wait_reply(cx, &upd_reply).1).starts_with("Rejected"));

    let _ = std::fs::remove_dir_all(&work);
}
