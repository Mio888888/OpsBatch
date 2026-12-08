//! Left sidebar with the host tree (port of the asset panel in MainLayout.tsx, read/select side; editing dialogs,
//! context menus and drag & drop arrive with M3).

use std::collections::HashMap;
use std::sync::Arc;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::HostCloudLinkInfo;
use ops_i18n::t;

use crate::asset_menu::{self, MenuEnv};
use crate::asset_tree::{
    auto_expanded_groups, build_rows, host_matches, CheckState, ExpandState, HostKind, TreeRow,
    DEFAULT_GROUP_ID,
};
use crate::host_dialog::HostDialog;
use crate::stores::assets::{AssetsEvent, AssetsStore};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetPanelEvent {
    Close,
    /// Open the host in its session window (terminal tab / RDP / VNC — wired in M4/M8).
    OpenHost(String),
    /// Broadcast terminal / batch upload requested for these Linux hosts (wired in M5).
    BroadcastTerminal(Vec<String>),
    BatchUpload(Vec<String>),
}

/// Drag payload: a host row being dragged onto a group row.
#[derive(Clone)]
pub struct DraggedHost {
    pub id: String,
    pub name: String,
}

struct DragPreview(String);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded(px(6.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.primary)
            .text_size(px(12.))
            .text_color(theme.popover_foreground)
            .child(self.0.clone())
    }
}

struct CachedAssetTree {
    query: String,
    default_name: String,
    lang: ops_i18n::Language,
    rows: Arc<Vec<TreeRow>>,
    visible: usize,
    auto: Arc<std::collections::HashSet<String>>,
}

pub struct AssetPanel {
    assets: Entity<AssetsStore>,
    search: Entity<InputState>,
    query: String,
    expand: ExpandState,
    /// "Recent connections" block above the tree (open by default).
    recent_open: bool,
    cached_tree: Option<CachedAssetTree>,
    /// 已纳管主机对应的云实例关联缓存（`host_id -> HostCloudLinkInfo`）。
    cloud_links: HashMap<String, HostCloudLinkInfo>,
    cloud_links_loading: bool,
    links_seq: u64,
    _subs: Vec<Subscription>,
    _cloud_links_task: Option<Task<()>>,
}

impl EventEmitter<AssetPanelEvent> for AssetPanel {}

