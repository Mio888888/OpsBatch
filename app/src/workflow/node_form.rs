//! The configuration form of one workflow node (port of `ConfigForm` in `NodeEditModal.tsx`). Every edit is written
//! back as the node's `config` string in exactly the shapes the Tauri build used.

use crate::scale::px;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_i18n::t;
use ops_workflow::model::CloudActionConfig;
use serde_json::{json, Value};

use crate::stores::assets::AssetsStore;
use crate::widgets::choice::{confirmed_value, new_select, Choice, ChoiceSelect};
use crate::widgets::form::{field, switch_row};

pub const REMOTE_PATH_QUICK_FILLS: &[(&str, &str)] = &[
    ("batchTransfer.hostName", "/home/{host}/"),
    ("batchTransfer.firstDir", "/home/{firstdir:/home}/"),
    ("/tmp/", "/tmp/"),
    ("/opt/", "/opt/"),
    ("/home/", "/home/"),
    ("/var/log/", "/var/log/"),
    ("/usr/local/bin/", "/usr/local/bin/"),
    ("/etc/", "/etc/"),
    ("/data/", "/data/"),
    ("/www/wwwroot/", "/www/wwwroot/"),
    ("/var/www/", "/var/www/"),
    ("/usr/local/src/", "/usr/local/src/"),
];

// ---------------------------------------------------------------------------
// Config shapes (pure, tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConfig {
    pub direction: String,
    pub local_paths: Vec<String>,
    pub remote_path: String,
}

impl TransferConfig {
    pub fn parse(config: &str) -> Self {
        let v: Value = serde_json::from_str(config).unwrap_or(Value::Null);
        let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let paths: Vec<String> = match v.get("localPaths").and_then(Value::as_array) {
            Some(list) if !list.is_empty() => list
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Some(text("localPath"))
                .filter(|s| !s.is_empty())
                .into_iter()
                .collect(),
        };
        Self {
            direction: if text("direction") == "download" {
                "download".into()
            } else {
                "upload".into()
            },
            local_paths: paths,
            remote_path: text("remotePath"),
        }
    }

