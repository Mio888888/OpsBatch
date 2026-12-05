//! M3 headless UI tests: host add/edit dialog, groups, drag & drop, menus — all against a real SQLite
//! database through the real services.

mod common;

use std::collections::BTreeMap;

use common::*;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext, Entity, TestAppContext};
use ops_cloud::{
    AccountInput, CloudAccount, CloudInstance, EnrollOptions, InstanceAction, InstanceKind,
    ProviderKind,
};
use ops_core::security::SECRET_PLACEHOLDER;
use opsbatch_app::asset_menu::{self, MenuEnv};
use opsbatch_app::asset_tree::{build_rows, ExpandState, TreeRow};
use opsbatch_app::cloud::actions::{
    request_lifecycle_targets, InstanceActionTarget, SnapshotDialog, SnapshotDialogTarget,
};
use opsbatch_app::group_dialog::{GroupDialog, GroupDialogMode};
use opsbatch_app::host_dialog::{HostDialog, Tab};
use opsbatch_app::host_form::{Field, OsKind};

fn set_text(
    cx: &mut gpui_kit::App,
    window: &mut gpui_kit::Window,
    e: &Entity<gpui_kit::component::input::InputState>,
    v: &str,
) {
    e.update(cx, |s, cx| s.set_value(v.to_string(), window, cx));
}

fn render(cx: &mut TestAppContext, fx: &Fixture) {
    cx.update_window(fx.handle.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
}

#[gpui_kit::test]
fn clicking_outside_the_host_dialog_keeps_it_open(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let store = open_sidebar(cx, &fx, 0);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        HostDialog::open_with_handle(store.clone(), None, None, window, cx)
    })
    .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find("host-dialog").is_some());
        // the sidebar lies behind the backdrop, so this click lands on the backdrop, not on the sidebar
        window.click("asset-panel", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("host-dialog").is_some(),
            "a click on the backdrop must not discard what was typed"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn adding_a_host_validates_then_saves_secrets_to_the_vault(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let store = open_sidebar(cx, &fx, 0);

    let dialog = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            HostDialog::open_with_handle(store.clone(), None, None, window, cx)
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(
            window.try_find("host-dialog").is_some(),
            "dialog is on screen"
        )
    })
    .unwrap();

    // Empty submit: name + address are required, nothing is created.
    cx.update_window(fx.handle.into(), |_, window, cx| {
        dialog.update(cx, |d, cx| d.submit(window, cx))
    })
    .unwrap();
    cx.update(|cx| assert_eq!(dialog.read(cx).errors(), &[Field::Name, Field::Ip]));
    assert_eq!(cx.update(|cx| store.read(cx).hosts.len()), 0);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        let i = &dialog.read(cx).inputs;
        let (name, ip, user, pw) = (
            i.name.clone(),
            i.ip.clone(),
            i.username.clone(),
            i.password.clone(),
        );
        set_text(cx, window, &name, "web-01");
        set_text(cx, window, &ip, "10.0.0.5");
        set_text(cx, window, &user, "deploy");
        set_text(cx, window, &pw, "s3cret");
        window.render_frame(cx);
        window.click("host-save", cx);
    })
    .unwrap();
    wait_until(cx, "host created", |cx| {
        cx.update(|cx| store.read(cx).hosts.len() == 1)
    });
    let host = cx.update(|cx| store.read(cx).hosts[0].clone());
    assert_eq!(
        (
            host.name.as_str(),
            host.ip.as_str(),
            host.username.as_str(),
            host.port
        ),
        ("web-01", "10.0.0.5", "deploy", 22)
    );
    assert_eq!(
        host.password.as_deref(),
        Some(SECRET_PLACEHOLDER),
        "the row never holds the password"
    );
    assert_eq!(
        ops_core::keychain::get_host_password(&host.id).unwrap(),
        "s3cret"
    );
    // The dialog closed itself.
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("host-dialog").is_none())
    })
    .unwrap();
}

