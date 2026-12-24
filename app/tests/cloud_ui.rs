//! 多云管理一级页面端到端无头 UI 集成测试：覆盖页签渲染、多维统计与筛选、批量纳管、只读拦截、生产强确认与操作审计。

mod common;

use std::collections::BTreeMap;

use common::{assets, click_until, serial, setup, wait_until, Fixture};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use ops_cloud::{
    AccountInput, AuthFieldMode, BillingSummary, CloudAccount, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, EnrollOptions, InstanceAction, InstanceKind, InstanceMetrics,
    NewCloudOperation, ProviderKind, SecurityGroup, SecurityGroupRule, TempSecurityRule,
};
use opsbatch_app::cloud::account_dialog::AccountDialog;
use opsbatch_app::cloud::actions::candidate_csv_export_dirs;
use opsbatch_app::cloud::page::CloudPage;
use opsbatch_app::cloud::scheduler::{run_cloud_tick, DEFAULT_TRAY_TOOLTIP};
use opsbatch_app::cloud::store::{CloudOverviewStats, CloudStore, CloudTab, InstanceGroup};
use opsbatch_app::workbench::Mode;

/// 触发当前窗口重绘一帧。
fn render(cx: &mut TestAppContext, fx: &Fixture) {
    cx.update_window(fx.handle.into(), |_, w, cx| w.render_frame(cx))
        .unwrap();
}

/// 切换工作台到「云管理」模式并等待首次数据库异步加载完成。
fn open_cloud_mode(
    cx: &mut TestAppContext,
    fx: &Fixture,
) -> (Entity<CloudPage>, Entity<CloudStore>) {
    cx.update_window(fx.handle.into(), |_, window, cx| {
        // 禁用 GPUI 弹窗入场滑动动画，避免高负载 CI 下 MouseDown/MouseUp 帧间位移导致点击落空
        cx.set_reduce_motion(true);
        // 放大测试窗口以确保宽表格右侧的操作按钮完全落在可视区域内
        window.resize(gpui_kit::size(gpui_kit::px(1600.), gpui_kit::px(960.)));
        window.render_frame(cx);
        window.click("mode-cloud", cx);
        window.render_frame(cx);
        assert_eq!(fx.workbench.read(cx).mode(), Mode::Cloud);
        assert!(
            window.try_find("cloud-page").is_some(),
            "切换到 Mode::Cloud 后应渲染 cloud-page"
        );
    })
    .unwrap();

    let page = cx.update(|cx| {
        fx.workbench
            .read(cx)
            .cloud_page()
            .cloned()
            .expect("cloud page created")
    });
    let store = cx.update(|cx| page.read(cx).store().clone());
    wait_until(cx, "云管理数据初始加载完成", |cx| {
        cx.update(|cx| !store.read(cx).loading)
    });
    render(cx, fx);
    (page, store)
}

/// 构造用于写入测试数据库的云账号输入参数（AK 强制转为确定性纯可见 ASCII，兼容输入校验）。
fn account_input(
    provider: ProviderKind,
    name: &str,
    env: &str,
    regions: &[&str],
    read_only: bool,
) -> AccountInput {
    let hash = name
        .bytes()
        .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
    AccountInput {
        provider,
        name: name.to_string(),
        access_key_id: format!("AK_{}_{:08x}", provider.as_str(), hash),
        access_key_secret: Some(format!("SK_{}_{:08x}_SECRET", provider.as_str(), hash).into()),
        extra: serde_json::json!({}),
        regions: regions.iter().map(|r| (*r).to_string()).collect(),
        env: env.to_string(),
        read_only,
        enabled: true,
        auto_sync_minutes: 0,
    }
}

/// 构造一条多云实例记录（`gone` 需通过二次对账写入）。
#[allow(clippy::too_many_arguments)]
fn cloud_instance(
    account: &CloudAccount,
    region: &str,
    instance_id: &str,
    kind: InstanceKind,
    name: &str,
    public_ip: &str,
    private_ip: &str,
    os: &str,
    status: &str,
    expire_at: String,
) -> CloudInstance {
    CloudInstance {
        account_id: account.id.clone(),
        provider: account.provider,
        account_name: account.name.clone(),
        env: account.env.clone(),
        region: region.to_string(),
        instance_id: instance_id.to_string(),
        kind,
        name: name.to_string(),
        public_ip: public_ip.to_string(),
        private_ip: private_ip.to_string(),
        os: os.to_string(),
        status: status.to_string(),
        instance_type: match kind {
            InstanceKind::Vm => "ecs.c6.large".to_string(),
            InstanceKind::Swas => "swas.s.c2m2s40b1".to_string(),
            InstanceKind::Lighthouse => "lh.c2m4".to_string(),
        },
        zone: format!("{region}-a"),
        charge_type: "PrePaid".to_string(),
        expire_at,
        tags: BTreeMap::from([("env".to_string(), account.env.clone())]),
        gone: false,
        synced_at: "2026-12-04 12:00:00".to_string(),
        linked_host_id: None,
    }
}

/// 生成相对当前 UTC 时间偏移 `days` 天的到期时间字符串（确保 7 天窗口测试不随日期失效）。
fn expire_in_days(days: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::days(days))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// 通过真实键盘事件清空当前聚焦输入框并录入文本。
fn replace_focused_input(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, text: &str) {
    let select_all = if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    };
    window.press(select_all, cx);
    window.press("backspace", cx);
    window.input(text, cx);
}

/// 打开指定的 `Select` 筛选下拉并按键盘方向键确认选中第 `steps` 个后续选项。
fn pick_select_option(
    cx: &mut TestAppContext,
    fx: &Fixture,
    filter_id: &'static str,
    steps: usize,
) {
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.within(filter_id).click("input", cx);
        for _ in 0..steps {
            window.press("down", cx);
        }
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, fx);
}

#[gpui_kit::test]
fn switching_to_cloud_mode_renders_sidebar_and_all_four_tabs(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let (_page, store) = open_cloud_mode(cx, &fx);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        // 校验左侧账号栏与顶部 4 个页签
        for id in [
            "cloud-page",
            "cloud-account-sidebar",
            "cloud-add-account",
            "cloud-account-all",
            "cloud-accounts-empty",
            "cloud-tab-overview",
            "cloud-tab-instances",
            "cloud-tab-lightweight",
            "cloud-tab-operations",
            "cloud-sync",
        ] {
            assert!(window.try_find(id).is_some(), "缺少云管理基础控件: {id}");
        }
        assert_eq!(
            window.find("cloud-sync").disabled(),
            Some(true),
            "无云账号时同步按钮应禁用"
        );

        // 默认处于概览页签
        assert_eq!(store.read(cx).active_tab, CloudTab::Overview);
        for id in [
            "cloud-overview",
            "cloud-stat-total",
            "cloud-stat-running",
            "cloud-stat-stopped",
            "cloud-stat-expiring",
            "cloud-stat-unenrolled",
            "cloud-stat-gone",
            "cloud-stat-error-accounts",
            "cloud-overview-expiring",
            "cloud-overview-errors",
        ] {
            assert!(window.try_find(id).is_some(), "缺少概览控件: {id}");
        }

        // 切换到「实例」页签
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Instances);
        assert!(window.try_find("cloud-instances-table").is_some());
        assert!(window.try_find("cloud-instances-empty").is_some());

        // 切换到「轻量服务器」页签
        window.click("cloud-tab-lightweight", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Lightweight);
        assert!(window.try_find("cloud-instances-table").is_some());
        assert!(window.try_find("cloud-instances-empty").is_some());

        // 切换到「操作记录」页签
        window.click("cloud-tab-operations", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Operations);
        assert!(window.try_find("cloud-operations-list").is_some());
        assert!(window.try_find("cloud-ops-empty").is_some());

        // 切回「概览」页签
        window.click("cloud-tab-overview", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Overview);
        assert!(window.try_find("cloud-overview").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn overview_stats_and_instance_search_and_filters_reflect_multi_cloud_inventory(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let mut ali_id = String::new();
    let mut tx_id = String::new();

    let fx = setup(cx, |core| {
        let acc_ali = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "阿里云-生产",
                "prod",
                &["cn-hangzhou", "cn-shanghai"],
                false,
            ),
        )
        .unwrap();
        let acc_tx = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Tencent,
                "腾讯云-测试",
                "test",
                &["ap-guangzhou"],
                false,
            ),
        )
        .unwrap();
        ali_id = acc_ali.id.clone();
        tx_id = acc_tx.id.clone();

        // 为阿里云账号写入同步异常信息，用于验证异常账号统计与快捷卡片
        ops_cloud::store::update_account_sync_status(
            &core.db,
            &acc_ali.id,
            "2026-12-04 12:00:00",
            Some("DescribeInstances 请求超时"),
        )
        .unwrap();

        let lin_prod = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "i-lin-prod",
            InstanceKind::Vm,
            "prod-web-01",
            "47.98.1.10",
            "10.0.1.10",
            "Ubuntu 22.04",
            "Running",
            expire_in_days(3),
        );
        let win_prod = cloud_instance(
            &acc_ali,
            "cn-shanghai",
            "i-win-prod",
            InstanceKind::Vm,
            "prod-win-01",
            "47.99.2.20",
            "10.0.2.20",
            "Windows Server 2022",
            "Stopped",
            expire_in_days(30),
        );
        let swas_ali = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "swas-ali-01",
            InstanceKind::Swas,
            "ali-swas-edge",
            "47.98.3.30",
            "172.16.0.3",
            "Debian 12",
            "Running",
            expire_in_days(2),
        );
        let gone_vm = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "i-gone-01",
            InstanceKind::Vm,
            "retired-vm",
            "47.98.9.99",
            "10.0.9.99",
            "CentOS 7",
            "Stopped",
            String::new(),
        );

        // 先写入包含 retired-vm 的列表，再在第二次对账时将其省略以触发 gone=true 标记
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ali.id,
            &["cn-hangzhou".into(), "cn-shanghai".into()],
            &[
                lin_prod.clone(),
                win_prod.clone(),
                swas_ali.clone(),
                gone_vm,
            ],
        )
        .unwrap();
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ali.id,
            &["cn-hangzhou".into()],
            &[lin_prod, swas_ali],
        )
        .unwrap();

        let tx_vm = cloud_instance(
            &acc_tx,
            "ap-guangzhou",
            "ins-tx-vm",
            InstanceKind::Vm,
            "tx-api-test",
            "119.29.5.50",
            "10.1.5.50",
            "AlmaLinux 9",
            "Running",
            String::new(),
        );
        let tx_lh = cloud_instance(
            &acc_tx,
            "ap-guangzhou",
            "lhins-tx-01",
            InstanceKind::Lighthouse,
            "tx-lh-dev",
            "119.29.4.40",
            "10.1.4.40",
            "Rocky Linux 9",
            "Stopped",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_tx.id,
            &["ap-guangzhou".into()],
            &[tx_vm.clone(), tx_lh],
        )
        .unwrap();

        // 预先纳管 tx_vm，以构造“已纳管 + 未纳管”混合状态
        ops_cloud::service::enroll_instances(&core.db, &[tx_vm], &EnrollOptions::default())
            .unwrap();
    });

    let (page, store) = open_cloud_mode(cx, &fx);

    // 1. 校验全局概览统计数字与快捷区块
    cx.update(|cx| {
        let stats = store.read(cx).overview_stats();
        assert_eq!(
            stats,
            CloudOverviewStats {
                total_instances: 5,
                running_instances: 3,
                stopped_instances: 2,
                expiring_soon_instances: 2,
                unenrolled_instances: 4,
                gone_instances: 1,
                error_accounts: 1,
            }
        );
    });
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find(("cloud-account-item", 0usize)).is_some());
        assert!(window.try_find(("cloud-account-item", 1usize)).is_some());
        assert!(window
            .try_find(gpui_kit::ElementId::Name(
                format!("exp-jump-{ali_id}-cn-hangzhou-i-lin-prod").into()
            ))
            .is_some());
        assert!(window
            .try_find(gpui_kit::ElementId::Name(
                format!("exp-jump-{ali_id}-cn-hangzhou-swas-ali-01").into()
            ))
            .is_some());
        assert!(window
            .try_find(gpui_kit::ElementId::Name(
                format!("err-sync-{ali_id}").into()
            ))
            .is_some());
        assert!(window
            .try_find(gpui_kit::ElementId::Name(
                format!("err-edit-{ali_id}").into()
            ))
            .is_some());
    })
    .unwrap();

    // 2. 点击左侧腾讯云账号卡片应按账号隔离统计，再点击「全部账号」恢复全局视图
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.selected_account_id.as_deref(), Some(tx_id.as_str()));
        assert_eq!(
            s.overview_stats(),
            CloudOverviewStats {
                total_instances: 2,
                running_instances: 1,
                stopped_instances: 1,
                expiring_soon_instances: 0,
                unenrolled_instances: 1,
                gone_instances: 0,
                error_accounts: 0,
            }
        );
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-account-all", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert!(store.read(cx).selected_account_id.is_none()));

    // 3. 点击概览「即将到期」卡片应跳转到实例页签并激活到期筛选
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-stat-expiring", cx);
        window.render_frame(cx);
        assert!(window.try_find(("cloud-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-row", 1usize)).is_none());
        assert!(window.try_find("cloud-clear-filters").is_some());
    })
    .unwrap();
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.active_tab, CloudTab::Instances);
        assert!(s.expiring_only);
        let ids: Vec<&str> = s
            .filtered_instances(InstanceGroup::Vm)
            .into_iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        assert_eq!(ids, vec!["i-lin-prod"]);
    });

    // 清空筛选后实例页签展示全部 4 台 VM（含 gone 实例），不混入轻量服务器
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-clear-filters", cx);
        window.render_frame(cx);
        for idx in 0..4usize {
            assert!(window.try_find(("cloud-row", idx)).is_some());
        }
        assert!(window.try_find(("cloud-row", 4usize)).is_none());
    })
    .unwrap();

    // 4. 轻量服务器页签仅展示 Swas + Lighthouse（2 条）
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-lightweight", cx);
        window.render_frame(cx);
        assert!(window.try_find(("cloud-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-row", 1usize)).is_some());
        assert!(window.try_find(("cloud-row", 2usize)).is_none());
    })
    .unwrap();

    // 切回实例页签，逐项测试关键词搜索与区域/状态/环境/纳管筛选
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 4a. 关键词搜索
    let search = cx.update(|cx| page.read(cx).search_input().clone());
    cx.update_window(fx.handle.into(), |_, window, cx| {
        search.update(cx, |s, cx| s.focus(window, cx));
        window.input("prod-win", cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, &fx);
    cx.update(|cx| {
        assert_eq!(search.read(cx).value().to_string(), "prod-win");
        assert_eq!(store.read(cx).query, "prod-win");
        let ids: Vec<&str> = store
            .read(cx)
            .filtered_instances(InstanceGroup::Vm)
            .into_iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        assert_eq!(ids, vec!["i-win-prod"]);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find(("cloud-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-row", 1usize)).is_none());
        window.click("cloud-clear-filters", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 4b. 区域筛选（available_regions 排序后第 1 项为 ap-guangzhou）
    pick_select_option(cx, &fx, "cloud-filter-region", 1);
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.region_filter.as_deref(), Some("ap-guangzhou"));
        let ids: Vec<&str> = s
            .filtered_instances(InstanceGroup::Vm)
            .into_iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        assert_eq!(ids, vec!["ins-tx-vm"]);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find(("cloud-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-row", 1usize)).is_none());
        window.click("cloud-clear-filters", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 4c. 状态筛选（"全部状态" 之后第 3 项为 "gone"）
    pick_select_option(cx, &fx, "cloud-filter-status", 3);
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.status_filter.as_deref(), Some("gone"));
        let ids: Vec<&str> = s
            .filtered_instances(InstanceGroup::Vm)
            .into_iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        assert_eq!(ids, vec!["i-gone-01"]);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-clear-filters", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 4d. 环境筛选（available_envs 排序后第 1 项为 "prod"）
    pick_select_option(cx, &fx, "cloud-filter-env", 1);
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.env_filter.as_deref(), Some("prod"));
        assert_eq!(s.filtered_instances(InstanceGroup::Vm).len(), 3);
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-clear-filters", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 4e. 纳管状态筛选（"全部纳管状态" 之后第 1 项为 "enrolled"）
    pick_select_option(cx, &fx, "cloud-filter-enrolled", 1);
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(
            s.enrolled_filter,
            opsbatch_app::cloud::store::EnrolledFilter::Enrolled
        );
        let ids: Vec<&str> = s
            .filtered_instances(InstanceGroup::Vm)
            .into_iter()
            .map(|i| i.instance_id.as_str())
            .collect();
        assert_eq!(ids, vec!["ins-tx-vm"]);
    });
}