    pub fn to_config(&self) -> String {
        json!({
            "localPath": self.local_paths.first().cloned().unwrap_or_default(),
            "localPaths": self.local_paths,
            "remotePath": self.remote_path,
            "direction": self.direction,
        })
        .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchConfig {
    pub expression: String,
    /// `(label, value)`; the value `*` is the default branch.
    pub cases: Vec<(String, String)>,
}

impl SwitchConfig {
    pub fn parse(config: &str) -> Self {
        let v: Value = serde_json::from_str(config).unwrap_or(Value::Null);
        let cases: Vec<(String, String)> = v
            .get("cases")
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .map(|c| {
                        (
                            c.get("label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            c.get("value")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![(t!("nodeEdit.branchDefault"), "*".into())]);
        Self {
            expression: v
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            cases,
        }
    }

    pub fn to_config(&self) -> String {
        json!({ "expression": self.expression, "cases": self.cases.iter().map(|(l, v)| json!({"label": l, "value": v})).collect::<Vec<_>>() }).to_string()
    }
}

pub fn parse_host_ids(config: &str) -> Vec<String> {
    serde_json::from_str::<Value>(config)
        .ok()
        .and_then(|v| {
            v.get("hostIds").and_then(Value::as_array).map(|l| {
                l.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

pub fn host_ids_config(ids: &[String]) -> String {
    json!({ "hostIds": ids }).to_string()
}

/// 将逗号或换行分隔的云实例 ID 输入拆分为去空白字符串列表。
pub fn parse_instance_ids_input(raw: &str) -> Vec<String> {
    raw.split([',', '，', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn normalized_cloud_action_value(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stop" => "stop",
        "reboot" | "restart" => "reboot",
        "snapshot" => "snapshot",
        _ => "start",
    }
}

/// 云操作节点表单中最近获得焦点的输入控件，用于模板芯片精准插入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloudFocusField {
    AccountId,
    Region,
    InstanceIds,
    DiskId,
    SnapshotName,
}

/// Template chips offered next to the input of a node type: `(label, text to insert)`.
pub fn snippets(kind: &str) -> Vec<(String, String)> {
    let mut chips = vec![
        (
            t!("nodeEdit.snippetOutput"),
            "{{lastResult.output}}".to_string(),
        ),
        (
            t!("nodeEdit.snippetExitCode"),
            "{{lastResult.exitCode}}".to_string(),
        ),
        (
            t!("nodeEdit.snippetSuccess"),
            "{{lastResult.success}}".to_string(),
        ),
    ];
    if matches!(
        kind,
        "command" | "script" | "quickAction" | "rollback" | "transfer"
    ) {
        chips.push(("IP".into(), "{{host.ip}}".into()));
        chips.push((t!("nodeEdit.snippetHostName"), "{{host.name}}".into()));
    }
    if matches!(kind, "condition" | "switch") {
        chips.push((
            t!("nodeEdit.snippetSucceeded"),
            "{{lastResult.exitCode}} === 0".into(),
        ));
        chips.push((
            t!("nodeEdit.snippetFailed"),
            "{{lastResult.exitCode}} !== 0".into(),
        ));
        chips.push((
            t!("nodeEdit.snippetContains"),
            "{{lastResult.output}}.includes(\"\")".into(),
        ));
    }
    chips
}

// ---------------------------------------------------------------------------
// The form view
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum NodeFormEvent {
    Config(String),
}

pub struct NodeForm {
    kind: String,
    assets: Entity<AssetsStore>,
    /// command / quickAction / script / rollback / confirm text.
    text: Entity<TextareaState>,
    /// delay seconds, condition expression, switch expression, transfer remote path.
    line: Entity<InputState>,
    direction: Entity<ChoiceSelect>,
    transfer: TransferConfig,
    switch: SwitchConfig,
    case_inputs: Vec<(Entity<InputState>, Entity<InputState>)>,
    host_ids: Vec<String>,
    /// 云操作节点（`cloudAction`）的配置状态及对应表单控件。
    cloud_action: CloudActionConfig,
    cloud_action_select: Entity<ChoiceSelect>,
    cloud_account_id: Entity<InputState>,
    cloud_region: Entity<InputState>,
    cloud_instance_ids: Entity<InputState>,
    cloud_disk_id: Entity<InputState>,
    cloud_snapshot_name: Entity<InputState>,
    cloud_focus: CloudFocusField,
    _subs: Vec<Subscription>,
}

impl EventEmitter<NodeFormEvent> for NodeForm {}

fn has_text_area(kind: &str) -> bool {
    matches!(
        kind,
        "command" | "quickAction" | "script" | "rollback" | "confirm"
    )
}

fn placeholder_for(kind: &str) -> String {
    match kind {
        "command" | "quickAction" => t!("nodeEdit.commandPlaceholder"),
        "script" => t!("nodeEdit.scriptPlaceholder"),
        "rollback" => t!("nodeEdit.rollbackCommand"),
        "confirm" => t!("nodeEdit.confirmPlaceholder"),
        "delay" => t!("nodeEdit.delaySeconds"),
        "condition" => t!("nodeEdit.conditionPlaceholder"),
        "switch" => t!("nodeEdit.expressionPlaceholder"),
        "transfer" => t!("nodeEdit.remoteFilePath"),
        _ => t!("nodeEdit.configContent"),
    }
}

impl NodeForm {
    pub fn new(
        kind: &str,
        config: &str,
        assets: Entity<AssetsStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let transfer = TransferConfig::parse(config);
        let switch = SwitchConfig::parse(config);
        let line_initial = match kind {
            "delay" | "condition" => config.to_string(),
            "switch" => switch.expression.clone(),
            "transfer" => transfer.remote_path.clone(),
            _ => String::new(),
        };
        let text_initial = if has_text_area(kind) {
            config.to_string()
        } else {
            String::new()
        };
        let ph = placeholder_for(kind);
        let text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(ph.clone())
                .auto_grow(3, 8)
                .default_value(text_initial)
        });
        let line = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(ph)
                .default_value(line_initial)
        });
        let direction = cx.new(|cx| {
            new_select(
                vec![
                    Choice::new("upload", t!("nodeEdit.uploadLabel")),
                    Choice::new("download", t!("nodeEdit.downloadLabel")),
                ],
                &transfer.direction,
                window,
                cx,
            )
        });
        let mut cloud_action = if kind == "cloudAction" {
            CloudActionConfig::parse_lossy(config)
        } else {
            CloudActionConfig::default()
        };
        cloud_action.action = normalized_cloud_action_value(&cloud_action.action).to_string();
        let cloud_action_select = cx.new(|cx| {
            new_select(
                vec![
                    Choice::new("start", t!("nodeEdit.cloudActionStart")),
                    Choice::new("stop", t!("nodeEdit.cloudActionStop")),
                    Choice::new("reboot", t!("nodeEdit.cloudActionReboot")),
                    Choice::new("snapshot", t!("nodeEdit.cloudActionSnapshot")),
                ],
                &cloud_action.action,
                window,
                cx,
            )
        });
        let cloud_account_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("nodeEdit.cloudAccountIdPlaceholder"))
                .default_value(cloud_action.account_id.clone())
        });
        let cloud_region = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("nodeEdit.cloudRegionPlaceholder"))
                .default_value(cloud_action.region.clone())
        });
        let cloud_instance_ids = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("nodeEdit.cloudInstanceIdsPlaceholder"))
                .default_value(cloud_action.instance_ids.join(", "))
        });
        let cloud_disk_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("nodeEdit.cloudDiskIdPlaceholder"))
                .default_value(cloud_action.disk_id.clone())
        });
        let cloud_snapshot_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("nodeEdit.cloudSnapshotNamePlaceholder"))
                .default_value(cloud_action.snapshot_name.clone())
        });
        let cloud_focus = if cloud_action.action == "snapshot" {
            CloudFocusField::SnapshotName
        } else {
            CloudFocusField::InstanceIds
        };
        let mut this = Self {
            kind: kind.to_string(),
            assets,
            text: text.clone(),
            line: line.clone(),
            direction: direction.clone(),
            transfer,
            switch,
            case_inputs: Vec::new(),
            host_ids: if kind == "selectHost" {
                parse_host_ids(config)
            } else {
                Vec::new()
            },
            cloud_action,
            cloud_action_select: cloud_action_select.clone(),
            cloud_account_id: cloud_account_id.clone(),
            cloud_region: cloud_region.clone(),
            cloud_instance_ids: cloud_instance_ids.clone(),
            cloud_disk_id: cloud_disk_id.clone(),
            cloud_snapshot_name: cloud_snapshot_name.clone(),
            cloud_focus,
            _subs: Vec::new(),
        };
        let subs = vec![
            cx.subscribe(&text, |this, state, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    let v = state.read(cx).value().to_string();
                    cx.emit(NodeFormEvent::Config(v));
                    let _ = this;
                }
            }),
            cx.subscribe(&line, |this, state, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    let v = state.read(cx).value().to_string();
                    this.line_changed(v, cx);
                }
            }),
            cx.subscribe(&direction, |this, _, ev, cx| {
                if let Some(v) = confirmed_value(ev) {
                    this.transfer.direction = v;
                    cx.emit(NodeFormEvent::Config(this.transfer.to_config()));
                    cx.notify();
                }
            }),
            cx.subscribe(&cloud_action_select, |this, _, ev, cx| {
                if let Some(v) = confirmed_value(ev) {
                    this.cloud_action.action = normalized_cloud_action_value(&v).to_string();
                    if this.cloud_action.action == "snapshot" {
                        this.cloud_focus = CloudFocusField::SnapshotName;
                    }
                    this.emit_cloud_action(cx);
                    cx.notify();
                }
            }),
            Self::bind_cloud_input(
                &cloud_account_id,
                CloudFocusField::AccountId,
                |cfg, v| cfg.account_id = v.trim().to_string(),
                cx,
            ),
            Self::bind_cloud_input(
                &cloud_region,
                CloudFocusField::Region,
                |cfg, v| cfg.region = v.trim().to_string(),
                cx,
            ),
            Self::bind_cloud_input(
                &cloud_instance_ids,
                CloudFocusField::InstanceIds,
                |cfg, v| cfg.instance_ids = parse_instance_ids_input(&v),
                cx,
            ),
            Self::bind_cloud_input(
                &cloud_disk_id,
                CloudFocusField::DiskId,
                |cfg, v| cfg.disk_id = v.trim().to_string(),
                cx,
            ),
            Self::bind_cloud_input(
                &cloud_snapshot_name,
                CloudFocusField::SnapshotName,
                |cfg, v| cfg.snapshot_name = v,
                cx,
            ),
            cx.observe(&this.assets, |_, _, cx| cx.notify()),
        ];
        this._subs = subs;
        if kind == "switch" {
            this.rebuild_case_inputs(window, cx);
        }
        this
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn text_input(&self) -> &Entity<TextareaState> {
        &self.text
    }
    pub fn line_input(&self) -> &Entity<InputState> {
        &self.line
    }
    pub fn case_inputs(&self) -> &[(Entity<InputState>, Entity<InputState>)] {
        &self.case_inputs
    }
    /// 获取当前云操作配置快照（供视图和集成测试读取）。
    pub fn cloud_action_config(&self) -> &CloudActionConfig {
        &self.cloud_action
    }
    /// 获取云操作类型下拉框实体。
    pub fn cloud_action_select(&self) -> &Entity<ChoiceSelect> {
        &self.cloud_action_select
    }
    /// 获取手动云账号输入框实体。
    pub fn cloud_account_input(&self) -> &Entity<InputState> {
        &self.cloud_account_id
    }
    /// 获取手动区域输入框实体。
    pub fn cloud_region_input(&self) -> &Entity<InputState> {
        &self.cloud_region
    }
    /// 获取手动实例 ID 输入框实体。
    pub fn cloud_instance_ids_input(&self) -> &Entity<InputState> {
        &self.cloud_instance_ids
    }
    /// 获取云盘 ID 输入框实体。
    pub fn cloud_disk_input(&self) -> &Entity<InputState> {
        &self.cloud_disk_id
    }
    /// 获取快照名称模板输入框实体。
    pub fn cloud_snapshot_name_input(&self) -> &Entity<InputState> {
        &self.cloud_snapshot_name
    }

    fn bind_cloud_input(
        input: &Entity<InputState>,
        focus_field: CloudFocusField,
        apply: fn(&mut CloudActionConfig, String),
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(input, move |this, state, ev: &InputEvent, cx| match ev {
            InputEvent::Focus => {
                this.cloud_focus = focus_field;
            }
            InputEvent::Change => {
                let value = state.read(cx).value().to_string();
                apply(&mut this.cloud_action, value);
                this.emit_cloud_action(cx);
            }
            _ => {}
        })
    }

    fn emit_cloud_action(&self, cx: &mut Context<Self>) {
        cx.emit(NodeFormEvent::Config(self.cloud_action.to_config()));
    }

    fn active_cloud_input(&self) -> Option<&Entity<InputState>> {
        let show_manual = !self.cloud_action.use_selected_hosts;
        let show_snapshot = self.cloud_action.action == "snapshot";
        match self.cloud_focus {
            CloudFocusField::AccountId if show_manual => Some(&self.cloud_account_id),
            CloudFocusField::Region if show_manual => Some(&self.cloud_region),
            CloudFocusField::InstanceIds if show_manual => Some(&self.cloud_instance_ids),
            CloudFocusField::DiskId if show_snapshot => Some(&self.cloud_disk_id),
            CloudFocusField::SnapshotName if show_snapshot => Some(&self.cloud_snapshot_name),
            _ if show_snapshot => Some(&self.cloud_snapshot_name),
            _ if show_manual => Some(&self.cloud_instance_ids),
            _ => None,
        }
    }

    fn line_changed(&mut self, value: String, cx: &mut Context<Self>) {
        match self.kind.as_str() {
            "delay" | "condition" => cx.emit(NodeFormEvent::Config(value)),
            "switch" => {
                self.switch.expression = value;
                cx.emit(NodeFormEvent::Config(self.switch.to_config()));
            }
            "transfer" => {
                self.transfer.remote_path = value;
                cx.emit(NodeFormEvent::Config(self.transfer.to_config()));
            }
            _ => {}
        }
    }

    fn rebuild_case_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.case_inputs = self
            .switch
            .cases
            .iter()
            .enumerate()
            .map(|(i, (label, value))| {
                let l = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(t!("nodeEdit.labelPlaceholder"))
                        .default_value(label.clone())
                });
                let v = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(t!("nodeEdit.valuePlaceholder"))
                        .default_value(value.clone())
                });
                self._subs
                    .push(cx.subscribe(&l, move |this, s, ev: &InputEvent, cx| {
                        if let InputEvent::Change = ev {
                            if let Some(c) = this.switch.cases.get_mut(i) {
                                c.0 = s.read(cx).value().to_string();
                                cx.emit(NodeFormEvent::Config(this.switch.to_config()));
                            }
                        }
                    }));
                self._subs
                    .push(cx.subscribe(&v, move |this, s, ev: &InputEvent, cx| {
                        if let InputEvent::Change = ev {
                            if let Some(c) = this.switch.cases.get_mut(i) {
                                c.1 = s.read(cx).value().to_string();
                                cx.emit(NodeFormEvent::Config(this.switch.to_config()));
                            }
                        }
                    }));
                (l, v)
            })
            .collect();
    }

    pub fn add_case(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.switch.cases.len() + 1;
        self.switch
            .cases
            .push((t!("nodeEdit.branchPlaceholder", count = n), String::new()));
        self.rebuild_case_inputs(window, cx);
        cx.emit(NodeFormEvent::Config(self.switch.to_config()));
        cx.notify();
    }

    pub fn remove_case(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.switch.cases.len() {
            self.switch.cases.remove(index);
            self.rebuild_case_inputs(window, cx);
            cx.emit(NodeFormEvent::Config(self.switch.to_config()));
            cx.notify();
        }
    }

    pub fn toggle_host(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(i) = self.host_ids.iter().position(|h| h == id) {
            self.host_ids.remove(i);
        } else {
            self.host_ids.push(id.to_string());
        }
        cx.emit(NodeFormEvent::Config(host_ids_config(&self.host_ids)));
        cx.notify();
    }

    fn set_local_paths(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        self.transfer.local_paths = paths;
        cx.emit(NodeFormEvent::Config(self.transfer.to_config()));
        cx.notify();
    }

    fn pick_local(&mut self, directory: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: !directory,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let list: Vec<String> = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let _ = this.update(cx, |this, cx| this.set_local_paths(list, cx));
        })
        .detach();
    }

    fn insert_snippet(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.to_string();
        if self.kind == "cloudAction" {
            if let Some(target) = self.active_cloud_input().cloned() {
                target.update(cx, |s, cx| s.insert(text, window, cx));
            }
        } else if has_text_area(&self.kind) {
            self.text.update(cx, |s, cx| s.insert(text, window, cx));
        } else {
            self.line.update(cx, |s, cx| s.insert(text, window, cx));
        }
    }

    pub fn set_remote_path(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let p = path.to_string();
        self.line.update(cx, |s, cx| s.set_value(p, window, cx));
        self.transfer.remote_path = path.to_string();
        cx.emit(NodeFormEvent::Config(self.transfer.to_config()));
    }

    fn chips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .gap_1()
            .flex_wrap()
            .items_center()
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("{ }"),
            )
            .children(
                snippets(&self.kind)
                    .into_iter()
                    .enumerate()
                    .map(|(i, (label, value))| {
                        Button::new(ElementId::Name(format!("wf-snippet-{i}").into()))
                            .ghost()
                            .xsmall()
                            .label(label)
                            .tooltip(value.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_snippet(&value, window, cx)
                            }))
                    }),
            )
    }
}