#[gpui_kit::test]
fn editing_a_host_prefills_updates_and_keeps_the_stored_secret(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            let mut h = new_host("db-01", "10.0.0.9", "linux", None);
            h.password = Some("topsecret".into());
            h.username = Some("root".into());
            ops_ssh::hosts::add_host(&core.db, h).await.unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 1);
    let host = cx.update(|cx| store.read(cx).hosts[0].clone());

    let dialog = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            HostDialog::open_with_handle(store.clone(), Some(host.clone()), None, window, cx)
        })
        .unwrap();
    cx.update(|cx| {
        let d = dialog.read(cx);
        assert_eq!(d.inputs.name.read(cx).value().to_string(), "db-01");
        assert_eq!(d.inputs.ip.read(cx).value().to_string(), "10.0.0.9");
        assert_eq!(
            d.inputs.password.read(cx).value().to_string(),
            "",
            "secrets are never shown; blank = keep"
        );
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let name = dialog.read(cx).inputs.name.clone();
        set_text(cx, window, &name, "db-primary");
        dialog.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    wait_until(cx, "host renamed", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .hosts
                .first()
                .map(|h| h.name == "db-primary")
                .unwrap_or(false)
        })
    });
    assert_eq!(
        ops_core::keychain::get_host_password(&host.id).unwrap(),
        "topsecret",
        "blank password field keeps the secret"
    );
}

#[gpui_kit::test]
fn switching_system_type_retargets_fields_and_tabs(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let store = open_sidebar(cx, &fx, 0);
    let dialog = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            HostDialog::open_with_handle(store.clone(), None, None, window, cx)
        })
        .unwrap();

    cx.update_window(fx.handle.into(), |_, window, cx| {
        dialog.update(cx, |d, cx| d.change_os(OsKind::Windows, window, cx));
    })
    .unwrap();
    cx.update(|cx| {
        let d = dialog.read(cx);
        assert_eq!(d.inputs.port.read(cx).value().to_string(), "3389");
        assert_eq!(
            d.inputs.username.read(cx).value().to_string(),
            "Administrator"
        );
    });
    // Windows' advanced tab carries the RDP options.
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-tab-advanced", cx);
        window.render_frame(cx);
        for id in [
            "rdp-clipboard",
            "rdp-audio",
            "rdp-map-disk",
            "proxy-enabled",
        ] {
            assert!(window.try_find(id).is_some(), "missing {id} on the RDP tab");
        }
        let disk_path_id = dialog.read(cx).inputs.rdp_disk_path.entity_id();
        assert!(!dialog.read(cx).values().rdp_map_disk);
        assert!(window.try_find(("input", disk_path_id)).is_none());
        window.click("rdp-map-disk", cx);
        window.render_frame(cx);
        assert!(dialog.read(cx).values().rdp_map_disk);
        assert!(window.try_find(("input", disk_path_id)).is_some());
        window.click("rdp-map-disk", cx);
        window.render_frame(cx);
        assert!(!dialog.read(cx).values().rdp_map_disk);
        assert!(window.try_find(("input", disk_path_id)).is_none());
    })
    .unwrap();
    cx.update(|cx| assert_eq!(dialog.read(cx).tab(), Tab::Advanced));

    // VNC returns to the basic tab and drops the SSH-only fields.
    cx.update_window(fx.handle.into(), |_, window, cx| {
        dialog.update(cx, |d, cx| d.change_os(OsKind::Vnc, window, cx))
    })
    .unwrap();
    cx.update(|cx| {
        let d = dialog.read(cx);
        assert_eq!(d.tab(), Tab::Basic);
        assert_eq!(d.inputs.port.read(cx).value().to_string(), "5900");
        assert_eq!(d.values().os, OsKind::Vnc);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("vnc-shared").is_some() && window.try_find("vnc-view-only").is_some()
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn proxy_and_jump_chain_are_persisted_from_the_advanced_tab(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            ops_ssh::hosts::add_host(&core.db, new_host("bastion", "10.9.9.1", "linux", None))
                .await
                .unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 1);
    let bastion = cx.update(|cx| store.read(cx).hosts[0].id.clone());
    let dialog = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            // the advanced tab is long and the Windows fonts make it longer: give it room so every control is clickable
            window.resize(gpui_kit::size(gpui_kit::px(1280.), gpui_kit::px(1600.)));
            HostDialog::open_with_handle(store.clone(), None, None, window, cx)
        })
        .unwrap();
    let ph = cx.update(|cx| dialog.read(cx).inputs.proxy_host.clone());
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let i = &dialog.read(cx).inputs;
        let (name, ip) = (i.name.clone(), i.ip.clone());
        set_text(cx, window, &name, "inner");
        set_text(cx, window, &ip, "10.1.1.1");
        window.render_frame(cx);
        window.click("host-tab-advanced", cx);
        window.render_frame(cx);
    })
    .unwrap();
    // Each control is pressed until the dialog shows its effect: a click can go nowhere on a loaded CI machine.
    common::click_until(cx, &fx, "proxy-enabled", |cx| {
        cx.update(|cx| dialog.read(cx).values().proxy_enabled)
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        set_text(cx, window, &ph, " proxy.internal ");
    })
    .unwrap();
    common::click_until(cx, &fx, ("jump", 0usize), |cx| {
        cx.update(|cx| !dialog.read(cx).values().jump_chain.is_empty())
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        dialog.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    wait_until(cx, "host saved", |cx| {
        cx.update(|cx| store.read(cx).hosts.len() == 2)
    });
    let inner = cx.update(|cx| {
        store
            .read(cx)
            .hosts
            .iter()
            .find(|h| h.name == "inner")
            .cloned()
            .unwrap()
    });
    let proxy: serde_json::Value = serde_json::from_str(&inner.proxy_settings).unwrap();
    assert_eq!(
        (
            proxy["enabled"].clone(),
            proxy["host"].clone(),
            proxy["type"].clone(),
            proxy["port"].clone()
        ),
        (
            true.into(),
            "proxy.internal".into(),
            "socks5".into(),
            1080.into()
        )
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&inner.jump_chain).unwrap(),
        vec![bastion]
    );
}

