//! Library window: commands, docker, scripts, quick actions (real DB; execution against a private sshd).

mod common;
#[path = "../../crates/ops-ssh/tests/support/mod.rs"]
mod ssh_support;

use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, TestAppContext};
use ops_ssh::hosts::NewHost;
use opsbatch_app::library::store::library_store;
use opsbatch_app::library::window::{LibraryTab, LibraryWindow};

use common::{serial, wait_until};

fn seed_library(core: &ops_core::Core) {
    let c = core.db.pool.get().unwrap();
    for (id, name, cmd, tags, cat, builtin) in [
        ("c1", "Disk usage", "df -h", "[]", "disk", 1),
        ("c2", "Memory", "free -m", "[\"ram\"]", "memory", 1),
        (
            "c3",
            "Docker ps",
            "docker ps",
            "[\"docker\"]",
            "container",
            0,
        ),
    ] {
        c.execute("INSERT INTO commands (id,name,command,tags,category,is_builtin,description,risk,platform,parameters,url) VALUES (?1,?2,?3,?4,?5,?6,'','low','linux','[]','')", rusqlite::params![id, name, cmd, tags, cat, builtin]).unwrap();
    }
    c.execute("INSERT INTO scripts (id,name,language,category,content,is_builtin,tags,risk,description,parameters,url,platform) VALUES ('s1','Backup','shell','ops','echo backup',0,'[]','low','nightly','[]','','linux')", []).unwrap();
    c.execute("INSERT INTO scripts (id,name,language,category,content,is_builtin,tags,risk,description,parameters,url,platform) VALUES ('s2','Builtin','python','ops','print(1)',1,'[]','low','','[]','','linux')", []).unwrap();
}