#[gpui_kit::test]
fn selecting_and_enrolling_instances_creates_assets_links_and_skips_duplicates(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let fx = setup(cx, |core| {
        let acc = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "阿里云-纳管测试",
                "test",
                &["cn-hangzhou"],
                false,
            ),
        )
        .unwrap();
        let lin = cloud_instance(
            &acc,
            "cn-hangzhou",
            "i-enroll-lin",
            InstanceKind::Vm,
            "web-linux-01",
            "47.100.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        let win = cloud_instance(
            &acc,
            "cn-hangzhou",
            "i-enroll-win",
            InstanceKind::Vm,
            "app-win-01",
            "47.100.1.2",
            "10.0.1.2",
            "Windows Server 2022",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[lin, win],
        )
        .unwrap();
    });

    let (_page, cloud_store) = open_cloud_mode(cx, &fx);
    let assets_store = assets(cx);

    // 切换到实例页签，未勾选前批量纳管按钮禁用
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
        assert_eq!(window.find("cloud-enroll").disabled(), Some(true));
        window.click(("cloud-check", 0usize), cx);
        window.click(("cloud-check", 1usize), cx);
        window.render_frame(cx);
        assert_ne!(
            window.find("cloud-enroll").disabled(),
            Some(true),
            "勾选实例后应启用批量纳管按钮"
        );
    })
    .unwrap();
    cx.update(|cx| assert_eq!(cloud_store.read(cx).selected.len(), 2));

    // 点击纳管打开弹窗并提交（默认按账号/区域建组、Linux 22/root、Windows 3389/Administrator）
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-enroll", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-enroll-dialog").is_some());
        window.click("cloud-enroll-submit", cx);
    })
    .unwrap();

    wait_until(cx, "纳管后的主机已同步到 AssetsStore", |cx| {
        cx.update(|cx| {
            let a = assets_store.read(cx);
            let c = cloud_store.read(cx);
            a.hosts.len() == 2 && !a.loading && !c.loading && c.selected.is_empty()
        })
    });
    render(cx, &fx);

    // 校验 AssetsStore 中主机端口/系统/用户名及自动建组结果
    let (lin_host_id, win_host_id) = cx.update(|cx| {
        let a = assets_store.read(cx);
        assert_eq!(
            a.groups.len(),
            2,
            "ByAccountRegion 应自动创建账号父组与区域子组"
        );
        let lin = a
            .hosts
            .iter()
            .find(|h| h.name == "web-linux-01")
            .expect("linux host enrolled");
        assert_eq!(lin.os, "linux");
        assert_eq!(lin.ip, "47.100.1.1");
        assert_eq!(lin.port, 22);
        assert_eq!(lin.username, "root");

        let win = a
            .hosts
            .iter()
            .find(|h| h.name == "app-win-01")
            .expect("windows host enrolled");
        assert_eq!(win.os, "windows");
        assert_eq!(win.ip, "47.100.1.2");
        assert_eq!(win.port, 3389);
        assert_eq!(win.username, "Administrator");

        let c = cloud_store.read(cx);
        assert!(c.instances.iter().all(|inst| inst.linked_host_id.is_some()));
        (lin.id.clone(), win.id.clone())
    });

    // 校验数据库 cloud_host_links 表已正确写入关联记录
    let links: Vec<(String, String, i64)> = {
        let conn = fx.ctx.db.pool.get().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT host_id, instance_id, follow_ip FROM cloud_host_links ORDER BY instance_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        links,
        vec![
            (lin_host_id, "i-enroll-lin".to_string(), 1),
            (win_host_id, "i-enroll-win".to_string(), 1),
        ]
    );

    // 校验行内「纳管」按钮已隐藏、「连接」按钮已启用，并测试重复纳管自动跳过
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find("cloud-enroll-dialog").is_none());
        assert!(window.try_find(("cloud-row-enroll", 0usize)).is_none());
        assert!(window.try_find(("cloud-row-enroll", 1usize)).is_none());
        assert_ne!(
            window.find(("cloud-connect", 0usize)).disabled(),
            Some(true)
        );

        window.click("cloud-select-all", cx);
        window.render_frame(cx);
        window.click("cloud-enroll", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-enroll-dialog").is_some());
        window.click("cloud-enroll-submit", cx);
    })
    .unwrap();
    wait_until(cx, "重复纳管弹窗关闭且数据未重复", |cx| {
        cx.update(|cx| !cloud_store.read(cx).loading && cloud_store.read(cx).selected.is_empty())
    });
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-enroll-dialog").is_none());
    })
    .unwrap();
    cx.update(|cx| assert_eq!(assets_store.read(cx).hosts.len(), 2));

    // 直接调用服务层再次校验重复纳管报告中的跳过计数
    let cached = cx.update(|cx| cloud_store.read(cx).instances.clone());
    let report =
        ops_cloud::service::enroll_instances(&fx.ctx.db, &cached, &EnrollOptions::default())
            .unwrap();
    assert_eq!(report.created_count, 0);
    assert_eq!(report.skipped_existing_link, 2);
}