#[gpui_kit::test]
fn group_dialog_creates_renames_and_validates(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let store = open_sidebar(cx, &fx, 0);

    // empty name -> required error, nothing created
    let dialog = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            GroupDialog::open_with_handle(
                store.clone(),
                GroupDialogMode::New { parent: None },
                window,
                cx,
            )
        })
        .unwrap();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        dialog.update(cx, |d, cx| d.submit(window, cx))
    })
    .unwrap();
    cx.update(|cx| assert!(dialog.read(cx).has_required_error()));

    cx.update_window(fx.handle.into(), |_, window, cx| {
        let input = dialog.read(cx).input.clone();
        set_text(cx, window, &input, "  生产环境  ");
        window.render_frame(cx);
        window.click("group-save", cx);
    })
    .unwrap();
    wait_until(cx, "group created", |cx| {
        cx.update(|cx| store.read(cx).groups.len() == 1)
    });
    let group = cx.update(|cx| store.read(cx).groups[0].clone());
    assert_eq!(group.name, "生产环境", "trimmed");

    // sub group + rename
    let sub = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            GroupDialog::open_with_handle(
                store.clone(),
                GroupDialogMode::New {
                    parent: Some(group.id.clone()),
                },
                window,
                cx,
            )
        })
        .unwrap();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let input = sub.read(cx).input.clone();
        set_text(cx, window, &input, "web");
        sub.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    wait_until(cx, "sub group", |cx| {
        cx.update(|cx| store.read(cx).groups.len() == 2)
    });
    assert!(cx.update(|cx| store
        .read(cx)
        .groups
        .iter()
        .any(|g| g.name == "web" && g.parent_id.as_deref() == Some(group.id.as_str()))));

    let rename = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            GroupDialog::open_with_handle(
                store.clone(),
                GroupDialogMode::Rename {
                    id: group.id.clone(),
                    name: group.name.clone(),
                },
                window,
                cx,
            )
        })
        .unwrap();
    cx.update(|cx| {
        assert_eq!(
            rename.read(cx).input.read(cx).value().to_string(),
            "生产环境",
            "prefilled"
        )
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let input = rename.read(cx).input.clone();
        set_text(cx, window, &input, "prod");
        rename.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    wait_until(cx, "renamed", |cx| {
        cx.update(|cx| store.read(cx).groups.iter().any(|g| g.name == "prod"))
    });

    // the implicit default group is renamed locally and persisted
    let def = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            GroupDialog::open_with_handle(
                store.clone(),
                GroupDialogMode::RenameDefault {
                    name: "未分组".into(),
                },
                window,
                cx,
            )
        })
        .unwrap();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let input = def.read(cx).input.clone();
        set_text(cx, window, &input, "Ungrouped");
        def.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    assert_eq!(
        cx.update(|cx| store.read(cx).default_group_name.clone()),
        "Ungrouped"
    );
    let ctx = fx.ctx.clone();
    wait_until(cx, "default name saved", |_| {
        ops_core::rt::block_on(ops_core::settings::get_general_settings(&ctx.db))
            .unwrap()
            .get("defaultGroupName")
            .map(String::as_str)
            == Some("Ungrouped")
    });
}