fn open_window(
    cx: &mut TestAppContext,
) -> (
    gpui_kit::WindowHandle<gpui_kit::base::Root>,
    gpui_kit::Entity<LibraryWindow>,
) {
    cx.update(|cx| {
        let (w, v) = gpui_kit::open_window(
            gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds {
                    origin: Default::default(),
                    size: gpui_kit::size(gpui_kit::px(1100.), gpui_kit::px(720.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| LibraryWindow::new(LibraryTab::Commands, window, cx)),
        )
        .unwrap();
        (w.downcast::<gpui_kit::base::Root>().unwrap(), v)
    })
}

#[gpui_kit::test]
fn commands_docker_and_scripts_pages_browse_filter_add_edit_and_delete(cx: &mut TestAppContext) {
    let _s = serial();
    let _fx = common::setup(cx, seed_library);
    let (handle, win) = open_window(cx);
    let store = cx.update(|cx| library_store(cx));
    wait_until(cx, "library loaded", |cx| {
        cx.update(|cx| store.read(cx).commands.len() == 3 && store.read(cx).scripts.len() == 2)
    });

    // ---- commands page: docker commands are not listed here ----
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find(("clib-row", 0usize)).is_some()
                && w.try_find(("clib-row", 1usize)).is_some()
        );
        assert!(
            w.try_find(("clib-row", 2usize)).is_none(),
            "docker command hidden in the command library"
        );
        // built-in rows have no delete button
        assert!(w.try_find(("clib-delete", 0usize)).is_none());
        // category rail: all + 2 categories; pick one
        assert!(w.try_find(("clib-cat", 2usize)).is_some());
        w.click(("clib-cat", 1usize), cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("clib-row", 0usize)).is_some());
        assert!(
            w.try_find(("clib-row", 1usize)).is_none(),
            "filtered to one category"
        );
        w.click(("clib-cat", 0usize), cx);
    })
    .unwrap();

    // Add a custom command through the dialog (validation first).
    let page = cx.update(|cx| win.read(cx).commands().clone());
    let dlg = cx
        .update_window(handle.into(), |_, w, cx| {
            page.update(cx, |p, cx| p.open_add(w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| d.submit(w, cx));
    })
    .unwrap();
    cx.update(|cx| assert_eq!(dlg.read(cx).errors(), ["name", "category", "command"]));
    cx.update_window(handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| {
            d.name.update(cx, |s, cx| s.set_value("Uptime", w, cx));
            d.command.update(cx, |s, cx| s.set_value("uptime", w, cx));
            d.set_category("system", w, cx);
            d.submit(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "command added", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .commands
                .iter()
                .any(|c| c.name == "Uptime" && !c.is_builtin)
        })
    });

    // Search narrows the list; delete removes the custom command.
    cx.update_window(handle.into(), |_, w, cx| {
        page.update(cx, |p, cx| p.set_search("uptime", w, cx));
        w.render_frame(cx);
        assert!(
            w.try_find(("clib-row", 0usize)).is_some()
                && w.try_find(("clib-row", 1usize)).is_none()
        );
        w.click(("clib-delete", 0usize), cx);
    })
    .unwrap();
    wait_until(cx, "command deleted", |cx| {
        cx.update(|cx| !store.read(cx).commands.iter().any(|c| c.name == "Uptime"))
    });

    // "Add to quick actions".
    cx.update_window(handle.into(), |_, w, cx| {
        page.update(cx, |p, cx| p.set_search("", w, cx));
        w.render_frame(cx);
        w.click(("clib-quick", 0usize), cx);
    })
    .unwrap();
    wait_until(cx, "quick action created", |cx| {
        cx.update(|cx| store.read(cx).actions.len() == 1)
    });

    // ---- docker tab shows only the docker command ----
    cx.update(|cx| win.update(cx, |w, cx| w.set_tab(LibraryTab::Docker, cx)));
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find(("clib-row", 0usize)).is_some()
                && w.try_find(("clib-row", 1usize)).is_none()
        );
    })
    .unwrap();

    // ---- scripts ----
    cx.update(|cx| win.update(cx, |w, cx| w.set_tab(LibraryTab::Scripts, cx)));
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("sl-row", 1usize)).is_some());
        // Only the custom script can be edited / deleted.
        let rows = [
            w.try_find(("sl-edit", 0usize)).is_some(),
            w.try_find(("sl-edit", 1usize)).is_some(),
        ];
        assert_eq!(rows.iter().filter(|x| **x).count(), 1);
    })
    .unwrap();
    let scripts = cx.update(|cx| win.read(cx).scripts().clone());
    let custom = cx.update(|cx| {
        store
            .read(cx)
            .scripts
            .iter()
            .find(|s| s.id == "s1")
            .cloned()
            .unwrap()
    });
    let view = cx
        .update_window(handle.into(), |_, w, cx| {
            scripts.update(cx, |p, cx| p.open_view(custom.clone(), w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("script-view").is_some());
        let _ = &view;
        w.click("script-view-close", cx);
    })
    .unwrap();

    let edit = cx
        .update_window(handle.into(), |_, w, cx| {
            scripts.update(cx, |p, cx| p.open_edit(custom.clone(), w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        edit.update(cx, |d, cx| {
            d.name.update(cx, |s, cx| s.set_value("Backup v2", w, cx));
            d.code
                .update(cx, |c, cx| c.set_text("echo backup v2", w, cx));
            d.save(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "script saved", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .scripts
                .iter()
                .any(|s| s.name == "Backup v2" && s.content == "echo backup v2")
        })
    });
    // Two versions of the old content were recorded (on opening the editor and on saving).
    // (the store shows the save before the version rows are written)
    let db = cx.update(|cx| opsbatch_app::services::ctx(cx)).db.clone();
    let list = || {
        ops_core::rt::block_on(ops_library::library::list_script_versions(&db, "s1".into()))
            .unwrap()
    };
    wait_until(cx, "script versions recorded", |_| !list().is_empty());
    let versions = list();
    assert!(
        !versions.is_empty() && versions.iter().all(|v| v.content == "echo backup"),
        "{versions:?}"
    );

    // Add a script.
    let add = cx
        .update_window(handle.into(), |_, w, cx| {
            scripts.update(cx, |p, cx| p.open_add(w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        add.update(cx, |d, cx| d.submit(w, cx))
    })
    .unwrap();
    cx.update(|cx| assert_eq!(add.read(cx).errors(), ["name", "category", "content"]));
    cx.update_window(handle.into(), |_, w, cx| {
        add.update(cx, |d, cx| {
            d.name.update(cx, |s, cx| s.set_value("Cleanup", w, cx));
            d.code
                .update(cx, |c, cx| c.set_text("rm -rf /tmp/x", w, cx));
            d.set_category("ops", w, cx);
            d.submit(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "script added", |cx| {
        cx.update(|cx| store.read(cx).scripts.iter().any(|s| s.name == "Cleanup"))
    });
}

#[gpui_kit::test]
fn quick_actions_run_on_selected_hosts_with_parameters_and_record_the_result(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let _fx = common::setup(cx, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            NewHost {
                name: "qa".into(),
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
        .id;
        let c = core.db.pool.get().unwrap();
        c.execute("INSERT INTO quick_actions (id,name,command,category,parameters,sort_order,starred,description,tags,language,last_run_at,last_status) VALUES ('a1','plain','echo plain-$((1+1))','sys','[]',0,0,'','[]','shell','','')", []).unwrap();
        c.execute("INSERT INTO quick_actions (id,name,command,category,parameters,sort_order,starred,description,tags,language,last_run_at,last_status) VALUES ('a2','with param','echo hello-{{who:world}}','sys','[]',1,0,'','[]','shell','','')", []).unwrap();
    });
    let (handle, win) = open_window(cx);
    let store = cx.update(|cx| library_store(cx));
    cx.update(|cx| win.update(cx, |w, cx| w.set_tab(LibraryTab::Actions, cx)));
    wait_until(cx, "actions loaded", |cx| {
        cx.update(|cx| store.read(cx).actions.len() == 2)
    });
    let page = cx.update(|cx| win.read(cx).actions().clone());
    let assets = cx.update(|cx| {
        cx.global::<opsbatch_app::ui_state::UiState>()
            .assets
            .clone()
    });

    // No hosts selected: execute refuses (button disabled / warning), nothing runs.
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find(("qa-run", 0usize)).disabled(), Some(true));
        let a = store.read(cx).actions[0].clone();
        assert!(page.update(cx, |p, cx| p.execute(&a, w, cx)).is_none());
    })
    .unwrap();
    cx.update(|cx| {
        assert!(store
            .read(cx)
            .actions
            .iter()
            .all(|a| a.last_status.is_empty()))
    });

    // Select the host and run the plain action: status gets recorded.
    cx.update(|cx| assets.update(cx, |s, cx| s.set_selected([host_id.clone()], cx)));
    cx.update_window(handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert_ne!(w.find(("qa-run", 0usize)).disabled(), Some(true));
        w.click(("qa-run", 0usize), cx);
    })
    .unwrap();
    wait_until(cx, "status recorded", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .actions
                .iter()
                .any(|a| a.id == "a1" && a.last_status == "success" && !a.last_run_at.is_empty())
        })
    });

    // Parameter action opens the dialog; empty values are rejected, then it runs.
    let a2 = cx.update(|cx| {
        store
            .read(cx)
            .actions
            .iter()
            .find(|a| a.id == "a2")
            .cloned()
            .unwrap()
    });
    let dlg = cx
        .update_window(handle.into(), |_, w, cx| {
            page.update(cx, |p, cx| p.execute(&a2, w, cx))
        })
        .unwrap()
        .expect("param dialog");
    cx.update_window(handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| {
            d.inputs[0].update(cx, |s, cx| s.set_value("", w, cx));
            d.submit(w, cx);
        });
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| store
            .read(cx)
            .actions
            .iter()
            .find(|a| a.id == "a2")
            .unwrap()
            .last_status
            .clone()),
        ""
    );
    cx.update_window(handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| {
            d.inputs[0].update(cx, |s, cx| s.set_value("gpui", w, cx));
            d.submit(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "param action recorded", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .actions
                .iter()
                .any(|a| a.id == "a2" && a.last_status == "success")
        })
    });

    // Create + edit + delete.
    let form = cx
        .update_window(handle.into(), |_, w, cx| {
            page.update(cx, |p, cx| p.open_edit(None, w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        form.update(cx, |d, cx| d.submit(w, cx))
    })
    .unwrap();
    cx.update(|cx| assert_eq!(form.read(cx).errors(), ["name", "category", "command"]));
    cx.update_window(handle.into(), |_, w, cx| {
        form.update(cx, |d, cx| {
            d.name.update(cx, |s, cx| s.set_value("uptime", w, cx));
            d.command.update(cx, |s, cx| s.set_value("uptime", w, cx));
            d.tags.update(cx, |s, cx| s.set_value("a, b ,", w, cx));
            d.set_category("sys", w, cx);
            d.submit(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "action created", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .actions
                .iter()
                .any(|a| a.name == "uptime" && a.tags == ["a", "b"])
        })
    });
    let created = cx.update(|cx| {
        store
            .read(cx)
            .actions
            .iter()
            .find(|a| a.name == "uptime")
            .cloned()
            .unwrap()
    });
    let edit = cx
        .update_window(handle.into(), |_, w, cx| {
            page.update(cx, |p, cx| p.open_edit(Some(created.clone()), w, cx))
        })
        .unwrap();
    cx.update_window(handle.into(), |_, w, cx| {
        edit.update(cx, |d, cx| {
            d.name.update(cx, |s, cx| s.set_value("uptime -p", w, cx));
            d.submit(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "action renamed", |cx| {
        cx.update(|cx| store.read(cx).actions.iter().any(|a| a.name == "uptime -p"))
    });
}

#[gpui_kit::test]
fn inline_panels_insert_commands_scripts_and_docker_entries_on_the_prompt(cx: &mut TestAppContext) {
    use opsbatch_app::terminal::workspace::{workspace, ConnState};
    let _s = serial();
    let fx = common::setup(cx, |core| {
        seed_library(core);
        let c = core.db.pool.get().unwrap();
        c.execute("UPDATE commands SET parameters='[{\"name\":\"NAME\",\"description\":\"container\",\"required\":true,\"defaultValue\":\"\"}]', command='docker logs ${NAME}' WHERE id='c3'", []).unwrap();
        c.execute("UPDATE scripts SET parameters='[]' WHERE id='s1'", [])
            .unwrap();
        c.execute("INSERT INTO commands (id,name,command,tags,category,is_builtin,description,risk,platform,parameters,url) VALUES ('c4','Docker info','docker info','[\"docker\"]','overview',1,'','low','linux','[]','')", []).unwrap();
    });
    let wsp = cx.update(|cx| workspace(cx));
    cx.update(|cx| wsp.update(cx, |w, cx| drop(w.open_local(cx))));
    wait_until(cx, "local tab", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .active_tab()
                .is_some_and(|t| t.state == ConnState::Connected)
        })
    });
    let page = cx.update(|cx| fx.workbench.read(cx).terminal_page().unwrap().clone());
    let pane = cx.update(|cx| wsp.read(cx).active_tab().unwrap().pane.clone().unwrap());
    common::wait_shell_ready(cx, &pane);
    cx.run_until_parked();

    // Local shells get commands/scripts but no docker tab.
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("bottom-tab-docker").is_none());
        w.click("bottom-tab-commands", cx);
    })
    .unwrap();
    let cmds = cx
        .update(|cx| page.read(cx).inline_panel("commands").cloned())
        .expect("commands panel");
    wait_until(cx, "commands listed", |cx| {
        cx.update(|cx| library_store(cx).read(cx).commands.len() == 4)
    });
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find(("inline-cmd", 1000usize)).is_some()
                && w.try_find(("inline-cmd", 1003usize)).is_some(),
            "all commands incl. docker ones are listed"
        );
    })
    .unwrap();

    // Run "Disk usage": the dialog previews the command; confirming puts it on the prompt without executing.
    let id = cx.update(|cx| {
        library_store(cx)
            .read(cx)
            .commands
            .iter()
            .find(|c| c.name == "Disk usage")
            .unwrap()
            .id
            .clone()
    });
    let dlg = cx
        .update_window(fx.handle.into(), |_, w, cx| {
            cmds.update(cx, |p, cx| p.run(&id, w, cx))
        })
        .unwrap()
        .expect("dialog");
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("inline-run-dialog").is_some());
        assert_eq!(dlg.read(cx).resolved(cx), "df -h");
        w.click("run-confirm", cx);
    })
    .unwrap();
    wait_until(cx, "inserted on prompt", |cx| {
        cx.update(|cx| pane.read(cx).screen_text().contains("df -h"))
    });

    // Scripts tab.
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("bottom-tab-scripts", cx);
    })
    .unwrap();
    let scripts = cx
        .update(|cx| page.read(cx).inline_panel("scripts").cloned())
        .expect("scripts panel");
    wait_until(cx, "scripts listed", |cx| {
        cx.update(|cx| library_store(cx).read(cx).scripts.len() == 2)
    });
    let dlg = cx
        .update_window(fx.handle.into(), |_, w, cx| {
            scripts.update(cx, |p, cx| p.run("s1", w, cx))
        })
        .unwrap()
        .expect("dialog");
    cx.update(|cx| assert_eq!(dlg.read(cx).resolved(cx), "echo backup"));
    cx.update_window(fx.handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| d.confirm(w, cx))
    })
    .unwrap();
    wait_until(cx, "script inserted", |cx| {
        cx.update(|cx| pane.read(cx).screen_text().contains("echo backup"))
    });

    // Star toggling goes through the store.
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("inline-script", 5000usize), cx);
    })
    .unwrap();
    wait_until(cx, "star persisted", |cx| {
        cx.update(|cx| library_store(cx).read(cx).scripts.iter().any(|s| s.starred))
    });
}