impl Render for NodeForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let body: AnyElement = match self.kind.as_str() {
            "start" | "end" => div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(t!("nodeEdit.noConfig"))
                .into_any_element(),
            "command" | "quickAction" | "script" | "rollback" | "confirm" => {
                let chips = self.chips(cx);
                v_flex()
                    .gap_1()
                    .child(Textarea::new(&self.text))
                    .child(chips)
                    .into_any_element()
            }
            "delay" | "condition" => {
                let chips = self.chips(cx);
                v_flex()
                    .gap_1()
                    .child(Input::new(&self.line))
                    .child(chips)
                    .into_any_element()
            }
            "switch" => {
                let chips = self.chips(cx);
                v_flex()
                    .gap_2()
                    .child(Input::new(&self.line))
                    .child(chips)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("nodeEdit.branchList")),
                    )
                    .children(self.case_inputs.iter().enumerate().map(|(i, (l, v))| {
                        h_flex()
                            .id(ElementId::Name(format!("wf-case-{i}").into()))
                            .test_support()
                            .gap_1()
                            .items_center()
                            .child(div().flex_1().child(Input::new(l).small()))
                            .child(div().flex_1().child(Input::new(v).small()))
                            .child(
                                Button::new(ElementId::Name(format!("wf-case-del-{i}").into()))
                                    .ghost()
                                    .xsmall()
                                    .label("x")
                                    .tooltip(t!("nodeEdit.deleteBranch"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.remove_case(i, window, cx)
                                    })),
                            )
                    }))
                    .child(
                        Button::new("wf-case-add")
                            .small()
                            .label(t!("nodeEdit.addBranch"))
                            .on_click(cx.listener(|this, _, window, cx| this.add_case(window, cx))),
                    )
                    .into_any_element()
            }
            "transfer" => {
                let chips = self.chips(cx);
                v_flex()
                    .gap_2()
                    .child(Select::new(&self.direction))
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("wf-pick-files")
                                    .small()
                                    .label(t!("nodeEdit.selectFileButton"))
                                    .tooltip(t!("nodeEdit.selectLocalFiles"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.pick_local(false, cx)),
                                    ),
                            )
                            .child(
                                Button::new("wf-pick-folder")
                                    .small()
                                    .label(t!("nodeEdit.selectFolderButton"))
                                    .tooltip(t!("nodeEdit.selectLocalFolder"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.pick_local(true, cx)),
                                    ),
                            ),
                    )
                    .children(self.transfer.local_paths.iter().enumerate().map(|(i, p)| {
                        let name = p
                            .rsplit(['/', '\\'])
                            .find(|s| !s.is_empty())
                            .unwrap_or(p)
                            .to_string();
                        let full = p.clone();
                        let remove = p.clone();
                        h_flex()
                            .id(ElementId::Name(format!("wf-local-{i}").into()))
                            .test_support()
                            .gap_2()
                            .items_center()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(full),
                                    ),
                            )
                            .child(
                                Button::new(ElementId::Name(format!("wf-local-del-{i}").into()))
                                    .ghost()
                                    .xsmall()
                                    .label("x")
                                    .tooltip(t!("common.delete"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let rest: Vec<String> = this
                                            .transfer
                                            .local_paths
                                            .iter()
                                            .filter(|x| **x != remove)
                                            .cloned()
                                            .collect();
                                        this.set_local_paths(rest, cx);
                                    })),
                            )
                    }))
                    .child(Input::new(&self.line))
                    .child(chips)
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.muted_foreground)
                            .child(t!("nodeEdit.remotePathQuickFill")),
                    )
                    .child(
                        h_flex().gap_1().flex_wrap().children(
                            REMOTE_PATH_QUICK_FILLS.iter().enumerate().map(
                                |(i, (label, value))| {
                                    Button::new(ElementId::Name(format!("wf-preset-{i}").into()))
                                        .ghost()
                                        .xsmall()
                                        .label(if label.contains('.') {
                                            t!(label)
                                        } else {
                                            (*label).to_string()
                                        })
                                        .tooltip(*value)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_remote_path(value, window, cx)
                                        }))
                                },
                            ),
                        ),
                    )
                    .into_any_element()
            }
            "selectHost" => {
                let hosts: Vec<(String, String)> = self
                    .assets
                    .read(cx)
                    .hosts
                    .iter()
                    .map(|h| {
                        (
                            h.id.clone(),
                            if h.name.is_empty() {
                                h.ip.clone()
                            } else {
                                h.name.clone()
                            },
                        )
                    })
                    .collect();
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.muted_foreground)
                            .child(t!("nodeEdit.selectTargetHosts")),
                    )
                    .child(
                        v_flex()
                            .id("wf-host-list")
                            .max_h(px(200.))
                            .overflow_y_scroll()
                            .border_1()
                            .border_color(theme.border)
                            .rounded(px(6.))
                            .p_1()
                            .when(hosts.is_empty(), |d| {
                                d.child(
                                    div()
                                        .p_3()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .child(t!("nodeEdit.noHosts")),
                                )
                            })
                            .children(hosts.into_iter().enumerate().map(|(i, (id, name))| {
                                let selected = self.host_ids.contains(&id);
                                h_flex()
                                    .id(ElementId::Name(format!("wf-host-{i}").into()))
                                    .test_support()
                                    .gap_2()
                                    .px_1p5()
                                    .py_1()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .when(selected, |d| d.bg(theme.accent))
                                    .child(div().child(if selected { "☑" } else { "☐" }))
                                    .child(div().text_size(px(12.)).child(name))
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_host(&id, cx)
                                        }),
                                    )
                            })),
                    )
                    .when(!self.host_ids.is_empty(), |d| {
                        d.child(
                            div()
                                .id("wf-host-count")
                                .test_support()
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .child(t!("nodeEdit.selectedCount", count = self.host_ids.len())),
                        )
                    })
                    .into_any_element()
            }
            "cloudAction" => {
                let show_manual = !self.cloud_action.use_selected_hosts;
                let show_snapshot = self.cloud_action.action == "snapshot";
                let show_chips = show_manual || show_snapshot;
                let chips = show_chips.then(|| self.chips(cx));
                let form_entity = cx.entity();
                v_flex()
                    .gap_2()
                    .child(field(
                        t!("nodeEdit.cloudAction"),
                        div()
                            .id("wf-cloud-action")
                            .test_support()
                            .child(Select::new(&self.cloud_action_select)),
                        None,
                        cx,
                    ))
                    .child(switch_row(
                        "wf-cloud-use-hosts",
                        self.cloud_action.use_selected_hosts,
                        t!("nodeEdit.cloudUseSelectedHosts"),
                        t!("nodeEdit.cloudUseSelectedHostsHint"),
                        move |checked, _, cx| {
                            form_entity.update(cx, |this, cx| {
                                this.cloud_action.use_selected_hosts = checked;
                                this.emit_cloud_action(cx);
                                cx.notify();
                            });
                        },
                        cx,
                    ))
                    .when(show_manual, |d| {
                        d.child(field(
                            t!("nodeEdit.cloudAccountId"),
                            div()
                                .id("wf-cloud-account")
                                .test_support()
                                .child(Input::new(&self.cloud_account_id)),
                            None,
                            cx,
                        ))
                        .child(field(
                            t!("nodeEdit.cloudRegion"),
                            div()
                                .id("wf-cloud-region")
                                .test_support()
                                .child(Input::new(&self.cloud_region)),
                            None,
                            cx,
                        ))
                        .child(field(
                            t!("nodeEdit.cloudInstanceIds"),
                            div()
                                .id("wf-cloud-instances")
                                .test_support()
                                .child(Input::new(&self.cloud_instance_ids)),
                            None,
                            cx,
                        ))
                    })
                    .when(show_snapshot, |d| {
                        d.when(show_manual, |d| {
                            d.child(field(
                                t!("nodeEdit.cloudDiskId"),
                                div()
                                    .id("wf-cloud-disk")
                                    .test_support()
                                    .child(Input::new(&self.cloud_disk_id)),
                                None,
                                cx,
                            ))
                        })
                        .child(field(
                            t!("nodeEdit.cloudSnapshotName"),
                            div()
                                .id("wf-cloud-snapshot-name")
                                .test_support()
                                .child(Input::new(&self.cloud_snapshot_name)),
                            None,
                            cx,
                        ))
                    })
                    .when_some(chips, |d, chips| d.child(chips))
                    .into_any_element()
            }
            _ => Input::new(&self.line).into_any_element(),
        };
        v_flex()
            .id("wf-node-form")
            .test_support()
            .gap_2()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        host_ids_config, normalized_cloud_action_value, parse_host_ids, parse_instance_ids_input,
        snippets, SwitchConfig, TransferConfig,
    };

    #[test]
    fn transfer_config_keeps_the_original_shape_and_reads_legacy_forms() {
        let c = TransferConfig::parse(
            r#"{"localPath":"/a","remotePath":"/tmp/","direction":"download"}"#,
        );
        assert_eq!(
            (
                c.direction.as_str(),
                c.local_paths.clone(),
                c.remote_path.as_str()
            ),
            ("download", vec!["/a".to_string()], "/tmp/")
        );
        let multi = TransferConfig::parse(
            r#"{"localPath":"/ignored","localPaths":["/x","","/y"],"remotePath":"/r"}"#,
        );
        assert_eq!(multi.local_paths, ["/x", "/y"]);
        assert_eq!(multi.direction, "upload", "default direction");
        let json: serde_json::Value = serde_json::from_str(&multi.to_config()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"localPath": "/x", "localPaths": ["/x", "/y"], "remotePath": "/r", "direction": "upload"})
        );
        assert_eq!(TransferConfig::parse("garbage").local_paths.len(), 0);
    }

    #[test]
    fn switch_config_round_trips_and_defaults_to_a_catch_all() {
        let d = SwitchConfig::parse("");
        assert_eq!(d.cases.len(), 1);
        assert_eq!(d.cases[0].1, "*");
        let c = SwitchConfig {
            expression: "{{lastResult.exitCode}}".into(),
            cases: vec![("成功".into(), "0".into()), ("其它".into(), "*".into())],
        };
        assert_eq!(SwitchConfig::parse(&c.to_config()), c);
        assert_eq!(
            SwitchConfig::parse(r#"{"expression":"x","cases":[]}"#)
                .cases
                .len(),
            0
        );
    }

    #[test]
    fn host_selection_config() {
        assert_eq!(parse_host_ids(r#"{"hostIds":["a","b"]}"#), ["a", "b"]);
        assert!(parse_host_ids("").is_empty());
        assert_eq!(host_ids_config(&["a".into()]), r#"{"hostIds":["a"]}"#);
    }

    #[test]
    fn snippets_depend_on_the_node_type() {
        let values = |k: &str| snippets(k).into_iter().map(|s| s.1).collect::<Vec<_>>();
        assert_eq!(values("delay").len(), 3);
        assert!(values("command").contains(&"{{host.ip}}".to_string()));
        assert!(values("condition").contains(&"{{lastResult.exitCode}} === 0".to_string()));
        assert!(!values("condition").contains(&"{{host.ip}}".to_string()));
        assert_eq!(values("cloudAction").len(), 3);
    }

    #[test]
    fn cloud_action_form_helpers_normalize_action_and_split_instance_ids() {
        assert_eq!(normalized_cloud_action_value("START"), "start");
        assert_eq!(normalized_cloud_action_value("stop"), "stop");
        assert_eq!(normalized_cloud_action_value("restart"), "reboot");
        assert_eq!(normalized_cloud_action_value("snapshot"), "snapshot");
        assert_eq!(normalized_cloud_action_value("unknown"), "start");

        assert_eq!(
            parse_instance_ids_input("i-1, i-2，i-3\n i-4 , "),
            vec!["i-1", "i-2", "i-3", "i-4"]
        );
        assert!(parse_instance_ids_input("  , \n ").is_empty());
    }
}