#[gpui_kit::test]
fn read_only_account_disables_write_buttons_and_records_blocked_audit(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ro_account_id = String::new();

    let fx = setup(cx, |core| {
        let acc = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "只读账号",
                "test",
                &["cn-hangzhou"],
                true,
            ),
        )
        .unwrap();
        ro_account_id = acc.id.clone();

        let running_vm = cloud_instance(
            &acc,
            "cn-hangzhou",
            "i-ro-run",
            InstanceKind::Vm,
            "ro-running",
            "47.101.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        let stopped_vm = cloud_instance(
            &acc,
            "cn-hangzhou",
            "i-ro-stop",
            InstanceKind::Vm,
            "ro-stopped",
            "47.101.1.2",
            "10.0.1.2",
            "Ubuntu 22.04",
            "Stopped",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[running_vm, stopped_vm],
        )
        .unwrap();
    });

    let (_page, store) = open_cloud_mode(cx, &fx);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        use gpui_kit::component::WindowExt as _;

        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);

        // 只读账号下行级启/停/重启按钮必须全部禁用
        for row in 0..2usize {
            assert_eq!(window.find(("cloud-row-start", row)).disabled(), Some(true));
            assert_eq!(window.find(("cloud-row-stop", row)).disabled(), Some(true));
            assert_eq!(
                window.find(("cloud-row-reboot", row)).disabled(),
                Some(true)
            );
        }

        // 勾选只读实例后，工具栏批量写操作按钮也必须禁用且点击不弹确认框
        window.click("cloud-select-all", cx);
        window.render_frame(cx);
        assert_eq!(window.find("cloud-batch-start").disabled(), Some(true));
        assert_eq!(window.find("cloud-batch-stop").disabled(), Some(true));
        assert_eq!(window.find("cloud-batch-reboot").disabled(), Some(true));
        window.click("cloud-batch-stop", cx);
        window.render_frame(cx);
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
    cx.update(|cx| assert!(store.read(cx).all_selected_read_only()));

    // 混合勾选「已失联的可写实例」与「在线只读实例」时，all_selected_read_only 仍应判定为只读并禁用工具栏按钮
    let gone_writable_acc = ops_cloud::service::create_account(
        &fx.ctx.db,
        account_input(
            ProviderKind::Tencent,
            "可写账号",
            "test",
            &["ap-guangzhou"],
            false,
        ),
    )
    .unwrap();
    let gone_inst = cloud_instance(
        &gone_writable_acc,
        "ap-guangzhou",
        "ins-rw-gone",
        InstanceKind::Vm,
        "rw-gone",
        "119.29.9.9",
        "10.1.9.9",
        "Ubuntu 22.04",
        "Stopped",
        String::new(),
    );
    ops_cloud::store::upsert_instances_and_reconcile(
        &fx.ctx.db,
        &gone_writable_acc.id,
        &["ap-guangzhou".into()],
        &[gone_inst],
    )
    .unwrap();
    ops_cloud::store::upsert_instances_and_reconcile(
        &fx.ctx.db,
        &gone_writable_acc.id,
        &["ap-guangzhou".into()],
        &[],
    )
    .unwrap();
    cx.update(|cx| store.update(cx, |s, cx| s.reload(cx)));
    wait_until(cx, "混合账号重载完成", |cx| {
        cx.update(|cx| store.read(cx).instances.len() == 3 && !store.read(cx).loading)
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-select-all", cx);
        window.render_frame(cx);
        assert_eq!(window.find("cloud-batch-stop").disabled(), Some(true));
    })
    .unwrap();
    cx.update(|cx| assert!(store.read(cx).all_selected_read_only()));

    // 服务层直接拦截只读写操作并落库 status="blocked" 审计记录
    let err = ops_cloud::service::execute_instance_action(
        &fx.ctx.db,
        &ro_account_id,
        "cn-hangzhou",
        InstanceKind::Vm,
        &["i-ro-run".into()],
        InstanceAction::Stop,
        "ui",
    )
    .unwrap_err();
    assert!(
        matches!(err, CloudError::ReadOnlyBlocked(_)),
        "只读账号应返回 ReadOnlyBlocked，实际为: {err:?}"
    );

    let ops = ops_cloud::service::list_operations(&fx.ctx.db, Some(&ro_account_id), 20).unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].status, "blocked");
    assert_eq!(ops[0].action, "stop");
    assert_eq!(ops[0].resource_id, "i-ro-run");
    assert_eq!(ops[0].source, "ui");

    // 刷新操作记录页签，确认界面正确渲染该 blocked 记录
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-operations", cx);
        window.render_frame(cx);
        window.click("cloud-ops-refresh", cx);
    })
    .unwrap();
    wait_until(cx, "只读拦截审计已加载到页面", |cx| {
        cx.update(|cx| store.read(cx).operations.len() == 1)
    });
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find(("cloud-op-row", 0usize)).is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn prod_account_requires_typed_confirmation_for_stop_and_reboot(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = setup(cx, |core| {
        let prod_en = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "A-核心生产",
                "prod",
                &["cn-hangzhou"],
                false,
            ),
        )
        .unwrap();
        let prod_zh = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Tencent,
                "B-中文生产",
                "生产",
                &["ap-guangzhou"],
                false,
            ),
        )
        .unwrap();

        let en_1 = cloud_instance(
            &prod_en,
            "cn-hangzhou",
            "i-prod-1",
            InstanceKind::Vm,
            "prod-api-01",
            "47.102.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        let en_2 = cloud_instance(
            &prod_en,
            "cn-hangzhou",
            "i-prod-2",
            InstanceKind::Vm,
            "prod-api-02",
            "47.102.1.2",
            "10.0.1.2",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &prod_en.id,
            &["cn-hangzhou".into()],
            &[en_1, en_2],
        )
        .unwrap();

        let zh_1 = cloud_instance(
            &prod_zh,
            "ap-guangzhou",
            "ins-prod-zh",
            InstanceKind::Vm,
            "核心支付节点",
            "119.29.8.8",
            "10.2.8.8",
            "Rocky Linux 9",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &prod_zh.id,
            &["ap-guangzhou".into()],
            &[zh_1],
        )
        .unwrap();
    });

    let (_page, store) = open_cloud_mode(cx, &fx);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);

        // 1. env="prod" 单台停止：需精确输入实例名 prod-api-01
        window.click(("cloud-row-stop", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_some());
        assert_eq!(window.find("cloud-confirm-ok").disabled(), Some(true));

        window.input("prod-api-wrong", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("cloud-confirm-ok").disabled(),
            Some(true),
            "输入不匹配时确认按钮必须保持禁用"
        );

        replace_focused_input(window, cx, "prod-api-01");
        window.render_frame(cx);
        assert_ne!(
            window.find("cloud-confirm-ok").disabled(),
            Some(true),
            "输入正确实例名后确认按钮应启用"
        );
        window.click("cloud-confirm-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_none());

        // 2. env="生产" 单台重启：同样弹出强确认并要求输入中文实例名
        window.click(("cloud-row-reboot", 2usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_some());
        assert_eq!(window.find("cloud-confirm-ok").disabled(), Some(true));
        window.input("错误节点", cx);
        window.render_frame(cx);
        assert_eq!(window.find("cloud-confirm-ok").disabled(), Some(true));
        replace_focused_input(window, cx, "核心支付节点");
        window.render_frame(cx);
        assert_ne!(window.find("cloud-confirm-ok").disabled(), Some(true));
        window.click("cloud-confirm-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_none());

        // 3. 生产环境批量重启（2 台实例）：要求精确输入 CONFIRM
        window.click(("cloud-account-item", 0usize), cx);
        window.render_frame(cx);
        window.click("cloud-select-all", cx);
        window.render_frame(cx);
        window.click("cloud-batch-reboot", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_some());
        assert_eq!(window.find("cloud-confirm-ok").disabled(), Some(true));

        window.input("prod-api-01", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("cloud-confirm-ok").disabled(),
            Some(true),
            "批量危险操作输入单个实例名不应放行"
        );

        replace_focused_input(window, cx, "CONFIRM");
        window.render_frame(cx);
        assert_ne!(
            window.find("cloud-confirm-ok").disabled(),
            Some(true),
            "输入 CONFIRM 后批量危险操作确认按钮应启用"
        );
        window.click("cloud-confirm-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-prod-confirm-dialog").is_none());
    })
    .unwrap();
    let _ = store;
}

#[gpui_kit::test]
fn operations_tab_renders_persisted_audit_rows_and_refreshes(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ali_id = String::new();
    let mut aws_id = String::new();

    let fx = setup(cx, |core| {
        let acc_ali = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "阿里云审计",
                "test",
                &["cn-hangzhou"],
                false,
            ),
        )
        .unwrap();
        let acc_aws = ops_cloud::service::create_account(
            &core.db,
            account_input(ProviderKind::Aws, "AWS审计", "prod", &["us-east-1"], true),
        )
        .unwrap();
        ali_id = acc_ali.id.clone();
        aws_id = acc_aws.id.clone();

        ops_cloud::store::record_operation(
            &core.db,
            NewCloudOperation {
                account_id: acc_ali.id.clone(),
                region: "cn-hangzhou".into(),
                resource_id: "i-ali-1".into(),
                action: "start".into(),
                params: serde_json::json!({"kind": "vm"}),
                status: "success".into(),
                request_id: "req-1001".into(),
                error: String::new(),
                source: "ui".into(),
            },
        )
        .unwrap();
        ops_cloud::store::record_operation(
            &core.db,
            NewCloudOperation {
                account_id: acc_aws.id.clone(),
                region: "us-east-1".into(),
                resource_id: "i-aws-2".into(),
                action: "stop".into(),
                params: serde_json::json!({"kind": "vm"}),
                status: "blocked".into(),
                request_id: String::new(),
                error: "只读账号拦截".into(),
                source: "ai".into(),
            },
        )
        .unwrap();
        ops_cloud::store::record_operation(
            &core.db,
            NewCloudOperation {
                account_id: acc_ali.id,
                region: "cn-hangzhou".into(),
                resource_id: "i-ali-3".into(),
                action: "reboot".into(),
                params: serde_json::json!({"kind": "vm"}),
                status: "failed".into(),
                request_id: "req-1003".into(),
                error: "API throttled".into(),
                source: "cli".into(),
            },
        )
        .unwrap();
    });

    let (_page, store) = open_cloud_mode(cx, &fx);

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-operations", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-operations-list").is_some());
        assert!(window.try_find("cloud-ops-empty").is_none());
        for idx in 0..3usize {
            assert!(
                window.try_find(("cloud-op-row", idx)).is_some(),
                "应渲染第 {idx} 条 cloud_operations 审计记录"
            );
        }
        assert!(window.try_find(("cloud-op-row", 3usize)).is_none());
    })
    .unwrap();

    // 新增一条数据库审计记录后，点击刷新按钮应增量渲染到列表中
    ops_cloud::store::record_operation(
        &fx.ctx.db,
        NewCloudOperation {
            account_id: aws_id.clone(),
            region: "us-east-1".into(),
            resource_id: "i-aws-4".into(),
            action: "start".into(),
            params: serde_json::json!({"kind": "vm"}),
            status: "blocked".into(),
            request_id: String::new(),
            error: "只读保护再次拦截".into(),
            source: "ui".into(),
        },
    )
    .unwrap();

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-ops-refresh", cx);
    })
    .unwrap();
    wait_until(cx, "操作记录刷新后达到 4 条", |cx| {
        cx.update(|cx| store.read(cx).operations.len() == 4)
    });
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find(("cloud-op-row", 3usize)).is_some());

        // 选中特定账号后，操作记录列表按账号过滤为对应子集（ali_id 拥有 2 条）
        window.click(("cloud-account-item", 0usize), cx);
    })
    .unwrap();
    wait_until(cx, "按阿里云账号过滤操作记录", |cx| {
        cx.update(|cx| {
            let s = store.read(cx);
            s.selected_account_id.as_deref() == Some(ali_id.as_str()) && s.operations.len() == 2
        })
    });
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find(("cloud-op-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-op-row", 1usize)).is_some());
        assert!(window.try_find(("cloud-op-row", 2usize)).is_none());

        window.click("cloud-account-all", cx);
    })
    .unwrap();
    wait_until(
        cx,
        "切回全部账号恢复全部 4 条审计记录",
        |cx| cx.update(|cx| store.read(cx).operations.len() == 4),
    );
}