#[gpui_kit::test]
fn docker_panel_needs_parameters_before_inserting_and_validates_required_ones(
    cx: &mut TestAppContext,
) {
    use opsbatch_app::terminal::workspace::{workspace, ConnState};
    let _s = serial();
    let Some(sshd) = ssh_support::Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let (port, key) = (sshd.port as i32, sshd.private_key.clone());
    let mut host_id = String::new();
    let fx = common::setup(cx, |core| {
        host_id = ops_core::rt::block_on(ops_ssh::hosts::add_host(
            &core.db,
            NewHost {
                name: "dk".into(),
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
        .id;
        seed_library(core);
        let c = core.db.pool.get().unwrap();
        c.execute("UPDATE commands SET parameters='[{\"name\":\"NAME\",\"description\":\"container\",\"required\":true,\"defaultValue\":\"\"}]', command='docker logs ${NAME}' WHERE id='c3'", []).unwrap();
        c.execute("INSERT INTO commands (id,name,command,tags,category,is_builtin,description,risk,platform,parameters,url) VALUES ('c4','Docker info','docker info','[\"docker\"]','overview',1,'','low','linux','[]','')", []).unwrap();
    });
    let wsp = cx.update(|cx| workspace(cx));
    cx.update(|cx| {
        wsp.update(cx, |w, cx| {
            let _ = w.open_host(&host_id, "dk", "127.0.0.1", cx);
        })
    });
    wait_until(cx, "ssh tab", |cx| {
        cx.update(|cx| {
            wsp.read(cx)
                .active_tab()
                .is_some_and(|t| t.state == ConnState::Connected)
        })
    });
    let page = cx.update(|cx| fx.workbench.read(cx).terminal_page().unwrap().clone());
    let pane = cx.update(|cx| wsp.read(cx).active_tab().unwrap().pane.clone().unwrap());
    common::wait_shell_ready(cx, &pane);
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("bottom-tab-docker", cx);
    })
    .unwrap();
    let docker = cx
        .update(|cx| page.read(cx).inline_panel("docker").cloned())
        .expect("docker panel");
    wait_until(cx, "docker commands", |cx| {
        cx.update(|cx| library_store(cx).read(cx).commands.len() == 4)
    });
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find(("inline-docker", 1000usize)).is_some()
                && w.try_find(("inline-docker", 1001usize)).is_some()
        );
        assert!(
            w.try_find(("inline-docker", 1002usize)).is_none(),
            "only docker-kind commands"
        );
    })
    .unwrap();

    // Without parameters: inserted immediately, no dialog.
    let none = cx
        .update_window(fx.handle.into(), |_, w, cx| {
            docker.update(cx, |p, cx| p.run("c4", w, cx))
        })
        .unwrap();
    assert!(none.is_none());
    wait_until(cx, "docker info on prompt", |cx| {
        cx.update(|cx| pane.read(cx).screen_text().contains("docker info"))
    });

    // With a required parameter: dialog, validation error, then resolved command.
    let dlg = cx
        .update_window(fx.handle.into(), |_, w, cx| {
            docker.update(cx, |p, cx| p.run("c3", w, cx))
        })
        .unwrap()
        .expect("dialog");
    cx.update_window(fx.handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| d.confirm(w, cx))
    })
    .unwrap();
    cx.update(|cx| assert!(dlg.read(cx).error().is_some_and(|e| e.contains("NAME"))));
    cx.update_window(fx.handle.into(), |_, w, cx| {
        dlg.update(cx, |d, cx| {
            d.inputs[0].update(cx, |s, cx| s.set_value("web-1", w, cx));
            assert_eq!(d.resolved(cx), "docker logs web-1");
            d.confirm(w, cx);
        });
    })
    .unwrap();
    wait_until(cx, "docker logs on prompt", |cx| {
        cx.update(|cx| pane.read(cx).screen_text().contains("docker logs web-1"))
    });
}