#[gpui_kit::test]
fn dragging_a_host_onto_a_group_moves_it_and_back_to_ungrouped(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            let g = ops_ssh::groups::add_group(&core.db, "prod".into(), None)
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("alpha", "10.0.0.1", "linux", None))
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("beta", "10.0.0.2", "linux", Some(&g.id)))
                .await
                .unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 2);
    let find_rows = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let s = store.read(cx);
            let rows = build_rows(&s.hosts, &s.groups, "", "d", &ExpandState::default(), &s.selected);
            let host_ix = |name: &str| rows.iter().position(|r| matches!(r, TreeRow::Host { id, .. } if s.host(id).map(|h| h.name == name).unwrap_or(false)));
            let group_ix = |gid: &str| rows.iter().position(|r| matches!(r, TreeRow::Group { id, .. } if id == gid));
            let prod = s.groups[0].id.clone();
            (host_ix("alpha").unwrap(), group_ix(&prod).unwrap(), host_ix("beta").unwrap(), group_ix("__default__").unwrap(), prod)
        })
    };
    render(cx, &fx);
    let (alpha, prod_row, beta, default_row, prod) = find_rows(cx);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.drag_to(("host", alpha), ("group", prod_row), cx);
    })
    .unwrap();
    wait_until(cx, "alpha moved into prod", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .hosts
                .iter()
                .any(|h| h.name == "alpha" && h.group_id.as_deref() == Some(prod.as_str()))
        })
    });

    render(cx, &fx);
    let (_, _, beta2, default_row2, _) = find_rows(cx);
    let _ = (beta, default_row);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.drag_to(("host", beta2), ("group", default_row2), cx);
    })
    .unwrap();
    wait_until(cx, "beta ungrouped", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .hosts
                .iter()
                .any(|h| h.name == "beta" && h.group_id.is_none())
        })
    });
}

#[gpui_kit::test]
fn delete_confirmation_opens_and_deleting_removes_host_and_secret(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            let mut h = new_host("tmp", "10.0.0.7", "linux", None);
            h.password = Some("pw".into());
            ops_ssh::hosts::add_host(&core.db, h).await.unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 1);
    let host = cx.update(|cx| store.read(cx).hosts[0].clone());
    let env = MenuEnv {
        store: store.clone(),
        panel: gpui_kit::WeakEntity::new_invalid(),
    };
    cx.update_window(fx.handle.into(), |_, window, cx| {
        use gpui_kit::component::WindowExt as _;
        asset_menu::confirm_delete_host(&env, &host, window, cx);
        window.render_frame(cx);
        assert!(window.has_active_dialog(cx), "confirmation dialog is open");
    })
    .unwrap();
    // Confirm with the keyboard (Enter triggers the dialog's OK): the host and its stored secret disappear.
    cx.update_window(fx.handle.into(), |_, window, cx| window.press("enter", cx))
        .unwrap();
    wait_until(cx, "host deleted", |cx| {
        cx.update(|cx| store.read(cx).hosts.is_empty())
    });
    assert!(
        ops_core::keychain::get_host_password(&host.id).is_err(),
        "secret removed with the host"
    );
}