#[gpui_kit::test]
fn account_dialog_validates_creates_copies_policy_and_preserves_secret_on_edit(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let (_page, store) = open_cloud_mode(cx, &fx);

    // 1. 点击左侧「添加」按钮打开账号弹窗：空表单直接保存失败不关闭，点击复制策略可写入剪贴板
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-add-account", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-account-dialog").is_some(),
            "必填校验未通过时弹窗不得关闭"
        );
        window.click("cloud-account-copy-policy", cx);
        window.click("cloud-account-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_none());
    })
    .unwrap();
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert!(
        copied
            .as_deref()
            .is_some_and(|text| text.contains("ecs:DescribeInstances")),
        "最小权限策略应复制到剪贴板: {copied:?}"
    );

    // 2. 通过 AccountDialog::open 创建账号并校验区域芯片、只读开关与 Keychain 落库
    let dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            opsbatch_app::cloud::account_dialog::AccountDialog::open(
                store.clone(),
                None,
                window,
                cx,
            )
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let (name, ak, sk) = {
            let d = dlg.read(cx);
            (d.name_input.clone(), d.ak_input.clone(), d.sk_input.clone())
        };
        name.update(cx, |s, cx| {
            s.set_value("新阿里云账号".to_string(), window, cx)
        });
        ak.update(cx, |s, cx| s.set_value("AK_NEW_UI".to_string(), window, cx));
        sk.update(cx, |s, cx| {
            s.set_value("SK_NEW_UI_SECRET".to_string(), window, cx)
        });
        window.click(("cloud-region-chip", 1usize), cx);
        window.click("cloud-account-readonly", cx);
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(
        cx,
        "新建云账号保存到数据库并重载到 Store",
        |cx| cx.update(|cx| store.read(cx).accounts.len() == 1 && !store.read(cx).loading),
    );
    render(cx, &fx);

    let created = cx.update(|cx| store.read(cx).accounts[0].clone());
    assert_eq!(created.name, "新阿里云账号");
    assert!(created.read_only);
    assert_eq!(
        created.regions,
        vec!["cn-hangzhou".to_string(), "cn-shanghai".to_string()]
    );
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &created.id)
            .unwrap()
            .access_key_secret,
        "SK_NEW_UI_SECRET"
    );

    // 3. 编辑账号时 Secret 留空保存，应保留原加密密钥不被清空
    let edit_dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            opsbatch_app::cloud::account_dialog::AccountDialog::open(
                store.clone(),
                Some(created.clone()),
                window,
                cx,
            )
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert_eq!(
            edit_dlg.read(cx).sk_input.read(cx).value().to_string(),
            "",
            "编辑模式下不得回填明文密钥"
        );
        let name = edit_dlg.read(cx).name_input.clone();
        name.update(cx, |s, cx| {
            s.set_value("新阿里云账号-已改名".to_string(), window, cx)
        });
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "编辑云账号名称更新完成", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .accounts
                .first()
                .is_some_and(|a| a.name == "新阿里云账号-已改名")
                && !store.read(cx).loading
        })
    });
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &created.id)
            .unwrap()
            .access_key_secret,
        "SK_NEW_UI_SECRET",
        "Secret 留空编辑时必须保留原密钥"
    );
}

#[gpui_kit::test]
fn security_groups_and_storage_tabs_render_and_enforce_read_only_protection(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let mut rw_acc_id = String::new();
    let mut ro_acc_id = String::new();

    let fx = setup(cx, |core| {
        let acc_rw = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "A-可写账号",
                "test",
                &["cn-hangzhou"],
                false,
            ),
        )
        .unwrap();
        let acc_ro = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Tencent,
                "B-只读账号",
                "test",
                &["ap-guangzhou"],
                true,
            ),
        )
        .unwrap();
        rw_acc_id = acc_rw.id.clone();
        ro_acc_id = acc_ro.id.clone();

        let inst_rw = cloud_instance(
            &acc_rw,
            "cn-hangzhou",
            "i-sg-rw",
            InstanceKind::Vm,
            "sg-rw-node",
            "47.110.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        let inst_ro = cloud_instance(
            &acc_ro,
            "ap-guangzhou",
            "ins-sg-ro",
            InstanceKind::Vm,
            "sg-ro-node",
            "119.29.1.2",
            "10.1.1.2",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_rw.id,
            &["cn-hangzhou".into()],
            &[inst_rw],
        )
        .unwrap();
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ro.id,
            &["ap-guangzhou".into()],
            &[inst_ro],
        )
        .unwrap();
    });

    let (page, store) = open_cloud_mode(cx, &fx);

    // 注入安全组、入站规则、临时放行规则、云盘与快照测试数据
    let rw_key = (
        rw_acc_id.clone(),
        "cn-hangzhou".to_string(),
        "i-sg-rw".to_string(),
    );
    let ro_key = (
        ro_acc_id.clone(),
        "ap-guangzhou".to_string(),
        "ins-sg-ro".to_string(),
    );

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(rw_key.clone()), cx);
            s.set_security_groups_for_test(
                vec![SecurityGroup {
                    id: "sg-rw-default".into(),
                    name: "默认安全组".into(),
                    description: "SSH 与 Web 入站控制".into(),
                    rules: vec![
                        SecurityGroupRule {
                            direction: "ingress".into(),
                            protocol: "tcp".into(),
                            port_range: "22/22".into(),
                            cidr: "203.0.113.1/32".into(),
                            policy: "accept".into(),
                            description: "SSH".into(),
                        },
                        SecurityGroupRule {
                            direction: "ingress".into(),
                            protocol: "tcp".into(),
                            port_range: "443/443".into(),
                            cidr: "0.0.0.0/0".into(),
                            policy: "accept".into(),
                            description: "HTTPS".into(),
                        },
                    ],
                }],
                cx,
            );
            s.set_temp_rules_for_test(
                vec![
                    TempSecurityRule {
                        id: "tr-rw".into(),
                        account_id: rw_acc_id.clone(),
                        region: "cn-hangzhou".into(),
                        instance_id: "i-sg-rw".into(),
                        security_group_id: "sg-rw-default".into(),
                        direction: "ingress".into(),
                        protocol: "tcp".into(),
                        port_range: "22/22".into(),
                        cidr: "203.0.113.88/32".into(),
                        description: "临时SSH".into(),
                        expires_at: "2026-12-06 12:00:00".into(),
                        revoked: false,
                        revoked_at: None,
                        created_at: "2026-12-05 00:00:00".into(),
                    },
                    TempSecurityRule {
                        id: "tr-ro".into(),
                        account_id: ro_acc_id.clone(),
                        region: "ap-guangzhou".into(),
                        instance_id: "ins-sg-ro".into(),
                        security_group_id: "sg-ro-default".into(),
                        direction: "ingress".into(),
                        protocol: "tcp".into(),
                        port_range: "3389/3389".into(),
                        cidr: "203.0.113.99/32".into(),
                        description: "只读临时规则".into(),
                        expires_at: String::new(),
                        revoked: false,
                        revoked_at: None,
                        created_at: "2026-12-05 00:00:00".into(),
                    },
                ],
                cx,
            );
            s.set_disks_for_test(
                vec![
                    CloudDisk {
                        disk_id: "d-sys-01".into(),
                        name: "系统盘".into(),
                        size_gb: 50,
                        category: "cloud_essd".into(),
                        disk_type: "system".into(),
                        status: "In_use".into(),
                        instance_id: "i-sg-rw".into(),
                        region: "cn-hangzhou".into(),
                        zone: "cn-hangzhou-a".into(),
                        encrypted: true,
                    },
                    CloudDisk {
                        disk_id: "d-data-02".into(),
                        name: "业务数据盘".into(),
                        size_gb: 200,
                        category: "cloud_essd".into(),
                        disk_type: "data".into(),
                        status: "In_use".into(),
                        instance_id: "i-sg-rw".into(),
                        region: "cn-hangzhou".into(),
                        zone: "cn-hangzhou-a".into(),
                        encrypted: false,
                    },
                ],
                cx,
            );
            s.set_snapshots_for_test(
                vec![CloudSnapshot {
                    snapshot_id: "s-snap-01".into(),
                    name: "上线前备份".into(),
                    disk_id: "d-sys-01".into(),
                    size_gb: 50,
                    status: "accomplished".into(),
                    progress: "100%".into(),
                    created_at: "2026-12-05 00:00:00".into(),
                    region: "cn-hangzhou".into(),
                }],
                cx,
            );
        });
    });
    cx.run_until_parked();
    render(cx, &fx);

    // 1. 切换到「安全组」页签并校验渲染、端口/TTL 切换与只读保护
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-security-groups", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::SecurityGroups);
        for id in [
            "cloud-security-groups",
            "cloud-sg-instance-select",
            "cloud-sg-refresh",
            "cloud-sg-quick-allow",
            "cloud-sg-group-select",
            "cloud-sg-port-22",
            "cloud-sg-port-3389",
            "cloud-sg-port-custom",
            "cloud-sg-port-input",
            "cloud-sg-ttl-1h",
            "cloud-sg-ttl-4h",
            "cloud-sg-ttl-24h",
            "cloud-sg-cidr-input",
            "cloud-sg-detect-ip",
            "cloud-sg-allow-btn",
            "cloud-temp-rules-section",
            "cloud-sg-list",
        ] {
            assert!(window.try_find(id).is_some(), "安全组页签缺少控件: {id}");
        }
        assert!(window.try_find(("cloud-sg-card", 0usize)).is_some());
        assert!(window.try_find(("cloud-sg-rule", 0usize)).is_some());
        assert!(window.try_find(("cloud-sg-rule", 1usize)).is_some());
        assert!(window.try_find(("cloud-temp-rule-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-temp-rule-row", 1usize)).is_some());

        // 端口快捷按钮：切换 3389 自动填值，再切 22 填回 22，切自定义可编辑
        window.click("cloud-sg-port-3389", cx);
        window.render_frame(cx);
        assert_eq!(
            page.read(cx).sg_port_input.read(cx).value().to_string(),
            "3389"
        );
        window.click("cloud-sg-port-22", cx);
        window.render_frame(cx);
        assert_eq!(
            page.read(cx).sg_port_input.read(cx).value().to_string(),
            "22"
        );
        window.click("cloud-sg-port-custom", cx);
        window.click("cloud-sg-ttl-1h", cx);
        window.click("cloud-sg-ttl-24h", cx);
        window.render_frame(cx);

        // 可写目标实例下：放行按钮启用；第 0 条（可写）撤销启用，第 1 条（只读）撤销禁用
        assert_ne!(window.find("cloud-sg-allow-btn").disabled(), Some(true));
        assert_ne!(
            window.find(("cloud-temp-rule-revoke", 0usize)).disabled(),
            Some(true)
        );
        assert_eq!(
            window.find(("cloud-temp-rule-revoke", 1usize)).disabled(),
            Some(true),
            "只读账号下的临时规则撤销按钮必须禁用"
        );
    })
    .unwrap();

    // 切换目标实例到只读账号实例：安全组放行按钮必须禁用
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(ro_key.clone()), cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert_eq!(
            window.find("cloud-sg-allow-btn").disabled(),
            Some(true),
            "只读账号实例下「一键放行本机 IP」按钮必须禁用"
        );
    })
    .unwrap();

    // 2. 切换到「云盘/快照」页签：验证只读账号禁用「打快照」，可写账号启用并可打开弹窗
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-storage", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Storage);
        for id in [
            "cloud-storage",
            "cloud-storage-instance-select",
            "cloud-storage-refresh",
            "cloud-disks-section",
            "cloud-snapshots-section",
        ] {
            assert!(window.try_find(id).is_some(), "云盘/快照页签缺少控件: {id}");
        }
        assert!(window.try_find(("cloud-disk-row", 0usize)).is_some());
        assert!(window.try_find(("cloud-disk-row", 1usize)).is_some());
        assert!(window.try_find(("cloud-snapshot-row", 0usize)).is_some());
        assert_eq!(
            window.find(("cloud-disk-snapshot", 0usize)).disabled(),
            Some(true),
            "只读账号下云盘打快照按钮必须禁用"
        );
        assert_eq!(
            window.find(("cloud-disk-snapshot", 1usize)).disabled(),
            Some(true),
            "只读账号下云盘打快照按钮必须禁用"
        );
    })
    .unwrap();

    // 切回可写实例，验证打快照按钮启用且点击弹出备注名输入弹窗
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(rw_key), cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert_ne!(
            window.find(("cloud-disk-snapshot", 0usize)).disabled(),
            Some(true)
        );
        window.click(("cloud-disk-snapshot", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-snapshot-dialog").is_some());
        assert!(window.try_find("cloud-snapshot-name-input").is_some());
        window.click("cloud-snapshot-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-snapshot-dialog").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn csv_export_writes_bom_rfc4180_content_to_resolved_writable_dir(cx: &mut TestAppContext) {
    let _s = serial();
    let candidate_dirs = candidate_csv_export_dirs();
    assert!(
        !candidate_dirs.is_empty(),
        "应返回至少一个候选 CSV 导出目录"
    );

    let fx = setup(cx, |core| {
        let acc = ops_cloud::service::create_account(
            &core.db,
            account_input(
                ProviderKind::Aliyun,
                "阿里云-导出测试",
                "prod",
                &["cn-hangzhou"],
                false,
            ),
        )
        .unwrap();
        let mut inst = cloud_instance(
            &acc,
            "cn-hangzhou",
            "i-csv-01",
            InstanceKind::Vm,
            "web, \"prod\"",
            "47.100.8.8",
            "10.0.8.8",
            "Ubuntu 22.04",
            "Running",
            "2026-12-31T00:00:00Z".into(),
        );
        inst.tags.insert("owner".into(), "ops-team".into());
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[inst],
        )
        .unwrap();
    });

    let (_page, store) = open_cloud_mode(cx, &fx);
    let export_dir =
        std::env::temp_dir().join(format!("opsbatch-csv-test-{}", uuid::Uuid::new_v4()));
    let export_dir_for_store = export_dir.clone();

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_export_dir_for_test(Some(export_dir_for_store), cx);
        });
    });

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-export-csv").is_some());
        assert_ne!(window.find("cloud-export-csv").disabled(), Some(true));
        window.click("cloud-export-csv", cx);
    })
    .unwrap();

    wait_until(cx, "CSV 文件导出完成", |cx| {
        cx.update(|cx| store.read(cx).last_exported_csv_path.is_some())
    });

    let csv_path = cx
        .update(|cx| store.read(cx).last_exported_csv_path.clone())
        .expect("exported path recorded");
    assert!(csv_path.starts_with(&export_dir));
    assert_eq!(csv_path.extension().and_then(|e| e.to_str()), Some("csv"));

    let raw = std::fs::read_to_string(&csv_path).expect("read exported csv");
    assert!(raw.starts_with('\u{FEFF}'), "CSV 必须以 UTF-8 BOM 开头");
    let without_bom = raw.trim_start_matches('\u{FEFF}');
    let mut lines = without_bom.lines();
    let header = lines.next().expect("csv header");
    assert!(header.starts_with("account_id,account_name,provider,env,region,instance_id"));
    let row = lines.next().expect("csv data row");
    assert!(row.contains("i-csv-01"));
    assert!(
        row.contains("\"web, \"\"prod\"\"\""),
        "含逗号与双引号的实例名称应符合 RFC 4180 转义: {row}"
    );

    let _ = std::fs::remove_dir_all(&export_dir);
}