struct RestoreLang(ops_i18n::Language);

impl Drop for RestoreLang {
    fn drop(&mut self) {
        ops_i18n::set_current_language(self.0);
    }
}

#[test]
fn category_normalization_and_localization_switch() {
    use ops_i18n::Language;
    use opsbatch_app::library::model::{
        canonical_category, category_counts, category_label, category_label_key, category_matches,
        category_options, filter_actions, filter_commands, filter_scripts, CommandEntry, Kind,
        Platform, QuickActionEntry, Risk, ScriptEntry,
    };

    let _s = serial();
    let _restore = RestoreLang(ops_i18n::current_language());

    let canonical_keys = [
        "cleanup",
        "compose",
        "containers",
        "cpu",
        "deployment",
        "diagnostics",
        "disk",
        "images",
        "inspection",
        "log",
        "maintenance",
        "memory",
        "monitoring",
        "network",
        "other",
        "overview",
        "packageManagement",
        "process",
        "registry",
        "resources",
        "security",
        "service",
        "shell",
        "storage",
        "system",
        "systemInfo",
        "troubleshooting",
        "user",
        "volumes",
    ];
    for k in canonical_keys {
        assert_eq!(
            category_label_key(k),
            Some(format!("library.category.{k}").as_str())
        );
    }

    assert_eq!(canonical_category(" 网络 "), "network");
    assert_eq!(canonical_category("networks"), "network");
    assert_eq!(canonical_category("logging"), "log");
    assert_eq!(canonical_category("日志"), "log");
    assert_eq!(
        canonical_category("package-management"),
        "packageManagement"
    );
    assert_eq!(canonical_category("Package Mgmt"), "packageManagement");
    assert_eq!(canonical_category("软件包管理"), "packageManagement");
    assert_eq!(canonical_category("包管理"), "packageManagement");
    assert_eq!(canonical_category("总览"), "overview");
    assert_eq!(canonical_category("故障排查"), "troubleshooting");
    assert_eq!(canonical_category("巡检"), "inspection");
    assert_eq!(canonical_category("镜像仓库"), "registry");
    assert_eq!(canonical_category("数据卷"), "volumes");
    // Keep short custom/test tags distinct.
    assert_eq!(canonical_category("net"), "net");
    assert_eq!(canonical_category("ops"), "ops");
    assert_eq!(canonical_category("sys"), "sys");
    assert_eq!(canonical_category("Custom"), "Custom");

    let counts = category_counts([
        "网络", "network", "networks", "日志", "logging", "net", "net", "  ",
    ]);
    assert_eq!(counts.get("network"), Some(&3));
    assert_eq!(counts.get("log"), Some(&2));
    assert_eq!(counts.get("net"), Some(&2));
    assert_eq!(counts.len(), 3);

    assert!(category_matches("网络", "networks"));
    assert!(category_matches("logging", "日志"));
    assert!(!category_matches("network", "disk"));

    assert_eq!(
        category_options(
            &["network", "log"],
            vec!["网络".into(), "logging".into(), "Ops".into(), "".into()],
        ),
        vec!["network", "log", "Ops"]
    );

    let cmds = vec![CommandEntry {
        id: "c1".into(),
        name: "Socket Check".into(),
        command: "ss -tulpn".into(),
        tags: vec![],
        category: "网络".into(),
        kind: Kind::Command,
        is_builtin: false,
        description: String::new(),
        risk: Risk::Low,
        platform: Platform::Linux,
        parameters: vec![],
        url: String::new(),
        starred: false,
    }];
    assert_eq!(filter_commands(&cmds, false, Some("networks"), "").len(), 1);

    let scripts = vec![ScriptEntry {
        id: "s1".into(),
        name: "Backup".into(),
        language: "shell".into(),
        category: "维护".into(),
        content: String::new(),
        is_builtin: false,
        tags: vec![],
        risk: Risk::Low,
        description: String::new(),
        parameters: vec![],
        url: String::new(),
        platform: Platform::Linux,
        starred: false,
    }];
    assert_eq!(filter_scripts(&scripts, Some("maintenance"), "").len(), 1);

    let actions = vec![QuickActionEntry {
        id: "a1".into(),
        name: "Inspect".into(),
        command: "uptime".into(),
        category: "巡检".into(),
        parameters_json: "[]".into(),
        order: 0,
        starred: false,
        description: String::new(),
        tags: vec![],
        language: "shell".into(),
        last_run_at: String::new(),
        last_status: String::new(),
    }];
    assert_eq!(filter_actions(&actions, Some("inspection"), "").len(), 1);

    ops_i18n::set_current_language(Language::ZhCn);
    assert_eq!(category_label("network"), "网络");
    assert_eq!(category_label("networks"), "网络");
    assert_eq!(category_label("troubleshooting"), "故障排查");
    assert_eq!(category_label("inspection"), "巡检");
    assert_eq!(category_label("registry"), "镜像仓库");
    assert_eq!(category_label("package-management"), "软件包管理");
    assert_eq!(category_label("volumes"), "数据卷");
    assert_eq!(category_label("compose"), "编排");
    assert_eq!(category_label("cpu"), "CPU");
    assert_eq!(category_label("Custom"), "Custom");
    for k in canonical_keys {
        assert_ne!(category_label(k), format!("library.category.{k}"));
    }

    ops_i18n::set_current_language(Language::EnUs);
    assert_eq!(category_label("网络"), "Network");
    assert_eq!(category_label("故障排查"), "Troubleshooting");
    assert_eq!(category_label("巡检"), "Inspection");
    assert_eq!(category_label("镜像仓库"), "Registry");
    assert_eq!(category_label("软件包管理"), "Package Management");
    assert_eq!(category_label("数据卷"), "Volumes");
    assert_eq!(category_label("编排"), "Compose");
    assert_eq!(category_label("cpu"), "CPU");
    for k in canonical_keys {
        assert_ne!(category_label(k), format!("library.category.{k}"));
    }
}