#[gpui_kit::test]
fn asset_sidebar_does_not_render_legacy_cloud_import_button(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let _store = open_sidebar(cx, &fx, 0);
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(
            window.try_find("asset-panel").is_some(),
            "打开资产侧边栏后应渲染 asset-panel"
        );
        assert!(
            window.try_find("assets-add").is_some(),
            "资产侧边栏保留新增主机按钮，用于确认工具栏已完整渲染"
        );
        assert!(
            window.try_find("assets-cloud").is_none(),
            "旧版云导入入口 assets-cloud 必须已从资产侧边栏彻底移除"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn context_menus_build_for_every_target_without_panicking(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            let g = ops_ssh::groups::add_group(&core.db, "prod".into(), None)
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("lin", "10.0.0.1", "linux", Some(&g.id)))
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("win", "10.0.0.2", "windows", None))
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("vnc", "10.0.0.3", "vnc", None))
                .await
                .unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 3);
    let (hosts, group_id) = cx.update(|cx| {
        (
            store.read(cx).hosts.clone(),
            store.read(cx).groups[0].id.clone(),
        )
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let env = MenuEnv {
            store: store.clone(),
            panel: gpui_kit::WeakEntity::new_invalid(),
        };
        for h in &hosts {
            let (e, h) = (env.clone(), h.clone());
            let _ = gpui_kit::component::menu::PopupMenu::build(window, cx, move |m, w, cx| {
                asset_menu::host_menu(e, h, m, w, cx)
            });
        }
        for gid in [group_id.clone(), "__default__".to_string()] {
            let e = env.clone();
            let _ = gpui_kit::component::menu::PopupMenu::build(window, cx, move |m, w, cx| {
                asset_menu::group_menu(e, gid, m, w, cx)
            });
        }
        let e = env.clone();
        let _ = gpui_kit::component::menu::PopupMenu::build(window, cx, move |m, _, _| {
            asset_menu::empty_menu(e, m)
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn deleting_a_group_ungroups_its_hosts_after_confirmation(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        ops_core::rt::block_on(async {
            let g = ops_ssh::groups::add_group(&core.db, "old".into(), None)
                .await
                .unwrap();
            ops_ssh::hosts::add_host(&core.db, new_host("keep", "10.0.0.1", "linux", Some(&g.id)))
                .await
                .unwrap();
        });
    });
    let store = open_sidebar(cx, &fx, 1);
    let gid = cx.update(|cx| store.read(cx).groups[0].id.clone());
    let env = MenuEnv {
        store: store.clone(),
        panel: gpui_kit::WeakEntity::new_invalid(),
    };
    cx.update_window(fx.handle.into(), |_, window, cx| {
        use gpui_kit::component::WindowExt as _;
        asset_menu::confirm_delete_group(&env, gid.clone(), window, cx);
        window.render_frame(cx);
        assert!(window.has_active_dialog(cx));
        window.press("enter", cx);
    })
    .unwrap();
    wait_until(cx, "group deleted", |cx| {
        cx.update(|cx| store.read(cx).groups.is_empty())
    });
    wait_until(cx, "host kept and ungrouped", |cx| {
        cx.update(|cx| {
            store.read(cx).hosts.len() == 1 && store.read(cx).hosts[0].group_id.is_none()
        })
    });
}

fn cloud_inst_for_host_test(
    acc: &CloudAccount,
    region: &str,
    instance_id: &str,
    name: &str,
    public_ip: &str,
) -> CloudInstance {
    CloudInstance {
        account_id: acc.id.clone(),
        provider: acc.provider,
        account_name: acc.name.clone(),
        env: acc.env.clone(),
        region: region.to_string(),
        instance_id: instance_id.to_string(),
        kind: InstanceKind::Vm,
        name: name.to_string(),
        public_ip: public_ip.to_string(),
        private_ip: "10.0.0.10".to_string(),
        os: "Ubuntu 22.04".to_string(),
        status: "Running".to_string(),
        instance_type: "ecs.c6.large".to_string(),
        zone: format!("{region}-a"),
        charge_type: "PostPaid".to_string(),
        expire_at: String::new(),
        tags: BTreeMap::new(),
        gone: false,
        synced_at: "2026-12-05 00:00:00".to_string(),
        linked_host_id: None,
    }
}

#[gpui_kit::test]
fn enrolled_cloud_hosts_show_cloud_badges_and_cloud_action_submenus(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        let acc_prod = ops_cloud::service::create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aliyun,
                name: "生产云账号".into(),
                access_key_id: "AK_PROD".into(),
                access_key_secret: Some("SK_PROD".into()),
                regions: vec!["cn-hangzhou".into()],
                env: "prod".into(),
                read_only: false,
                enabled: true,
                auto_sync_minutes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let acc_ro = ops_cloud::service::create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Tencent,
                name: "只读云账号".into(),
                access_key_id: "AK_RO".into(),
                access_key_secret: Some("SK_RO".into()),
                regions: vec!["ap-guangzhou".into()],
                env: "test".into(),
                read_only: true,
                enabled: true,
                auto_sync_minutes: 0,
                ..Default::default()
            },
        )
        .unwrap();

        let prod_live = cloud_inst_for_host_test(
            &acc_prod,
            "cn-hangzhou",
            "i-prod-live",
            "prod-live",
            "47.1.1.10",
        );
        let prod_gone = cloud_inst_for_host_test(
            &acc_prod,
            "cn-hangzhou",
            "i-prod-gone",
            "prod-gone",
            "47.1.1.11",
        );
        let ro_live = cloud_inst_for_host_test(
            &acc_ro,
            "ap-guangzhou",
            "ins-ro-live",
            "ro-live",
            "119.29.1.12",
        );

        // 先写入 prod_live 与 prod_gone 并纳管，随后二次对账忽略 prod_gone 以触发 gone=true
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_prod.id,
            &["cn-hangzhou".into()],
            &[prod_live.clone(), prod_gone.clone()],
        )
        .unwrap();
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ro.id,
            &["ap-guangzhou".into()],
            std::slice::from_ref(&ro_live),
        )
        .unwrap();

        ops_cloud::service::enroll_instances(
            &core.db,
            &[prod_live.clone(), prod_gone, ro_live],
            &EnrollOptions::default(),
        )
        .unwrap();

        // 二次同步移除 prod_gone，使其标记 gone = true
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_prod.id,
            &["cn-hangzhou".into()],
            &[prod_live],
        )
        .unwrap();

        // 额外新增一台普通手工主机（未关联任何云实例）
        ops_core::rt::block_on(async {
            ops_ssh::hosts::add_host(&core.db, new_host("manual-host", "10.9.9.9", "linux", None))
                .await
                .unwrap();
        });
    });

    let store = open_sidebar(cx, &fx, 4);
    let find_host_row = |cx: &mut TestAppContext, name: &str| {
        cx.update(|cx| {
            let s = store.read(cx);
            let rows = build_rows(
                &s.hosts,
                &s.groups,
                "",
                "默认分组",
                &ExpandState::default(),
                &s.selected,
            );
            rows.iter()
                .position(|r| {
                    matches!(r, TreeRow::Host { id, .. } if s.host(id).is_some_and(|h| h.name == name))
                })
                .expect("host row present")
        })
    };

    let prod_row = find_host_row(cx, "prod-live");
    let gone_row = find_host_row(cx, "prod-gone");
    let ro_row = find_host_row(cx, "ro-live");
    let manual_row = find_host_row(cx, "manual-host");

    // 等待 AssetPanel 异步加载云关联并在 3 台已纳管主机行渲染云徽标
    wait_until(cx, "资产树渲染已纳管云主机徽标", |cx| {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.try_find(("asset-cloud-badge", prod_row)).is_some()
                && window.try_find(("asset-cloud-badge", gone_row)).is_some()
                && window.try_find(("asset-cloud-badge", ro_row)).is_some()
        })
        .unwrap()
    });
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(
            window.try_find(("asset-cloud-badge", manual_row)).is_none(),
            "未关联云实例的普通主机不得显示云徽标"
        );
    })
    .unwrap();

    // 悬停正常与失联云主机的云关联徽标，验证零延迟 Tooltip 渲染路径及正常/失联文案区分
    cx.update(|cx| {
        gpui_kit::component::tooltip::TooltipDefaults::new()
            .with_show_delay(std::time::Duration::ZERO)
            .install(cx);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.hover(("asset-cloud-badge", prod_row), cx);
        window.render_frame(cx);
        window.hover(("asset-cloud-badge", gone_row), cx);
        window.render_frame(cx);
        window.hover(("asset-cloud-badge", ro_row), cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 验证 AssetPanel 自身异步加载到的云关联状态区分正常实例与 gone=true 失联实例
    let inspect_panel = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            cx.new(|cx| {
                opsbatch_app::workbench::asset_panel::AssetPanel::new(store.clone(), window, cx)
            })
        })
        .unwrap();
    wait_until(cx, "AssetPanel 异步加载云关联状态完成", |cx| {
        cx.update(|cx| !inspect_panel.read(cx).cloud_links_loading())
    });

    // 验证 host_menu 构建带「云操作」子菜单及右键弹出正常，且生产强确认与只读拦截逻辑正确
    let (prod_host, gone_host, ro_host, manual_host) = cx.update(|cx| {
        let s = store.read(cx);
        let by_name = |n: &str| s.hosts.iter().find(|h| h.name == n).cloned().unwrap();
        (
            by_name("prod-live"),
            by_name("prod-gone"),
            by_name("ro-live"),
            by_name("manual-host"),
        )
    });

    cx.update(|cx| {
        let panel = inspect_panel.read(cx);
        let p_link = panel
            .cloud_link(&prod_host.id)
            .expect("prod cloud link loaded");
        assert!(!p_link.gone);
        assert_eq!(p_link.region, "cn-hangzhou");
        let g_link = panel
            .cloud_link(&gone_host.id)
            .expect("gone cloud link loaded");
        assert!(g_link.gone);
        assert!(panel.cloud_link(&manual_host.id).is_none());

        // 核对正常与失联云主机徽标的 tooltip 字典文本区分
        let normal_tip = ops_i18n::t!(
            "assets.cloudBadgeTooltip",
            provider = opsbatch_app::cloud::provider_label(p_link.provider),
            account = p_link.account_name.clone(),
            region = p_link.region.clone(),
            instance = p_link.instance_id.clone()
        );
        let gone_tip = ops_i18n::t!(
            "assets.cloudBadgeGoneTooltip",
            provider = opsbatch_app::cloud::provider_label(g_link.provider),
            account = g_link.account_name.clone(),
            instance = g_link.instance_id.clone()
        );
        assert!(normal_tip.contains("cn-hangzhou"));
        assert!(normal_tip.contains(&p_link.instance_id));
        assert!(gone_tip.contains(&g_link.instance_id));
        assert_ne!(normal_tip, gone_tip);
    });

    cx.update_window(fx.handle.into(), |_, window, cx| {
        let env = MenuEnv {
            store: store.clone(),
            panel: gpui_kit::WeakEntity::new_invalid(),
        };
        let prod_link = asset_menu::resolve_host_cloud_link(&env, &prod_host.id, cx).unwrap();
        assert!(!prod_link.read_only);
        assert!(!prod_link.gone);
        let gone_link = asset_menu::resolve_host_cloud_link(&env, &gone_host.id, cx).unwrap();
        assert!(gone_link.gone);
        let ro_link = asset_menu::resolve_host_cloud_link(&env, &ro_host.id, cx).unwrap();
        assert!(ro_link.read_only);
        assert!(asset_menu::resolve_host_cloud_link(&env, &manual_host.id, cx).is_none());

        for h in [&prod_host, &gone_host, &ro_host, &manual_host] {
            let e = env.clone();
            let h = h.clone();
            let menu = gpui_kit::component::menu::PopupMenu::build(window, cx, move |m, w, cx| {
                asset_menu::host_menu(e, h, m, w, cx)
            });
            assert!(!menu.read(cx).is_empty());
        }

        // 右键弹出已纳管主机菜单后按 Esc 收起
        window.right_click(("host", prod_row), cx);
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);

        // 只读与失联主机发起生命周期写操作必须被拦截（不会打开确认框）
        request_lifecycle_targets(
            vec![InstanceActionTarget::from_host_link(&ro_link)],
            InstanceAction::Stop,
            std::rc::Rc::new(|_, _, _, _| {}),
            window,
            cx,
        );
        window.render_frame(cx);
        assert!(!window.has_active_dialog(cx));

        request_lifecycle_targets(
            vec![InstanceActionTarget::from_host_link(&gone_link)],
            InstanceAction::Reboot,
            std::rc::Rc::new(|_, _, _, _| {}),
            window,
            cx,
        );
        window.render_frame(cx);
        assert!(!window.has_active_dialog(cx));

        // 生产账号主机执行停止操作必须弹出强确认弹窗，且精确输入实例名后才启用确认按钮
        request_lifecycle_targets(
            vec![InstanceActionTarget::from_host_link(&prod_link)],
            InstanceAction::Stop,
            std::rc::Rc::new(|_, _, _, _| {}),
            window,
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_some());
        assert_eq!(window.find("cloud-confirm-ok").disabled(), Some(true));
        window.input("prod-live", cx);
        window.render_frame(cx);
        assert_ne!(window.find("cloud-confirm-ok").disabled(), Some(true));
        window.click("cloud-confirm-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_none());

        // 资产树打快照弹窗可打开且包含备注输入框
        SnapshotDialog::open(
            SnapshotDialogTarget {
                account_id: prod_link.account_id,
                region: prod_link.region,
                instance_id: prod_link.instance_id,
                instance_name: prod_link.instance_name,
                read_only: prod_link.read_only,
                preselected_disk: None,
            },
            None,
            window,
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("cloud-snapshot-dialog").is_some());
        assert!(window.try_find("cloud-snapshot-name-input").is_some());
        window.click("cloud-snapshot-cancel", cx);
    })
    .unwrap();
}