#[gpui_kit::test]
fn account_dialog_persists_auto_sync_minutes_and_scheduler_dedups_expiring_alerts(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let (_page, store) = open_cloud_mode(cx, &fx);

    // 1. AccountDialog 校验 auto_sync_minutes 非法值拦下，合法整数 15 成功落库
    let dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            opsbatch_app::cloud::account_dialog::AccountDialog::open(
                store.clone(),
                None,
                window,
                cx,
            )
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find("cloud-account-auto-sync").is_some());
        let (name, ak, sk, auto_sync) = {
            let d = dlg.read(cx);
            (
                d.name_input.clone(),
                d.ak_input.clone(),
                d.sk_input.clone(),
                d.auto_sync_input.clone(),
            )
        };
        name.update(cx, |s, cx| s.set_value("定时同步测试账号", window, cx));
        ak.update(cx, |s, cx| s.set_value("AK_SYNC", window, cx));
        sk.update(cx, |s, cx| s.set_value("SK_SYNC_SECRET", window, cx));
        auto_sync.update(cx, |s, cx| s.set_value("-5", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-account-dialog").is_some(),
            "负数定时同步间隔应被校验拦截"
        );

        auto_sync.update(cx, |s, cx| s.set_value("15", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();

    wait_until(cx, "带定时同步间隔的账号已保存", |cx| {
        cx.update(|cx| store.read(cx).accounts.len() == 1 && !store.read(cx).loading)
    });
    let acc = cx.update(|cx| store.read(cx).accounts[0].clone());
    assert_eq!(acc.auto_sync_minutes, 15);

    // 2. 验证 tray::set_tooltip 在无托盘测试环境下安全忽略不崩溃
    cx.update(|cx| {
        opsbatch_app::tray::set_tooltip("OpsBatch - test", cx);
    });

    // 3. 验证 scheduler::run_cloud_tick 到期实例托盘提醒与日志去重
    let inst = cloud_instance(
        &acc,
        "cn-hangzhou",
        "i-expiring-sched",
        InstanceKind::Vm,
        "expiring-node",
        "47.1.2.3",
        "10.0.2.3",
        "Linux",
        "Running",
        expire_in_days(2),
    );
    ops_cloud::store::upsert_instances_and_reconcile(
        &fx.ctx.db,
        &acc.id,
        &["cn-hangzhou".into()],
        &[inst],
    )
    .unwrap();

    let mut sig = None;
    let tick1 = run_cloud_tick(&fx.ctx.core, &mut sig);
    assert_eq!(tick1.expiring_count, 1);
    assert!(tick1.logged_expiring);
    assert_ne!(tick1.tooltip, DEFAULT_TRAY_TOOLTIP);

    let tick2 = run_cloud_tick(&fx.ctx.core, &mut sig);
    assert_eq!(tick2.expiring_count, 1);
    assert!(!tick2.logged_expiring);
}

/// 构造适配不同 `AuthFieldMode` 云厂商的测试账号输入参数。
fn provider_account_input(
    provider: ProviderKind,
    name: &str,
    env: &str,
    regions: &[&str],
) -> AccountInput {
    match provider.auth_field_mode() {
        AuthFieldMode::AkSk | AuthFieldMode::AkSkWithProject => {
            account_input(provider, name, env, regions, false)
        }
        AuthFieldMode::GcpServiceAccount => AccountInput {
            provider,
            name: name.to_string(),
            access_key_id: String::new(),
            access_key_secret: Some(
                serde_json::json!({
                    "type": "service_account",
                    "project_id": "test-gcp-project",
                    "client_email": "ops@test-gcp-project.iam.gserviceaccount.com",
                    "private_key": "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKY=\n-----END PRIVATE KEY-----\n"
                })
                .to_string()
                .into(),
            ),
            extra: serde_json::json!({"project_id": "test-gcp-project"}),
            regions: regions.iter().map(|r| (*r).to_string()).collect(),
            env: env.to_string(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 0,
        },
        AuthFieldMode::AzureServicePrincipal => AccountInput {
            provider,
            name: name.to_string(),
            access_key_id: String::new(),
            access_key_secret: Some("azure-client-secret-test".to_string().into()),
            extra: serde_json::json!({
                "tenant_id": "11111111-1111-1111-1111-111111111111",
                "subscription_id": "22222222-2222-2222-2222-222222222222",
                "client_id": "33333333-3333-3333-3333-333333333333"
            }),
            regions: regions.iter().map(|r| (*r).to_string()).collect(),
            env: env.to_string(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 0,
        },
        AuthFieldMode::BearerToken => AccountInput {
            provider,
            name: name.to_string(),
            access_key_id: String::new(),
            access_key_secret: Some(format!("TOKEN_{}_SECRET", name).into()),
            extra: serde_json::json!({}),
            regions: regions.iter().map(|r| (*r).to_string()).collect(),
            env: env.to_string(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 0,
        },
    }
}

/// 校验当前 `AccountDialog` 渲染出的鉴权控件是否与指定厂商的 `AuthFieldMode` 精确一致。
fn assert_auth_fields_for_provider(window: &gpui_kit::Window, provider: ProviderKind) {
    let mode = provider.auth_field_mode();
    let has_ak = window.try_find("cloud-account-ak").is_some();
    let has_sk = window.try_find("cloud-account-sk").is_some();
    let has_project = window.try_find("cloud-account-project-id").is_some();
    let has_sa_json = window.try_find("cloud-account-sa-json").is_some();
    let has_tenant = window.try_find("cloud-account-tenant-id").is_some();
    let has_sub = window.try_find("cloud-account-subscription-id").is_some();
    let has_client = window.try_find("cloud-account-client-id").is_some();
    let has_client_sec = window.try_find("cloud-account-client-secret").is_some();
    let has_token = window.try_find("cloud-account-api-token").is_some();

    match mode {
        AuthFieldMode::AkSk => {
            assert!(has_ak && has_sk, "{provider} 应展示 AK/SK");
            assert!(!has_project && !has_sa_json && !has_tenant && !has_token);
        }
        AuthFieldMode::AkSkWithProject => {
            assert!(
                has_ak && has_sk && has_project,
                "{provider} 应展示 AK/SK/Project ID"
            );
            assert!(!has_sa_json && !has_tenant && !has_token);
        }
        AuthFieldMode::GcpServiceAccount => {
            assert!(
                has_project && has_sa_json,
                "{provider} 应展示 Project ID 与 SA JSON"
            );
            assert!(!has_ak && !has_sk && !has_tenant && !has_token);
        }
        AuthFieldMode::AzureServicePrincipal => {
            assert!(
                has_tenant && has_sub && has_client && has_client_sec,
                "{provider} 应展示 Azure 服务主体四元组"
            );
            assert!(!has_ak && !has_sk && !has_project && !has_sa_json && !has_token);
        }
        AuthFieldMode::BearerToken => {
            assert!(has_token, "{provider} 应展示 API Token");
            assert!(!has_ak && !has_sk && !has_project && !has_sa_json && !has_tenant);
        }
    }
}

/// 通过界面下拉组件按位置选中目标厂商。
fn select_provider_by_index(
    cx: &mut TestAppContext,
    fx: &Fixture,
    dlg: &Entity<AccountDialog>,
    target_provider: ProviderKind,
) {
    let target_idx = ProviderKind::ALL
        .iter()
        .position(|p| *p == target_provider)
        .expect("provider in ALL");
    let current_idx = cx.update(|cx| {
        let cur = dlg.read(cx).selected_provider();
        ProviderKind::ALL.iter().position(|p| *p == cur).unwrap()
    });
    if current_idx != target_idx {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.within("cloud-account-provider").click("input", cx);
            if target_idx > current_idx {
                for _ in 0..(target_idx - current_idx) {
                    window.press("down", cx);
                }
            } else {
                for _ in 0..(current_idx - target_idx) {
                    window.press("up", cx);
                }
            }
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        render(cx, fx);
    }
    cx.update(|cx| assert_eq!(dlg.read(cx).selected_provider(), target_provider));
}

#[gpui_kit::test]
fn account_dialog_supports_all_ten_providers_dynamic_fields_validation_and_secret_isolation(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let fx = setup(cx, |_| {});
    let (_page, store) = open_cloud_mode(cx, &fx);

    // 1. 打开弹窗并在 UI 下拉中逐一遍历全部 10 家云厂商，验证动态鉴权表单切换
    let dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), None, window, cx)
        })
        .unwrap();
    render(cx, &fx);

    for provider in ProviderKind::ALL {
        select_provider_by_index(cx, &fx, &dlg, provider);
        cx.update_window(fx.handle.into(), |_, window, _| {
            assert_auth_fields_for_provider(window, provider);
        })
        .unwrap();
    }
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-account-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_none());
    })
    .unwrap();

    // 2. 华为云 (AkSkWithProject)：校验可选 project_id 格式拦截、保存、编辑回显与留空保秘
    let hw_dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), None, window, cx)
        })
        .unwrap();
    render(cx, &fx);
    select_provider_by_index(cx, &fx, &hw_dlg, ProviderKind::Huawei);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let (name, ak, sk, pid) = {
            let d = hw_dlg.read(cx);
            (
                d.name_input.clone(),
                d.ak_input.clone(),
                d.sk_input.clone(),
                d.project_id_input.clone(),
            )
        };
        name.update(cx, |s, cx| s.set_value("华为云测试", window, cx));
        ak.update(cx, |s, cx| s.set_value("HW_AK_01", window, cx));
        sk.update(cx, |s, cx| s.set_value("HW_SK_SECRET", window, cx));
        pid.update(cx, |s, cx| s.set_value("invalid/project", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-account-dialog").is_some(),
            "包含非法字符的华为云 Project ID 必须被校验拦截"
        );

        pid.update(cx, |s, cx| s.set_value("proj-hw-cn4", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "华为云账号保存完成", |cx| {
        cx.update(|cx| store.read(cx).accounts.len() == 1 && !store.read(cx).loading)
    });
    let hw_acc = cx.update(|cx| store.read(cx).accounts[0].clone());
    assert_eq!(hw_acc.provider, ProviderKind::Huawei);
    assert_eq!(hw_acc.extra["project_id"], "proj-hw-cn4");
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &hw_acc.id)
            .unwrap()
            .access_key_secret,
        "HW_SK_SECRET"
    );

    let hw_edit = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), Some(hw_acc.clone()), window, cx)
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert_eq!(
            hw_edit.read(cx).project_id_input.read(cx).value(),
            "proj-hw-cn4"
        );
        assert_eq!(hw_edit.read(cx).sk_input.read(cx).value(), "");
        window.click("cloud-account-cancel", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 3. GCP (GcpServiceAccount)：校验空/坏 JSON 拦截、SA JSON 落 Keychain 而不落 extra、编辑留空保秘
    let gcp_dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), None, window, cx)
        })
        .unwrap();
    render(cx, &fx);
    select_provider_by_index(cx, &fx, &gcp_dlg, ProviderKind::Gcp);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let (name, pid, sa_json) = {
            let d = gcp_dlg.read(cx);
            (
                d.name_input.clone(),
                d.project_id_input.clone(),
                d.sa_json_input.clone(),
            )
        };
        name.update(cx, |s, cx| s.set_value("GCP测试账号", window, cx));
        // 空 SA JSON 提交必须拦截
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());

        // 无效 JSON 提交必须拦截
        sa_json.update(cx, |s, cx| s.set_value("{invalid", window, cx));
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());

        // JSON 缺少 project_id 且输入框留空时必须拦截
        sa_json.update(cx, |s, cx| {
            s.set_value(
                serde_json::json!({
                    "client_email": "ops@gcp-test.iam.gserviceaccount.com",
                    "private_key": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----\n"
                })
                .to_string(),
                window,
                cx,
            )
        });
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-account-dialog").is_some(),
            "Project ID 与 JSON.project_id 均为空时应拦截"
        );

        // 填入 Project ID 后成功提交
        pid.update(cx, |s, cx| s.set_value("gcp-prod-01", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "GCP 账号保存完成", |cx| {
        cx.update(|cx| store.read(cx).accounts.len() == 2 && !store.read(cx).loading)
    });
    let gcp_acc = cx.update(|cx| {
        store
            .read(cx)
            .accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Gcp)
            .cloned()
            .unwrap()
    });
    assert_eq!(gcp_acc.extra["project_id"], "gcp-prod-01");
    assert!(
        gcp_acc.extra.get("private_key").is_none()
            && gcp_acc.extra.get("service_account_json").is_none()
            && gcp_acc.extra.get("client_email").is_none(),
        "GCP Service Account 敏感凭据绝不能存入 extra: {:?}",
        gcp_acc.extra
    );
    let stored_gcp_sa = ops_cloud::store::get_account_credential(&fx.ctx.db, &gcp_acc.id)
        .unwrap()
        .access_key_secret
        .clone();
    assert!(stored_gcp_sa.contains("ops@gcp-test.iam.gserviceaccount.com"));

    // 编辑 GCP 账号时回显 project_id，SA JSON 永不回填明文，修改 project_id 留空 SA JSON 保存后原 Keychain 凭据保留
    let gcp_edit = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), Some(gcp_acc.clone()), window, cx)
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert_eq!(
            gcp_edit.read(cx).project_id_input.read(cx).value(),
            "gcp-prod-01"
        );
        assert_eq!(
            gcp_edit.read(cx).sa_json_input.read(cx).value(),
            "",
            "编辑模式下不得回填 Service Account JSON"
        );
        let pid = gcp_edit.read(cx).project_id_input.clone();
        pid.update(cx, |s, cx| s.set_value("gcp-prod-02", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "GCP 编辑更新完成", |cx| {
        cx.update(|cx| {
            store
                .read(cx)
                .accounts
                .iter()
                .any(|a| a.id == gcp_acc.id && a.extra["project_id"] == "gcp-prod-02")
                && !store.read(cx).loading
        })
    });
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &gcp_acc.id)
            .unwrap()
            .access_key_secret,
        stored_gcp_sa,
        "编辑 GCP 账号留空 SA JSON 时应保留原 Keychain 凭据"
    );

    // 4. Azure (AzureServicePrincipal)：校验三元组+Secret 必填拦截、落库隔离与编辑回显
    let az_dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), None, window, cx)
        })
        .unwrap();
    render(cx, &fx);
    select_provider_by_index(cx, &fx, &az_dlg, ProviderKind::Azure);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let (name, tenant, sub, client, secret) = {
            let d = az_dlg.read(cx);
            (
                d.name_input.clone(),
                d.tenant_id_input.clone(),
                d.subscription_id_input.clone(),
                d.client_id_input.clone(),
                d.client_secret_input.clone(),
            )
        };
        name.update(cx, |s, cx| s.set_value("Azure测试", window, cx));
        tenant.update(cx, |s, cx| s.set_value("t-uuid-1", window, cx));
        // 缺少 subscription_id 应拦截
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());

        sub.update(cx, |s, cx| s.set_value("s-uuid-2", window, cx));
        client.update(cx, |s, cx| s.set_value("c-uuid-3", window, cx));
        // 缺少 client_secret 应拦截
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());

        secret.update(cx, |s, cx| s.set_value("AZ_CLIENT_SECRET_XYZ", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "Azure 账号保存完成", |cx| {
        cx.update(|cx| store.read(cx).accounts.len() == 3 && !store.read(cx).loading)
    });
    let az_acc = cx.update(|cx| {
        store
            .read(cx)
            .accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Azure)
            .cloned()
            .unwrap()
    });
    assert_eq!(az_acc.extra["tenant_id"], "t-uuid-1");
    assert_eq!(az_acc.extra["subscription_id"], "s-uuid-2");
    assert_eq!(az_acc.extra["client_id"], "c-uuid-3");
    assert!(az_acc.extra.get("client_secret").is_none());
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &az_acc.id)
            .unwrap()
            .access_key_secret,
        "AZ_CLIENT_SECRET_XYZ"
    );

    let az_edit = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), Some(az_acc.clone()), window, cx)
        })
        .unwrap();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let d = az_edit.read(cx);
        assert_eq!(d.tenant_id_input.read(cx).value(), "t-uuid-1");
        assert_eq!(d.subscription_id_input.read(cx).value(), "s-uuid-2");
        assert_eq!(d.client_id_input.read(cx).value(), "c-uuid-3");
        assert_eq!(d.client_secret_input.read(cx).value(), "");
        window.click("cloud-account-cancel", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 5. DigitalOcean (BearerToken)：校验 Token 必填拦截与 Keychain 落库
    let do_dlg = cx
        .update_window(fx.handle.into(), |_, window, cx| {
            AccountDialog::open(store.clone(), None, window, cx)
        })
        .unwrap();
    render(cx, &fx);
    select_provider_by_index(cx, &fx, &do_dlg, ProviderKind::DigitalOcean);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        let (name, token) = {
            let d = do_dlg.read(cx);
            (d.name_input.clone(), d.api_token_input.clone())
        };
        name.update(cx, |s, cx| s.set_value("DO测试", window, cx));
        window.click("cloud-account-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-account-dialog").is_some());

        token.update(cx, |s, cx| s.set_value("dop_v1_secret_token", window, cx));
        window.render_frame(cx);
        window.click("cloud-account-save", cx);
    })
    .unwrap();
    wait_until(cx, "DigitalOcean 账号保存完成", |cx| {
        cx.update(|cx| store.read(cx).accounts.len() == 4 && !store.read(cx).loading)
    });
    let do_acc = cx.update(|cx| {
        store
            .read(cx)
            .accounts
            .iter()
            .find(|a| a.provider == ProviderKind::DigitalOcean)
            .cloned()
            .unwrap()
    });
    assert_eq!(
        ops_cloud::store::get_account_credential(&fx.ctx.db, &do_acc.id)
            .unwrap()
            .access_key_secret,
        "dop_v1_secret_token"
    );
}