#[gpui_kit::test]
fn language_switch_resyncs_cached_bilingual_repo_and_reloads_library_store(
    cx: &mut TestAppContext,
) {
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let _s = serial();
    let _restore = RestoreLang(ops_i18n::current_language());
    let fx = common::setup(cx, |_| {});
    let core = fx.ctx.core.clone();

    let origin = TempDirGuard(
        std::env::temp_dir().join(format!("opsbatch-ui-bilingual-{}", uuid::Uuid::new_v4())),
    );
    std::fs::create_dir_all(origin.0.join("commands")).unwrap();
    std::fs::create_dir_all(origin.0.join("docker-commands")).unwrap();
    std::fs::create_dir_all(origin.0.join("scripts")).unwrap();
    std::fs::create_dir_all(origin.0.join("quick-actions")).unwrap();

    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(&origin.0)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.com"]);
    std::fs::write(origin.0.join("library_en.json"), "{}").unwrap();
    std::fs::write(origin.0.join("library_cn.json"), "{}").unwrap();
    std::fs::write(
        origin.0.join("commands/net_en.yaml"),
        "name: Network Probe\ncommand: ss -tulpn\ncategory: network\nrisk: low\ndescription: sockets\nplatform:\n  - linux\n",
    )
    .unwrap();
    std::fs::write(
        origin.0.join("commands/net_cn.yaml"),
        "name: 网络连接检查\ncommand: ss -tulpn\ncategory: 网络\nrisk: low\ndescription: 端口\nplatform:\n  - linux\n",
    )
    .unwrap();
    std::fs::write(
        origin.0.join("docker-commands/reg_en.yaml"),
        "name: Login Registry\ncommand: docker login\ncategory: registry\nrisk: low\ndescription: login\nplatform:\n  - linux\n",
    )
    .unwrap();
    std::fs::write(
        origin.0.join("docker-commands/reg_cn.yaml"),
        "name: 登录镜像仓库\ncommand: docker login\ncategory: 镜像仓库\nrisk: low\ndescription: 登录\nplatform:\n  - linux\n",
    )
    .unwrap();
    std::fs::write(origin.0.join("scripts/bak_en.sh"), "#!/bin/sh\necho en\n").unwrap();
    std::fs::write(
        origin.0.join("scripts/bak_en.meta.json"),
        r#"{"name":"Backup Script","language":"shell","category":"maintenance","risk":"low","description":"en","platform":["linux"]}"#,
    )
    .unwrap();
    std::fs::write(origin.0.join("scripts/bak_cn.sh"), "#!/bin/sh\necho cn\n").unwrap();
    std::fs::write(
        origin.0.join("scripts/bak_cn.meta.json"),
        r#"{"name":"备份脚本","language":"shell","category":"维护","risk":"low","description":"cn","platform":["linux"]}"#,
    )
    .unwrap();
    std::fs::write(
        origin.0.join("quick-actions/inspect_en.json"),
        r#"{"name":"Host Check","category":"inspection","steps":[{"type":"command","ref":"commands/net_en.yaml"}]}"#,
    )
    .unwrap();
    std::fs::write(
        origin.0.join("quick-actions/inspect_cn.json"),
        r#"{"name":"主机巡检","category":"巡检","steps":[{"type":"command","ref":"commands/net_cn.yaml"}]}"#,
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init bilingual"]);

    let origin_url = origin.0.to_string_lossy().to_string();
    let repo_id = ops_core::rt::block_on(async move {
        let _ = ops_library::github::delete_repo(&core.db, "opsbatch-default-library-repo".into())
            .await;
        let id = ops_library::github::add_repo(&core.db, origin_url, "main".into(), None, false)
            .await
            .unwrap();
        let pull = ops_library::github::pull_repo(
            core.data_dir.clone(),
            &core.db,
            id.clone(),
            Some("en-US".into()),
        )
        .await
        .unwrap();
        assert!(pull.errors.is_empty(), "{:?}", pull.errors);
        id
    });
    assert!(!repo_id.is_empty());
    // Delete upstream to ensure switching UI language resyncs offline from the local cache.
    let _ = std::fs::remove_dir_all(&origin.0);

    let store = cx.update(|cx| library_store(cx));
    cx.update(|cx| {
        opsbatch_app::language::set_mode(ops_i18n::LanguageMode::EnUs, cx);
        store.update(cx, |l, cx| l.load_all(cx));
    });
    wait_until(cx, "en-US items loaded", |cx| {
        cx.update(|cx| {
            let s = store.read(cx);
            s.commands.iter().any(|c| c.name == "Network Probe")
                && s.commands.iter().any(|c| c.name == "Login Registry")
                && s.scripts.iter().any(|sc| sc.name == "Backup Script")
                && s.actions.iter().any(|a| a.name == "Host Check")
        })
    });

    // Switch UI language to zh-CN without manually calling load_all.
    cx.update(|cx| opsbatch_app::language::set_mode(ops_i18n::LanguageMode::ZhCn, cx));
    wait_until(cx, "zh-CN items auto-resynced and reloaded", |cx| {
        cx.update(|cx| {
            let s = store.read(cx);
            s.commands
                .iter()
                .any(|c| c.name == "网络连接检查" && c.category == "网络")
                && s.commands
                    .iter()
                    .any(|c| c.name == "登录镜像仓库" && c.category == "镜像仓库")
                && s.scripts
                    .iter()
                    .any(|sc| sc.name == "备份脚本" && sc.category == "维护")
                && s.actions
                    .iter()
                    .any(|a| a.name == "主机巡检" && a.category == "巡检")
                && !s.commands.iter().any(|c| c.name == "Network Probe")
        })
    });
}