impl AssetPanel {
    pub fn new(assets: Entity<AssetsStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("assets.searchPlaceholder")));
        let subs = vec![
            cx.observe(&assets, |this: &mut Self, _, cx| {
                this.cached_tree = None;
                cx.notify();
            }),
            cx.subscribe(&assets, |this: &mut Self, _, ev: &AssetsEvent, cx| {
                this.cached_tree = None;
                if matches!(ev, AssetsEvent::Loaded) {
                    this.reload_cloud_links(cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(
                &search,
                window,
                |this: &mut Self, state, ev: &InputEvent, _window, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.query = state.read(cx).value().to_string();
                        this.cached_tree = None;
                        cx.notify();
                    }
                },
            ),
        ];
        let _cloud_links_task = cx
            .try_global::<crate::services::Services>()
            .map(|services| {
                let rx = services
                    .core
                    .events
                    .subscribe(crate::cloud::CLOUD_LINKS_CHANGED_TOPIC);
                cx.spawn(async move |this, cx| {
                    while rx.recv_async().await.is_ok() {
                        if this
                            .update(cx, |this, cx| this.reload_cloud_links(cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            });
        let mut this = Self {
            assets,
            search,
            query: String::new(),
            expand: ExpandState::default(),
            recent_open: true,
            cached_tree: None,
            cloud_links: HashMap::new(),
            cloud_links_loading: false,
            links_seq: 0,
            _subs: subs,
            _cloud_links_task,
        };
        this.reload_cloud_links(cx);
        this
    }

    /// 异步从数据库刷新主机与云实例的纳管关联缓存，使用递增序号防止并发响应乱序覆盖。
    pub fn reload_cloud_links(&mut self, cx: &mut Context<Self>) {
        let Some(services) = cx.try_global::<crate::services::Services>() else {
            return;
        };
        let core = services.core.clone();
        self.links_seq += 1;
        let seq = self.links_seq;
        self.cloud_links_loading = true;

        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::list_host_cloud_links(&core.db)
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.links_seq {
                    return;
                }
                this.cloud_links_loading = false;
                if let Ok(Ok(links)) = res {
                    this.cloud_links = links
                        .into_iter()
                        .map(|item| (item.host_id.clone(), item))
                        .collect();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 查询指定主机的云端关联信息（若有）。
    pub fn cloud_link(&self, host_id: &str) -> Option<&HostCloudLinkInfo> {
        self.cloud_links.get(host_id)
    }

    /// 返回云关联信息是否仍在后台加载中。
    pub fn cloud_links_loading(&self) -> bool {
        self.cloud_links_loading
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn recent_open(&self) -> bool {
        self.recent_open
    }

    /// The "recent connections" block: a collapsible header and the latest hosts (filtered by the search box).
    fn recent_block(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let hosts: Vec<_> = self
            .assets
            .read(cx)
            .recent_hosts()
            .into_iter()
            .filter(|h| host_matches(h, &self.query))
            .cloned()
            .collect();
        let open = self.recent_open;
        let mut rows = Vec::new();
        for (index, host) in hosts.iter().enumerate() {
            let id = host.id.clone();
            let kind_icon = match HostKind::of(host) {
                HostKind::Linux => IconName::Code,
                HostKind::Windows | HostKind::Vnc => IconName::Server,
            };
            rows.push(
                h_flex()
                    .id(("recent-host", index))
                    .test_support()
                    .min_h(px(30.))
                    .pl(px(16.))
                    .pr(px(8.))
                    .py(px(3.))
                    .gap(px(8.))
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(ui.primary.opacity(0.1)))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AssetPanelEvent::OpenHost(id.clone()))
                    }))
                    .child(Icon::new(kind_icon).size_4().text_color(ui.text_secondary))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .line_height(relative(1.25))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ui.text)
                                    .child(host.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted)
                                    .child(format!("{}@{}:{}", host.username, host.ip, host.port)),
                            ),
                    )
                    .into_any_element(),
            );
        }
        let count = rows.len();
        v_flex()
            .id("asset-recent")
            .test_support()
            .pb(px(6.))
            .child(
                h_flex()
                    .id("asset-recent-toggle")
                    .test_support()
                    .min_h(px(30.))
                    .pl(px(16.))
                    .pr(px(4.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(ui.primary.opacity(0.1)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.recent_open = !this.recent_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size_3p5()
                        .text_color(ui.text_muted),
                    )
                    .child(
                        Icon::new(IconName::Clock)
                            .size_4()
                            .text_color(ui.text_secondary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui.text_secondary)
                            .child(t!("assets.recent")),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .bg(ui.main)
                            .text_size(px(11.))
                            .line_height(relative(1.4))
                            .text_color(ui.text_muted)
                            .child(count.to_string()),
                    ),
            )
            .when(open && rows.is_empty(), |d| {
                d.child(
                    div()
                        .id("asset-recent-empty")
                        .test_support()
                        .pl(px(40.))
                        .py(px(4.))
                        .text_size(px(11.))
                        .text_color(ui.text_muted)
                        .child(t!("assets.noRecent")),
                )
            })
            .when(open, |d| d.children(rows))
    }

    fn action_button(
        &self,
        id: &'static str,
        icon: IconName,
        label: String,
        primary: bool,
        disabled: bool,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let b = Button::new(id)
            .small()
            .icon(Icon::new(icon))
            .label(label)
            .disabled(disabled)
            .px(px(8.))
            .text_size(px(11.))
            .flex_shrink_0();
        let b = if primary { b.primary() } else { b };
        b.on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
    }
}

fn check_box(state: CheckState, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let filled = state != CheckState::None;
    div()
        .size(px(14.))
        .flex_shrink_0()
        .rounded(px(3.))
        .border_1()
        .border_color(if filled { theme.primary } else { theme.input })
        .bg(if filled {
            theme.primary
        } else {
            theme.transparent
        })
        .flex()
        .items_center()
        .justify_center()
        .when(state == CheckState::All, |d| {
            d.child(
                Icon::new(IconName::Check)
                    .size_3()
                    .text_color(theme.primary_foreground),
            )
        })
        .when(state == CheckState::Some, |d| {
            d.child(
                Icon::new(IconName::Minus)
                    .size_3()
                    .text_color(theme.primary_foreground),
            )
        })
}

impl Render for AssetPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (muted_foreground, theme_danger) = {
            let theme = cx.theme();
            (theme.muted_foreground, theme.danger)
        };
        let ui = crate::theme::ui(cx);
        let (default_name, total, selected_count, loading, linux_targets, error, lang) = {
            let store = self.assets.read(cx);
            let default_name = if store.default_group_name.trim().is_empty() {
                t!("assets.defaultGroup")
            } else {
                store.default_group_name.clone()
            };
            (
                default_name,
                store.hosts.len(),
                store.selected.len(),
                store.loading,
                store.selected_linux_host_ids(),
                store.error.clone(),
                ops_i18n::current_language(),
            )
        };
        let cache_hit = self.cached_tree.as_ref().is_some_and(|c| {
            c.query == self.query && c.default_name == default_name && c.lang == lang
        });
        if !cache_hit {
            let store = self.assets.read(cx);
            let rows = build_rows(
                &store.hosts,
                &store.groups,
                &self.query,
                &default_name,
                &self.expand,
                &store.selected,
            );
            let visible = crate::asset_tree::visible_host_count(&store.hosts, &self.query);
            let auto = auto_expanded_groups(&store.hosts, &store.groups);
            self.cached_tree = Some(CachedAssetTree {
                query: self.query.clone(),
                default_name,
                lang,
                rows: Arc::new(rows),
                visible,
                auto: Arc::new(auto),
            });
        }
        let cached = self.cached_tree.as_ref().expect("asset tree cached");
        let rows = Arc::clone(&cached.rows);
        let visible = cached.visible;
        let auto = Arc::clone(&cached.auto);
        let has_selection = selected_count > 0;
        let env = MenuEnv {
            store: self.assets.clone(),
            panel: cx.entity().downgrade(),
        };

        let mut list = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            match row {
                TreeRow::Group {
                    id,
                    name,
                    depth,
                    host_count,
                    expanded,
                    check,
                } => {
                    let toggle_id = id.clone();
                    let check_id = id.clone();
                    let auto = Arc::clone(&auto);
                    let drop_id = id.clone();
                    let menu_id = id.clone();
                    let name = name.clone();
                    let depth = *depth;
                    let host_count = *host_count;
                    let expanded = *expanded;
                    let check = *check;
                    let menu_env = env.clone();
                    let drop_env = env.clone();
                    list.push(
                        h_flex()
                            .id(("group", index))
                            .test_support()
                            .min_h(px(30.))
                            .my(px(2.))
                            .pl(px(16. + depth as f32 * 24.))
                            .pr(px(4.))
                            .gap(px(6.))
                            .items_center()
                            .rounded(px(8.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(ui.primary.opacity(0.1)))
                            .drag_over::<DraggedHost>(|s, _, _, cx| {
                                s.bg(cx.theme().drop_target)
                                    .border_1()
                                    .border_color(cx.theme().primary)
                            })
                            .on_drop(cx.listener(move |_, dragged: &DraggedHost, window, cx| {
                                let target = (drop_id != DEFAULT_GROUP_ID).then(|| drop_id.clone());
                                asset_menu::move_host(&drop_env, &dragged.id, target, window, cx);
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.expand.toggle(&toggle_id, &auto);
                                this.cached_tree = None;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size_3p5()
                                .text_color(muted_foreground),
                            )
                            .child(
                                div()
                                    .id(("group-check", index))
                                    .test_support()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        let query = this.query.clone();
                                        this.assets.update(cx, |s, cx| {
                                            s.toggle_group(&check_id, &query, cx)
                                        });
                                    }))
                                    .child(check_box(check, cx)),
                            )
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size_4()
                                    .text_color(ui.text_secondary),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(ui.text_secondary)
                                    .child(name),
                            )
                            // `.asset-tree-count`: pill on the soft surface
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded_full()
                                    .bg(ui.main)
                                    .text_size(px(11.))
                                    .line_height(relative(1.4))
                                    .text_color(ui.text_muted)
                                    .child(host_count.to_string()),
                            )
                            .context_menu(move |menu, window, cx| {
                                asset_menu::group_menu(
                                    menu_env.clone(),
                                    menu_id.clone(),
                                    menu,
                                    window,
                                    cx,
                                )
                            })
                            .into_any_element(),
                    );
                }
                TreeRow::Host { id, depth, checked } => {
                    let depth = *depth;
                    let checked = *checked;
                    // 渲染期仅提取展示所需的轻量字段，避免对每行主机整份深拷贝 4 次。
                    let (host_name, subtitle, host_remark, kind) = {
                        let store = self.assets.read(cx);
                        let Some(host) = store.host(id) else {
                            continue;
                        };
                        (
                            host.name.clone(),
                            format!("{}@{}:{}", host.username, host.ip, host.port),
                            host.remark.clone(),
                            HostKind::of(host),
                        )
                    };
                    let kind_label = match kind {
                        HostKind::Linux => t!("assets.linuxHost"),
                        HostKind::Windows => t!("assets.windowsHost"),
                        HostKind::Vnc => t!("assets.vncHost"),
                    };
                    let toggle_id = id.clone();
                    let _group_name: SharedString = format!("host-row-{index}").into();
                    let menu_env = env.clone();
                    let menu_id = id.clone();
                    let open_id = id.clone();
                    let edit_id = id.clone();
                    let del_id = id.clone();
                    let edit_env = env.clone();
                    let del_env = env.clone();
                    let drag_id = id.clone();
                    let drag_name = host_name.clone();
                    let cloud_link = self.cloud_links.get(id).cloned();
                    let open_icon = if kind == HostKind::Linux {
                        IconName::Code
                    } else {
                        IconName::Server
                    };
                    let tip_open = match kind {
                        HostKind::Linux => t!("assets.openTerminal"),
                        HostKind::Windows => t!("assets.openRdp"),
                        HostKind::Vnc => t!("assets.openVnc"),
                    };
                    let check_id = id.clone();
                    let icon_btn = |id: (&'static str, usize), icon: IconName, tip: String, danger: bool, on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
                        // `.asset-tree-host-icon-button`: 24px, 6px corners, 72% opacity, fills on hover
                        let hover_bg: Hsla = if danger { gpui_kit::rgb(0xff4d4f).into() } else { ui.primary };
                        div()
                            .id(id)
                            .test_support()
                            .size(px(24.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .opacity(0.72)
                            .text_color(ui.text_secondary)
                            .hover(move |d| d.opacity(1.).bg(hover_bg).text_color(gpui_kit::white()))
                            .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                            .child(Icon::new(icon).size_4())
                            .on_click(move |e, w, cx| {
                                cx.stop_propagation();
                                on_click(e, w, cx)
                            })
                    };
                    let open_btn = {
                        let id = open_id.clone();
                        icon_btn(
                            ("host-open", index),
                            open_icon,
                            tip_open,
                            false,
                            Box::new(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.emit(AssetPanelEvent::OpenHost(id.clone()))
                            })),
                        )
                    };
                    let row_open_id = id.clone();
                    list.push(
                        h_flex()
                            .id(("host", index))
                            .test_support()
                            .min_h(px(30.))
                            .my(px(2.))
                            .pl(px(16. + depth as f32 * 24.))
                            .pr(px(4.))
                            .py(px(4.))
                            .gap(px(6.))
                            .items_center()
                            .rounded(px(8.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(ui.primary.opacity(0.1)))
                            .when(checked, |d| d.bg(ui.primary.opacity(0.1)))
                            .on_drag(
                                DraggedHost {
                                    id: drag_id,
                                    name: drag_name,
                                },
                                |d, _, _, cx| cx.new(|_| DragPreview(d.name.clone())),
                            )
                            // clicking the row opens the session (ctrl / cmd + click selects instead), like the tree title
                            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                if ev.modifiers().secondary() {
                                    this.assets
                                        .update(cx, |s, cx| s.toggle_host(&toggle_id, cx));
                                } else {
                                    cx.emit(AssetPanelEvent::OpenHost(row_open_id.clone()));
                                }
                            }))
                            .child(
                                div()
                                    .id(("host-check", index))
                                    .test_support()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.assets
                                            .update(cx, |s, cx| s.toggle_host(&check_id, cx));
                                    }))
                                    .child(check_box(
                                        if checked {
                                            CheckState::All
                                        } else {
                                            CheckState::None
                                        },
                                        cx,
                                    )),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.))
                                    .line_height(relative(1.25))
                                    .child(
                                        h_flex()
                                            .gap(px(4.))
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(ui.text)
                                                    .child(host_name),
                                            )
                                            .when_some(cloud_link, |d, link| {
                                                let badge_color = if link.gone {
                                                    theme_danger
                                                } else {
                                                    ui.primary
                                                };
                                                let provider =
                                                    crate::cloud::provider_label(link.provider);
                                                let badge_tip = if link.gone {
                                                    t!(
                                                        "assets.cloudBadgeGoneTooltip",
                                                        provider = provider,
                                                        account = link.account_name.clone(),
                                                        instance = link.instance_id.clone()
                                                    )
                                                } else {
                                                    t!(
                                                        "assets.cloudBadgeTooltip",
                                                        provider = provider,
                                                        account = link.account_name.clone(),
                                                        region = link.region.clone(),
                                                        instance = link.instance_id.clone()
                                                    )
                                                };
                                                d.child(
                                                    div()
                                                        .id(("asset-cloud-badge", index))
                                                        .test_support()
                                                        .flex_none()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .px(px(3.))
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .bg(badge_color.opacity(0.14))
                                                        .tooltip(move |window, cx| {
                                                            gpui_kit::component::tooltip::Tooltip::new(
                                                                badge_tip.clone(),
                                                            )
                                                            .build(window, cx)
                                                        })
                                                        .child(
                                                            Icon::new(IconName::Cloud)
                                                                .size_3()
                                                                .text_color(badge_color),
                                                        ),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.))
                                            .text_color(ui.text_muted)
                                            .child(subtitle),
                                    )
                                    .child(
                                        h_flex()
                                            .gap(px(6.))
                                            .text_size(px(11.))
                                            .text_color(ui.text_muted)
                                            .child(kind_label)
                                            .when(!host_remark.is_empty(), |d| {
                                                d.child(div().truncate().child(host_remark))
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap(px(2.))
                                    .child(open_btn)
                                    .child(icon_btn(
                                        ("host-edit", index),
                                        IconName::SquarePen,
                                        t!("common.edit"),
                                        false,
                                        Box::new(move |_, window, cx| {
                                            if let Some(host) =
                                                edit_env.store.read(cx).host(&edit_id).cloned()
                                            {
                                                HostDialog::open(
                                                    edit_env.store.clone(),
                                                    Some(host),
                                                    None,
                                                    window,
                                                    cx,
                                                )
                                            }
                                        }),
                                    ))
                                    .child(icon_btn(
                                        ("host-delete", index),
                                        IconName::Trash,
                                        t!("common.delete"),
                                        true,
                                        Box::new(move |_, window, cx| {
                                            if let Some(host) =
                                                del_env.store.read(cx).host(&del_id).cloned()
                                            {
                                                asset_menu::confirm_delete_host(
                                                    &del_env, &host, window, cx,
                                                )
                                            }
                                        }),
                                    )),
                            )
                            .context_menu(move |menu, window, cx| {
                                if let Some(host) = menu_env.store.read(cx).host(&menu_id).cloned()
                                {
                                    asset_menu::host_menu(
                                        menu_env.clone(),
                                        host,
                                        menu,
                                        window,
                                        cx,
                                    )
                                } else {
                                    menu
                                }
                            })
                            .into_any_element(),
                    );
                }
            }
        }

        let recent = self.recent_block(cx);
        let body: AnyElement = if loading && total == 0 {
            div()
                .p_4()
                .text_size(px(12.))
                .text_color(muted_foreground)
                .child(t!("assets.loadingHosts"))
                .into_any_element()
        } else if total == 0 {
            div()
                .p_4()
                .text_size(px(12.))
                .text_color(muted_foreground)
                .child(t!("assets.noHosts"))
                .into_any_element()
        } else if visible == 0 {
            div()
                .p_4()
                .text_size(px(12.))
                .text_color(muted_foreground)
                .child(t!("assets.noMatchedHosts"))
                .into_any_element()
        } else {
            v_flex().children(list).into_any_element()
        };

        let summary = t!(
            "assets.selectedSummary",
            selected = selected_count,
            visible = visible,
            total = total
        );
        let linux_for_broadcast = linux_targets.clone();
        let linux_for_upload = linux_targets;

        let ui = crate::theme::ui(cx);
        // `.workbench-asset-panel` (380px, 12px/14px gutter on the window background) holding the white
        // `.asset-sidebar-panel` card: 14px padding, 10px gaps, 14px corners, hairline border and a soft shadow
        div()
            .id("asset-panel")
            .test_support()
            .w(px(380.))
            .min_w(px(320.))
            .h_full()
            .flex_none()
            .pr(px(12.))
            .pb(px(14.))
            .bg(ui.page)
            .child(
                v_flex()
                    .size_full()
                    .gap(px(10.))
                    .p(px(14.))
                    .overflow_hidden()
                    .bg(ui.card)
                    .rounded(px(14.))
                    .border_1()
                    .border_color(ui.border)
                    .shadow(vec![BoxShadow {
                        color: gpui_kit::rgba(0x26304419).into(),
                        offset: point(px(0.), px(16.)),
                        blur_radius: px(36.),
                        spread_radius: px(0.),
                        inset: false,
                    }])
                    .text_color(ui.text)
                    .child(
                        h_flex()
                            .items_start()
                            .justify_between()
                            .child(
                                v_flex().child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::BOLD)
                                        .child(t!("assets.title")),
                                ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("assets-refresh")
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(IconName::RefreshCw))
                                            .loading(loading)
                                            .tooltip(t!("assets.refresh"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.assets.update(cx, |s, cx| s.reload(cx))
                                            })),
                                    )
                                    .child(
                                        Button::new("assets-hide")
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(IconName::X))
                                            .tooltip(t!("assets.hide"))
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(AssetPanelEvent::Close)
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div().child(
                            Input::new(&self.search)
                                .prefix(Icon::new(IconName::Search).size_3p5())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(self.action_button(
                                "assets-add",
                                IconName::Plus,
                                t!("common.add"),
                                true,
                                false,
                                |this, window, cx| {
                                    HostDialog::open(this.assets.clone(), None, None, window, cx)
                                },
                                cx,
                            ))
                            .child(self.action_button(
                                "assets-broadcast",
                                IconName::Code,
                                t!("assets.broadcastTerminal"),
                                true,
                                !has_selection,
                                move |_, _, cx| {
                                    cx.emit(AssetPanelEvent::BroadcastTerminal(
                                        linux_for_broadcast.clone(),
                                    ))
                                },
                                cx,
                            ))
                            .child(self.action_button(
                                "assets-upload",
                                IconName::Upload,
                                t!("assets.batchUpload"),
                                false,
                                !has_selection,
                                move |_, _, cx| {
                                    cx.emit(AssetPanelEvent::BatchUpload(linux_for_upload.clone()))
                                },
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .id("asset-summary")
                            .test_support()
                            .text_size(px(12.))
                            .line_height(relative(1.35))
                            .text_color(ui.text_muted)
                            .child(summary),
                    )
                    .when_some(error, |d, e| {
                        d.child(div().text_size(px(11.)).text_color(theme_danger).child(e))
                    })
                    .child(
                        div()
                            .id("asset-tree")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(recent)
                            .child(body)
                            .context_menu(move |menu, _, _| {
                                asset_menu::empty_menu(env.clone(), menu)
                            }),
                    ),
            )
    }
}