#[gpui_kit::test]
fn capabilities_matrix_drives_lightweight_security_groups_snapshots_batch_and_expire_ui(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let mut ali_acc_id = String::new();
    let mut aws_acc_id = String::new();
    let mut gcp_acc_id = String::new();
    let mut vultr_acc_id = String::new();
    let mut linode_acc_id = String::new();

    let fx = setup(cx, |core| {
        let acc_ali = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aliyun, "A-阿里云", "test", &["cn-hangzhou"]),
        )
        .unwrap();
        let acc_aws = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aws, "B-AWS", "test", &["us-east-1"]),
        )
        .unwrap();
        let acc_gcp = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Gcp, "C-GCP", "test", &["us-central1"]),
        )
        .unwrap();
        let acc_vultr = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Vultr, "D-Vultr", "test", &["ewr"]),
        )
        .unwrap();
        let acc_linode = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Linode, "E-Linode", "test", &["us-east"]),
        )
        .unwrap();

        ali_acc_id = acc_ali.id.clone();
        aws_acc_id = acc_aws.id.clone();
        gcp_acc_id = acc_gcp.id.clone();
        vultr_acc_id = acc_vultr.id.clone();
        linode_acc_id = acc_linode.id.clone();

        let ali_vm = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "i-ali-vm",
            InstanceKind::Vm,
            "ali-vm-01",
            "47.1.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            expire_in_days(20),
        );
        let ali_swas = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "swas-ali-01",
            InstanceKind::Swas,
            "ali-swas-01",
            "47.1.1.2",
            "172.16.1.2",
            "Debian 12",
            "Running",
            expire_in_days(15),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ali.id,
            &["cn-hangzhou".into()],
            &[ali_vm, ali_swas],
        )
        .unwrap();

        let aws_vm = cloud_instance(
            &acc_aws,
            "us-east-1",
            "i-aws-01",
            InstanceKind::Vm,
            "aws-node-01",
            "54.1.1.1",
            "10.1.1.1",
            "Amazon Linux 2023",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_aws.id,
            &["us-east-1".into()],
            &[aws_vm],
        )
        .unwrap();

        let gcp_vm1 = cloud_instance(
            &acc_gcp,
            "us-central1",
            "gcp-inst-1",
            InstanceKind::Vm,
            "gcp-node-01",
            "34.1.1.1",
            "10.2.1.1",
            "Debian 12",
            "Running",
            String::new(),
        );
        let gcp_vm2 = cloud_instance(
            &acc_gcp,
            "us-central1",
            "gcp-inst-2",
            InstanceKind::Vm,
            "gcp-node-02",
            "34.1.1.2",
            "10.2.1.2",
            "Debian 12",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_gcp.id,
            &["us-central1".into()],
            &[gcp_vm1, gcp_vm2],
        )
        .unwrap();

        let vultr_vm = cloud_instance(
            &acc_vultr,
            "ewr",
            "vultr-inst-1",
            InstanceKind::Vm,
            "vultr-node-01",
            "45.1.1.1",
            "10.3.1.1",
            "Ubuntu 24.04",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_vultr.id,
            &["ewr".into()],
            &[vultr_vm],
        )
        .unwrap();

        let linode_vm = cloud_instance(
            &acc_linode,
            "us-east",
            "1234567",
            InstanceKind::Vm,
            "linode-node-01",
            "172.104.1.1",
            "192.168.1.1",
            "Ubuntu 24.04",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_linode.id,
            &["us-east".into()],
            &[linode_vm],
        )
        .unwrap();
    });

    let (_page, store) = open_cloud_mode(cx, &fx);

    // 1. 左侧账号栏应按 ProviderKind::ALL 顺序渲染全部 5 个账号（Aliyun=0, Aws=1, Gcp=2, Vultr=3, Linode=4）
    cx.update_window(fx.handle.into(), |_, window, cx| {
        for idx in 0..5usize {
            assert!(
                window.try_find(("cloud-account-item", idx)).is_some(),
                "左侧栏应渲染第 {idx} 个多云账号"
            );
        }

        // 切换到「实例」页签，并切换到无 expire_at 的 GCP 账号（第 2 个账号）验证优雅显示占位符与顺序提示
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 2. 选中 GCP 账号（第 2 个账号）并全选 2 台实例，验证无 expire_at 显示占位符与 batch_action=false 逐台顺序执行提示
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 2usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(
            store.read(cx).selected_account_id.as_deref(),
            Some(gcp_acc_id.as_str())
        )
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(
            window.try_find(("cloud-expire-cell", 0usize)).is_some(),
            "无 expire_at 的海外云实例应渲染专用占位单元格"
        );
        window.click("cloud-select-all", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-batch-sequential-tip").is_some(),
            "GCP 多选批量操作时应显示逐台顺序执行提示"
        );
    })
    .unwrap();

    // 3. 轻量服务器页签：选中不支持轻量的 AWS（index=1）或 GCP（index=2）账号，应显示不支持友好提示与跳转按钮
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(
            store.read(cx).selected_account_id.as_deref(),
            Some(aws_acc_id.as_str())
        )
    });
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-lightweight", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-lightweight-unsupported").is_some(),
            "AWS 不支持轻量服务器时应在轻量页签渲染不支持提示"
        );
        assert!(
            window.try_find("cloud-instances-empty").is_none(),
            "不支持提示出现时不应再展示普通空列表文案"
        );
        window.click("cloud-lw-goto-instances", cx);
        window.render_frame(cx);
        assert_eq!(store.read(cx).active_tab, CloudTab::Instances);
    })
    .unwrap();

    // 切回「全部账号」再进入轻量页签，应正常显示阿里云 SWAS 实例
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-account-all", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-lightweight", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-lightweight-unsupported").is_none());
        assert!(window.try_find(("cloud-row", 0usize)).is_some());
    })
    .unwrap();

    // 4. 安全组页签：切换到 Vultr（security_groups=false），验证屏蔽放行操作与不支持提示；切回 Aliyun 恢复
    let vultr_key = (vultr_acc_id, "ewr".to_string(), "vultr-inst-1".to_string());
    let ali_key = (
        ali_acc_id,
        "cn-hangzhou".to_string(),
        "i-ali-vm".to_string(),
    );
    let linode_key = (linode_acc_id, "us-east".to_string(), "1234567".to_string());

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(vultr_key), cx);
        });
    });
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-security-groups", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("cloud-sg-unsupported").is_some(),
            "Vultr 不支持安全组时应展示不支持提示"
        );
        assert!(
            window.try_find("cloud-sg-quick-allow").is_none(),
            "Vultr 不支持安全组时应隐藏放行操作卡片"
        );
        assert!(window.try_find("cloud-sg-allow-btn").is_none());
        assert_eq!(window.find("cloud-sg-refresh").disabled(), Some(true));
    })
    .unwrap();

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(ali_key.clone()), cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-sg-unsupported").is_none());
        assert!(window.try_find("cloud-sg-quick-allow").is_some());
        assert!(window.try_find("cloud-sg-allow-btn").is_some());
    })
    .unwrap();

    // 5. 云盘/快照页签：注入测试磁盘，切换到 Linode（snapshots=false），验证隐藏打快照按钮与不支持提示
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_disks_for_test(
                vec![CloudDisk {
                    disk_id: "disk-test-01".into(),
                    name: "boot-disk".into(),
                    size_gb: 50,
                    category: "ssd".into(),
                    disk_type: "system".into(),
                    status: "In_use".into(),
                    instance_id: "1234567".into(),
                    region: "us-east".into(),
                    zone: "us-east".into(),
                    encrypted: false,
                }],
                cx,
            );
            s.set_target_instance_for_test(Some(linode_key), cx);
        });
    });
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-storage", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("cloud-storage-snapshots-unsupported")
                .is_some(),
            "Linode 不支持快照时应展示不支持提示"
        );
        assert!(
            window.try_find(("cloud-disk-snapshot", 0usize)).is_none(),
            "Linode 不支持快照时应屏蔽/隐藏云盘打快照按钮"
        );
        assert_eq!(window.find("cloud-storage-refresh").disabled(), Some(true));
    })
    .unwrap();

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(ali_key), cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window
            .try_find("cloud-storage-snapshots-unsupported")
            .is_none());
        assert!(window.try_find(("cloud-disk-snapshot", 0usize)).is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn overview_billing_summary_and_capabilities_gate(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ali_acc_id = String::new();
    let mut do_acc_id = String::new();
    let mut aws_acc = None::<CloudAccount>;
    let mut vultr_acc = None::<CloudAccount>;

    let fx = setup(cx, |core| {
        let acc_ali = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aliyun, "A-阿里云", "test", &["cn-hangzhou"]),
        )
        .unwrap();
        let acc_aws = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aws, "B-AWS", "test", &["us-east-1"]),
        )
        .unwrap();
        let acc_do = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::DigitalOcean, "C-DO", "test", &["nyc3"]),
        )
        .unwrap();
        let acc_vultr = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Vultr, "D-Vultr", "test", &["ewr"]),
        )
        .unwrap();

        ali_acc_id = acc_ali.id.clone();
        do_acc_id = acc_do.id.clone();
        aws_acc = Some(acc_aws);
        vultr_acc = Some(acc_vultr);
    });

    let (_page, store) = open_cloud_mode(cx, &fx);

    // 1. 全部账号视图下：既有支持 billing（Aliyun/DigitalOcean）又有不支持 billing（AWS/Vultr）的账号
    // 应展示选择器、查询按钮与部分跳过提示，不展示全局不支持卡片
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert_eq!(store.read(cx).active_tab, CloudTab::Overview);
        assert!(window.try_find("cloud-billing-section").is_some());
        assert!(window.try_find("cloud-billing-account-select").is_some());
        assert!(window.try_find("cloud-billing-query").is_some());
        assert!(window.try_find("cloud-billing-empty").is_some());
        assert!(window.try_find("cloud-billing-partial-note").is_some());
        assert!(window.try_find("cloud-billing-unsupported").is_none());
    })
    .unwrap();

    // 2. 通过 set_billing_for_test 注入阿里云余额与费用摘要，验证币种/余额/消费/更新时间/备注渲染
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_billing_for_test(
                BillingSummary {
                    account_id: ali_acc_id.clone(),
                    currency: "CNY".into(),
                    available_balance: Some(1234.56),
                    month_spend: Some(88.9),
                    updated_at: "2026-12-05 01:00:00".into(),
                    note: "信用额度正常".into(),
                },
                cx,
            );
            s.set_billing_for_test(
                BillingSummary {
                    account_id: do_acc_id.clone(),
                    currency: "USD".into(),
                    available_balance: Some(50.0),
                    month_spend: Some(12.34),
                    updated_at: "2026-12-05 01:05:00".into(),
                    note: "Monthly usage to date".into(),
                },
                cx,
            );
        });
    });
    cx.run_until_parked();
    render(cx, &fx);

    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-billing-empty").is_none());
        assert_eq!(window.find("cloud-billing-currency").label(), Some("CNY"));
        assert_eq!(
            window.find("cloud-billing-balance").label(),
            Some("1234.56")
        );
        assert_eq!(window.find("cloud-billing-spend").label(), Some("88.90"));
        assert_eq!(
            window.find("cloud-billing-updated-at").label(),
            Some("2026-12-05 01:00:00")
        );
        assert_eq!(
            window.find("cloud-billing-note").label(),
            Some("信用额度正常")
        );
    })
    .unwrap();

    // 3. 在全部账号视图下通过下拉选择器切换到 DigitalOcean，验证切换展示 USD 账单
    pick_select_option(cx, &fx, "cloud-billing-account-select", 1);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert_eq!(window.find("cloud-billing-currency").label(), Some("USD"));
        assert_eq!(window.find("cloud-billing-balance").label(), Some("50.00"));
        assert_eq!(window.find("cloud-billing-spend").label(), Some("12.34"));
        assert_eq!(
            window.find("cloud-billing-note").label(),
            Some("Monthly usage to date")
        );
    })
    .unwrap();

    // 4. 选中左侧不支持 billing 的 AWS（index=1，按 ProviderKind::ALL 顺序：Aliyun=0, Aws=1, DigitalOcean=2, Vultr=3）
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-billing-section").is_some());
        assert!(
            window.try_find("cloud-billing-unsupported").is_some(),
            "AWS 不支持 billing 时应显示不支持提示"
        );
        assert!(
            window.try_find("cloud-billing-query").is_none(),
            "AWS 不支持 billing 时应隐藏查询按钮"
        );
        assert!(window.try_find("cloud-billing-balance").is_none());
        assert!(window.try_find("cloud-billing-spend").is_none());
        assert!(window.try_find("cloud-billing-account-select").is_none());
    })
    .unwrap();

    // 5. 切到支持 billing 的 DigitalOcean（index=2），确认单账号支持时隐藏下拉选择器并显示查询按钮与结果
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 2usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-billing-unsupported").is_none());
        assert!(window.try_find("cloud-billing-query").is_some());
        assert!(window.try_find("cloud-billing-account-select").is_none());
        assert_eq!(window.find("cloud-billing-currency").label(), Some("USD"));
        assert_eq!(window.find("cloud-billing-balance").label(), Some("50.00"));
    })
    .unwrap();

    // 6. 注入仅包含不支持 billing 的账号列表并切回全部账号视图，验证全部不支持时展示 unsupported 且隐藏 query
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_selected_account_for_test(None, cx);
            s.set_accounts_for_test(vec![aws_acc.unwrap(), vultr_acc.unwrap()], cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find("cloud-billing-unsupported").is_some());
        assert!(window.try_find("cloud-billing-query").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn instance_metrics_dialog_window_switching_and_capabilities_gate(cx: &mut TestAppContext) {
    let _s = serial();
    let mut ali_acc = None::<CloudAccount>;
    let mut do_acc = None::<CloudAccount>;

    let fx = setup(cx, |core| {
        let acc_ali = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aliyun, "A-阿里云", "test", &["cn-hangzhou"]),
        )
        .unwrap();
        let acc_aws = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Aws, "B-AWS", "test", &["us-east-1"]),
        )
        .unwrap();
        let acc_do = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::DigitalOcean, "C-DO", "test", &["nyc3"]),
        )
        .unwrap();
        let acc_vultr = ops_cloud::service::create_account(
            &core.db,
            provider_account_input(ProviderKind::Vultr, "D-Vultr", "test", &["ewr"]),
        )
        .unwrap();

        let ali_vm = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "i-ali-01",
            InstanceKind::Vm,
            "ali-live-01",
            "47.1.1.1",
            "10.0.1.1",
            "Ubuntu 22.04",
            "Running",
            String::new(),
        );
        let ali_gone = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "i-ali-gone",
            InstanceKind::Vm,
            "ali-gone-02",
            "47.1.1.2",
            "10.0.1.2",
            "Ubuntu 22.04",
            "Stopped",
            String::new(),
        );
        let ali_swas = cloud_instance(
            &acc_ali,
            "cn-hangzhou",
            "swas-ali-01",
            InstanceKind::Swas,
            "ali-swas-01",
            "47.1.1.3",
            "172.16.1.3",
            "Debian 12",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ali.id,
            &["cn-hangzhou".into()],
            &[ali_vm.clone(), ali_gone, ali_swas.clone()],
        )
        .unwrap();
        // 二次同步省略 ali_gone 以标记 gone = true
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_ali.id,
            &["cn-hangzhou".into()],
            &[ali_vm, ali_swas],
        )
        .unwrap();

        let aws_vm = cloud_instance(
            &acc_aws,
            "us-east-1",
            "i-aws-01",
            InstanceKind::Vm,
            "aws-live-01",
            "54.1.1.1",
            "10.1.1.1",
            "Amazon Linux 2023",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_aws.id,
            &["us-east-1".into()],
            &[aws_vm],
        )
        .unwrap();

        let do_vm = cloud_instance(
            &acc_do,
            "nyc3",
            "do-1001",
            InstanceKind::Vm,
            "do-node-01",
            "167.1.1.1",
            "10.2.1.1",
            "Ubuntu 24.04",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_do.id,
            &["nyc3".into()],
            &[do_vm],
        )
        .unwrap();

        let vultr_vm = cloud_instance(
            &acc_vultr,
            "ewr",
            "vultr-1001",
            InstanceKind::Vm,
            "vultr-node-01",
            "45.1.1.1",
            "10.3.1.1",
            "Debian 12",
            "Running",
            String::new(),
        );
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc_vultr.id,
            &["ewr".into()],
            &[vultr_vm],
        )
        .unwrap();

        ali_acc = Some(acc_ali);
        do_acc = Some(acc_do);
    });

    let (_page, store) = open_cloud_mode(cx, &fx);
    let ali_acc = ali_acc.unwrap();
    let do_acc = do_acc.unwrap();

    // 1. 切换到「实例」页签，验证不同厂商行的 Capabilities::metrics 门控
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // DigitalOcean（index=2）与 Vultr（index=3）不支持 metrics，不得展示监控按钮
    for (acc_idx, label) in [(2usize, "DigitalOcean"), (3usize, "Vultr")] {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.click(("cloud-account-item", acc_idx), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        render(cx, &fx);
        cx.update_window(fx.handle.into(), |_, window, _| {
            assert!(window.try_find(("cloud-row", 0usize)).is_some());
            assert!(
                window.try_find(("cloud-row-metrics", 0usize)).is_none(),
                "{label} 不支持 metrics 时应隐藏行监控入口"
            );
        })
        .unwrap();
    }

    // AWS（index=1）支持 metrics，应展示且可点击
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find(("cloud-row-metrics", 0usize)).is_some());
        assert_ne!(
            window.find(("cloud-row-metrics", 0usize)).disabled(),
            Some(true)
        );
    })
    .unwrap();

    // 2. 切到阿里云账号（index=0），检查正常实例与失联实例监控按钮门控
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-account-item", 0usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(cx, &fx);

    let (live_idx, gone_idx) = cx.update(|cx| {
        let s = store.read(cx);
        let rows = s.filtered_instances(InstanceGroup::Vm);
        let live = rows
            .iter()
            .position(|i| i.instance_id == "i-ali-01")
            .expect("ali live vm present");
        let gone = rows
            .iter()
            .position(|i| i.instance_id == "i-ali-gone")
            .expect("ali gone vm present");
        (live, gone)
    });

    cx.update_window(fx.handle.into(), |_, window, _| {
        assert!(window.try_find(("cloud-row-metrics", live_idx)).is_some());
        assert_ne!(
            window.find(("cloud-row-metrics", live_idx)).disabled(),
            Some(true)
        );
        assert_eq!(
            window.find(("cloud-row-metrics", gone_idx)).disabled(),
            Some(true),
            "失联云实例行监控按钮应禁用"
        );
    })
    .unwrap();

    // 3. 注入 15 分钟 / 1 小时 / 6 小时监控数据并打开弹窗验证渲染与窗口切换
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_metrics_for_test(
                InstanceMetrics {
                    instance_id: "i-ali-01".into(),
                    region: "cn-hangzhou".into(),
                    window_minutes: 15,
                    cpu_avg_percent: Some(24.5),
                    cpu_max_percent: Some(61.0),
                    net_in_kbps: Some(128.4),
                    net_out_kbps: Some(256.8),
                    collected_at: "2026-12-05 01:05:00".into(),
                },
                cx,
            );
            s.set_metrics_for_test(
                InstanceMetrics {
                    instance_id: "i-ali-01".into(),
                    region: "cn-hangzhou".into(),
                    window_minutes: 60,
                    cpu_avg_percent: Some(32.0),
                    cpu_max_percent: Some(78.5),
                    net_in_kbps: Some(512.0),
                    net_out_kbps: Some(1024.5),
                    collected_at: "2026-12-05 01:00:00".into(),
                },
                cx,
            );
            s.set_metrics_for_test(
                InstanceMetrics {
                    instance_id: "i-ali-01".into(),
                    region: "cn-hangzhou".into(),
                    window_minutes: 360,
                    cpu_avg_percent: Some(18.2),
                    cpu_max_percent: Some(45.0),
                    net_in_kbps: Some(90.0),
                    net_out_kbps: Some(180.0),
                    collected_at: "2026-12-05 00:00:00".into(),
                },
                cx,
            );
        });
    });

    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click(("cloud-row-metrics", live_idx), cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-metrics-dialog").is_some());
        assert!(window.try_find("cloud-metrics-window-15").is_some());
        assert!(window.try_find("cloud-metrics-window-60").is_some());
        assert!(window.try_find("cloud-metrics-window-360").is_some());
        assert_eq!(window.find("cloud-metrics-cpu-avg").label(), Some("24.5%"));
        assert_eq!(window.find("cloud-metrics-cpu-max").label(), Some("61.0%"));
        assert_eq!(
            window.find("cloud-metrics-net-in").label(),
            Some("128.4 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-net-out").label(),
            Some("256.8 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-collected-at").label(),
            Some("2026-12-05 01:05:00")
        );
    })
    .unwrap();

    // 切换到 1 小时窗口
    click_until(cx, &fx, "cloud-metrics-window-60", |cx| {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find("cloud-metrics-cpu-avg")
                .is_some_and(|s| s.label() == Some("32.0%"))
        })
        .unwrap()
    });
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert_eq!(window.find("cloud-metrics-cpu-avg").label(), Some("32.0%"));
        assert_eq!(window.find("cloud-metrics-cpu-max").label(), Some("78.5%"));
        assert_eq!(
            window.find("cloud-metrics-net-in").label(),
            Some("512.0 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-net-out").label(),
            Some("1024.5 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-collected-at").label(),
            Some("2026-12-05 01:00:00")
        );
    })
    .unwrap();

    // 切换到 6 小时窗口
    click_until(cx, &fx, "cloud-metrics-window-360", |cx| {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find("cloud-metrics-cpu-avg")
                .is_some_and(|s| s.label() == Some("18.2%"))
        })
        .unwrap()
    });
    cx.update_window(fx.handle.into(), |_, window, _| {
        assert_eq!(window.find("cloud-metrics-cpu-avg").label(), Some("18.2%"));
        assert_eq!(window.find("cloud-metrics-cpu-max").label(), Some("45.0%"));
        assert_eq!(
            window.find("cloud-metrics-net-in").label(),
            Some("90.0 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-net-out").label(),
            Some("180.0 kbps")
        );
        assert_eq!(
            window.find("cloud-metrics-collected-at").label(),
            Some("2026-12-05 00:00:00")
        );
    })
    .unwrap();

    click_until(cx, &fx, "cloud-metrics-close", |cx| {
        cx.update_window(fx.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.try_find("cloud-metrics-dialog").is_none()
        })
        .unwrap()
    });

    // 4. 验证轻量页签及安全组/存储页签目标实例栏按 (ProviderKind, InstanceKind) 门控
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-lightweight", cx);
        window.render_frame(cx);
        assert!(
            window.try_find(("cloud-row-metrics", 0usize)).is_none(),
            "轻量服务器（SWAS / Lighthouse）应隐藏标准 ECS/CVM 监控入口"
        );
    })
    .unwrap();

    let ali_key = (
        ali_acc.id,
        "cn-hangzhou".to_string(),
        "i-ali-01".to_string(),
    );
    let do_key = (do_acc.id, "nyc3".to_string(), "do-1001".to_string());
    // 切回「全部账号」以跨账号切换安全组/存储的目标实例
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_selected_account_for_test(None, cx);
            s.set_target_instance_for_test(Some(ali_key), cx);
        });
    });
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-security-groups", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-sg-metrics").is_some());
        window.click("cloud-tab-storage", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-storage-metrics").is_some());
    })
    .unwrap();

    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_target_instance_for_test(Some(do_key), cx);
        });
    });
    cx.run_until_parked();
    render(cx, &fx);
    cx.update_window(fx.handle.into(), |_, window, cx| {
        assert!(window.try_find("cloud-storage-metrics").is_none());
        window.click("cloud-tab-security-groups", cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-sg-metrics").is_none());
    })
    .unwrap();

    // 5. 验证无数据库真实账号记录的虚拟实例触发异步拉取时安全报错（不发外网请求）
    let mut fake_vm = cloud_instance(
        &CloudAccount {
            id: "missing-acc-for-async-test".into(),
            provider: ProviderKind::Aliyun,
            name: "Virtual".into(),
            access_key_id: "AK".into(),
            has_secret: true,
            extra: serde_json::json!({}),
            regions: vec!["cn-hangzhou".into()],
            env: "test".into(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 0,
            last_sync_at: None,
            last_sync_error: None,
            created_at: String::new(),
            updated_at: String::new(),
        },
        "cn-hangzhou",
        "i-virtual-01",
        InstanceKind::Vm,
        "virtual-01",
        "1.2.3.4",
        "10.0.0.1",
        "Linux",
        "Running",
        String::new(),
    );
    fake_vm.account_id = "missing-acc-for-async-test".into();
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.set_selected_account_for_test(None, cx);
            s.set_instances_for_test(vec![fake_vm], cx);
        });
    });
    cx.run_until_parked();
    cx.update_window(fx.handle.into(), |_, window, cx| {
        window.click("cloud-tab-instances", cx);
        window.render_frame(cx);
        window.click(("cloud-row-metrics", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("cloud-metrics-dialog").is_some());
    })
    .unwrap();
    wait_until(
        cx,
        "虚拟实例监控异步查询错误提示就绪",
        |cx| {
            cx.update_window(fx.handle.into(), |_, window, cx| {
                window.render_frame(cx);
                window.try_find("cloud-metrics-error").is_some()
            })
            .unwrap()
        },
    );
}
